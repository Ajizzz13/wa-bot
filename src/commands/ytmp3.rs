use std::io::{BufWriter, Read, Write};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::youtube::{extract_video_id, resolve_video_stream, MAX_VIDEO_BYTES};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct YtMp3;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Unduh stream Android MP4 langsung ke file sementara (hemat RAM),
/// lalu ekstrak track audionya menjadi MP3 murni 128 kbps via ffmpeg
/// (fallback ke stream-copy M4A jika encoder libmp3lame tidak tersedia).
fn download_and_extract_mp3(
    agent: &ureq::Agent,
    stream_url: &str,
    user_agent: &str,
) -> Result<(Vec<u8>, &'static str, &'static str), String> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_dir = std::env::temp_dir();
    let in_path = tmp_dir.join(format!("wabot_yt_{pid}_{seq}.mp4"));
    let out_mp3 = tmp_dir.join(format!("wabot_yt_{pid}_{seq}.mp3"));
    let out_m4a = tmp_dir.join(format!("wabot_yt_{pid}_{seq}.m4a"));

    let mut resp = agent
        .get(stream_url)
        .header("User-Agent", user_agent)
        .call()
        .map_err(|e| format!("gagal mengunduh stream: {e}"))?;

    let mut total_bytes: u64 = 0;
    {
        let file = std::fs::File::create(&in_path)
            .map_err(|e| format!("gagal membuat file sementara: {e}"))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let mut reader = resp.body_mut().as_reader().take(MAX_VIDEO_BYTES + 1);
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("gagal membaca stream: {e}"))?;
            if n == 0 {
                break;
            }
            total_bytes += n as u64;
            if total_bytes > MAX_VIDEO_BYTES {
                let _ = std::fs::remove_file(&in_path);
                return Err("ukuran video sumber melebihi batas 60 MB".to_string());
            }
            writer
                .write_all(&buf[..n])
                .map_err(|e| format!("gagal menulis file sementara: {e}"))?;
        }
        writer
            .flush()
            .map_err(|e| format!("gagal flush file sementara: {e}"))?;
    }

    if total_bytes == 0 {
        let _ = std::fs::remove_file(&in_path);
        return Err("stream audio kosong".to_string());
    }

    // 1. Konversi ke MP3 murni (128 kbps)
    let mp3_ok = StdCommand::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&in_path)
        .args(["-vn", "-c:a", "libmp3lame", "-b:a", "128k"])
        .arg(&out_mp3)
        .status()
        .is_ok_and(|s| s.success());

    if mp3_ok {
        let bytes = std::fs::read(&out_mp3).ok().filter(|b| !b.is_empty());
        let _ = std::fs::remove_file(&in_path);
        let _ = std::fs::remove_file(&out_mp3);
        if let Some(b) = bytes {
            return Ok((b, "audio/mpeg", "MP3"));
        }
    }

    // 2. Fallback cepat: stream-copy AAC audio-only (-vn -c:a copy) tanpa re-encode
    let m4a_ok = StdCommand::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&in_path)
        .args(["-vn", "-c:a", "copy", "-movflags", "+faststart"])
        .arg(&out_m4a)
        .status()
        .is_ok_and(|s| s.success());

    let _ = std::fs::remove_file(&out_mp3);
    if m4a_ok {
        let bytes = std::fs::read(&out_m4a).ok().filter(|b| !b.is_empty());
        let _ = std::fs::remove_file(&in_path);
        let _ = std::fs::remove_file(&out_m4a);
        if let Some(b) = bytes {
            return Ok((b, "audio/mp4", "M4A"));
        }
    }

    // 3. Fallback terakhir jika ffmpeg tidak terpasang sama sekali
    let _ = std::fs::remove_file(&out_m4a);
    let raw = std::fs::read(&in_path).map_err(|e| format!("gagal membaca file: {e}"))?;
    let _ = std::fs::remove_file(&in_path);
    Ok((raw, "audio/mp4", "M4A"))
}

impl Command for YtMp3 {
    fn name(&self) -> &'static str {
        "ytmp3"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["yta", "ytaudio"]
    }

    fn description(&self) -> &'static str {
        "Download audio YouTube MP3"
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
            let (title, audio_bytes, final_mime, fmt_label) = match tokio::task::spawn_blocking(
                move || -> Result<_, String> {
                    let resolved = resolve_video_stream(&agent, &vid_owned)?;
                    let (bytes, mime, label) =
                        download_and_extract_mp3(&agent, &resolved.url, resolved.user_agent)?;
                    Ok((resolved.title, bytes, mime, label))
                },
            )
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

            let size_mb = audio_bytes.len() as f64 / (1024.0 * 1024.0);
            let upload = ctx
                .client
                .upload(audio_bytes, MediaType::Audio, Default::default())
                .await?;

            let mut audio = wa::message::AudioMessage::default();
            audio.url = Some(upload.url);
            audio.direct_path = Some(upload.direct_path);
            audio.media_key = Some(upload.media_key.to_vec());
            audio.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
            audio.file_sha256 = Some(upload.file_sha256.to_vec());
            audio.file_length = Some(upload.file_length);
            audio.media_key_timestamp = Some(upload.media_key_timestamp);
            audio.mimetype = Some(final_mime.to_string());
            audio.ptt = Some(false);

            let mut message = wa::Message::default();
            message.audio_message = MessageField::some(audio);

            ctx.reply_quoting(format!("*{title}*\n{fmt_label} • {size_mb:.1} MB")).await?;
            ctx.send_message(message).await?;
            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}
