use std::io::Cursor;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::upload::UploadResponse;
use whatsapp_rust::wacore::download::MediaType;

use super::{BotContext, BoxFut, Command, CommandResult};

pub struct Instagram;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
const CRAWLER_UA: &str = "facebookexternalhit/1.1";
const MAX_HTML_BYTES: u64 = 4 * 1024 * 1024;
const MAX_VIDEO_BYTES: u64 = 60 * 1024 * 1024; // 60 MB batas WhatsApp
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024; // 20 MB batas gambar
const MAX_CAROUSEL_ITEMS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgMediaKind {
    Video,
    Image,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IgMediaItem {
    kind: IgMediaKind,
    url: String,
    slide_number: Option<usize>,
}

#[derive(Debug, Clone)]
struct ExtractedIgPost {
    author: Option<String>,
    caption: Option<String>,
    items: Vec<IgMediaItem>,
    total_slides: usize,
}

struct UploadedIgItem {
    kind: IgMediaKind,
    mimetype: &'static str,
    slide_number: Option<usize>,
    upload: UploadResponse,
}

fn extract_shortcode(url: &str) -> Option<&str> {
    let patterns = ["/reel/", "/reels/", "/p/", "/tv/"];
    for p in patterns {
        if let Some(pos) = url.find(p) {
            let rest = &url[pos + p.len()..];
            let code = rest.split('?').next().unwrap_or(rest);
            let code = code.split('&').next().unwrap_or(code);
            let code = code.split('#').next().unwrap_or(code);
            let code = code.trim_matches('/');
            if !code.is_empty() {
                return Some(code);
            }
        }
    }
    None
}

fn id_to_pk(shortcode: &str) -> Option<u64> {
    let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let code = if shortcode.len() > 28 {
        &shortcode[..shortcode.len() - 28]
    } else {
        shortcode
    };
    let mut pk: u64 = 0;
    for &b in code.as_bytes() {
        let idx = table.iter().position(|&c| c == b)? as u64;
        pk = pk.checked_mul(64)?.checked_add(idx)?;
    }
    Some(pk)
}

fn html_unescape_url(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace(r"\/", "/")
        .replace(r"\u0026", "&")
}

fn extract_single_item(obj: &Value, slide_number: Option<usize>) -> Option<IgMediaItem> {
    if let Some(versions) = obj.get("video_versions").and_then(|v| v.as_array()) {
        if let Some(url) = versions
            .first()
            .and_then(|v| v.get("url"))
            .and_then(|u| u.as_str())
            .filter(|s| !s.is_empty())
        {
            return Some(IgMediaItem {
                kind: IgMediaKind::Video,
                url: url.to_string(),
                slide_number,
            });
        }
    }

    if let Some(url) = obj
        .get("video_url")
        .and_then(|u| u.as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(IgMediaItem {
            kind: IgMediaKind::Video,
            url: url.to_string(),
            slide_number,
        });
    }

    if let Some(candidates) = obj
        .get("image_versions2")
        .and_then(|iv| iv.get("candidates"))
        .and_then(|c| c.as_array())
    {
        if let Some(url) = candidates
            .first()
            .and_then(|c| c.get("url"))
            .and_then(|u| u.as_str())
            .filter(|s| !s.is_empty())
        {
            return Some(IgMediaItem {
                kind: IgMediaKind::Image,
                url: url.to_string(),
                slide_number,
            });
        }
    }

    if let Some(url) = obj
        .get("display_url")
        .and_then(|u| u.as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(IgMediaItem {
            kind: IgMediaKind::Image,
            url: url.to_string(),
            slide_number,
        });
    }

    None
}

fn parse_media_object(obj: &Value) -> Option<ExtractedIgPost> {
    let author = obj
        .get("user")
        .or_else(|| obj.get("owner"))
        .and_then(|u| u.get("username"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string());

    let caption = obj
        .get("caption")
        .and_then(|c| c.get("text"))
        .and_then(|s| s.as_str())
        .or_else(|| {
            obj.get("edge_media_to_caption")
                .and_then(|e| e.get("edges"))
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
                .and_then(|n| n.get("node"))
                .and_then(|n| n.get("text"))
                .and_then(|s| s.as_str())
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // Selalu ambil semua slide carousel (maks. MAX_CAROUSEL_ITEMS) agar bisa dikirim sebagai carousel
    if let Some(carousel) = obj.get("carousel_media").and_then(|v| v.as_array()) {
        if !carousel.is_empty() {
            let total = carousel.len();
            let mut items = Vec::new();
            for (i, slide) in carousel.iter().take(MAX_CAROUSEL_ITEMS).enumerate() {
                if let Some(item) = extract_single_item(slide, Some(i + 1)) {
                    items.push(item);
                }
            }
            if !items.is_empty() {
                return Some(ExtractedIgPost {
                    author,
                    caption,
                    items,
                    total_slides: total,
                });
            }
        }
    }

    if let Some(edges) = obj
        .get("edge_sidecar_to_children")
        .and_then(|s| s.get("edges"))
        .and_then(|e| e.as_array())
    {
        if !edges.is_empty() {
            let total = edges.len();
            let mut items = Vec::new();
            for (i, edge) in edges.iter().take(MAX_CAROUSEL_ITEMS).enumerate() {
                if let Some(node) = edge.get("node") {
                    if let Some(item) = extract_single_item(node, Some(i + 1)) {
                        items.push(item);
                    }
                }
            }
            if !items.is_empty() {
                return Some(ExtractedIgPost {
                    author,
                    caption,
                    items,
                    total_slides: total,
                });
            }
        }
    }

    let single = extract_single_item(obj, None)?;
    Some(ExtractedIgPost {
        author,
        caption,
        items: vec![single],
        total_slides: 1,
    })
}

fn find_media_in_json<'a>(val: &'a Value, shortcode: &str) -> Option<&'a Value> {
    match val {
        Value::Object(map) => {
            let code_matches = map
                .get("code")
                .or_else(|| map.get("shortcode"))
                .and_then(|v| v.as_str())
                == Some(shortcode);

            if code_matches
                && (map.contains_key("carousel_media")
                    || map.contains_key("video_versions")
                    || map.contains_key("image_versions2")
                    || map.contains_key("edge_sidecar_to_children")
                    || map.contains_key("video_url")
                    || map.contains_key("display_url"))
            {
                return Some(val);
            }

            for v in map.values() {
                if let Some(found) = find_media_in_json(v, shortcode) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_media_in_json(v, shortcode) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_media_from_html(html: &str, shortcode: &str) -> Option<ExtractedIgPost> {
    let mut cursor = html;
    let marker = r#"<script type="application/json""#;

    while let Some(start) = cursor.find(marker) {
        let after_marker = &cursor[start + marker.len()..];
        let Some(tag_end) = after_marker.find('>') else {
            break;
        };
        let body_start = &after_marker[tag_end + 1..];
        let Some(close_pos) = body_start.find("</script>") else {
            break;
        };
        let json_str = &body_start[..close_pos];
        cursor = &body_start[close_pos + "</script>".len()..];

        if !json_str.contains(shortcode) {
            continue;
        }
        if !json_str.contains("carousel_media")
            && !json_str.contains("video_versions")
            && !json_str.contains("image_versions2")
            && !json_str.contains("edge_sidecar_to_children")
            && !json_str.contains("video_url")
            && !json_str.contains("display_url")
        {
            continue;
        }

        if let Ok(parsed) = serde_json::from_str::<Value>(json_str) {
            if let Some(media_obj) = find_media_in_json(&parsed, shortcode) {
                if let Some(post) = parse_media_object(media_obj) {
                    return Some(post);
                }
            }
        }
    }

    None
}

fn try_extract_from_web_html(
    agent: &ureq::Agent,
    original_url: &str,
    shortcode: &str,
) -> Option<ExtractedIgPost> {
    let kind_path = if original_url.contains("/reel/") || original_url.contains("/reels/") {
        "reel"
    } else {
        "p"
    };
    let page_url = format!("https://www.instagram.com/{kind_path}/{shortcode}/");

    let mut resp = agent
        .get(&page_url)
        .header("User-Agent", USER_AGENT)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Sec-Fetch-Mode", "navigate")
        .call()
        .ok()?;

    let html = resp
        .body_mut()
        .with_config()
        .limit(MAX_HTML_BYTES)
        .read_to_string()
        .ok()?;

    extract_media_from_html(&html, shortcode)
}

fn try_native_info_api(agent: &ureq::Agent, pk: u64) -> Option<ExtractedIgPost> {
    let url = format!("https://i.instagram.com/api/v1/media/{pk}/info/");
    let mut resp = agent
        .get(&url)
        .header("User-Agent", USER_AGENT)
        .header("X-IG-App-ID", "936619743392459")
        .header("Accept", "*/*")
        .call()
        .ok()?;

    let buf = resp
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_string()
        .ok()?;
    let val: Value = serde_json::from_str(&buf).ok()?;
    let first = val.get("items")?.as_array()?.first()?;
    parse_media_object(first)
}

static IG_OG_VIDEO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"property="og:video(?::secure_url)?"\s+content="([^"]+)""#).expect("valid regex")
});
static IG_OG_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"property="og:image"\s+content="([^"]+)""#).expect("valid regex")
});

fn extract_og_meta(html: &str) -> Option<ExtractedIgPost> {
    if let Some(caps) = IG_OG_VIDEO_RE.captures(html) {
        if let Some(m) = caps.get(1) {
            let url = html_unescape_url(m.as_str());
            if url.starts_with("http") {
                return Some(ExtractedIgPost {
                    author: None,
                    caption: None,
                    items: vec![IgMediaItem {
                        kind: IgMediaKind::Video,
                        url,
                        slide_number: None,
                    }],
                    total_slides: 1,
                });
            }
        }
    }

    if let Some(caps) = IG_OG_IMAGE_RE.captures(html) {
        if let Some(m) = caps.get(1) {
            let url = html_unescape_url(m.as_str());
            if url.starts_with("http") {
                return Some(ExtractedIgPost {
                    author: None,
                    caption: None,
                    items: vec![IgMediaItem {
                        kind: IgMediaKind::Image,
                        url,
                        slide_number: None,
                    }],
                    total_slides: 1,
                });
            }
        }
    }

    None
}

fn try_extract_from_og_meta(agent: &ureq::Agent, shortcode: &str) -> Option<ExtractedIgPost> {
    let url = format!("https://www.instagram.com/p/{shortcode}/");
    let mut resp = agent
        .get(&url)
        .header("User-Agent", CRAWLER_UA)
        .header("Accept", "text/html,application/xhtml+xml")
        .call()
        .ok()?;

    let html = resp
        .body_mut()
        .with_config()
        .limit(MAX_HTML_BYTES)
        .read_to_string()
        .ok()?;

    extract_og_meta(&html)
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

fn build_video_proto(upload: UploadResponse, mimetype: &'static str, caption: Option<String>) -> wa::message::VideoMessage {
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

/// Resolve URL stream video Instagram saja (menolak foto tunggal dan carousel foto).
pub fn resolve_instagram_video_url(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let shortcode = extract_shortcode(url)
        .ok_or_else(|| "Format link Instagram tidak dikenali.".to_string())?;

    let post = try_extract_from_web_html(agent, url, shortcode)
        .or_else(|| id_to_pk(shortcode).and_then(|pk| try_native_info_api(agent, pk)))
        .or_else(|| try_extract_from_og_meta(agent, shortcode))
        .ok_or_else(|| "Gagal mengekstrak media Instagram. Pastikan post bersifat publik.".to_string())?;

    if post.items.len() != 1 || post.items[0].kind != IgMediaKind::Video {
        return Err(
            "Link Instagram ini berupa foto/slide. SW Grup hanya mendukung format video tunggal."
                .to_string(),
        );
    }

    Ok(post.items[0].url.clone())
}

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

            let shortcode = match extract_shortcode(url) {
                Some(code) => code,
                None => {
                    ctx.reply_quoting("Format link Instagram tidak dikenali. Gunakan link post atau reel.").await?;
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
            let url_owned = url.to_string();
            let sc_owned = shortcode.to_string();
            let post = tokio::task::spawn_blocking(move || {
                try_extract_from_web_html(&agent, &url_owned, &sc_owned)
                    .or_else(|| id_to_pk(&sc_owned).and_then(|pk| try_native_info_api(&agent, pk)))
                    .or_else(|| try_extract_from_og_meta(&agent, &sc_owned))
            })
            .await
            .ok()
            .flatten();

            let post = match post {
                Some(p) if !p.items.is_empty() => p,
                _ => {
                    ctx.reply_quoting("Gagal mengekstrak media Instagram. Pastikan post bersifat publik.").await?;
                    return Ok(());
                }
            };
            crate::media_memory_checkpoint("ig extracted");

            // Paralelkan unduh + konversi + upload hingga 4 slide sekaligus (hemat waktu 3-4x)
            let slide_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
            let mut join_set = tokio::task::JoinSet::new();

            for (idx, item) in post.items.iter().cloned().enumerate() {
                let sem = std::sync::Arc::clone(&slide_sem);
                let client = std::sync::Arc::clone(&ctx.client);
                let agent = bot.http.clone();
                join_set.spawn(async move {
                    let _permit = sem.acquire_owned().await.ok()?;
                    match item.kind {
                        IgMediaKind::Video => {
                            let upload = super::stream_download_and_upload(
                                &client,
                                agent,
                                item.url,
                                USER_AGENT,
                                Some("https://www.instagram.com/"),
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
                                    slide_number: item.slide_number,
                                    upload,
                                },
                            ))
                        }
                        IgMediaKind::Image => {
                            let (img_bytes, mime) = tokio::task::spawn_blocking(move || {
                                let mut resp = agent
                                    .get(&item.url)
                                    .header("User-Agent", USER_AGENT)
                                    .header("Referer", "https://www.instagram.com/")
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
                            Some((
                                idx,
                                UploadedIgItem {
                                    kind: IgMediaKind::Image,
                                    mimetype: mime,
                                    slide_number: item.slide_number,
                                    upload,
                                },
                            ))
                        }
                    }
                });
            }

            let mut indexed_items: Vec<(usize, UploadedIgItem)> = Vec::with_capacity(post.items.len());
            while let Some(res) = join_set.join_next().await {
                if let Ok(Some(pair)) = res {
                    indexed_items.push(pair);
                }
            }
            indexed_items.sort_by_key(|(idx, _)| *idx);
            let mut uploaded_items: Vec<UploadedIgItem> =
                indexed_items.into_iter().map(|(_, item)| item).collect();

            if uploaded_items.is_empty() {
                ctx.reply_quoting("Gagal mengunduh media Instagram.").await?;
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
                let canonical_url = format!("https://www.instagram.com/p/{shortcode}/");
                let carousel_msg = build_carousel_message(&post, uploaded_items, &canonical_url);
                ctx.send_message(carousel_msg).await?;
            }

            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shortcode() {
        let url = "https://www.instagram.com/p/DX_oaW5D1WR/?img_index=4&cnvx=MTJvdDhkaWhqdHV1Yw==";
        assert_eq!(extract_shortcode(url), Some("DX_oaW5D1WR"));

        let reel = "https://www.instagram.com/reel/C8abc123XYZ/?igsh=foo";
        assert_eq!(extract_shortcode(reel), Some("C8abc123XYZ"));
    }

    #[test]
    fn extracts_all_carousel_slides_from_web_html() {
        let html = r#"<html><body><script type="application/json" data-sjs>{"data":{"xig_polaris_media":{"code":"DX_oaW5D1WR","user":{"username":"rizz0xv"},"caption":{"text":"sunset"},"carousel_media":[{"image_versions2":{"candidates":[{"url":"https://cdn.example/1.webp"}]}},{"image_versions2":{"candidates":[{"url":"https://cdn.example/2.webp"}]}},{"image_versions2":{"candidates":[{"url":"https://cdn.example/3.webp"}]}},{"image_versions2":{"candidates":[{"url":"https://cdn.example/4.webp"}]}}]}}}</script></body></html>"#;

        let all = extract_media_from_html(html, "DX_oaW5D1WR").expect("all slides");
        assert_eq!(all.author.as_deref(), Some("rizz0xv"));
        assert_eq!(all.caption.as_deref(), Some("sunset"));
        assert_eq!(all.total_slides, 4);
        assert_eq!(all.items.len(), 4);
        assert_eq!(all.items[0].url, "https://cdn.example/1.webp");
        assert_eq!(all.items[3].url, "https://cdn.example/4.webp");
    }

    #[test]
    fn extracts_reel_video_from_web_html() {
        let html = r#"<script type="application/json">{"media":{"code":"REEL123","user":{"username":"demo"},"video_versions":[{"url":"https://cdn.example/reel.mp4"}]}}</script>"#;
        let post = extract_media_from_html(html, "REEL123").expect("reel");
        assert_eq!(post.items.len(), 1);
        assert_eq!(post.items[0].kind, IgMediaKind::Video);
        assert_eq!(post.items[0].url, "https://cdn.example/reel.mp4");
    }

    #[test]
    fn extracts_og_meta_fallback() {
        let html = r#"<meta property="og:image" content="https://scontent.example/p.jpg?a=1&amp;b=2" />"#;
        let post = extract_og_meta(html).expect("og image");
        assert_eq!(post.items.len(), 1);
        assert_eq!(post.items[0].kind, IgMediaKind::Image);
        assert_eq!(post.items[0].url, "https://scontent.example/p.jpg?a=1&b=2");
    }
}
