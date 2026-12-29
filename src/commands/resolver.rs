use serde_json::Value;

use super::resolver_proxy;

pub const RESOLVER_BASE_URL: &str = "https://wa-media-resolver.azizawaludin928.workers.dev";
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedItem {
    pub kind: String,
    pub url: String,
    pub mime: String,
    pub protocol: String,
    pub quality: Option<String>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub size: Option<u64>,
    pub headers: Vec<(String, String)>,
}

impl ResolvedItem {
    pub fn is_video(&self) -> bool {
        self.kind == "video"
    }

    pub fn is_image(&self) -> bool {
        self.kind == "image"
    }

    pub fn is_audio(&self) -> bool {
        self.kind == "audio"
    }

    pub fn is_hls(&self) -> bool {
        self.protocol == "hls" || self.url.contains(".m3u8")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMedia {
    pub platform: String,
    pub id: String,
    pub kind: String,
    pub via: String,
    pub title: String,
    pub author_username: Option<String>,
    pub cached: bool,
    pub items: Vec<ResolvedItem>,
    pub audio: Option<ResolvedItem>,
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn parse_resolved_item(raw: &Value, default_kind: &str) -> Option<ResolvedItem> {
    let url = raw
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if url.is_empty() {
        return None;
    }
    let kind = raw
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or(default_kind)
        .to_string();
    let mime = raw
        .get("mime")
        .and_then(Value::as_str)
        .unwrap_or(if kind == "image" {
            "image/jpeg"
        } else if kind == "audio" {
            "audio/mp4"
        } else {
            "video/mp4"
        })
        .to_string();
    let protocol = raw
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("http")
        .to_string();
    let quality = raw
        .get("quality")
        .and_then(Value::as_str)
        .map(str::to_string);
    let width = raw.get("width").and_then(Value::as_u64);
    let height = raw.get("height").and_then(Value::as_u64);
    let size = raw.get("size").and_then(Value::as_u64);
    let mut headers = Vec::new();
    if let Some(obj) = raw.get("headers").and_then(Value::as_object) {
        for (name, value) in obj {
            if let Some(text) = value.as_str() {
                headers.push((name.clone(), text.to_string()));
            }
        }
    }
    Some(ResolvedItem {
        kind,
        url,
        mime,
        protocol,
        quality,
        width,
        height,
        size,
        headers,
    })
}

fn parse_resolve_response(val: &Value) -> Result<ResolvedMedia, String> {
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = val
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let message = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("resolver gagal");
        return Err(if code.is_empty() {
            message.to_string()
        } else {
            format!("{message} ({code})")
        });
    }

    let platform = val
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let id = val
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let kind = val
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let via = val
        .get("via")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let author_username = val
        .get("author")
        .and_then(|a| a.get("username"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut items = Vec::new();
    if let Some(list) = val.get("items").and_then(Value::as_array) {
        for raw in list {
            if let Some(item) = parse_resolved_item(raw, "video") {
                items.push(item);
            }
        }
    }

    if items.is_empty() {
        return Err("resolver tidak mengembalikan media".to_string());
    }

    let audio = val
        .get("audio")
        .and_then(|raw| parse_resolved_item(raw, "audio"));

    let cached = val.get("cached").and_then(Value::as_bool).unwrap_or(false);

    Ok(ResolvedMedia {
        platform,
        id,
        kind,
        via,
        title,
        author_username,
        cached,
        items,
        audio,
    })
}

enum AttemptError {
    Retryable(String),
    Final(String),
}

impl AttemptError {
    fn message(&self) -> String {
        match self {
            AttemptError::Retryable(message) | AttemptError::Final(message) => message.clone(),
        }
    }
}

fn build_endpoint(base: &str, url: &str, proxy: Option<&str>) -> String {
    let mut endpoint = format!("{base}/v1/resolve?url={}", percent_encode(url.trim()));
    if let Some(proxy) = proxy.filter(|p| !p.is_empty()) {
        endpoint.push_str("&proxy=");
        endpoint.push_str(&percent_encode(proxy));
    }
    endpoint
}

fn resolve_once(
    agent: &ureq::Agent,
    base: &str,
    url: &str,
    proxy: Option<&str>,
) -> Result<ResolvedMedia, AttemptError> {
    let endpoint = build_endpoint(base, url, proxy);
    let mut resp = agent
        .get(&endpoint)
        .config()
        .http_status_as_error(false)
        .build()
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .call()
        .map_err(|e| AttemptError::Retryable(format!("request resolver gagal: {e}")))?;

    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| AttemptError::Retryable(format!("gagal membaca response resolver: {e}")))?;
    let val: Value = serde_json::from_str(&body).map_err(|e| {
        let message = format!("response resolver tidak valid: {e}");
        if status >= 500 {
            AttemptError::Retryable(message)
        } else {
            AttemptError::Final(message)
        }
    })?;

    match parse_resolve_response(&val) {
        Ok(media) => Ok(media),
        Err(message) => {
            let code = val
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("");
            if code == "upstream_failed" || status >= 500 {
                Err(AttemptError::Retryable(message))
            } else {
                Err(AttemptError::Final(message))
            }
        }
    }
}

fn observe_proxy_result(proxy: &str, media: &ResolvedMedia) {
    if media.cached {
        return;
    }
    if media.via == "web:proxy" || media.via.ends_with(":proxy") {
        resolver_proxy::report_success(proxy);
    } else if !media.via.starts_with("web:") && !media.via.starts_with("yt:") {
        // Direct web extraction was unavailable and the fallback API answered instead,
        // which means the Worker's proxy attempt failed for this proxy.
        resolver_proxy::report_failure(proxy);
    }
}

pub fn resolve_media(agent: &ureq::Agent, url: &str) -> Result<ResolvedMedia, String> {
    let base = std::env::var("WA_MEDIA_RESOLVER_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| RESOLVER_BASE_URL.to_string());

    if !resolver_proxy::url_uses_proxy(url) {
        return resolve_once(agent, &base, url, None).map_err(|e| e.message());
    }

    let candidates = resolver_proxy::select_candidates(agent);
    for proxy in &candidates {
        match resolve_once(agent, &base, url, Some(proxy)) {
            Ok(media) => {
                observe_proxy_result(proxy, &media);
                return Ok(media);
            }
            Err(AttemptError::Retryable(_)) => {
                resolver_proxy::report_failure(proxy);
            }
            Err(AttemptError::Final(message)) => return Err(message),
        }
    }

    resolve_once(agent, &base, url, None).map_err(|e| e.message())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_success_contract() {
        let val = serde_json::json!({
            "v": 1,
            "ok": true,
            "platform": "instagram",
            "id": "DRFytotD2hV",
            "kind": "video",
            "via": "web:html",
            "title": "snapping turtle",
            "author": { "username": "evanrosenman", "nickname": "Evan Era" },
            "items": [
                {
                    "type": "video",
                    "url": "https://scontent.cdninstagram.com/reel.mp4",
                    "mime": "video/mp4",
                    "headers": { "Referer": "https://www.instagram.com/" }
                }
            ]
        });
        let parsed = parse_resolve_response(&val).expect("valid response");
        assert_eq!(parsed.platform, "instagram");
        assert_eq!(parsed.id, "DRFytotD2hV");
        assert_eq!(parsed.kind, "video");
        assert_eq!(parsed.author_username.as_deref(), Some("evanrosenman"));
        assert_eq!(parsed.items.len(), 1);
        assert!(parsed.items[0].is_video());
        assert_eq!(
            parsed.items[0].headers,
            vec![(
                "Referer".to_string(),
                "https://www.instagram.com/".to_string()
            )]
        );
    }

    #[test]
    fn parses_error_contract() {
        let val = serde_json::json!({
            "v": 1,
            "ok": false,
            "error": { "code": "not_found", "message": "video Facebook tidak ditemukan" }
        });
        let err = parse_resolve_response(&val).unwrap_err();
        assert!(err.contains("video Facebook tidak ditemukan"));
        assert!(err.contains("not_found"));
    }

    #[test]
    fn encodes_query_url() {
        assert_eq!(
            percent_encode("https://www.facebook.com/watch/?v=1&x=a b"),
            "https%3A%2F%2Fwww.facebook.com%2Fwatch%2F%3Fv%3D1%26x%3Da%20b"
        );
    }

    #[test]
    fn builds_endpoint_with_optional_proxy() {
        let base = "https://worker.example";
        let url = "https://vt.tiktok.com/ZSG7PxE17/";
        assert_eq!(
            build_endpoint(base, url, None),
            "https://worker.example/v1/resolve?url=https%3A%2F%2Fvt.tiktok.com%2FZSG7PxE17%2F"
        );
        assert_eq!(
            build_endpoint(base, url, Some("socks4://103.23.100.9:1080")),
            "https://worker.example/v1/resolve?url=https%3A%2F%2Fvt.tiktok.com%2FZSG7PxE17%2F&proxy=socks4%3A%2F%2F103.23.100.9%3A1080"
        );
    }

    #[test]
    fn parses_cached_flag() {
        let val = serde_json::json!({
            "v": 1,
            "ok": true,
            "platform": "tiktok",
            "id": "1",
            "kind": "video",
            "via": "web:proxy",
            "cached": true,
            "items": [
                { "type": "video", "url": "https://cdn.example/v.mp4", "mime": "video/mp4" }
            ]
        });
        let parsed = parse_resolve_response(&val).expect("valid cached response");
        assert!(parsed.cached);
        assert_eq!(parsed.via, "web:proxy");
        assert!(parsed.audio.is_none());
        assert_eq!(parsed.items[0].protocol, "http");
    }

    #[test]
    fn parses_youtube_hls_contract() {
        let val = serde_json::json!({
            "v": 1,
            "ok": true,
            "platform": "youtube",
            "id": "-SEKt_0pdHM",
            "kind": "video",
            "via": "yt:visionos",
            "title": "NMIXX",
            "items": [
                {
                    "type": "video",
                    "url": "https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/270/index.m3u8",
                    "mime": "video/mp4",
                    "protocol": "hls",
                    "quality": "1080p",
                    "width": 1920,
                    "height": 1080,
                    "size": 39103318,
                    "headers": { "User-Agent": "Safari" }
                }
            ],
            "audio": {
                "type": "audio",
                "url": "https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/234/index.m3u8",
                "mime": "audio/mp4",
                "protocol": "hls",
                "quality": "aac-234",
                "size": 2674922,
                "headers": { "User-Agent": "Safari" }
            }
        });
        let parsed = parse_resolve_response(&val).expect("valid youtube response");
        assert_eq!(parsed.platform, "youtube");
        assert_eq!(parsed.items.len(), 1);
        assert!(parsed.items[0].is_video());
        assert!(parsed.items[0].is_hls());
        assert_eq!(parsed.items[0].height, Some(1080));
        assert_eq!(parsed.items[0].size, Some(39103318));
        let audio = parsed.audio.expect("audio");
        assert!(audio.is_audio());
        assert!(audio.is_hls());
        assert_eq!(audio.quality.as_deref(), Some("aac-234"));
    }
}
