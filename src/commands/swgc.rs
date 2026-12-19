use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::process::Command as StdCommand;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, RgbImage};
use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;
use whatsapp_rust::NodeBuilder;

use super::group_access::normalize_group_id;
use super::resolver::{resolve_media, USER_AGENT};
use super::{is_group_chat, is_owner, BotContext, BoxFut, Command, CommandResult};

pub struct SwGc;

const MAX_SW_VIDEO_BYTES: u64 = 60 * 1024 * 1024;
const MAX_SW_VIDEO_SECS: u32 = 90;
const MAX_SW_IMAGE_DIM: u32 = 1600;
const THUMB_MAX_DIM: u32 = 96;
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

struct PreparedStatusImage {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    jpeg_thumbnail: Option<Vec<u8>>,
}

struct PreparedStatusVideo {
    video_path: std::path::PathBuf,
    seconds: u32,
    width: Option<u32>,
    height: Option<u32>,
    jpeg_thumbnail: Option<Vec<u8>>,
}

impl Drop for PreparedStatusVideo {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.video_path);
    }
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

fn generate_message_secret() -> Vec<u8> {
    let mut buf = [0u8; 32];
    if let Ok(mut f) = File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return buf.to_vec();
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let seq = SW_TMP_SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    let mut state = nanos ^ (seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)) ^ (std::process::id() as u128);
    for chunk in buf.chunks_exact_mut(8) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        chunk.copy_from_slice(&(state as u64).to_le_bytes());
    }
    buf.to_vec()
}

fn build_group_status_context(
    source_type: wa::context_info::StatusSourceType,
    author_jid: Option<&str>,
) -> wa::ContextInfo {
    let mut ci = wa::ContextInfo::default();
    ci.is_group_status = Some(true);
    ci.status_source_type = Some(source_type);
    if let Some(author) = author_jid.filter(|s| !s.is_empty()) {
        let mut gs = wa::status_attribution::GroupStatus::default();
        gs.author_jid = Some(author.to_string());

        let mut attr = wa::StatusAttribution::default();
        attr.r#type = Some(wa::status_attribution::Type::GROUP_STATUS);
        attr.attribution_data = Some(wa::status_attribution::AttributionData::GroupStatus(
            Box::new(gs),
        ));
        ci.status_attributions.push(attr);
    }
    ci
}

fn resolve_author_jid(client: &Client) -> Option<String> {
    if let Some(lid) = client.lid() {
        return Some(format!("{}@lid", lid.user_base()));
    }
    if let Some(pn) = client.pn() {
        return Some(format!("{}@s.whatsapp.net", pn.user_base()));
    }
    None
}

fn wrap_group_status(mut inner: wa::Message, author_jid: Option<&str>) -> wa::Message {
    if let Some(img) = inner.image_message.as_option_mut() {
        if img.context_info.is_unset() {
            img.context_info = MessageField::some(build_group_status_context(
                wa::context_info::StatusSourceType::IMAGE,
                author_jid,
            ));
        }
    } else if let Some(vid) = inner.video_message.as_option_mut() {
        if vid.context_info.is_unset() {
            let st = if vid.gif_playback == Some(true) {
                wa::context_info::StatusSourceType::GIF
            } else {
                wa::context_info::StatusSourceType::VIDEO
            };
            vid.context_info = MessageField::some(build_group_status_context(st, author_jid));
        }
    } else if let Some(aud) = inner.audio_message.as_option_mut() {
        if aud.context_info.is_unset() {
            aud.context_info = MessageField::some(build_group_status_context(
                wa::context_info::StatusSourceType::AUDIO,
                author_jid,
            ));
        }
    } else if let Some(ext) = inner.extended_text_message.as_option_mut() {
        if ext.context_info.is_unset() {
            ext.context_info = MessageField::some(build_group_status_context(
                wa::context_info::StatusSourceType::TEXT,
                author_jid,
            ));
        }
    }

    let mut fp = wa::message::FutureProofMessage::default();
    fp.message = MessageField::some(inner);

    let mut mci = wa::MessageContextInfo::default();
    mci.message_secret = Some(generate_message_secret());

    let mut outer = wa::Message::default();
    outer.group_status_message_v2 = MessageField::some(fp);
    outer.message_context_info = MessageField::some(mci);
    outer
}

async fn send_group_status(
    client: &Client,
    target_jid: &Jid,
    inner: wa::Message,
) -> Result<SendResult, SendError> {
    let author = resolve_author_jid(client);
    let status_msg = wrap_group_status(inner, author.as_deref());
    let meta = NodeBuilder::new("meta")
        .attr("is_group_status", "true")
        .attr("origin", "group_status")
        .build();
    let req = SendRequest::new(target_jid, status_msg)
        .with_options(SendOptions::default().with_extra_stanza_nodes(vec![meta]));
    client.send(req).await
}

/// Baca metadata video (codec, pix_fmt, width, height, duration) via ffprobe,
/// atau fallback pure-Rust via crate `mp4`.
fn probe_video_meta(path: &Path) -> (String, String, Option<u32>, Option<u32>, u32) {
    let mut probe_cmd = StdCommand::new("ffprobe");
    probe_cmd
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
        .arg(path);
    if let Some(stdout) =
        super::run_command_stdout_timeout(&mut probe_cmd, std::time::Duration::from_secs(15))
    {
        let txt = String::from_utf8_lossy(&stdout);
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
/// Mengambil alih kepemilikan `in_path` dan mengembalikan path file hasil untuk di-upload secara streaming.
fn prepare_status_video(in_path: std::path::PathBuf) -> Result<PreparedStatusVideo, String> {
    let seq = SW_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_dir = std::env::temp_dir();
    let out_path = tmp_dir.join(format!("wabot_sw_out_{pid}_{seq}.mp4"));
    let thumb_path = tmp_dir.join(format!("wabot_sw_thumb_{pid}_{seq}.jpg"));

    let (codec, pix_fmt, mut width, mut height, mut seconds) = probe_video_meta(&in_path);
    let is_h264_compat = codec == "h264"
        && (pix_fmt.is_empty() || pix_fmt == "yuv420p")
        && seconds <= MAX_SW_VIDEO_SECS;

    let used_out = if is_h264_compat {
        // Fast remux: tambahkan -movflags +faststart (~0.05 detik)
        let mut cmd = StdCommand::new("ffmpeg");
        cmd.args(["-y", "-loglevel", "error", "-i"])
            .arg(&in_path)
            .args(["-c", "copy", "-movflags", "+faststart"])
            .arg(&out_path);
        let ok = super::run_command_status_timeout(&mut cmd, std::time::Duration::from_secs(30));
        ok && out_path.exists()
    } else {
        // Transcode ke H.264 yuv420p + AAC + faststart (maks 90 detik untuk Status WA)
        let mut cmd = StdCommand::new("ffmpeg");
        cmd.args(["-y", "-loglevel", "error", "-i"])
            .arg(&in_path)
            .args([
                "-t",
                "90",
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
            .arg(&out_path);
        let ok = super::run_command_status_timeout(&mut cmd, std::time::Duration::from_secs(120));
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
            true
        } else {
            false
        }
    };

    let video_path = if used_out {
        let _ = std::fs::remove_file(&in_path);
        out_path
    } else {
        let _ = std::fs::remove_file(&out_path);
        in_path
    };

    // Buat thumbnail JPEG untuk preview Status
    let mut thumb_cmd = StdCommand::new("ffmpeg");
    thumb_cmd
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&video_path)
        .args(["-ss", "00:00:00.5", "-vframes", "1", "-vf", "scale=320:-2", "-q:v", "6"])
        .arg(&thumb_path);
    let thumb_ok =
        super::run_command_status_timeout(&mut thumb_cmd, std::time::Duration::from_secs(15));

    let jpeg_thumbnail = if thumb_ok {
        std::fs::read(&thumb_path).ok().filter(|b| !b.is_empty())
    } else {
        None
    };
    let _ = std::fs::remove_file(&thumb_path);

    let file_len = std::fs::metadata(&video_path)
        .map(|m| m.len())
        .unwrap_or(0);
    if file_len == 0 {
        let _ = std::fs::remove_file(&video_path);
        return Err("file video hasil kosong".to_string());
    }

    Ok(PreparedStatusVideo {
        video_path,
        seconds: seconds.clamp(1, MAX_SW_VIDEO_SECS),
        width,
        height,
        jpeg_thumbnail,
    })
}

fn download_url_to_temp(
    agent: &ureq::Agent,
    url: &str,
    ua: &str,
    headers: &[(String, String)],
) -> Result<std::path::PathBuf, String> {
    let seq = SW_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = std::env::temp_dir().join(format!("wabot_sw_in_{}_{seq}.mp4", std::process::id()));

    let mut req = agent.get(url).header("User-Agent", ua);
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        req = req.header(name.as_str(), value.as_str());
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

fn flatten_to_rgb(img: &DynamicImage) -> RgbImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = Vec::with_capacity((w as usize) * (h as usize) * 3);
    for px in rgba.as_raw().chunks_exact(4) {
        let alpha = px[3] as u16;
        if alpha == 255 {
            out.extend_from_slice(&px[..3]);
        } else {
            let inv = 255u16 - alpha;
            out.push(((px[0] as u16 * alpha + 255 * inv) / 255) as u8);
            out.push(((px[1] as u16 * alpha + 255 * inv) / 255) as u8);
            out.push(((px[2] as u16 * alpha + 255 * inv) / 255) as u8);
        }
    }
    RgbImage::from_raw(w, h, out).expect("buffer matches dimensions")
}

fn decode_image_with_ffmpeg_fallback(raw_bytes: &[u8]) -> Result<DynamicImage, String> {
    if let Ok(img) = image::load_from_memory(raw_bytes) {
        return Ok(img);
    }

    let seq = SW_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_dir = std::env::temp_dir();
    let in_path = tmp_dir.join(format!("wabot_sw_img_in_{pid}_{seq}.bin"));
    let out_path = tmp_dir.join(format!("wabot_sw_img_out_{pid}_{seq}.jpg"));

    std::fs::write(&in_path, raw_bytes)
        .map_err(|e| format!("gagal menulis gambar sementara: {e}"))?;

    let mut img_cmd = StdCommand::new("ffmpeg");
    img_cmd
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&in_path)
        .args(["-frames:v", "1", "-q:v", "2"])
        .arg(&out_path);
    let ok = super::run_command_status_timeout(&mut img_cmd, std::time::Duration::from_secs(20));

    let converted = if ok {
        std::fs::read(&out_path).ok()
    } else {
        None
    };
    let _ = std::fs::remove_file(&in_path);
    let _ = std::fs::remove_file(&out_path);

    let jpg_bytes = converted
        .filter(|b| !b.is_empty())
        .ok_or_else(|| "format gambar tidak dikenali atau rusak".to_string())?;
    image::load_from_memory(&jpg_bytes)
        .map_err(|e| format!("gagal decode gambar konversi: {e}"))
}

/// Pastikan foto 100% kompatibel dengan pemutar Status WhatsApp:
/// - Flatten transparansi (alpha -> putih), skala maks 1600px, encode baseline JPEG (`image/jpeg`)
/// - Menghasilkan `width`, `height`, dan `jpeg_thumbnail` yang akurat agar tidak blank hitam.
fn prepare_status_image(raw_bytes: &[u8]) -> Result<PreparedStatusImage, String> {
    let (width, height, rgb) = {
        let dyn_img = decode_image_with_ffmpeg_fallback(raw_bytes)?;
        let (orig_w, orig_h) = dyn_img.dimensions();
        if orig_w == 0 || orig_h == 0 {
            return Err("dimensi gambar tidak valid".to_string());
        }

        let resized = if orig_w > MAX_SW_IMAGE_DIM || orig_h > MAX_SW_IMAGE_DIM {
            dyn_img.resize(MAX_SW_IMAGE_DIM, MAX_SW_IMAGE_DIM, FilterType::Lanczos3)
        } else {
            dyn_img
        };
        let (w, h) = resized.dimensions();
        let rgb = flatten_to_rgb(&resized);
        (w, h, rgb)
    };

    let mut jpeg_bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg_bytes, 88)
        .encode_image(&rgb)
        .map_err(|e| format!("gagal encode JPEG gambar: {e}"))?;
    if jpeg_bytes.is_empty() {
        return Err("hasil encode JPEG gambar kosong".to_string());
    }

    let thumb_dyn = DynamicImage::ImageRgb8(rgb).resize(
        THUMB_MAX_DIM,
        THUMB_MAX_DIM,
        FilterType::Triangle,
    );
    let thumb_rgb = thumb_dyn.to_rgb8();
    drop(thumb_dyn);
    let mut thumb_bytes = Vec::new();
    let jpeg_thumbnail = if JpegEncoder::new_with_quality(&mut thumb_bytes, 50)
        .encode_image(&thumb_rgb)
        .is_ok()
        && !thumb_bytes.is_empty()
    {
        Some(thumb_bytes)
    } else {
        None
    };

    Ok(PreparedStatusImage {
        bytes: jpeg_bytes,
        width,
        height,
        jpeg_thumbnail,
    })
}

fn build_status_image_message(
    upload: whatsapp_rust::upload::UploadResponse,
    width: u32,
    height: u32,
    jpeg_thumbnail: Option<Vec<u8>>,
    caption: Option<String>,
) -> wa::Message {
    let mut new_img = wa::message::ImageMessage::default();
    new_img.url = Some(upload.url);
    new_img.direct_path = Some(upload.direct_path);
    new_img.media_key = Some(upload.media_key.to_vec());
    new_img.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
    new_img.file_sha256 = Some(upload.file_sha256.to_vec());
    new_img.file_length = Some(upload.file_length);
    new_img.media_key_timestamp = Some(upload.media_key_timestamp);
    new_img.mimetype = Some("image/jpeg".to_string());
    new_img.width = Some(width);
    new_img.height = Some(height);
    new_img.jpeg_thumbnail = jpeg_thumbnail;
    new_img.image_source_type = Some(wa::message::image_message::ImageSourceType::USER_IMAGE);
    new_img.caption = caption;

    let mut m = wa::Message::default();
    m.image_message = MessageField::some(new_img);
    m
}

fn build_status_video_message(
    upload: whatsapp_rust::upload::UploadResponse,
    prepared: &mut PreparedStatusVideo,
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
    new_vid.jpeg_thumbnail = prepared.jpeg_thumbnail.take();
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

            let (before_dash, after_dash) = split_downloader_args(args);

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
                        if !matches!(
                            plat.as_str(),
                            "tt" | "tiktok" | "ig" | "instagram" | "reel" | "reels" | "fb" | "facebook"
                        ) {
                            return Err(
                                "Platform tidak didukung. Gunakan `tt`, `ig`, atau `fb`."
                                    .to_string(),
                            );
                        }
                        let resolved = resolve_media(&http, &url_owned)?;
                        if resolved.platform == "instagram"
                            && (resolved.kind != "video" || resolved.items.len() != 1)
                        {
                            return Err(
                                "Link Instagram ini berupa foto/slide. SW Grup hanya mendukung format video tunggal."
                                    .to_string(),
                            );
                        }
                        let item = resolved
                            .items
                            .iter()
                            .find(|item| item.is_video())
                            .cloned()
                            .ok_or_else(|| "Media video tidak ditemukan pada link tersebut.".to_string())?;
                        let kind_label = match resolved.platform.as_str() {
                            "tiktok" => "TikTok Video",
                            "instagram" => "Instagram Video",
                            "facebook" => "Facebook Video",
                            _ => "Video",
                        };
                        let tmp_in = download_url_to_temp(&http, &item.url, USER_AGENT, &item.headers)?;
                        let prepared = prepare_status_video(tmp_in)?;
                        Ok((prepared, kind_label))
                    })
                    .await
                    {
                        Ok(r) => r,
                        Err(e) => Err(format!("task proses video gagal: {e}")),
                    };

                let (mut prepared, kind_label) = match prepared_res {
                    Ok(v) => v,
                    Err(e) => {
                        ctx.reply_quoting(e).await?;
                        return Ok(());
                    }
                };

                let upload = super::stream_file_and_upload(
                    &ctx.client,
                    prepared.video_path.clone(),
                    MAX_SW_VIDEO_BYTES,
                    MediaType::Video,
                    false,
                )
                .await?;

                let inner = build_status_video_message(upload, &mut prepared, spec.caption);
                drop(prepared);
                if let Err(e) = send_group_status(&ctx.client, &target_jid, inner).await {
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

                    let prepared_res =
                        tokio::task::spawn_blocking(move || prepare_status_image(&bytes)).await;

                    let prepared = match prepared_res {
                        Ok(Ok(p)) => p,
                        Ok(Err(e)) => {
                            ctx.reply_quoting(format!("Gagal menyiapkan foto SW: {e}"))
                                .await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Gagal memproses foto: {e}"))
                                .await?;
                            return Ok(());
                        }
                    };

                    let jpeg_len = prepared.bytes.len();
                    let thumb_len = prepared.jpeg_thumbnail.as_ref().map_or(0, Vec::len);
                    let width = prepared.width;
                    let height = prepared.height;
                    let jpeg_thumbnail = prepared.jpeg_thumbnail;

                    let upload = ctx
                        .client
                        .upload(prepared.bytes, MediaType::Image, Default::default())
                        .await?;
                    eprintln!(
                        "[SWGC Foto] {}x{}, jpeg={}B, thumb={}B, path={}",
                        width, height, jpeg_len, thumb_len, upload.direct_path
                    );

                    let cap = if text_arg.is_empty() {
                        None
                    } else {
                        Some(text_arg)
                    };
                    (
                        build_status_image_message(upload, width, height, jpeg_thumbnail, cap),
                        "Foto",
                    )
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
                        drop(bytes);
                        prepare_status_video(tmp_in)
                    })
                    .await;

                    let mut prepared = match prepared_res {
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

                    let upload = super::stream_file_and_upload(
                        &ctx.client,
                        prepared.video_path.clone(),
                        MAX_SW_VIDEO_BYTES,
                        MediaType::Video,
                        false,
                    )
                    .await?;

                    let cap = if text_arg.is_empty() {
                        None
                    } else {
                        Some(text_arg)
                    };
                    let inner = build_status_video_message(upload, &mut prepared, cap);
                    drop(prepared);
                    (inner, "Video")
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

            if let Err(e) = send_group_status(&ctx.client, &target_jid, inner_msg).await {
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

    #[test]
    fn prepares_status_image_with_dimensions_thumbnail_and_white_alpha() {
        let mut rgba = image::RgbaImage::new(2000, 1000);
        for px in rgba.pixels_mut() {
            *px = image::Rgba([0, 0, 0, 0]);
        }
        rgba.put_pixel(10, 10, image::Rgba([20, 40, 220, 255]));

        let mut png_buf = Vec::new();
        DynamicImage::ImageRgba8(rgba)
            .write_to(&mut std::io::Cursor::new(&mut png_buf), image::ImageFormat::Png)
            .expect("encode png");

        let prepared = prepare_status_image(&png_buf).expect("prepare_status_image");
        assert_eq!(prepared.width, 1600);
        assert_eq!(prepared.height, 800);
        assert!(prepared.bytes.starts_with(&[0xFF, 0xD8, 0xFF]));

        let thumb = prepared.jpeg_thumbnail.expect("jpeg_thumbnail");
        assert!(thumb.starts_with(&[0xFF, 0xD8, 0xFF]));
        let thumb_img = image::load_from_memory(&thumb).expect("decode thumb");
        assert!(thumb_img.width() <= THUMB_MAX_DIM && thumb_img.height() <= THUMB_MAX_DIM);

        let decoded = image::load_from_memory(&prepared.bytes)
            .expect("decode output jpeg")
            .to_rgb8();
        let corner = decoded.get_pixel(1500, 700).0;
        assert!(corner[0] > 240 && corner[1] > 240 && corner[2] > 240);
    }

    #[test]
    fn wraps_group_status_with_context_attribution_and_secret() {
        let mut inner = wa::Message::default();
        inner.image_message = MessageField::some(wa::message::ImageMessage::default());

        let wrapped = wrap_group_status(inner, Some("1234567890@lid"));
        let secret = wrapped
            .message_context_info
            .as_option()
            .and_then(|mci| mci.message_secret.as_ref())
            .expect("message_secret");
        assert_eq!(secret.len(), 32);

        let inner_img = wrapped
            .group_status_message_v2
            .as_option()
            .and_then(|fp| fp.message.as_option())
            .and_then(|m| m.image_message.as_option())
            .expect("wrapped image_message");
        let ci = inner_img.context_info.as_option().expect("context_info");
        assert_eq!(ci.is_group_status, Some(true));
        assert_eq!(
            ci.status_source_type,
            Some(wa::context_info::StatusSourceType::IMAGE)
        );
        assert_eq!(ci.status_attributions.len(), 1);
        assert_eq!(
            ci.status_attributions[0].r#type,
            Some(wa::status_attribution::Type::GROUP_STATUS)
        );
    }
}
