use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::resolver::{resolve_media, ResolvedItem, USER_AGENT};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct Facebook;

const MAX_VIDEO_BYTES: u64 = 60 * 1024 * 1024; // 60 MB batas WhatsApp

pub const FB_USER_AGENT: &str = USER_AGENT;

impl Command for Facebook {
    fn name(&self) -> &'static str {
        "fb"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["facebook"]
    }

    fn description(&self) -> &'static str {
        "Download video Facebook / Reels: /fb <link>"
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
                ctx.reply_quoting("❌ Masukkan URL Facebook yang valid.\nContoh: `/fb https://www.facebook.com/watch/?v=...` atau `/fb https://fb.watch/...`").await?;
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

            {
                let agent = bot.http.clone();
                let url_owned = url.to_string();
                let resolved =
                    match tokio::task::spawn_blocking(move || resolve_media(&agent, &url_owned))
                        .await
                    {
                        Ok(Ok(r)) => r,
                        Ok(Err(e)) => {
                            ctx.reply_quoting(format!("Gagal mengekstrak video Facebook: {e}"))
                                .await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Gagal memproses video Facebook: {e}"))
                                .await?;
                            return Ok(());
                        }
                    };

                let video_items: Vec<ResolvedItem> = resolved
                    .items
                    .iter()
                    .filter(|item| item.is_video())
                    .cloned()
                    .collect();
                if video_items.is_empty() {
                    ctx.reply_quoting(
                        "Gagal mengekstrak video Facebook. Pastikan video bersifat publik.",
                    )
                    .await?;
                    return Ok(());
                }

                let mut upload = None;
                let mut last_error = String::new();
                for item in video_items {
                    match super::stream_download_and_upload(
                        &ctx.client,
                        bot.http.clone(),
                        item.url,
                        USER_AGENT,
                        item.headers,
                        MAX_VIDEO_BYTES,
                        MediaType::Video,
                    )
                    .await
                    {
                        Ok(u) => {
                            upload = Some(u);
                            break;
                        }
                        Err(e) => last_error = e,
                    }
                }

                let upload = match upload {
                    Some(u) => u,
                    None => {
                        ctx.reply_quoting(format!("Gagal mengunduh video Facebook: {last_error}"))
                            .await?;
                        return Ok(());
                    }
                };

                let title = if resolved.title.trim().is_empty() {
                    "Facebook Video".to_string()
                } else {
                    resolved.title.clone()
                };

                let mut video = wa::message::VideoMessage::default();
                video.url = Some(upload.url);
                video.direct_path = Some(upload.direct_path);
                video.media_key = Some(upload.media_key.to_vec());
                video.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
                video.file_sha256 = Some(upload.file_sha256.to_vec());
                video.file_length = Some(upload.file_length);
                video.media_key_timestamp = Some(upload.media_key_timestamp);
                video.mimetype = Some("video/mp4".to_string());
                video.caption = Some(format!("*{title}*"));

                let mut message = wa::Message::default();
                message.video_message = MessageField::some(video);

                ctx.send_message(message).await?;
            }

            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}
