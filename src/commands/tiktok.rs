use std::io::Cursor;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::upload::UploadResponse;
use whatsapp_rust::wacore::download::MediaType;

use super::{BotContext, BoxFut, Command, CommandResult};

pub struct TikTok;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
const MAX_VIDEO_BYTES: u64 = 60 * 1024 * 1024; // 60 MB batas WhatsApp
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_CAROUSEL_ITEMS: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TikTokMedia {
    Video(String),
    Photos(Vec<String>),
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

fn parse_universal_item(item: &Value) -> Option<ExtractedTikTok> {
    let title = item
        .get("desc")
        .and_then(|t| t.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "TikTok".to_string());

    let author = item
        .get("author")
        .and_then(|a| a.get("uniqueId"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string());

    // 1. Foto slide (imagePost.images)
    if let Some(images) = item
        .get("imagePost")
        .and_then(|ip| ip.get("images"))
        .and_then(|a| a.as_array())
    {
        let mut urls = Vec::new();
        for img in images.iter().take(MAX_CAROUSEL_ITEMS) {
            if let Some(u) = img
                .get("imageURL")
                .and_then(|iu| iu.get("urlList"))
                .and_then(|ul| ul.as_array())
                .and_then(|ul| ul.first())
                .and_then(|u| u.as_str())
                .filter(|s| !s.is_empty())
            {
                urls.push(u.to_string());
            }
        }
        if !urls.is_empty() {
            return Some(ExtractedTikTok {
                author,
                title,
                media: TikTokMedia::Photos(urls),
            });
        }
    }

    // 2. Video biasa
    let play_addr = item
        .get("video")
        .and_then(|v| v.get("playAddr"))
        .and_then(|u| u.as_str())
        .filter(|s| !s.is_empty())?
        .to_string();

    Some(ExtractedTikTok {
        author,
        title,
        media: TikTokMedia::Video(play_addr),
    })
}

static UNIVERSAL_DATA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<script id="__UNIVERSAL_DATA_FOR_REHYDRATION__"[^>]*>(.*?)</script>"#)
        .expect("valid regex")
});

fn try_extract_native(agent: &ureq::Agent, url: &str) -> Option<ExtractedTikTok> {
    let mut resp = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.5")
        .call()
        .ok()?;

    let html = resp
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_string()
        .ok()?;
    let json_str = UNIVERSAL_DATA_RE.captures(&html)?.get(1)?.as_str();
    let v: Value = serde_json::from_str(json_str).ok()?;
    drop(html);

    let item = v
        .get("__DEFAULT_SCOPE__")?
        .get("webapp.video-detail")?
        .get("itemInfo")?
        .get("itemStruct")?;

    parse_universal_item(item)
}

fn parse_tikwm_response(v: &Value) -> Option<ExtractedTikTok> {
    if v.get("code").and_then(|c| c.as_i64()) != Some(0) {
        return None;
    }

    let data = v.get("data")?;
    let title = data
        .get("title")
        .and_then(|t| t.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "TikTok".to_string());

    let author = data
        .get("author")
        .and_then(|a| a.get("unique_id"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string());

    // 1. Foto slide (data.images)
    if let Some(images) = data.get("images").and_then(|i| i.as_array()) {
        let urls: Vec<String> = images
            .iter()
            .take(MAX_CAROUSEL_ITEMS)
            .filter_map(|u| u.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        if !urls.is_empty() {
            return Some(ExtractedTikTok {
                author,
                title,
                media: TikTokMedia::Photos(urls),
            });
        }
    }

    // 2. Video biasa
    let stream_url = data
        .get("play")
        .and_then(|u| u.as_str())
        .filter(|s| !s.is_empty())?
        .to_string();

    Some(ExtractedTikTok {
        author,
        title,
        media: TikTokMedia::Video(stream_url),
    })
}

fn try_extract_tikwm(agent: &ureq::Agent, url: &str) -> Option<ExtractedTikTok> {
    let api_url = format!("https://www.tikwm.com/api/?url={url}");
    let mut resp = agent
        .get(&api_url)
        .header("User-Agent", USER_AGENT)
        .call()
        .ok()?;

    let json_str = resp
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
        .ok()?;
    let v: Value = serde_json::from_str(&json_str).ok()?;
    parse_tikwm_response(&v)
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
        let suffix = if extracted.title.chars().count() > 300 { "…" } else { "" };
        header.push_str(&format!("\n\n{trimmed}{suffix}"));
    }

    header
}

fn build_image_proto(upload: UploadResponse, mimetype: &'static str, caption: Option<String>) -> wa::message::ImageMessage {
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

        let mut btn = wa::message::interactive_message::native_flow_message::NativeFlowButton::default();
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
            wa::message::interactive_message::InteractiveMessage::NativeFlowMessage(Box::new(native_flow)),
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

/// Resolve URL stream video TikTok saja (menolak foto slide).
pub fn resolve_tiktok_video_url(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let extracted = try_extract_native(agent, url)
        .or_else(|| try_extract_tikwm(agent, url))
        .ok_or_else(|| "Gagal mengekstrak media TikTok. Pastikan post bersifat publik.".to_string())?;

    match extracted.media {
        TikTokMedia::Video(stream_url) => Ok(stream_url),
        TikTokMedia::Photos(_) => {
            Err("Link TikTok ini berupa foto/slide. SW Grup hanya mendukung format video.".to_string())
        }
    }
}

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
                ctx.reply_quoting("Masukkan URL TikTok yang valid.\nContoh: `/tt https://vt.tiktok.com/...`").await?;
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
                let extracted_res = tokio::task::spawn_blocking(move || {
                    try_extract_native(&extract_agent, &url_owned)
                        .or_else(|| try_extract_tikwm(&extract_agent, &url_owned))
                })
                .await
                .ok()
                .flatten();

                let extracted = match extracted_res {
                    Some(res) => res,
                    None => {
                        ctx.reply_quoting("Gagal mengekstrak media TikTok. Pastikan post bersifat publik.").await?;
                        return Ok(());
                    }
                };
                crate::media_memory_checkpoint("tt extracted");

                let agent = bot.http.clone();
                match &extracted.media {
                    TikTokMedia::Video(stream_url) => {
                        let upload = match super::stream_download_and_upload(
                            &ctx.client,
                            agent,
                            stream_url.clone(),
                            USER_AGENT,
                            Some("https://www.tiktok.com/"),
                            MAX_VIDEO_BYTES,
                            MediaType::Video,
                        )
                        .await
                        {
                            Ok(u) => u,
                            Err(e) => {
                                ctx.reply_quoting(format!("Gagal mengunduh video TikTok: {e}")).await?;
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
                    TikTokMedia::Photos(photo_urls) => {
                        let slide_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
                        let mut join_set = tokio::task::JoinSet::new();

                        for (idx, photo_url) in photo_urls.iter().cloned().enumerate() {
                            let sem = std::sync::Arc::clone(&slide_sem);
                            let client = std::sync::Arc::clone(&ctx.client);
                            let ag = agent.clone();
                            join_set.spawn(async move {
                                let _permit = sem.acquire_owned().await.ok()?;
                                let (img_bytes, mimetype) = tokio::task::spawn_blocking(move || {
                                    let mut resp = ag
                                        .get(&photo_url)
                                        .header("User-Agent", USER_AGENT)
                                        .header("Referer", "https://www.tiktok.com/")
                                        .call()
                                        .ok()?;
                                    let raw = resp
                                        .body_mut()
                                        .with_config()
                                        .limit(MAX_IMAGE_BYTES)
                                        .read_to_vec()
                                        .ok()?;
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

                        let mut indexed: Vec<(usize, UploadedPhoto)> = Vec::with_capacity(photo_urls.len());
                        while let Some(res) = join_set.join_next().await {
                            if let Ok(Some(pair)) = res {
                                indexed.push(pair);
                            }
                        }
                        indexed.sort_by_key(|(idx, _)| *idx);
                        let mut uploaded_photos: Vec<UploadedPhoto> =
                            indexed.into_iter().map(|(_, p)| p).collect();

                        if uploaded_photos.is_empty() {
                            ctx.reply_quoting("Gagal mengunduh foto slide TikTok.").await?;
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
                            let carousel_msg = build_photo_carousel(&extracted, uploaded_photos, url);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tikwm_photo_slideshow() {
        let json = serde_json::json!({
            "code": 0,
            "data": {
                "title": "foto sunset",
                "author": { "unique_id": "kreator" },
                "images": [
                    "https://cdn.example/1.jpeg",
                    "https://cdn.example/2.jpeg",
                    "https://cdn.example/3.jpeg"
                ]
            }
        });
        let parsed = parse_tikwm_response(&json).expect("slideshow");
        assert_eq!(parsed.author.as_deref(), Some("kreator"));
        assert_eq!(parsed.title, "foto sunset");
        assert_eq!(
            parsed.media,
            TikTokMedia::Photos(vec![
                "https://cdn.example/1.jpeg".to_string(),
                "https://cdn.example/2.jpeg".to_string(),
                "https://cdn.example/3.jpeg".to_string(),
            ])
        );
    }

    #[test]
    fn parses_native_photo_slideshow() {
        let item = serde_json::json!({
            "desc": "slide native",
            "author": { "uniqueId": "user1" },
            "imagePost": {
                "images": [
                    { "imageURL": { "urlList": ["https://cdn.example/a.webp"] } },
                    { "imageURL": { "urlList": ["https://cdn.example/b.webp"] } }
                ]
            }
        });
        let parsed = parse_universal_item(&item).expect("native slideshow");
        assert_eq!(parsed.author.as_deref(), Some("user1"));
        assert_eq!(
            parsed.media,
            TikTokMedia::Photos(vec![
                "https://cdn.example/a.webp".to_string(),
                "https://cdn.example/b.webp".to_string(),
            ])
        );
    }
}
