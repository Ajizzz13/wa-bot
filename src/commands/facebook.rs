use std::io::Cursor;

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::upload::UploadResponse;
use whatsapp_rust::wacore::download::MediaType;

use super::resolver::{resolve_media, ResolvedItem, ResolvedMedia, USER_AGENT};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct Facebook;

const MAX_VIDEO_BYTES: u64 = 60 * 1024 * 1024; // 60 MB batas WhatsApp
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024; // 20 MB batas gambar

pub const FB_USER_AGENT: &str = USER_AGENT;

struct UploadedPhoto {
    mimetype: &'static str,
    upload: UploadResponse,
}

/// Pastikan byte gambar berformat JPEG/PNG agar kompatibel dengan ImageMessage WhatsApp.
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

fn download_image(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
) -> Option<(Vec<u8>, &'static str)> {
    let mut req = agent.get(url).header("User-Agent", USER_AGENT);
    for (name, value) in headers {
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
}

fn build_caption(resolved: &ResolvedMedia) -> String {
    let mut header = match &resolved.author_username {
        Some(user) => format!("*Facebook* • @{user}"),
        None => "*Facebook*".to_string(),
    };

    let title = resolved.title.trim();
    if !title.is_empty() && title != "Facebook" && title != "Facebook Video" {
        let trimmed: String = title.chars().take(300).collect();
        let suffix = if title.chars().count() > 300 {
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
    resolved: &ResolvedMedia,
    photos: Vec<UploadedPhoto>,
    post_url: &str,
) -> wa::Message {
    let total = photos.len();
    let footer_text = resolved.author_username.as_ref().map(|u| format!("@{u}"));
    let cta_params = serde_json::json!({
        "display_text": "Buka di Facebook",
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
    outer_body.text = Some(build_caption(resolved));

    let mut outer = wa::message::InteractiveMessage::default();
    outer.body = MessageField::some(outer_body);
    outer.interactive_message = Some(
        wa::message::interactive_message::InteractiveMessage::CarouselMessage(Box::new(carousel)),
    );

    let mut msg = wa::Message::default();
    msg.interactive_message = MessageField::some(outer);
    msg
}

impl Command for Facebook {
    fn name(&self) -> &'static str {
        "fb"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["facebook"]
    }

    fn description(&self) -> &'static str {
        "Download video/foto Facebook / Reels: /fb <link>"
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
                            ctx.reply_quoting(format!("Gagal mengekstrak media Facebook: {e}"))
                                .await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Gagal memproses media Facebook: {e}"))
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

                if !video_items.is_empty() {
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
                            ctx.reply_quoting(format!(
                                "Gagal mengunduh video Facebook: {last_error}"
                            ))
                            .await?;
                            return Ok(());
                        }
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
                    video.caption = Some(build_caption(&resolved));

                    let mut message = wa::Message::default();
                    message.video_message = MessageField::some(video);

                    ctx.send_message(message).await?;
                } else {
                    let image_items: Vec<ResolvedItem> = resolved
                        .items
                        .iter()
                        .filter(|item| item.is_image())
                        .cloned()
                        .collect();
                    if image_items.is_empty() {
                        ctx.reply_quoting(
                            "Gagal mengekstrak media Facebook. Pastikan post bersifat publik.",
                        )
                        .await?;
                        return Ok(());
                    }

                    if image_items.len() == 1 {
                        let item = image_items.into_iter().next().expect("single image");
                        let img_agent = bot.http.clone();
                        let downloaded = tokio::task::spawn_blocking(move || {
                            download_image(&img_agent, &item.url, &item.headers)
                        })
                        .await
                        .ok()
                        .flatten();
                        let (img_bytes, mimetype) = match downloaded {
                            Some(v) => v,
                            None => {
                                ctx.reply_quoting("Gagal mengunduh foto Facebook.").await?;
                                return Ok(());
                            }
                        };
                        let upload = match ctx
                            .client
                            .upload(img_bytes, MediaType::Image, Default::default())
                            .await
                        {
                            Ok(u) => u,
                            Err(e) => {
                                ctx.reply_quoting(format!("Gagal mengunggah foto Facebook: {e}"))
                                    .await?;
                                return Ok(());
                            }
                        };

                        let mut message = wa::Message::default();
                        message.image_message = MessageField::some(build_image_proto(
                            upload,
                            mimetype,
                            Some(build_caption(&resolved)),
                        ));
                        ctx.send_message(message).await?;
                    } else {
                        let slide_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
                        let mut join_set = tokio::task::JoinSet::new();

                        for (idx, item) in image_items.into_iter().enumerate() {
                            let sem = std::sync::Arc::clone(&slide_sem);
                            let client = std::sync::Arc::clone(&ctx.client);
                            let img_agent = bot.http.clone();
                            join_set.spawn(async move {
                                let _permit = sem.acquire_owned().await.ok()?;
                                let (img_bytes, mimetype) =
                                    tokio::task::spawn_blocking(move || {
                                        download_image(&img_agent, &item.url, &item.headers)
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
                            Vec::with_capacity(resolved.items.len());
                        while let Some(res) = join_set.join_next().await {
                            if let Ok(Some(pair)) = res {
                                indexed.push(pair);
                            }
                        }
                        indexed.sort_by_key(|(idx, _)| *idx);
                        let uploaded_photos: Vec<UploadedPhoto> =
                            indexed.into_iter().map(|(_, p)| p).collect();

                        if uploaded_photos.is_empty() {
                            ctx.reply_quoting("Gagal mengunduh foto Facebook.").await?;
                            return Ok(());
                        }

                        if uploaded_photos.len() == 1 {
                            let photo = uploaded_photos.into_iter().next().expect("single photo");
                            let mut message = wa::Message::default();
                            message.image_message = MessageField::some(build_image_proto(
                                photo.upload,
                                photo.mimetype,
                                Some(build_caption(&resolved)),
                            ));
                            ctx.send_message(message).await?;
                        } else {
                            let carousel = build_photo_carousel(&resolved, uploaded_photos, url);
                            ctx.send_message(carousel).await?;
                        }
                    }
                }
            }

            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}
