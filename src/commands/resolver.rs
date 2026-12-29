use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::resolver_proxy;

pub const RESOLVER_BASE_URL: &str = "https://wa-media-resolver.azizawaludin928.workers.dev";
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const YT_DIRECT_ATTEMPTS: usize = 4;
const YT_PROXY_ATTEMPTS: usize = 4;
const YT_DIRECT_PHASE_TIMEOUT: Duration = Duration::from_secs(14);
const YT_PROXY_PHASE_TIMEOUT: Duration = Duration::from_secs(26);
const YT_RETRY_PAUSE: Duration = Duration::from_millis(350);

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

fn build_endpoint(base: &str, url: &str, proxy: Option<&str>, refresh: bool) -> String {
    let mut endpoint = format!("{base}/v1/resolve?url={}", percent_encode(url.trim()));
    if let Some(proxy) = proxy.filter(|p| !p.is_empty()) {
        endpoint.push_str("&proxy=");
        endpoint.push_str(&percent_encode(proxy));
    }
    if refresh {
        endpoint.push_str("&refresh=1");
    }
    endpoint
}

fn resolve_once(
    agent: &ureq::Agent,
    base: &str,
    url: &str,
    proxy: Option<&str>,
    refresh: bool,
) -> Result<ResolvedMedia, AttemptError> {
    let endpoint = build_endpoint(base, url, proxy, refresh);
    let mut resp = agent
        .get(&endpoint)
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(REQUEST_TIMEOUT))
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
        if status >= 500 || status == 429 || status == 408 {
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
            let retryable = code == "upstream_failed"
                || status >= 500
                || status == 429
                || status == 408
                || (proxy.is_some() && code == "bad_request");
            if retryable {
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

enum BurstResult {
    Success(ResolvedMedia),
    AllFinal(String),
    Failed(Option<String>),
}

fn spawn_burst(
    agent: &ureq::Agent,
    base: &str,
    url: &str,
    proxies: Vec<Option<String>>,
    refresh: bool,
) -> (mpsc::Receiver<Result<ResolvedMedia, AttemptError>>, usize) {
    let (tx, rx) = mpsc::channel();
    let mut spawned = 0usize;
    for proxy in proxies {
        let tx = tx.clone();
        let agent = agent.clone();
        let base = base.to_string();
        let url = url.to_string();
        let spawned_thread = std::thread::Builder::new()
            .name("yt-resolver".to_string())
            .spawn(move || {
                let outcome = resolve_once(&agent, &base, &url, proxy.as_deref(), refresh);
                if let Some(proxy) = proxy.as_deref() {
                    match &outcome {
                        Ok(media) => observe_proxy_result(proxy, media),
                        Err(AttemptError::Retryable(_)) => resolver_proxy::report_failure(proxy),
                        Err(AttemptError::Final(_)) => {}
                    }
                }
                let _ = tx.send(outcome);
            });
        if spawned_thread.is_ok() {
            spawned += 1;
        }
    }
    (rx, spawned)
}

fn run_burst(
    agent: &ureq::Agent,
    base: &str,
    url: &str,
    proxies: Vec<Option<String>>,
    timeout: Duration,
    refresh: bool,
) -> BurstResult {
    let (rx, expected) = spawn_burst(agent, base, url, proxies, refresh);
    if expected == 0 {
        return BurstResult::Failed(None);
    }
    let deadline = Instant::now() + timeout;
    let mut received = 0usize;
    let mut final_count = 0usize;
    let mut last_error: Option<String> = None;
    while received < expected {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last_error.get_or_insert_with(|| "waktu tunggu resolver habis".to_string());
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok(Ok(media)) => return BurstResult::Success(media),
            Ok(Err(error)) => {
                match error {
                    AttemptError::Retryable(message) => last_error = Some(message),
                    AttemptError::Final(message) => {
                        final_count += 1;
                        last_error = Some(message);
                    }
                }
                received += 1;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                last_error.get_or_insert_with(|| "waktu tunggu resolver habis".to_string());
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if received == expected && final_count == expected {
        if let Some(message) = last_error {
            return BurstResult::AllFinal(message);
        }
    }
    BurstResult::Failed(last_error)
}

fn resolve_youtube(
    agent: &ureq::Agent,
    base: &str,
    url: &str,
    refresh: bool,
) -> Result<ResolvedMedia, String> {
    let first = run_burst(
        agent,
        base,
        url,
        vec![None; YT_DIRECT_ATTEMPTS],
        YT_DIRECT_PHASE_TIMEOUT,
        refresh,
    );
    let mut last_error = match first {
        BurstResult::Success(media) => return Ok(media),
        BurstResult::AllFinal(message) => return Err(message),
        BurstResult::Failed(message) => message,
    };

    let candidates = resolver_proxy::select_candidates(agent);
    if !candidates.is_empty() {
        let proxy_specs = candidates
            .into_iter()
            .take(YT_PROXY_ATTEMPTS)
            .map(Some)
            .collect();
        match run_burst(
            agent,
            base,
            url,
            proxy_specs,
            YT_PROXY_PHASE_TIMEOUT,
            refresh,
        ) {
            BurstResult::Success(media) => return Ok(media),
            BurstResult::AllFinal(message) => return Err(message),
            BurstResult::Failed(message) => {
                if message.is_some() {
                    last_error = message;
                }
            }
        }
    }

    std::thread::sleep(YT_RETRY_PAUSE);
    match run_burst(
        agent,
        base,
        url,
        vec![None; YT_DIRECT_ATTEMPTS],
        YT_DIRECT_PHASE_TIMEOUT,
        refresh,
    ) {
        BurstResult::Success(media) => Ok(media),
        BurstResult::AllFinal(message) | BurstResult::Failed(Some(message)) => Err(message),
        BurstResult::Failed(None) => {
            Err(last_error.unwrap_or_else(|| "resolver YouTube gagal".to_string()))
        }
    }
}

fn resolve_media_inner(
    agent: &ureq::Agent,
    url: &str,
    refresh: bool,
) -> Result<ResolvedMedia, String> {
    let base = std::env::var("WA_MEDIA_RESOLVER_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| RESOLVER_BASE_URL.to_string());

    if resolver_proxy::url_is_youtube(url) {
        return resolve_youtube(agent, &base, url, refresh);
    }

    if !resolver_proxy::url_uses_proxy(url) {
        return resolve_once(agent, &base, url, None, refresh).map_err(|e| e.message());
    }

    let candidates = resolver_proxy::select_candidates(agent);
    for proxy in &candidates {
        match resolve_once(agent, &base, url, Some(proxy), refresh) {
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

    resolve_once(agent, &base, url, None, refresh).map_err(|e| e.message())
}

pub fn resolve_media(agent: &ureq::Agent, url: &str) -> Result<ResolvedMedia, String> {
    resolve_media_inner(agent, url, false)
}

/// Resolve ulang dengan `refresh=1` agar Worker melewati cache dan memberi URL media baru.
pub fn resolve_media_refresh(agent: &ureq::Agent, url: &str) -> Result<ResolvedMedia, String> {
    resolve_media_inner(agent, url, true)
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
            build_endpoint(base, url, None, false),
            "https://worker.example/v1/resolve?url=https%3A%2F%2Fvt.tiktok.com%2FZSG7PxE17%2F"
        );
        assert_eq!(
            build_endpoint(base, url, Some("socks4://103.23.100.9:1080"), false),
            "https://worker.example/v1/resolve?url=https%3A%2F%2Fvt.tiktok.com%2FZSG7PxE17%2F&proxy=socks4%3A%2F%2F103.23.100.9%3A1080"
        );
        assert_eq!(
            build_endpoint(base, url, None, true),
            "https://worker.example/v1/resolve?url=https%3A%2F%2Fvt.tiktok.com%2FZSG7PxE17%2F&refresh=1"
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
