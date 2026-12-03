use serde_json::Value;
use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::{BotContext, BoxFut, Command, CommandResult};

pub struct Youtube;

const ANDROID_UA: &str = "com.google.android.youtube/21.26.364 (Linux; U; Android 11) gzip";
const IOS_UA: &str = "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
const MAX_VIDEO_BYTES: u64 = 60 * 1024 * 1024; // 60 MB batas WhatsApp
const MAX_AUDIO_BYTES: u64 = 30 * 1024 * 1024; // 30 MB batas audio

pub fn extract_video_id(url: &str) -> Option<String> {
    let url = url.trim();
    if let Some(idx) = url.find("v=") {
        let rest = &url[idx + 2..];
        let id = rest.split('&').next().unwrap_or(rest);
        let id = id.split('#').next().unwrap_or(id);
        if id.len() == 11 {
            return Some(id.to_string());
        }
    }

    for prefix in &["/shorts/", "/embed/", "/v/", "youtu.be/"] {
        if let Some(idx) = url.find(prefix) {
            let rest = &url[idx + prefix.len()..];
            let id = rest.split('?').next().unwrap_or(rest);
            let id = id.split('&').next().unwrap_or(id);
            let id = id.split('#').next().unwrap_or(id);
            let id = id.split('/').next().unwrap_or(id);
            if id.len() == 11 {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn fetch_innertube_player(agent: &ureq::Agent, video_id: &str) -> Result<(String, Value), String> {
    let payload = serde_json::json!({
        "videoId": video_id,
        "context": {
            "client": {
                "clientName": "ANDROID",
                "clientVersion": "21.26.364",
                "androidSdkVersion": 30,
                "userAgent": ANDROID_UA,
                "osName": "Android",
                "osVersion": "11"
            }
        }
    });
    let payload_str = payload.to_string();

    let mut resp = agent
        .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
        .header("Content-Type", "application/json")
        .header("User-Agent", ANDROID_UA)
        .send(&payload_str)
        .map_err(|e| format!("request InnerTube gagal: {e}"))?;

    let body_str = resp
        .body_mut()
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("gagal membaca respons InnerTube: {e}"))?;

    let json_val: Value =
        serde_json::from_str(&body_str).map_err(|e| format!("JSON parse error: {e}"))?;

    let playability = json_val.get("playabilityStatus");
    let status = playability
        .and_then(|p| p.get("status"))
        .and_then(|s| s.as_str())
        .unwrap_or("UNKNOWN");

    if status != "OK" {
        let reason = playability
            .and_then(|p| p.get("reason"))
            .and_then(|r| r.as_str())
            .unwrap_or("video tidak dapat diputar");
        return Err(format!("{status}: {reason}"));
    }

    let title = json_val
        .get("videoDetails")
        .and_then(|v| v.get("title"))
        .and_then(|t| t.as_str())
        .unwrap_or("YouTube Video")
        .to_string();

    Ok((title, json_val))
}

pub fn download_native_innertube(video_id: &str) -> Result<(String, Vec<u8>), String> {
    let agent: ureq::Agent = ureq::config::Config::builder().build().into();
    let (title, json_val) = fetch_innertube_player(&agent, video_id)?;

    let formats = json_val
        .get("streamingData")
        .and_then(|s| s.get("formats"))
        .and_then(|f| f.as_array())
        .ok_or_else(|| "tidak ada format stream langsung".to_string())?;

    let mut stream_url: Option<String> = None;
    for fmt in formats {
        let mime = fmt.get("mimeType").and_then(|m| m.as_str()).unwrap_or("");
        if mime.contains("mp4") {
            if let Some(u) = fmt.get("url").and_then(|u| u.as_str()) {
                stream_url = Some(u.to_string());
                break;
            }
        }
    }
    if stream_url.is_none() {
        for fmt in formats {
            if let Some(u) = fmt.get("url").and_then(|u| u.as_str()) {
                stream_url = Some(u.to_string());
                break;
            }
        }
    }

    let stream_url = stream_url.ok_or_else(|| "format tidak memiliki URL direct".to_string())?;

    let mut stream_resp = agent
        .get(&stream_url)
        .header("User-Agent", ANDROID_UA)
        .call()
        .map_err(|e| format!("gagal mengunduh stream: {e}"))?;

    let bytes = stream_resp
        .body_mut()
        .with_config()
        .limit(MAX_VIDEO_BYTES)
        .read_to_vec()
        .map_err(|e| format!("gagal membaca buffer video: {e}"))?;

    if bytes.is_empty() {
        return Err("buffer video kosong".to_string());
    }

    Ok((title, bytes))
}

/// Pilih URL stream audio-only terbaik dari `adaptiveFormats`.
/// Prioritas: `audio/mp4` (AAC) dengan bitrate terbaik, lalu `audio/webm` (Opus).
pub fn pick_best_audio_stream(json_val: &Value) -> Option<(String, String)> {
    let adaptive = json_val
        .get("streamingData")?
        .get("adaptiveFormats")?
        .as_array()?;

    let mut best_mp4: Option<(u64, String)> = None;
    let mut best_other: Option<(u64, String, String)> = None;

    for fmt in adaptive {
        let mime = fmt.get("mimeType").and_then(|m| m.as_str()).unwrap_or("");
        if !mime.starts_with("audio/") {
            continue;
        }
        let Some(url) = fmt.get("url").and_then(|u| u.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let bitrate = fmt
            .get("averageBitrate")
            .or_else(|| fmt.get("bitrate"))
            .and_then(|b| b.as_u64())
            .unwrap_or(0);

        if mime.starts_with("audio/mp4") {
            if best_mp4.as_ref().is_none_or(|(b, _)| bitrate > *b) {
                best_mp4 = Some((bitrate, url.to_string()));
            }
        } else {
            let base_mime = mime.split(';').next().unwrap_or("audio/webm").to_string();
            if best_other.as_ref().is_none_or(|(b, _, _)| bitrate > *b) {
                best_other = Some((bitrate, url.to_string(), base_mime));
            }
        }
    }

    if let Some((_, url)) = best_mp4 {
        return Some((url, "audio/mp4".to_string()));
    }
    best_other.map(|(_, url, mime)| (url, mime))
}

fn fetch_innertube_ios(agent: &ureq::Agent, video_id: &str) -> Result<(String, Value), String> {
    let payload = serde_json::json!({
        "videoId": video_id,
        "context": {
            "client": {
                "clientName": "IOS",
                "clientVersion": "20.10.4",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82"
            }
        }
    });
    let payload_str = payload.to_string();

    let mut resp = agent
        .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
        .header("Content-Type", "application/json")
        .header("User-Agent", IOS_UA)
        .send(&payload_str)
        .map_err(|e| format!("request InnerTube iOS gagal: {e}"))?;

    let body_str = resp
        .body_mut()
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("gagal membaca respons InnerTube iOS: {e}"))?;

    let json_val: Value =
        serde_json::from_str(&body_str).map_err(|e| format!("JSON parse error: {e}"))?;

    let playability = json_val.get("playabilityStatus");
    let status = playability
        .and_then(|p| p.get("status"))
        .and_then(|s| s.as_str())
        .unwrap_or("UNKNOWN");

    if status != "OK" {
        let reason = playability
            .and_then(|p| p.get("reason"))
            .and_then(|r| r.as_str())
            .unwrap_or("video tidak dapat diputar");
        return Err(format!("{status}: {reason}"));
    }

    let title = json_val
        .get("videoDetails")
        .and_then(|v| v.get("title"))
        .and_then(|t| t.as_str())
        .unwrap_or("YouTube Audio")
        .to_string();

    Ok((title, json_val))
}

/// Unduh stream audio-only dari YouTube InnerTube (klien iOS menyediakan URL adaptiveFormats audio-only langsung).
/// Jika klien iOS gagal, fallback ke stream Android lalu diekstrak audionya lewat ffmpeg.
pub fn download_audio_innertube(video_id: &str) -> Result<(String, Vec<u8>, String), String> {
    let agent: ureq::Agent = ureq::config::Config::builder().build().into();

    if let Ok((title, json_val)) = fetch_innertube_ios(&agent, video_id) {
        if let Some((stream_url, mime)) = pick_best_audio_stream(&json_val) {
            if let Ok(mut stream_resp) = agent
                .get(&stream_url)
                .header("User-Agent", IOS_UA)
                .call()
            {
                if let Ok(bytes) = stream_resp
                    .body_mut()
                    .with_config()
                    .limit(MAX_AUDIO_BYTES)
                    .read_to_vec()
                {
                    if !bytes.is_empty() {
                        return Ok((title, bytes, mime));
                    }
                }
            }
        }
    }

    // Fallback terakhir: unduh muxed Android MP4 lalu ffmpeg membuang track video (-vn) menjadi MP3 murni
    let (title, bytes) = download_native_innertube(video_id)?;
    Ok((title, bytes, "video/mp4".to_string()))
}

impl Command for Youtube {
    fn name(&self) -> &'static str {
        "yt"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["youtube", "ytdl"]
    }

    fn description(&self) -> &'static str {
        "Download video YouTube"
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
                ctx.reply_quoting("Masukkan URL YouTube yang valid.\nContoh: `/yt https://www.youtube.com/watch?v=...`").await?;
                return Ok(());
            }

            let video_id = match extract_video_id(url) {
                Some(id) => id,
                None => {
                    ctx.reply_quoting("Tidak dapat membaca ID video dari link YouTube.").await?;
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

            let (title, video_bytes) = match download_native_innertube(&video_id) {
                Ok(res) => res,
                Err(e) => {
                    ctx.reply_quoting(format!("Gagal mengunduh video: {e}")).await?;
                    return Ok(());
                }
            };

            let upload = ctx
                .client
                .upload(video_bytes, MediaType::Video, Default::default())
                .await?;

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
            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_audio_only_adaptive_stream() {
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    { "mimeType": "video/mp4; codecs=\"avc1\"", "bitrate": 2000000, "url": "https://video.example/v.mp4" },
                    { "mimeType": "audio/webm; codecs=\"opus\"", "averageBitrate": 160000, "url": "https://audio.example/a.webm" },
                    { "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "averageBitrate": 128000, "url": "https://audio.example/a.m4a" }
                ]
            }
        });
        let (url, mime) = pick_best_audio_stream(&json).expect("audio stream");
        assert_eq!(url, "https://audio.example/a.m4a");
        assert_eq!(mime, "audio/mp4");
    }
}
