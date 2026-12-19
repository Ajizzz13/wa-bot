use serde_json::Value;

pub const RESOLVER_BASE_URL: &str = "https://wa-media-resolver.azizawaludin928.workers.dev";
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedItem {
    pub kind: String,
    pub url: String,
    pub mime: String,
    pub headers: Vec<(String, String)>,
}

impl ResolvedItem {
    pub fn is_video(&self) -> bool {
        self.kind == "video"
    }

    pub fn is_image(&self) -> bool {
        self.kind == "image"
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
    pub items: Vec<ResolvedItem>,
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
            let url = raw
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if url.is_empty() {
                continue;
            }
            let item_kind = raw
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("video")
                .to_string();
            let mime = raw
                .get("mime")
                .and_then(Value::as_str)
                .unwrap_or(if item_kind == "image" {
                    "image/jpeg"
                } else {
                    "video/mp4"
                })
                .to_string();
            let mut headers = Vec::new();
            if let Some(obj) = raw.get("headers").and_then(Value::as_object) {
                for (name, value) in obj {
                    if let Some(text) = value.as_str() {
                        headers.push((name.clone(), text.to_string()));
                    }
                }
            }
            items.push(ResolvedItem {
                kind: item_kind,
                url,
                mime,
                headers,
            });
        }
    }

    if items.is_empty() {
        return Err("resolver tidak mengembalikan media".to_string());
    }

    Ok(ResolvedMedia {
        platform,
        id,
        kind,
        via,
        title,
        author_username,
        items,
    })
}

pub fn resolve_media(agent: &ureq::Agent, url: &str) -> Result<ResolvedMedia, String> {
    let base = std::env::var("WA_MEDIA_RESOLVER_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| RESOLVER_BASE_URL.to_string());
    let endpoint = format!("{base}/v1/resolve?url={}", percent_encode(url.trim()));

    let mut resp = agent
        .get(&endpoint)
        .config()
        .http_status_as_error(false)
        .build()
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .call()
        .map_err(|e| format!("request resolver gagal: {e}"))?;

    let body = resp
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("gagal membaca response resolver: {e}"))?;
    let val: Value =
        serde_json::from_str(&body).map_err(|e| format!("response resolver tidak valid: {e}"))?;
    parse_resolve_response(&val)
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
}
