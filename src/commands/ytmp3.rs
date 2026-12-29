use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::resolver::{resolve_media, resolve_media_refresh, ResolvedMedia};
use super::youtube::{download_audio_ffmpeg, pick_audio_item, MAX_AUDIO_BYTES};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct YtMp3;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn ytmp3_tmp_path() -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("wabot_yt_{}_{seq}.m4a", std::process::id()))
}

fn audio_title(resolved: &ResolvedMedia) -> String {
    let title = resolved.title.trim();
    if title.is_empty() {
        "YouTube Audio".to_string()
    } else {
        title.to_string()
    }
}

fn resolve_and_download_audio(agent: &ureq::Agent, url: &str) -> Result<(String, PathBuf), String> {
    let out_m4a = ytmp3_tmp_path();
    let resolved = resolve_media(agent, url)?;
    let title = audio_title(&resolved);
    let audio = pick_audio_item(&resolved)?;
    match download_audio_ffmpeg(audio, &out_m4a) {
        Ok(()) => return Ok((title, out_m4a)),
        Err(first_err) => {
            eprintln!("[YouTube] percobaan audio gagal: {first_err}; refresh resolver");
            match resolve_media_refresh(agent, url) {
                Ok(fresh) => {
                    let fresh_title = audio_title(&fresh);
                    let fresh_audio = pick_audio_item(&fresh)?;
                    match download_audio_ffmpeg(fresh_audio, &out_m4a) {
                        Ok(()) => return Ok((fresh_title, out_m4a)),
                        Err(err) => {
                            eprintln!("[YouTube] percobaan audio setelah refresh gagal: {err}");
                            return Err(err);
                        }
                    }
                }
                Err(err) => {
                    eprintln!("[YouTube] refresh resolver audio gagal: {err}");
                    return Err(first_err);
                }
            }
        }
    }
}

impl Command for YtMp3 {
    fn name(&self) -> &'static str {
        "ytmp3"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["yta", "ytaudio"]
    }

    fn description(&self) -> &'static str {
        "Download audio YouTube M4A"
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

            let _ = ctx.react("⏳").await;
            let _media_permit = bot
                .media_permits
                .clone()
                .acquire_owned()
                .await
                .expect("media semaphore must remain open");
            let _media_heap = super::MediaHeapGuard;

            let agent = bot.http.clone();
            let url_owned = url.to_string();
            let (title, out_m4a) =
                match tokio::task::spawn_blocking(move || -> Result<(String, PathBuf), String> {
                    resolve_and_download_audio(&agent, &url_owned)
                })
                .await
                {
                    Ok(Ok(res)) => res,
                    Ok(Err(e)) => {
                        ctx.reply_quoting(format!("Gagal mengunduh audio: {e}"))
                            .await?;
                        return Ok(());
                    }
                    Err(e) => {
                        ctx.reply_quoting(format!("Gagal memproses audio: {e}"))
                            .await?;
                        return Ok(());
                    }
                };

            let upload = super::stream_file_and_upload(
                &ctx.client,
                out_m4a,
                MAX_AUDIO_BYTES,
                MediaType::Audio,
                true,
            )
            .await?;
            let size_mb = upload.file_length as f64 / (1024.0 * 1024.0);

            let mut audio = wa::message::AudioMessage::default();
            audio.url = Some(upload.url);
            audio.direct_path = Some(upload.direct_path);
            audio.media_key = Some(upload.media_key.to_vec());
            audio.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
            audio.file_sha256 = Some(upload.file_sha256.to_vec());
            audio.file_length = Some(upload.file_length);
            audio.media_key_timestamp = Some(upload.media_key_timestamp);
            audio.mimetype = Some("audio/mp4".to_string());
            audio.ptt = Some(false);

            let mut message = wa::Message::default();
            message.audio_message = MessageField::some(audio);

            ctx.reply_quoting(format!("*{title}*\nM4A • {size_mb:.1} MB"))
                .await?;
            ctx.send_message(message).await?;
            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}
