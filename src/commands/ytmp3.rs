use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::youtube::{extract_video_id, resolve_audio_stream, MAX_AUDIO_BYTES, MAX_VIDEO_BYTES};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct YtMp3;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Konversi fallback (hanya dipakai jika stream bukan `audio/mp4`, misal WebM atau muxed video MP4).
fn transcode_to_mp3(raw_audio: Vec<u8>, src_mime: String) -> (Vec<u8>, String) {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ext = if src_mime.contains("webm") {
        "webm"
    } else if src_mime.contains("video/mp4") {
        "mp4"
    } else {
        "m4a"
    };
    let fallback_mime = if src_mime.starts_with("audio/") {
        src_mime
    } else {
        "audio/mp4".to_string()
    };

    let tmp_dir = std::env::temp_dir();
    let in_path = tmp_dir.join(format!("wabot_yt_{pid}_{seq}.{ext}"));
    let out_path = tmp_dir.join(format!("wabot_yt_{pid}_{seq}.mp3"));

    if std::fs::write(&in_path, &raw_audio).is_err() {
        return (raw_audio, fallback_mime);
    }

    let status = StdCommand::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&in_path)
        .args(["-vn", "-c:a", "libmp3lame", "-b:a", "128k"])
        .arg(&out_path)
        .status();

    let _ = std::fs::remove_file(&in_path);

    let result = match status {
        Ok(s) if s.success() => match std::fs::read(&out_path) {
            Ok(mp3_bytes) if !mp3_bytes.is_empty() => (mp3_bytes, "audio/mpeg".to_string()),
            _ => (raw_audio, fallback_mime),
        },
        _ => (raw_audio, fallback_mime),
    };

    let _ = std::fs::remove_file(&out_path);
    result
}

impl Command for YtMp3 {
    fn name(&self) -> &'static str {
        "ytmp3"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["yta", "ytaudio"]
    }

    fn description(&self) -> &'static str {
        "Download audio YouTube"
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a MessageContext,
        args: &'a str,
        bot: &'a BotContext,
    ) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let url = args.trim();
            if !url.starts_with("http") {
                ctx.reply_quoting("Masukkan URL YouTube yang valid.\nContoh: `/ytmp3 https://www.youtube.com/watch?v=...`").await?;
                return Ok(());
            }

            let video_id = match extract_video_id(url) {
                Some(id) => id,
                None => {
                    ctx.reply_quoting("Tidak dapat membaca ID video dari link YouTube.").await?;
                    return Ok(());
                }
            };

            let _ = ctx.react("⏳").await;
            let _media_permit = bot
                .media_permits
                .clone()
                .acquire_owned()
                .await
                .expect("media semaphore must remain open");
            let _media_heap = super::MediaHeapGuard;

            let agent = bot.http.clone();
            let vid_owned = video_id.clone();
            let resolved = match tokio::task::spawn_blocking(move || {
                resolve_audio_stream(&agent, &vid_owned)
            })
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    ctx.reply_quoting(format!("Gagal mengekstrak audio: {e}")).await?;
                    return Ok(());
                }
                Err(e) => {
                    ctx.reply_quoting(format!("Gagal memproses audio: {e}")).await?;
                    return Ok(());
                }
            };

            // Jalur cepat: stream audio-only M4A (AAC 128 kbps) langsung di-encrypt & upload streaming
            // tanpa perlu transcode ffmpeg (hemat CPU 1-3 detik & ukuran tetap ~1 MB/menit)
            let (upload, final_mime, fmt_label) =
                if resolved.is_audio_only && resolved.mime == "audio/mp4" {
                    let up = match super::stream_download_and_upload(
                        &ctx.client,
                        bot.http.clone(),
                        resolved.url,
                        resolved.user_agent,
                        None,
                        MAX_AUDIO_BYTES,
                        MediaType::Audio,
                    )
                    .await
                    {
                        Ok(u) => u,
                        Err(e) => {
                            ctx.reply_quoting(format!("Gagal mengunduh audio: {e}")).await?;
                            return Ok(());
                        }
                    };
                    (up, "audio/mp4".to_string(), "M4A")
                } else {
                    // Fallback (WebM / muxed video): ekstrak audio murni via ffmpeg ke MP3
                    let agent2 = bot.http.clone();
                    let url2 = resolved.url;
                    let ua2 = resolved.user_agent;
                    let src_mime = resolved.mime;
                    let limit = if resolved.is_audio_only {
                        MAX_AUDIO_BYTES
                    } else {
                        MAX_VIDEO_BYTES
                    };

                    let (audio_bytes, mime) = match tokio::task::spawn_blocking(move || -> Result<_, String> {
                        let mut resp = agent2
                            .get(&url2)
                            .header("User-Agent", ua2)
                            .call()
                            .map_err(|e| format!("gagal mengunduh stream: {e}"))?;
                        let raw = resp
                            .body_mut()
                            .with_config()
                            .limit(limit)
                            .read_to_vec()
                            .map_err(|e| format!("gagal membaca stream: {e}"))?;
                        if raw.is_empty() {
                            return Err("stream audio kosong".to_string());
                        }
                        Ok(transcode_to_mp3(raw, src_mime))
                    })
                    .await
                    {
                        Ok(Ok(res)) => res,
                        Ok(Err(e)) => {
                            ctx.reply_quoting(format!("Gagal mengunduh audio: {e}")).await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Gagal memproses audio: {e}")).await?;
                            return Ok(());
                        }
                    };

                    let label = if mime == "audio/mpeg" { "MP3" } else { "M4A" };
                    let up = ctx
                        .client
                        .upload(audio_bytes, MediaType::Audio, Default::default())
                        .await?;
                    (up, mime, label)
                };

            let size_mb = upload.file_length as f64 / (1024.0 * 1024.0);

            let mut audio = wa::message::AudioMessage::default();
            audio.url = Some(upload.url);
            audio.direct_path = Some(upload.direct_path);
            audio.media_key = Some(upload.media_key.to_vec());
            audio.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
            audio.file_sha256 = Some(upload.file_sha256.to_vec());
            audio.file_length = Some(upload.file_length);
            audio.media_key_timestamp = Some(upload.media_key_timestamp);
            audio.mimetype = Some(final_mime);
            audio.ptt = Some(false);

            let mut message = wa::Message::default();
            message.audio_message = MessageField::some(audio);

            ctx.reply_quoting(format!("*{}*\n{fmt_label} • {size_mb:.1} MB", resolved.title)).await?;
            ctx.send_message(message).await?;
            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}
