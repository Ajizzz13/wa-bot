use std::io::Cursor;

use regex::Regex;
use serde_json::Value;
use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;
use whatsapp_rust::wacore::proto_helpers::wrap_as_album_child;
use whatsapp_rust::upload::UploadResponse;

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

fn extract_img_index(url: &str) -> Option<usize> {
    let query = url.split('?').nth(1)?;
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("img_index=") {
            if let Ok(idx) = val.parse::<usize>() {
                if idx >= 1 {
                    return Some(idx);
                }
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

fn parse_media_object(obj: &Value, img_index: Option<usize>) -> Option<ExtractedIgPost> {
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

    if let Some(carousel) = obj.get("carousel_media").and_then(|v| v.as_array()) {
        if !carousel.is_empty() {
            let total = carousel.len();
            let mut items = Vec::new();
            if let Some(idx) = img_index {
                let zero_based = idx.saturating_sub(1);
                if let Some(target) = carousel.get(zero_based) {
                    if let Some(item) = extract_single_item(target, Some(idx)) {
                        items.push(item);
                    }
                }
            }
            if items.is_empty() {
                for (i, slide) in carousel.iter().take(MAX_CAROUSEL_ITEMS).enumerate() {
                    if let Some(item) = extract_single_item(slide, Some(i + 1)) {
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

    if let Some(edges) = obj
        .get("edge_sidecar_to_children")
        .and_then(|s| s.get("edges"))
        .and_then(|e| e.as_array())
    {
        if !edges.is_empty() {
            let total = edges.len();
            let mut items = Vec::new();
            if let Some(idx) = img_index {
                let zero_based = idx.saturating_sub(1);
                if let Some(node) = edges.get(zero_based).and_then(|e| e.get("node")) {
                    if let Some(item) = extract_single_item(node, Some(idx)) {
                        items.push(item);
                    }
                }
            }
            if items.is_empty() {
                for (i, edge) in edges.iter().take(MAX_CAROUSEL_ITEMS).enumerate() {
                    if let Some(node) = edge.get("node") {
                        if let Some(item) = extract_single_item(node, Some(i + 1)) {
                            items.push(item);
                        }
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

fn extract_media_from_html(
    html: &str,
    shortcode: &str,
    img_index: Option<usize>,
) -> Option<ExtractedIgPost> {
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
                if let Some(post) = parse_media_object(media_obj, img_index) {
                    return Some(post);
                }
            }
        }
    }

    None
}

fn try_extract_from_web_html(
    original_url: &str,
    shortcode: &str,
    img_index: Option<usize>,
) -> Option<ExtractedIgPost> {
    let agent: ureq::Agent = ureq::config::Config::builder().build().into();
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

    extract_media_from_html(&html, shortcode, img_index)
}

fn try_native_info_api(pk: u64, img_index: Option<usize>) -> Option<ExtractedIgPost> {
    let agent: ureq::Agent = ureq::config::Config::builder().build().into();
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
    parse_media_object(first, img_index)
}

fn extract_og_meta(html: &str) -> Option<ExtractedIgPost> {
    let og_video_re = Regex::new(r#"property="og:video(?::secure_url)?"\s+content="([^"]+)""#).ok()?;
    if let Some(caps) = og_video_re.captures(html) {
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

    let og_img_re = Regex::new(r#"property="og:image"\s+content="([^"]+)""#).ok()?;
    if let Some(caps) = og_img_re.captures(html) {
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

fn try_extract_from_og_meta(shortcode: &str) -> Option<ExtractedIgPost> {
    let agent: ureq::Agent = ureq::config::Config::builder().build().into();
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

fn build_caption(post: &ExtractedIgPost, slide_number: Option<usize>, is_album: bool) -> String {
    let mut header = match &post.author {
        Some(user) => format!("*Instagram* • @{user}"),
        None => "*Instagram*".to_string(),
    };

    if !is_album && post.total_slides > 1 {
        if let Some(slide) = slide_number {
            header.push_str(&format!(" • {slide}/{}", post.total_slides));
        }
    }

    if let Some(cap) = &post.caption {
        let trimmed: String = cap.chars().take(300).collect();
        let suffix = if cap.chars().count() > 300 { "…" } else { "" };
        header.push_str(&format!("\n\n{trimmed}{suffix}"));
    }

    header
}

fn build_media_message(item: UploadedIgItem, caption: Option<String>) -> wa::Message {
    let mut message = wa::Message::default();
    match item.kind {
        IgMediaKind::Video => {
            let mut video = wa::message::VideoMessage::default();
            video.url = Some(item.upload.url);
            video.direct_path = Some(item.upload.direct_path);
            video.media_key = Some(item.upload.media_key.to_vec());
            video.file_enc_sha256 = Some(item.upload.file_enc_sha256.to_vec());
            video.file_sha256 = Some(item.upload.file_sha256.to_vec());
            video.file_length = Some(item.upload.file_length);
            video.media_key_timestamp = Some(item.upload.media_key_timestamp);
            video.mimetype = Some(item.mimetype.to_string());
            video.caption = caption;
            message.video_message = MessageField::some(video);
        }
        IgMediaKind::Image => {
            let mut img_msg = wa::message::ImageMessage::default();
            img_msg.url = Some(item.upload.url);
            img_msg.direct_path = Some(item.upload.direct_path);
            img_msg.media_key = Some(item.upload.media_key.to_vec());
            img_msg.file_enc_sha256 = Some(item.upload.file_enc_sha256.to_vec());
            img_msg.file_sha256 = Some(item.upload.file_sha256.to_vec());
            img_msg.file_length = Some(item.upload.file_length);
            img_msg.media_key_timestamp = Some(item.upload.media_key_timestamp);
            img_msg.mimetype = Some(item.mimetype.to_string());
            img_msg.caption = caption;
            message.image_message = MessageField::some(img_msg);
        }
    }
    message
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

            let img_index = extract_img_index(url);

            let _ = ctx.react("⏳").await;
            let _media_permit = bot
                .media_permits
                .clone()
                .acquire_owned()
                .await
                .expect("media semaphore must remain open");
            let _media_heap = super::MediaHeapGuard;

            let post = try_extract_from_web_html(url, shortcode, img_index)
                .or_else(|| id_to_pk(shortcode).and_then(|pk| try_native_info_api(pk, img_index)))
                .or_else(|| try_extract_from_og_meta(shortcode));

            let post = match post {
                Some(p) if !p.items.is_empty() => p,
                _ => {
                    ctx.reply_quoting("Gagal mengekstrak media Instagram. Pastikan post bersifat publik.").await?;
                    return Ok(());
                }
            };
            crate::media_memory_checkpoint("ig extracted");

            let agent: ureq::Agent = ureq::config::Config::builder().build().into();
            let mut uploaded_items: Vec<UploadedIgItem> = Vec::with_capacity(post.items.len());

            for item in &post.items {
                let mut stream_resp = match agent
                    .get(&item.url)
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", "https://www.instagram.com/")
                    .call()
                {
                    Ok(r) => r,
                    Err(e) => {
                        if uploaded_items.is_empty() {
                            ctx.reply_quoting(format!("Gagal mengunduh media Instagram: {e}")).await?;
                            return Ok(());
                        }
                        break;
                    }
                };

                let limit = match item.kind {
                    IgMediaKind::Video => MAX_VIDEO_BYTES,
                    IgMediaKind::Image => MAX_IMAGE_BYTES,
                };

                let raw_bytes = match stream_resp.body_mut().with_config().limit(limit).read_to_vec() {
                    Ok(b) if !b.is_empty() => b,
                    Ok(_) => {
                        if uploaded_items.is_empty() {
                            ctx.reply_quoting("Stream media Instagram kosong.").await?;
                            return Ok(());
                        }
                        break;
                    }
                    Err(e) => {
                        if uploaded_items.is_empty() {
                            ctx.reply_quoting(format!("Gagal membaca media Instagram: {e}")).await?;
                            return Ok(());
                        }
                        break;
                    }
                };

                let (upload, mimetype) = match item.kind {
                    IgMediaKind::Video => {
                        let up = ctx
                            .client
                            .upload(raw_bytes, MediaType::Video, Default::default())
                            .await?;
                        (up, "video/mp4")
                    }
                    IgMediaKind::Image => {
                        let (img_bytes, mime) = normalize_image_for_whatsapp(raw_bytes);
                        let up = ctx
                            .client
                            .upload(img_bytes, MediaType::Image, Default::default())
                            .await?;
                        (up, mime)
                    }
                };

                uploaded_items.push(UploadedIgItem {
                    kind: item.kind,
                    mimetype,
                    slide_number: item.slide_number,
                    upload,
                });
            }

            if uploaded_items.is_empty() {
                ctx.reply_quoting("Gagal mengunduh media Instagram.").await?;
                return Ok(());
            }

            if uploaded_items.len() == 1 {
                let item = uploaded_items.remove(0);
                let caption = build_caption(&post, item.slide_number, false);
                let msg = build_media_message(item, Some(caption));
                ctx.send_message(msg).await?;
            } else {
                let image_count = uploaded_items
                    .iter()
                    .filter(|i| i.kind == IgMediaKind::Image)
                    .count() as u32;
                let video_count = uploaded_items
                    .iter()
                    .filter(|i| i.kind == IgMediaKind::Video)
                    .count() as u32;

                let mut album = wa::message::AlbumMessage::default();
                album.expected_image_count = Some(image_count);
                album.expected_video_count = Some(video_count);

                let mut album_msg = wa::Message::default();
                album_msg.album_message = MessageField::some(album);

                let parent_res = ctx.send_message(album_msg).await?;

                let mut parent_key = wa::MessageKey::default();
                parent_key.remote_jid = Some(ctx.info.source.chat.to_string());
                parent_key.from_me = Some(true);
                parent_key.id = Some(parent_res.message_id.to_string());

                for (idx, item) in uploaded_items.into_iter().enumerate() {
                    let caption = if idx == 0 {
                        Some(build_caption(&post, item.slide_number, true))
                    } else {
                        None
                    };
                    let inner = build_media_message(item, caption);
                    let child = wrap_as_album_child(inner, parent_key.clone());
                    ctx.send_message(child).await?;
                }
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
    fn parses_shortcode_and_img_index() {
        let url = "https://www.instagram.com/p/DX_oaW5D1WR/?img_index=4&cnvx=MTJvdDhkaWhqdHV1Yw==";
        assert_eq!(extract_shortcode(url), Some("DX_oaW5D1WR"));
        assert_eq!(extract_img_index(url), Some(4));

        let reel = "https://www.instagram.com/reel/C8abc123XYZ/?igsh=foo";
        assert_eq!(extract_shortcode(reel), Some("C8abc123XYZ"));
        assert_eq!(extract_img_index(reel), None);
    }

    #[test]
    fn extracts_carousel_slide_from_web_html() {
        let html = r#"<html><body><script type="application/json" data-sjs>{"data":{"xig_polaris_media":{"code":"DX_oaW5D1WR","user":{"username":"rizz0xv"},"caption":{"text":"sunset"},"carousel_media":[{"image_versions2":{"candidates":[{"url":"https://cdn.example/1.webp"}]}},{"image_versions2":{"candidates":[{"url":"https://cdn.example/2.webp"}]}},{"image_versions2":{"candidates":[{"url":"https://cdn.example/3.webp"}]}},{"image_versions2":{"candidates":[{"url":"https://cdn.example/4.webp"}]}}]}}}</script></body></html>"#;

        let slide4 = extract_media_from_html(html, "DX_oaW5D1WR", Some(4)).expect("slide 4");
        assert_eq!(slide4.author.as_deref(), Some("rizz0xv"));
        assert_eq!(slide4.caption.as_deref(), Some("sunset"));
        assert_eq!(slide4.total_slides, 4);
        assert_eq!(slide4.items.len(), 1);
        assert_eq!(slide4.items[0].kind, IgMediaKind::Image);
        assert_eq!(slide4.items[0].url, "https://cdn.example/4.webp");
        assert_eq!(slide4.items[0].slide_number, Some(4));

        let all = extract_media_from_html(html, "DX_oaW5D1WR", None).expect("all slides");
        assert_eq!(all.items.len(), 4);
        assert_eq!(all.items[0].url, "https://cdn.example/1.webp");
        assert_eq!(all.items[3].url, "https://cdn.example/4.webp");
    }

    #[test]
    fn extracts_reel_video_from_web_html() {
        let html = r#"<script type="application/json">{"media":{"code":"REEL123","user":{"username":"demo"},"video_versions":[{"url":"https://cdn.example/reel.mp4"}]}}</script>"#;
        let post = extract_media_from_html(html, "REEL123", None).expect("reel");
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
