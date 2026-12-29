use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::resolver::{resolve_media, ResolvedItem, ResolvedMedia};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct Youtube;

static YT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub const MAX_VIDEO_BYTES: u64 = 60 * 1024 * 1024; // 60 MB batas WhatsApp
pub const MAX_AUDIO_BYTES: u64 = 30 * 1024 * 1024; // 30 MB batas audio

fn yt_tmp_path(tag: &str) -> PathBuf {
    let seq = YT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("wabot_yt_{tag}_{}_{seq}", std::process::id()))
}

fn add_ffmpeg_headers(cmd: &mut StdCommand, headers: &[(String, String)]) {
    if let Some(ua) = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
        .map(|(_, value)| value.as_str())
    {
        cmd.arg("-user_agent").arg(ua);
    }
    let mut extra = String::new();
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        extra.push_str(name);
        extra.push_str(": ");
        extra.push_str(value);
        extra.push_str("\r\n");
    }
    if !extra.is_empty() {
        cmd.arg("-headers").arg(extra);
    }
}

fn run_ffmpeg(
    mut cmd: StdCommand,
    timeout_secs: u64,
    out_path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<(), String> {
    let ok = super::run_command_status_timeout(&mut cmd, Duration::from_secs(timeout_secs));
    let len = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
    if !ok || len == 0 {
        let _ = std::fs::remove_file(out_path);
        return Err(format!("ffmpeg gagal memproses {label} YouTube"));
    }
    if len > max_bytes {
        let _ = std::fs::remove_file(out_path);
        return Err(format!(
            "ukuran {label} melebihi batas {} MB",
            max_bytes / (1024 * 1024)
        ));
    }
    Ok(())
}

/// Unduh playlist HLS video + audio lalu remux ke MP4 (stream copy, tanpa transcoding).
pub fn download_video_ffmpeg(
    video: &ResolvedItem,
    audio: &ResolvedItem,
    out_path: &Path,
) -> Result<(), String> {
    let mut cmd = StdCommand::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error", "-nostdin"]);
    add_ffmpeg_headers(&mut cmd, &video.headers);
    cmd.arg("-i").arg(&video.url);
    add_ffmpeg_headers(&mut cmd, &audio.headers);
    cmd.arg("-i").arg(&audio.url);
    cmd.args([
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
        "-c",
        "copy",
        "-movflags",
        "+faststart",
    ]);
    cmd.arg(out_path);
    run_ffmpeg(cmd, 180, out_path, MAX_VIDEO_BYTES, "video")
}

/// Unduh playlist HLS audio lalu simpan sebagai M4A (AAC stream copy, tanpa transcoding).
pub fn download_audio_ffmpeg(audio: &ResolvedItem, out_path: &Path) -> Result<(), String> {
    let mut cmd = StdCommand::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error", "-nostdin"]);
    add_ffmpeg_headers(&mut cmd, &audio.headers);
    cmd.arg("-i").arg(&audio.url);
    cmd.args(["-vn", "-c:a", "copy", "-movflags", "+faststart"]);
    cmd.arg(out_path);
    run_ffmpeg(cmd, 120, out_path, MAX_AUDIO_BYTES, "audio")
}

/// `items` dari resolver sudah terurut preferensi (resolusi tertinggi dulu).
/// Pilih varian pertama yang ukurannya masih muat bersama audio di bawah batas WhatsApp.
pub fn pick_video_item<'a>(
    resolved: &'a ResolvedMedia,
    max_bytes: u64,
) -> Result<&'a ResolvedItem, String> {
    let audio_size = resolved.audio.as_ref().and_then(|a| a.size).unwrap_or(0);
    let margin: u64 = 512 * 1024;
    let budget = max_bytes.saturating_sub(audio_size).saturating_sub(margin);
    let videos: Vec<&ResolvedItem> = resolved.items.iter().filter(|i| i.is_video()).collect();
    if videos.is_empty() {
        return Err("format video YouTube tidak tersedia".to_string());
    }
    let mut saw_sized = false;
    for item in &videos {
        if let Some(size) = item.size {
            saw_sized = true;
            if size <= budget {
                return Ok(item);
            }
        }
    }
    if !saw_sized {
        return Ok(videos[0]);
    }
    Err(format!(
        "ukuran video YouTube melebihi batas {} MB",
        max_bytes / (1024 * 1024)
    ))
}

pub fn pick_audio_item(resolved: &ResolvedMedia) -> Result<&ResolvedItem, String> {
    resolved
        .audio
        .as_ref()
        .or_else(|| resolved.items.iter().find(|i| i.is_audio()))
        .ok_or_else(|| "audio YouTube tidak tersedia".to_string())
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
            let (title, out_path) =
                match tokio::task::spawn_blocking(move || -> Result<(String, PathBuf), String> {
                    let resolved = resolve_media(&agent, &url_owned)?;
                    let video = pick_video_item(&resolved, MAX_VIDEO_BYTES)?;
                    let audio = pick_audio_item(&resolved)?;
                    if !video.is_hls() {
                        return Err("resolver tidak mengembalikan stream HLS YouTube".to_string());
                    }
                    let out_path = yt_tmp_path("video.mp4");
                    download_video_ffmpeg(video, audio, &out_path)?;
                    let title = if resolved.title.trim().is_empty() {
                        "YouTube Video".to_string()
                    } else {
                        resolved.title
                    };
                    Ok((title, out_path))
                })
                .await
                {
                    Ok(Ok(res)) => res,
                    Ok(Err(e)) => {
                        ctx.reply_quoting(format!("Gagal mengekstrak video: {e}"))
                            .await?;
                        return Ok(());
                    }
                    Err(e) => {
                        ctx.reply_quoting(format!("Gagal memproses video: {e}"))
                            .await?;
                        return Ok(());
                    }
                };

            let upload = match super::stream_file_and_upload(
                &ctx.client,
                out_path,
                MAX_VIDEO_BYTES,
                MediaType::Video,
                true,
            )
            .await
            {
                Ok(u) => u,
                Err(e) => {
                    ctx.reply_quoting(format!("Gagal mengunggah video: {e}"))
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
            video.caption = Some(format!("*{}*", title));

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

    fn item(kind: &str, quality: &str, height: u64, size: u64) -> ResolvedItem {
        ResolvedItem {
            kind: kind.to_string(),
            url: format!("https://manifest.googlevideo.com/{quality}/index.m3u8"),
            mime: if kind == "audio" {
                "audio/mp4".to_string()
            } else {
                "video/mp4".to_string()
            },
            protocol: "hls".to_string(),
            quality: Some(quality.to_string()),
            width: None,
            height: if kind == "video" { Some(height) } else { None },
            size: Some(size),
            headers: vec![("User-Agent".to_string(), "Safari".to_string())],
        }
    }

    fn resolved(videos: Vec<ResolvedItem>, audio: Option<ResolvedItem>) -> ResolvedMedia {
        ResolvedMedia {
            platform: "youtube".to_string(),
            id: "-SEKt_0pdHM".to_string(),
            kind: "video".to_string(),
            via: "yt:visionos".to_string(),
            title: "judul".to_string(),
            author_username: None,
            cached: false,
            items: videos,
            audio,
        }
    }

    #[test]
    fn picks_highest_video_that_fits_budget() {
        let audio = item("audio", "aac-234", 0, 2_674_922);
        let media = resolved(
            vec![
                item("video", "1080p", 1080, 39_103_318),
                item("video", "720p", 720, 16_149_203),
            ],
            Some(audio),
        );
        let picked = pick_video_item(&media, MAX_VIDEO_BYTES).expect("video");
        assert_eq!(picked.quality.as_deref(), Some("1080p"));
    }

    #[test]
    fn drops_to_lower_video_when_high_res_exceeds_budget() {
        let audio = item("audio", "aac-234", 0, 2_674_922);
        let media = resolved(
            vec![
                item("video", "1080p", 1080, 70_000_000),
                item("video", "720p", 720, 16_149_203),
            ],
            Some(audio),
        );
        let picked = pick_video_item(&media, MAX_VIDEO_BYTES).expect("video");
        assert_eq!(picked.quality.as_deref(), Some("720p"));
    }

    #[test]
    fn errors_when_no_video_fits_budget() {
        let audio = item("audio", "aac-234", 0, 2_674_922);
        let media = resolved(vec![item("video", "4k", 2160, 70_000_000)], Some(audio));
        let err = pick_video_item(&media, MAX_VIDEO_BYTES).unwrap_err();
        assert!(err.contains("melebihi batas"));
    }

    #[test]
    fn picks_audio_rendition() {
        let audio = item("audio", "aac-234", 0, 2_674_922);
        let media = resolved(vec![item("video", "720p", 720, 16_149_203)], Some(audio));
        let picked = pick_audio_item(&media).expect("audio");
        assert_eq!(picked.quality.as_deref(), Some("aac-234"));
        assert!(picked.is_hls());
    }
}
