use std::io::Cursor;

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::upload::UploadResponse;
use whatsapp_rust::wacore::download::MediaType;

use super::resolver::{resolve_media, USER_AGENT};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct Instagram;

const MAX_VIDEO_BYTES: u64 = 60 * 1024 * 1024; // 60 MB batas WhatsApp
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024; // 20 MB batas gambar

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgMediaKind {
    Video,
    Image,
}

#[derive(Debug, Clone)]
struct IgMediaItem {
    kind: IgMediaKind,
    url: String,
    headers: Vec<(String, String)>,
    slide_number: Option<usize>,
}

#[derive(Debug, Clone)]
struct ExtractedIgPost {
    author: Option<String>,
    caption: Option<String>,
    items: Vec<IgMediaItem>,
}

struct UploadedIgItem {
    kind: IgMediaKind,
    mimetype: &'static str,
    slide_number: Option<usize>,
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

fn build_caption(post: &ExtractedIgPost) -> String {
    let mut header = match &post.author {
        Some(user) => format!("*Instagram* • @{user}"),
        None => "*Instagram*".to_string(),
    };

    if let Some(cap) = &post.caption {
        let trimmed: String = cap.chars().take(300).collect();
        let suffix = if cap.chars().count() > 300 { "…" } else { "" };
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

fn build_video_proto(
    upload: UploadResponse,
    mimetype: &'static str,
    caption: Option<String>,
) -> wa::message::VideoMessage {
    let mut video = wa::message::VideoMessage::default();
    video.url = Some(upload.url);
    video.direct_path = Some(upload.direct_path);
    video.media_key = Some(upload.media_key.to_vec());
    video.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
    video.file_sha256 = Some(upload.file_sha256.to_vec());
    video.file_length = Some(upload.file_length);
    video.media_key_timestamp = Some(upload.media_key_timestamp);
    video.mimetype = Some(mimetype.to_string());
    video.caption = caption;
    video
}

fn build_carousel_message(
    post: &ExtractedIgPost,
    items: Vec<UploadedIgItem>,
    post_url: &str,
) -> wa::Message {
    let total = items.len();
    let footer_text = post.author.as_ref().map(|u| format!("@{u}"));
    let cta_params = serde_json::json!({
        "display_text": "Buka di Instagram",
        "url": post_url,
    })
    .to_string();

    let mut cards = Vec::with_capacity(total);
    for (idx, item) in items.into_iter().enumerate() {
        let slide_num = item.slide_number.unwrap_or(idx + 1);
        let mut header = wa::message::interactive_message::Header::default();
        header.has_media_attachment = Some(true);
        header.media = Some(match item.kind {
            IgMediaKind::Image => wa::message::interactive_message::header::Media::ImageMessage(
                Box::new(build_image_proto(item.upload, item.mimetype, None)),
            ),
            IgMediaKind::Video => wa::message::interactive_message::header::Media::VideoMessage(
                Box::new(build_video_proto(item.upload, item.mimetype, None)),
            ),
        });

        let mut body = wa::message::interactive_message::Body::default();
        body.text = Some(format!("Slide {slide_num}/{total}"));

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
    outer_body.text = Some(build_caption(post));

    let mut outer = wa::message::InteractiveMessage::default();
    outer.body = MessageField::some(outer_body);
    outer.interactive_message = Some(
        wa::message::interactive_message::InteractiveMessage::CarouselMessage(Box::new(carousel)),
    );

    let mut msg = wa::Message::default();
    msg.interactive_message = MessageField::some(outer);
    msg
}

pub const IG_USER_AGENT: &str = USER_AGENT;

impl Command for Instagram {
    fn name(&self) -> &'static str {
        "ig"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["instagram", "reels", "reel"]
    }

    fn description(&self) -> &'static str {
        "Download foto/video Instagram"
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
                ctx.reply_quoting("Masukkan URL Instagram yang valid.\nContoh: `/ig https://www.instagram.com/p/...`").await?;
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
            let resolved = match tokio::task::spawn_blocking(move || {
                resolve_media(&agent, &url_owned)
            })
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    ctx.reply_quoting(format!("Gagal mengekstrak media Instagram: {e}"))
                        .await?;
                    return Ok(());
                }
                Err(e) => {
                    ctx.reply_quoting(format!("Gagal memproses media Instagram: {e}"))
                        .await?;
                    return Ok(());
                }
            };

            let total_items = resolved.items.len();
            let items: Vec<IgMediaItem> = resolved
                .items
                .iter()
                .enumerate()
                .map(|(idx, item)| IgMediaItem {
                    kind: if item.is_video() {
                        IgMediaKind::Video
                    } else {
                        IgMediaKind::Image
                    },
                    url: item.url.clone(),
                    headers: item.headers.clone(),
                    slide_number: if total_items > 1 { Some(idx + 1) } else { None },
                })
                .collect();

            let post = ExtractedIgPost {
                author: resolved.author_username.clone(),
                caption: if resolved.title.trim().is_empty() || resolved.title == "Instagram" {
                    None
                } else {
                    Some(resolved.title.clone())
                },
                items,
            };

            if post.items.is_empty() {
                ctx.reply_quoting(
                    "Gagal mengekstrak media Instagram. Pastikan post bersifat publik.",
                )
                .await?;
                return Ok(());
            }
            crate::media_memory_checkpoint("ig extracted");

            // Proses slide berurutan (1 permit) agar lonjakan RAM tetap rendah
            let slide_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
            let mut join_set = tokio::task::JoinSet::new();

            for (idx, item) in post.items.iter().cloned().enumerate() {
                let sem = std::sync::Arc::clone(&slide_sem);
                let client = std::sync::Arc::clone(&ctx.client);
                let agent = bot.http.clone();
                join_set.spawn(async move {
                    let _permit = sem.acquire_owned().await.ok()?;
                    let IgMediaItem {
                        kind,
                        url,
                        headers,
                        slide_number,
                    } = item;
                    match kind {
                        IgMediaKind::Video => {
                            let upload = super::stream_download_and_upload(
                                &client,
                                agent,
                                url,
                                USER_AGENT,
                                headers,
                                MAX_VIDEO_BYTES,
                                MediaType::Video,
                            )
                            .await
                            .ok()?;
                            Some((
                                idx,
                                UploadedIgItem {
                                    kind: IgMediaKind::Video,
                                    mimetype: "video/mp4",
                                    slide_number,
                                    upload,
                                },
                            ))
                        }
                        IgMediaKind::Image => {
                            let (img_bytes, mime) = tokio::task::spawn_blocking(move || {
                                let mut req = agent.get(&url).header("User-Agent", USER_AGENT);
                                for (name, value) in &headers {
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
                            Some((
                                idx,
                                UploadedIgItem {
                                    kind: IgMediaKind::Image,
                                    mimetype: mime,
                                    slide_number,
                                    upload,
                                },
                            ))
                        }
                    }
                });
            }

            let mut indexed_items: Vec<(usize, UploadedIgItem)> =
                Vec::with_capacity(post.items.len());
            while let Some(res) = join_set.join_next().await {
                if let Ok(Some(pair)) = res {
                    indexed_items.push(pair);
                }
            }
            indexed_items.sort_by_key(|(idx, _)| *idx);
            let mut uploaded_items: Vec<UploadedIgItem> =
                indexed_items.into_iter().map(|(_, item)| item).collect();

            if uploaded_items.is_empty() {
                ctx.reply_quoting("Gagal mengunduh media Instagram.")
                    .await?;
                return Ok(());
            }

            if uploaded_items.len() == 1 {
                let item = uploaded_items.remove(0);
                let caption = Some(build_caption(&post));
                let mut msg = wa::Message::default();
                match item.kind {
                    IgMediaKind::Video => {
                        msg.video_message = MessageField::some(build_video_proto(
                            item.upload,
                            item.mimetype,
                            caption,
                        ));
                    }
                    IgMediaKind::Image => {
                        msg.image_message = MessageField::some(build_image_proto(
                            item.upload,
                            item.mimetype,
                            caption,
                        ));
                    }
                }
                ctx.send_message(msg).await?;
            } else {
                let canonical_url = format!("https://www.instagram.com/p/{}/", resolved.id);
                let carousel_msg = build_carousel_message(&post, uploaded_items, &canonical_url);
                ctx.send_message(carousel_msg).await?;
            }

            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}
