use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::process::Command as StdCommand;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::facebook::{resolve_facebook_video_url, FB_USER_AGENT};
use super::group_access::normalize_group_id;
use super::instagram::{resolve_instagram_video_url, IG_USER_AGENT};
use super::tiktok::{resolve_tiktok_video_url, TIKTOK_USER_AGENT};
use super::{is_group_chat, is_owner, BotContext, BoxFut, Command, CommandResult};

pub struct SwGc;

const MAX_SW_VIDEO_BYTES: u64 = 60 * 1024 * 1024;
static SW_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

enum SwMedia<'a> {
    Image(&'a wa::message::ImageMessage),
    Video(&'a wa::message::VideoMessage),
    Audio(&'a wa::message::AudioMessage),
}

#[derive(Debug, PartialEq, Eq)]
struct DownloaderSpec {
    platform: String,
    url: String,
    caption: Option<String>,
}

struct PreparedStatusVideo {
    bytes: Vec<u8>,
    seconds: u32,
    width: Option<u32>,
    height: Option<u32>,
    jpeg_thumbnail: Option<Vec<u8>>,
}

fn extract_sw_media(msg: &wa::Message) -> Option<SwMedia<'_>> {
    let base = msg.get_base_message();

    if let Some(img) = base.image_message.as_option() {
        return Some(SwMedia::Image(img));
    }
    if let Some(vid) = base.video_message.as_option() {
        return Some(SwMedia::Video(vid));
    }
    if let Some(aud) = base.audio_message.as_option() {
        return Some(SwMedia::Audio(aud));
    }

    if let Some(ext) = base.extended_text_message.as_option() {
        if let Some(ctx_info) = ext.context_info.as_option() {
            if let Some(quoted) = ctx_info.quoted_message.as_option() {
                let q_base = quoted.get_base_message();
                if let Some(img) = q_base.image_message.as_option() {
                    return Some(SwMedia::Image(img));
                }
                if let Some(vid) = q_base.video_message.as_option() {
                    return Some(SwMedia::Video(vid));
                }
                if let Some(aud) = q_base.audio_message.as_option() {
                    return Some(SwMedia::Audio(aud));
                }
            }
        }
    }

    None
}

fn parse_downloader_spec(after_dash: &str) -> Result<DownloaderSpec, &'static str> {
    let s = after_dash.trim();
    let Some((plat_raw, rest)) = s.split_once(char::is_whitespace) else {
        return Err("Format: `/swgc [id_grup] -- tt|ig|fb <url> [caption]`");
    };
    let platform = plat_raw.trim().trim_start_matches('/').to_lowercase();
    let rest = rest.trim();

    let (url, caption) = match rest.split_once(char::is_whitespace) {
        Some((u, cap)) => {
            let c = cap.trim();
            (
                u.trim().to_string(),
                if c.is_empty() { None } else { Some(c.to_string()) },
            )
        }
        None => (rest.to_string(), None),
    };

    if !url.starts_with("http") {
        return Err("URL tidak valid. Contoh: `/swgc <id_grup> -- tt https://vt.tiktok.com/...`");
    }

    Ok(DownloaderSpec {
        platform,
        url,
        caption,
    })
}

fn split_downloader_args(args: &str) -> (&str, Option<&str>) {
    if let Some(rest) = args.trim_start().strip_prefix("-- ") {
        return ("", Some(rest));
    }
    if let Some((before, after)) = args.split_once(" -- ") {
        return (before.trim(), Some(after.trim()));
    }
    (args.trim(), None)
}

fn parse_target_and_text(ctx: &MessageContext, before: &str) -> Result<(Jid, String), &'static str> {
    let trimmed = before.trim();
    if let Some((first, rest)) = trimmed.split_once(' ') {
        if let Some(gc_id) = normalize_group_id(first) {
            if let Ok(jid) = Jid::from_str(&gc_id) {
                return Ok((jid, rest.trim().to_string()));
            }
        }
    } else if !trimmed.is_empty() {
        if let Some(gc_id) = normalize_group_id(trimmed) {
            if let Ok(jid) = Jid::from_str(&gc_id) {
                return Ok((jid, String::new()));
            }
        }
    }

    if is_group_chat(&ctx.info.source.chat) {
        return Ok((ctx.info.source.chat.clone(), trimmed.to_string()));
    }

    Err("Jalankan `/swgc` di dalam grup, atau sertakan ID grup: `/swgc <id_grup> <teks>` atau `/swgc <id_grup> -- tt <url>`")
}

fn wrap_group_status(inner: wa::Message) -> wa::Message {
    let mut fp = wa::message::FutureProofMessage::default();
    fp.message = MessageField::some(inner);

    let mut outer = wa::Message::default();
    outer.group_status_message_v2 = MessageField::some(fp);
    outer
}

/// Baca metadata video (codec, pix_fmt, width, height, duration) via ffprobe,
/// atau fallback pure-Rust via crate `mp4`.
fn probe_video_meta(path: &Path) -> (String, String, Option<u32>, Option<u32>, u32) {
    if let Ok(out) = StdCommand::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,pix_fmt,width,height:format=duration",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
    {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            let mut codec = String::new();
            let mut pix_fmt = String::new();
            let mut width = None;
            let mut height = None;
            let mut duration = 0u32;
            for line in txt.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    match k.trim() {
                        "codec_name" => codec = v.trim().to_lowercase(),
                        "pix_fmt" => pix_fmt = v.trim().to_lowercase(),
                        "width" => width = v.trim().parse::<u32>().ok(),
                        "height" => height = v.trim().parse::<u32>().ok(),
                        "duration" => {
                            if let Ok(d) = v.trim().parse::<f64>() {
                                duration = d.round().max(1.0) as u32;
                            }
                        }
                        _ => {}
                    }
                }
            }
            if duration > 0 || !codec.is_empty() {
                return (codec, pix_fmt, width, height, duration.max(1));
            }
        }
    }

    // Fallback pure-Rust pakai crate `mp4`
    if let Ok(file) = File::open(path) {
        if let Ok(meta) = file.metadata() {
            if let Ok(reader) = mp4::Mp4Reader::read_header(BufReader::new(file), meta.len()) {
                let dur = reader.duration().as_secs().max(1) as u32;
                let mut w = None;
                let mut h = None;
                let mut codec = String::new();
                for track in reader.tracks().values() {
                    if matches!(track.track_type(), Ok(mp4::TrackType::Video)) {
                        w = Some(track.width() as u32);
                        h = Some(track.height() as u32);
                        codec = match track.media_type() {
                            Ok(mp4::MediaType::H264) => "h264".to_string(),
                            Ok(mp4::MediaType::H265) => "hevc".to_string(),
                            _ => "other".to_string(),
                        };
                        break;
                    }
                }
                return (codec, String::new(), w, h, dur);
            }
        }
    }

    (String::new(), String::new(), None, None, 10)
}

/// Pastikan video 100% kompatibel dengan pemutar Status WhatsApp:
/// - Codec H.264 (`yuv420p`) + AAC + `faststart` (jika sumber HEVC/H.265/10-bit/durasi >60s otomatis dikonversi)
/// - Menghasilkan `jpeg_thumbnail`, `seconds`, `width`, dan `height` yang akurat.
fn prepare_status_video(in_path: &Path, allow_full: bool) -> Result<PreparedStatusVideo, String> {
    let seq = SW_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_dir = std::env::temp_dir();
    let out_path = tmp_dir.join(format!("wabot_sw_out_{pid}_{seq}.mp4"));
    let thumb_path = tmp_dir.join(format!("wabot_sw_thumb_{pid}_{seq}.jpg"));

    let (codec, pix_fmt, mut width, mut height, mut seconds) = probe_video_meta(in_path);
    let is_h264_compat = codec == "h264"
        && (pix_fmt.is_empty() || pix_fmt == "yuv420p")
        && (allow_full || seconds <= 60);

    let final_path = if is_h264_compat {
        // Fast remux: tambahkan -movflags +faststart (~0.05 detik)
        let ok = StdCommand::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-i"])
            .arg(in_path)
            .args(["-c", "copy", "-movflags", "+faststart"])
            .arg(&out_path)
            .status()
            .is_ok_and(|s| s.success());
        if ok && out_path.exists() {
            out_path.as_path()
        } else {
            in_path
        }
    } else {
        // Transcode ke H.264 yuv420p + AAC + faststart (potong 60 detik kecuali --full)
        let mut cmd = StdCommand::new("ffmpeg");
        cmd.args(["-y", "-loglevel", "error", "-i"]).arg(in_path);
        if !allow_full {
            cmd.args(["-t", "60"]);
        }
        let ok = cmd
            .args([
                "-c:v",
                "libx264",
                "-profile:v",
                "main",
                "-pix_fmt",
                "yuv420p",
                "-preset",
                "veryfast",
                "-crf",
                "24",
                "-vf",
                "scale='min(720,iw)':-2",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-ac",
                "2",
                "-movflags",
                "+faststart",
            ])
            .arg(&out_path)
            .status()
            .is_ok_and(|s| s.success());
        if ok && out_path.exists() {
            let (_, _, nw, nh, nd) = probe_video_meta(&out_path);
            if nw.is_some() {
                width = nw;
            }
            if nh.is_some() {
                height = nh;
            }
            if nd > 0 {
                seconds = nd;
            }
            out_path.as_path()
        } else {
            in_path
        }
    };

    // Buat thumbnail JPEG untuk preview Status
    let thumb_ok = StdCommand::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(final_path)
        .args(["-ss", "00:00:00.5", "-vframes", "1", "-vf", "scale=320:-2", "-q:v", "6"])
        .arg(&thumb_path)
        .status()
        .is_ok_and(|s| s.success());

    let jpeg_thumbnail = if thumb_ok {
        std::fs::read(&thumb_path).ok().filter(|b| !b.is_empty())
    } else {
        None
    };

    let bytes = std::fs::read(final_path).map_err(|e| format!("gagal membaca video hasil: {e}"))?;
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&thumb_path);

    if bytes.is_empty() {
        return Err("file video hasil kosong".to_string());
    }

    Ok(PreparedStatusVideo {
        bytes,
        seconds: seconds.clamp(1, 60),
        width,
        height,
        jpeg_thumbnail,
    })
}

fn download_url_to_temp(
    agent: &ureq::Agent,
    url: &str,
    ua: &str,
    referer: Option<&str>,
) -> Result<std::path::PathBuf, String> {
    let seq = SW_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = std::env::temp_dir().join(format!("wabot_sw_in_{}_{seq}.mp4", std::process::id()));

    let mut req = agent.get(url).header("User-Agent", ua);
    if let Some(r) = referer {
        req = req.header("Referer", r);
    }
    let mut resp = req
        .call()
        .map_err(|e| format!("gagal mengunduh video: {e}"))?;

    let mut total: u64 = 0;
    {
        let file = File::create(&tmp_path).map_err(|e| format!("gagal membuat file sementara: {e}"))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let mut reader = resp.body_mut().as_reader().take(MAX_SW_VIDEO_BYTES + 1);
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("gagal membaca stream video: {e}"))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > MAX_SW_VIDEO_BYTES {
                let _ = std::fs::remove_file(&tmp_path);
                return Err("ukuran video melebihi batas 60 MB".to_string());
            }
            writer
                .write_all(&buf[..n])
                .map_err(|e| format!("gagal menulis file sementara: {e}"))?;
        }
        writer
            .flush()
            .map_err(|e| format!("gagal flush file sementara: {e}"))?;
    }

    if total == 0 {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("stream video kosong".to_string());
    }

    Ok(tmp_path)
}

fn build_status_video_message(
    upload: whatsapp_rust::upload::UploadResponse,
    prepared: &PreparedStatusVideo,
    caption: Option<String>,
) -> wa::Message {
    let mut new_vid = wa::message::VideoMessage::default();
    new_vid.url = Some(upload.url);
    new_vid.direct_path = Some(upload.direct_path);
    new_vid.media_key = Some(upload.media_key.to_vec());
    new_vid.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
    new_vid.file_sha256 = Some(upload.file_sha256.to_vec());
    new_vid.file_length = Some(upload.file_length);
    new_vid.media_key_timestamp = Some(upload.media_key_timestamp);
    new_vid.streaming_sidecar = upload.streaming_sidecar;
    new_vid.mimetype = Some("video/mp4".to_string());
    new_vid.seconds = Some(prepared.seconds);
    new_vid.width = prepared.width;
    new_vid.height = prepared.height;
    new_vid.jpeg_thumbnail = prepared.jpeg_thumbnail.clone();
    new_vid.caption = caption;

    let mut m = wa::Message::default();
    m.video_message = MessageField::some(new_vid);
    m
}

impl Command for SwGc {
    fn name(&self) -> &'static str {
        "swgc"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["upswgc", "swgrup", "statusgc"]
    }

    fn description(&self) -> &'static str {
        "Upload Status Grup (SW Grup)"
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a MessageContext,
        args: &'a str,
        bot: &'a BotContext,
    ) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            if !is_owner(ctx, bot).await {
                ctx.reply_quoting("Perintah ini khusus untuk *Owner* bot.")
                    .await?;
                return Ok(());
            }

            let allow_full = args
                .split_whitespace()
                .any(|t| t.eq_ignore_ascii_case("--full") || t.eq_ignore_ascii_case("--notrim"));
            let cleaned_args: String = args
                .split_whitespace()
                .filter(|t| !t.eq_ignore_ascii_case("--full") && !t.eq_ignore_ascii_case("--notrim"))
                .collect::<Vec<_>>()
                .join(" ");

            let (before_dash, after_dash) = split_downloader_args(&cleaned_args);

            let (target_jid, text_arg) = match parse_target_and_text(ctx, before_dash) {
                Ok(res) => res,
                Err(msg) => {
                    ctx.reply_quoting(msg).await?;
                    return Ok(());
                }
            };

            // ── Mode Advance: Downloader Video -> SW Grup (`/swgc [id] -- tt|ig|fb <url> [caption]`)
            if let Some(dl_raw) = after_dash {
                let spec = match parse_downloader_spec(dl_raw) {
                    Ok(s) => s,
                    Err(msg) => {
                        ctx.reply_quoting(msg).await?;
                        return Ok(());
                    }
                };

                if matches!(spec.platform.as_str(), "yt" | "youtube" | "ytdl" | "ytmp3") {
                    ctx.reply_quoting(
                        "YouTube tidak didukung untuk SW Grup karena mayoritas video berdurasi panjang. Gunakan `tt`, `ig`, atau `fb`.",
                    )
                    .await?;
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

                let http = bot.http.clone();
                let url_owned = spec.url.clone();
                let plat = spec.platform.clone();

                let prepared_res: Result<(PreparedStatusVideo, &'static str), String> =
                    match tokio::task::spawn_blocking(move || -> Result<_, String> {
                        let (stream_url, agent, ua, referer, kind_label) = match plat.as_str() {
                            "tt" | "tiktok" => {
                                let (u, ag) = resolve_tiktok_video_url(&url_owned)?;
                                (
                                    u,
                                    ag,
                                    TIKTOK_USER_AGENT,
                                    Some("https://www.tiktok.com/"),
                                    "TikTok Video",
                                )
                            }
                            "ig" | "instagram" | "reel" | "reels" => {
                                let u = resolve_instagram_video_url(&http, &url_owned)?;
                                (
                                    u,
                                    http,
                                    IG_USER_AGENT,
                                    Some("https://www.instagram.com/"),
                                    "Instagram Video",
                                )
                            }
                            "fb" | "facebook" => {
                                let u = resolve_facebook_video_url(&url_owned)?;
                                (u, http, FB_USER_AGENT, None, "Facebook Video")
                            }
                            _ => {
                                return Err(
                                    "Platform tidak didukung. Gunakan `tt`, `ig`, atau `fb`."
                                        .to_string(),
                                )
                            }
                        };

                        let tmp_in = download_url_to_temp(&agent, &stream_url, ua, referer)?;
                        let prepared = prepare_status_video(&tmp_in, allow_full);
                        let _ = std::fs::remove_file(&tmp_in);
                        Ok((prepared?, kind_label))
                    })
                    .await
                    {
                        Ok(r) => r,
                        Err(e) => Err(format!("task proses video gagal: {e}")),
                    };

                let (prepared, kind_label) = match prepared_res {
                    Ok(v) => v,
                    Err(e) => {
                        ctx.reply_quoting(e).await?;
                        return Ok(());
                    }
                };

                let upload = ctx
                    .client
                    .upload(prepared.bytes.clone(), MediaType::Video, Default::default())
                    .await?;

                let inner = build_status_video_message(upload, &prepared, spec.caption);
                let status_msg = wrap_group_status(inner);
                if let Err(e) = ctx.client.send_message(target_jid.clone(), status_msg).await {
                    ctx.reply_quoting(format!("Gagal mengirim SW Grup: {e}"))
                        .await?;
                    return Ok(());
                }

                if target_jid != ctx.info.source.chat {
                    ctx.reply_quoting(format!(
                        "*SW GRUP TERKIRIM*\n────────────────\nSumber : {kind_label}\nTarget : `{target_jid}`"
                    ))
                    .await?;
                }
                let _ = ctx.react("✅").await;
                return Ok(());
            }

            // ── Mode Standar: Teks / Media langsung atau Reply
            let media = extract_sw_media(&ctx.message);
            if media.is_none() && text_arg.is_empty() {
                ctx.reply_quoting(
                    "*SW GRUP*\n\
                     ────────────────\n\
                     • `/swgc <teks>` — SW teks\n\
                     • Reply foto/video/audio + `/swgc [caption]`\n\
                     • `/swgc <id> -- tt <url> [caption]`\n\
                     • `/swgc <id> -- ig <url> [caption]`\n\
                     • `/swgc <id> -- fb <url> [caption]`",
                )
                .await?;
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

            let (inner_msg, kind_label) = match media {
                Some(SwMedia::Image(img)) => {
                    let bytes = match ctx.client.download(img, DownloadLimits::default()).await {
                        Ok(b) if !b.is_empty() => b,
                        Ok(_) => {
                            ctx.reply_quoting("File gambar kosong.").await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Gagal mengunduh gambar: {e}"))
                                .await?;
                            return Ok(());
                        }
                    };
                    let upload = ctx
                        .client
                        .upload(bytes, MediaType::Image, Default::default())
                        .await?;

                    let mut new_img = wa::message::ImageMessage::default();
                    new_img.url = Some(upload.url);
                    new_img.direct_path = Some(upload.direct_path);
                    new_img.media_key = Some(upload.media_key.to_vec());
                    new_img.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
                    new_img.file_sha256 = Some(upload.file_sha256.to_vec());
                    new_img.file_length = Some(upload.file_length);
                    new_img.media_key_timestamp = Some(upload.media_key_timestamp);
                    new_img.mimetype = img
                        .mimetype
                        .clone()
                        .or_else(|| Some("image/jpeg".to_string()));
                    if !text_arg.is_empty() {
                        new_img.caption = Some(text_arg);
                    }

                    let mut m = wa::Message::default();
                    m.image_message = MessageField::some(new_img);
                    (m, "Foto")
                }
                Some(SwMedia::Video(vid)) => {
                    let bytes = match ctx.client.download(vid, DownloadLimits::default()).await {
                        Ok(b) if !b.is_empty() => b,
                        Ok(_) => {
                            ctx.reply_quoting("File video kosong.").await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Gagal mengunduh video: {e}"))
                                .await?;
                            return Ok(());
                        }
                    };

                    let prepared_res = tokio::task::spawn_blocking(move || -> Result<_, String> {
                        let seq = SW_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                        let tmp_in = std::env::temp_dir()
                            .join(format!("wabot_sw_rep_{}_{seq}.mp4", std::process::id()));
                        std::fs::write(&tmp_in, &bytes)
                            .map_err(|e| format!("gagal menulis video sementara: {e}"))?;
                        let res = prepare_status_video(&tmp_in, allow_full);
                        let _ = std::fs::remove_file(&tmp_in);
                        res
                    })
                    .await;

                    let prepared = match prepared_res {
                        Ok(Ok(p)) => p,
                        Ok(Err(e)) => {
                            ctx.reply_quoting(format!("Gagal menyiapkan video SW: {e}"))
                                .await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Gagal memproses video: {e}"))
                                .await?;
                            return Ok(());
                        }
                    };

                    let upload = ctx
                        .client
                        .upload(prepared.bytes.clone(), MediaType::Video, Default::default())
                        .await?;

                    let cap = if text_arg.is_empty() {
                        None
                    } else {
                        Some(text_arg)
                    };
                    (build_status_video_message(upload, &prepared, cap), "Video")
                }
                Some(SwMedia::Audio(aud)) => {
                    let bytes = match ctx.client.download(aud, DownloadLimits::default()).await {
                        Ok(b) if !b.is_empty() => b,
                        Ok(_) => {
                            ctx.reply_quoting("File audio kosong.").await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Gagal mengunduh audio: {e}"))
                                .await?;
                            return Ok(());
                        }
                    };
                    let upload = ctx
                        .client
                        .upload(bytes, MediaType::Audio, Default::default())
                        .await?;

                    let mut new_aud = wa::message::AudioMessage::default();
                    new_aud.url = Some(upload.url);
                    new_aud.direct_path = Some(upload.direct_path);
                    new_aud.media_key = Some(upload.media_key.to_vec());
                    new_aud.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
                    new_aud.file_sha256 = Some(upload.file_sha256.to_vec());
                    new_aud.file_length = Some(upload.file_length);
                    new_aud.media_key_timestamp = Some(upload.media_key_timestamp);
                    new_aud.mimetype = aud
                        .mimetype
                        .clone()
                        .or_else(|| Some("audio/ogg; codecs=opus".to_string()));
                    new_aud.seconds = aud.seconds;
                    new_aud.ptt = Some(true);

                    let mut m = wa::Message::default();
                    m.audio_message = MessageField::some(new_aud);
                    (m, "Audio")
                }
                None => {
                    let mut ext = wa::message::ExtendedTextMessage::default();
                    ext.text = Some(text_arg);
                    ext.background_argb = Some(0xFF1F_2C34);

                    let mut m = wa::Message::default();
                    m.extended_text_message = MessageField::some(ext);
                    (m, "Teks")
                }
            };

            let status_msg = wrap_group_status(inner_msg);
            if let Err(e) = ctx.client.send_message(target_jid.clone(), status_msg).await {
                ctx.reply_quoting(format!("Gagal mengirim SW Grup: {e}"))
                    .await?;
                return Ok(());
            }

            if target_jid != ctx.info.source.chat {
                ctx.reply_quoting(format!(
                    "*SW GRUP TERKIRIM*\n────────────────\nTipe : {kind_label}\nTarget : `{target_jid}`"
                ))
                .await?;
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
    fn splits_and_parses_downloader_spec() {
        let (before, after) = split_downloader_args(
            "120363123456789012@g.us -- tt https://vt.tiktok.com/abc/ Halo dunia",
        );
        assert_eq!(before, "120363123456789012@g.us");
        let spec = parse_downloader_spec(after.unwrap()).expect("spec");
        assert_eq!(spec.platform, "tt");
        assert_eq!(spec.url, "https://vt.tiktok.com/abc/");
        assert_eq!(spec.caption.as_deref(), Some("Halo dunia"));

        let (before2, after2) = split_downloader_args("-- ig https://www.instagram.com/reel/XYZ/");
        assert_eq!(before2, "");
        let spec2 = parse_downloader_spec(after2.unwrap()).expect("spec2");
        assert_eq!(spec2.platform, "ig");
        assert_eq!(spec2.url, "https://www.instagram.com/reel/XYZ/");
        assert_eq!(spec2.caption, None);
    }
}
