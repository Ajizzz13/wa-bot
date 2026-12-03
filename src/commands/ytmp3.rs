use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::youtube::{download_audio_innertube, extract_video_id};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct YtMp3;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Konversi stream audio-only (M4A/WebM) menjadi MP3 murni (128 kbps) lewat ffmpeg.
/// Jika ffmpeg tidak tersedia atau gagal, fallback ke byte audio-only asli.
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
        .args([
            "-y",
            "-loglevel",
            "error",
            "-i",
        ])
        .arg(&in_path)
        .args([
            "-vn",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
        ])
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

            let (title, raw_audio, src_mime) = match download_audio_innertube(&video_id) {
                Ok(res) => res,
                Err(e) => {
                    ctx.reply_quoting(format!("Gagal mengunduh audio: {e}")).await?;
                    return Ok(());
                }
            };
            crate::media_memory_checkpoint("ytmp3 downloaded");

            let (audio_bytes, final_mime) = transcode_to_mp3(raw_audio, src_mime);
            let size_mb = audio_bytes.len() as f64 / (1024.0 * 1024.0);
            let fmt_label = if final_mime == "audio/mpeg" { "MP3" } else { "M4A" };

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
            audio.mimetype = Some(final_mime);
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
