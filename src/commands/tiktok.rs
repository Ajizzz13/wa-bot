use std::io::Cursor;

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::upload::UploadResponse;
use whatsapp_rust::wacore::download::MediaType;

use super::resolver::{resolve_media, ResolvedItem, ResolvedMedia, USER_AGENT};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct TikTok;

const MAX_VIDEO_BYTES: u64 = 60 * 1024 * 1024; // 60 MB batas WhatsApp
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TikTokMedia {
    Video(Vec<ResolvedItem>),
    Photos(Vec<ResolvedItem>),
}

#[derive(Debug, Clone)]
struct ExtractedTikTok {
    author: Option<String>,
    title: String,
    media: TikTokMedia,
}

struct UploadedPhoto {
    mimetype: &'static str,
    upload: UploadResponse,
}

fn from_resolved(resolved: &ResolvedMedia) -> Option<ExtractedTikTok> {
    let author = resolved.author_username.clone();
    let title = if resolved.title.trim().is_empty() || resolved.title == "TikTok" {
        "TikTok".to_string()
    } else {
        resolved.title.clone()
    };

    let media = if resolved.kind == "photo" {
        let photos: Vec<ResolvedItem> = resolved
            .items
            .iter()
            .filter(|item| item.is_image())
            .cloned()
            .collect();
        if photos.is_empty() {
            return None;
        }
        TikTokMedia::Photos(photos)
    } else {
        let videos: Vec<ResolvedItem> = resolved
            .items
            .iter()
            .filter(|item| item.is_video())
            .cloned()
            .collect();
        if videos.is_empty() {
            return None;
        }
        TikTokMedia::Video(videos)
    };

    Some(ExtractedTikTok {
        author,
        title,
        media,
    })
}

fn normalize_image_for_whatsapp(bytes: Vec<u8>) -> (Vec<u8>, &'static str) {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return (bytes, "image/jpeg");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"\x89PNG" {
        return (bytes, "image/png");
    }

    if let Ok(img) = image::load_from_memory(&bytes) {
        let rgb = img.to_rgb8();
        drop(img);
        let mut out = Vec::new();
        if rgb
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
            .is_ok()
            && !out.is_empty()
        {
            return (out, "image/jpeg");
        }
    }

    (bytes, "image/jpeg")
}

fn build_caption(extracted: &ExtractedTikTok) -> String {
    let mut header = match &extracted.author {
        Some(user) => format!("*TikTok* • @{user}"),
        None => "*TikTok*".to_string(),
    };

    if extracted.title != "TikTok" {
        let trimmed: String = extracted.title.chars().take(300).collect();
        let suffix = if extracted.title.chars().count() > 300 {
            "…"
        } else {
            ""
        };
        header.push_str(&format!("\n\n{trimmed}{suffix}"));
    }

    header
}

fn build_image_proto(
    upload: UploadResponse,
    mimetype: &'static str,
    caption: Option<String>,
) -> wa::message::ImageMessage {
    let mut img_msg = wa::message::ImageMessage::default();
    img_msg.url = Some(upload.url);
    img_msg.direct_path = Some(upload.direct_path);
    img_msg.media_key = Some(upload.media_key.to_vec());
    img_msg.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
    img_msg.file_sha256 = Some(upload.file_sha256.to_vec());
    img_msg.file_length = Some(upload.file_length);
    img_msg.media_key_timestamp = Some(upload.media_key_timestamp);
    img_msg.mimetype = Some(mimetype.to_string());
    img_msg.caption = caption;
    img_msg
}

fn build_photo_carousel(
    extracted: &ExtractedTikTok,
    photos: Vec<UploadedPhoto>,
    post_url: &str,
) -> wa::Message {
    let total = photos.len();
    let footer_text = extracted.author.as_ref().map(|u| format!("@{u}"));
    let cta_params = serde_json::json!({
        "display_text": "Buka di TikTok",
        "url": post_url,
    })
    .to_string();

    let mut cards = Vec::with_capacity(total);
    for (idx, photo) in photos.into_iter().enumerate() {
        let mut header = wa::message::interactive_message::Header::default();
        header.has_media_attachment = Some(true);
        header.media = Some(
            wa::message::interactive_message::header::Media::ImageMessage(Box::new(
                build_image_proto(photo.upload, photo.mimetype, None),
            )),
        );

        let mut body = wa::message::interactive_message::Body::default();
        body.text = Some(format!("Slide {}/{total}", idx + 1));

        let mut btn =
            wa::message::interactive_message::native_flow_message::NativeFlowButton::default();
        btn.name = Some("cta_url".to_string());
        btn.button_params_json = Some(cta_params.clone());

        let mut native_flow = wa::message::interactive_message::NativeFlowMessage::default();
        native_flow.buttons = vec![btn];
        native_flow.message_version = Some(1);

        let mut card = wa::message::InteractiveMessage::default();
        card.header = MessageField::some(header);
        card.body = MessageField::some(body);
        if let Some(ft) = &footer_text {
            let mut footer = wa::message::interactive_message::Footer::default();
            footer.text = Some(ft.clone());
            card.footer = MessageField::some(footer);
        }
        card.interactive_message = Some(
            wa::message::interactive_message::InteractiveMessage::NativeFlowMessage(Box::new(
                native_flow,
            )),
        );

        cards.push(card);
    }

    let mut carousel = wa::message::interactive_message::CarouselMessage::default();
    carousel.cards = cards;
    carousel.message_version = Some(1);
    carousel.carousel_card_type =
        Some(wa::message::interactive_message::carousel_message::CarouselCardType::HSCROLL_CARDS);

    let mut outer_body = wa::message::interactive_message::Body::default();
    outer_body.text = Some(build_caption(extracted));

    let mut outer = wa::message::InteractiveMessage::default();
    outer.body = MessageField::some(outer_body);
    outer.interactive_message = Some(
        wa::message::interactive_message::InteractiveMessage::CarouselMessage(Box::new(carousel)),
    );

    let mut msg = wa::Message::default();
    msg.interactive_message = MessageField::some(outer);
    msg
}

pub const TIKTOK_USER_AGENT: &str = USER_AGENT;

impl Command for TikTok {
    fn name(&self) -> &'static str {
        "tt"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["tiktok"]
    }

    fn description(&self) -> &'static str {
        "Download foto/video TikTok tanpa watermark"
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
                ctx.reply_quoting(
                    "Masukkan URL TikTok yang valid.\nContoh: `/tt https://vt.tiktok.com/...`",
                )
                .await?;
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
                let extract_agent = bot.http.clone();
                let url_owned = url.to_string();
                let resolved = match tokio::task::spawn_blocking(move || {
                    resolve_media(&extract_agent, &url_owned)
                })
                .await
                {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => {
                        ctx.reply_quoting(format!("Gagal mengekstrak media TikTok: {e}"))
                            .await?;
                        return Ok(());
                    }
                    Err(e) => {
                        ctx.reply_quoting(format!("Gagal memproses media TikTok: {e}"))
                            .await?;
                        return Ok(());
                    }
                };

                let extracted = match from_resolved(&resolved) {
                    Some(res) => res,
                    None => {
                        ctx.reply_quoting(
                            "Gagal mengekstrak media TikTok. Pastikan post bersifat publik.",
                        )
                        .await?;
                        return Ok(());
                    }
                };
                crate::media_memory_checkpoint("tt extracted");

                let agent = bot.http.clone();
                match &extracted.media {
                    TikTokMedia::Video(video_items) => {
                        let mut upload = None;
                        let mut last_error = String::new();
                        for item in video_items {
                            match super::stream_download_and_upload(
                                &ctx.client,
                                agent.clone(),
                                item.url.clone(),
                                USER_AGENT,
                                item.headers.clone(),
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
                                ctx.reply_quoting(format!(
                                    "Gagal mengunduh video TikTok: {last_error}"
                                ))
                                .await?;
                                return Ok(());
                            }
                        };
                        crate::media_memory_checkpoint("tt uploaded");

                        let mut video = wa::message::VideoMessage::default();
                        video.url = Some(upload.url);
                        video.direct_path = Some(upload.direct_path);
                        video.media_key = Some(upload.media_key.to_vec());
                        video.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
                        video.file_sha256 = Some(upload.file_sha256.to_vec());
                        video.file_length = Some(upload.file_length);
                        video.media_key_timestamp = Some(upload.media_key_timestamp);
                        video.mimetype = Some("video/mp4".to_string());
                        video.caption = Some(build_caption(&extracted));

                        let mut message = wa::Message::default();
                        message.video_message = MessageField::some(video);

                        ctx.send_message(message).await?;
                    }
                    TikTokMedia::Photos(photo_items) => {
                        let slide_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
                        let mut join_set = tokio::task::JoinSet::new();

                        for (idx, photo) in photo_items.iter().cloned().enumerate() {
                            let sem = std::sync::Arc::clone(&slide_sem);
                            let client = std::sync::Arc::clone(&ctx.client);
                            let ag = agent.clone();
                            join_set.spawn(async move {
                                let _permit = sem.acquire_owned().await.ok()?;
                                let (img_bytes, mimetype) =
                                    tokio::task::spawn_blocking(move || {
                                        let mut req =
                                            ag.get(&photo.url).header("User-Agent", USER_AGENT);
                                        for (name, value) in &photo.headers {
                                            if name.eq_ignore_ascii_case("user-agent") {
                                                continue;
                                            }
                                            req = req.header(name.as_str(), value.as_str());
                                        }
                                        let mut resp = req.call().ok()?;
                                        let raw = resp
                                            .body_mut()
                                            .with_config()
                                            .limit(MAX_IMAGE_BYTES)
                                            .read_to_vec()
                                            .ok()?;
                                        drop(resp);
                                        if raw.is_empty() {
                                            return None;
                                        }
                                        Some(normalize_image_for_whatsapp(raw))
                                    })
                                    .await
                                    .ok()??;

                                let upload = client
                                    .upload(img_bytes, MediaType::Image, Default::default())
                                    .await
                                    .ok()?;
                                Some((idx, UploadedPhoto { mimetype, upload }))
                            });
                        }

                        let mut indexed: Vec<(usize, UploadedPhoto)> =
                            Vec::with_capacity(photo_items.len());
                        while let Some(res) = join_set.join_next().await {
                            if let Ok(Some(pair)) = res {
                                indexed.push(pair);
                            }
                        }
                        indexed.sort_by_key(|(idx, _)| *idx);
                        let mut uploaded_photos: Vec<UploadedPhoto> =
                            indexed.into_iter().map(|(_, p)| p).collect();

                        if uploaded_photos.is_empty() {
                            ctx.reply_quoting("Gagal mengunduh foto slide TikTok.")
                                .await?;
                            return Ok(());
                        }

                        if uploaded_photos.len() == 1 {
                            let photo = uploaded_photos.remove(0);
                            let mut msg = wa::Message::default();
                            msg.image_message = MessageField::some(build_image_proto(
                                photo.upload,
                                photo.mimetype,
                                Some(build_caption(&extracted)),
                            ));
                            ctx.send_message(msg).await?;
                        } else {
                            let carousel_msg =
                                build_photo_carousel(&extracted, uploaded_photos, url);
                            ctx.send_message(carousel_msg).await?;
                        }
                    }
                }
            }
            crate::media_memory_checkpoint("tt sent");

            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}
