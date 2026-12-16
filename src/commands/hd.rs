use std::io::{Cursor, Write};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::{BotContext, BoxFut, Command, CommandResult};

pub struct Hd;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
const MAX_OUTPUT_BYTES: u64 = 20 * 1024 * 1024; // 20 MB batas output gambar

struct IloveImgSession {
    token: String,
    task_id: String,
    server: String,
}

fn parse_multiplier(args: &str) -> u8 {
    let clean = args.trim().to_lowercase();
    let clean = clean.trim_end_matches('x');
    match clean {
        "4" => 4,
        _ => 2,
    }
}

fn extract_target_image(msg: &wa::Message) -> Option<&wa::message::ImageMessage> {
    let base = msg.get_base_message();

    // 1. Foto langsung dengan caption /hd
    if let Some(img) = base.image_message.as_option() {
        return Some(img);
    }

    // 2. Reply ke foto dengan /hd
    if let Some(ext) = base.extended_text_message.as_option() {
        if let Some(ctx_info) = ext.context_info.as_option() {
            if let Some(quoted) = ctx_info.quoted_message.as_option() {
                let q_base = quoted.get_base_message();
                if let Some(img) = q_base.image_message.as_option() {
                    return Some(img);
                }
            }
        }
    }

    None
}

static ILOVEIMG_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""token"\s*:\s*"([^"]+)""#).expect("valid regex")
});
static ILOVEIMG_TASK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"taskId\s*=\s*['"]([^'"]+)['"]"#).expect("valid regex")
});
static ILOVEIMG_SERVERS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""servers"\s*:\s*(\[[^\]]+\])"#).expect("valid regex")
});

fn parse_iloveimg_session(html: &str) -> Option<IloveImgSession> {
    let token = ILOVEIMG_TOKEN_RE
        .captures(html)?
        .get(1)?
        .as_str()
        .to_string();
    let task_id = ILOVEIMG_TASK_RE
        .captures(html)?
        .get(1)?
        .as_str()
        .to_string();
    let srv_json = ILOVEIMG_SERVERS_RE.captures(html)?.get(1)?.as_str();
    let servers: Vec<String> = serde_json::from_str(srv_json).ok()?;
    let server = servers.into_iter().next()?;

    Some(IloveImgSession {
        token,
        task_id,
        server,
    })
}

fn build_multipart(
    boundary: &str,
    fields: &[(&str, &str)],
    file: Option<(&str, &str, &str, &[u8])>,
) -> Vec<u8> {
    let cap = fields.len() * (boundary.len() + 64)
        + file.map_or(0, |(_, _, _, data)| data.len() + boundary.len() + 128)
        + boundary.len()
        + 8;
    let mut body = Vec::with_capacity(cap);
    for &(name, val) in fields {
        let _ = write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n"
        );
    }
    if let Some((field_name, filename, content_type, data)) = file {
        let _ = write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{field_name}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
        );
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    let _ = write!(body, "--{boundary}--\r\n");
    body
}

fn normalize_input_image(bytes: Vec<u8>) -> (Vec<u8>, &'static str, &'static str) {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return (bytes, "image.jpg", "image/jpeg");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"\x89PNG" {
        return (bytes, "image.png", "image/png");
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
            return (out, "image.jpg", "image/jpeg");
        }
    }
    (bytes, "image.jpg", "image/jpeg")
}

fn detect_output_mime(bytes: &[u8]) -> &'static str {
    if bytes.len() >= 4 && &bytes[..4] == b"\x89PNG" {
        "image/png"
    } else {
        "image/jpeg"
    }
}

fn upscale_via_iloveimg(
    agent: &ureq::Agent,
    input_bytes: Vec<u8>,
    multiplier: u8,
) -> Result<(Vec<u8>, &'static str, u8), String> {
    // 1. Ambil session token, taskId, dan server dari halaman upscale-image
    let mut page_resp = agent
        .get("https://www.iloveimg.com/upscale-image")
        .header("User-Agent", USER_AGENT)
        .header("Accept-Language", "en-US,en;q=0.9")
        .call()
        .map_err(|e| format!("gagal membuka layanan upscale: {e}"))?;

    let html = page_resp
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("gagal membaca halaman upscale: {e}"))?;

    let session = parse_iloveimg_session(&html)
        .ok_or_else(|| "gagal membaca sesi dari layanan upscale".to_string())?;
    drop(html);
    drop(page_resp);

    let base = format!("https://{}.iloveimg.com", session.server);
    let auth = format!("Bearer {}", session.token);

    let (img_bytes, filename, content_type) = normalize_input_image(input_bytes);

    // 2. Upload gambar
    let bnd_up = "----WaBotIloveImgUp9a7b3c";
    let up_body = build_multipart(
        bnd_up,
        &[
            ("name", filename),
            ("chunk", "0"),
            ("chunks", "1"),
            ("task", &session.task_id),
            ("preview", "1"),
            ("v", "web.0"),
        ],
        Some(("file", filename, content_type, &img_bytes)),
    );

    let mut up_resp = agent
        .post(&format!("{base}/v1/upload"))
        .header("User-Agent", USER_AGENT)
        .header("Authorization", &auth)
        .header("Content-Type", &format!("multipart/form-data; boundary={bnd_up}"))
        .header("Origin", "https://www.iloveimg.com")
        .header("Referer", "https://www.iloveimg.com/")
        .send(&up_body[..])
        .map_err(|e| format!("gagal mengunggah gambar: {e}"))?;

    let up_str = up_resp
        .body_mut()
        .with_config()
        .limit(512 * 1024)
        .read_to_string()
        .map_err(|e| format!("gagal membaca respons upload: {e}"))?;

    let up_json: Value =
        serde_json::from_str(&up_str).map_err(|e| format!("respons upload tidak valid: {e}"))?;
    let server_filename = up_json
        .get("server_filename")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "server_filename tidak ditemukan".to_string())?
        .to_string();

    // Bebaskan buffer input segera setelah upload
    drop(img_bytes);
    drop(up_body);

    // 3. Proses upscale (jika 4x ditolak karena gambar terlalu besar, otomatis fallback ke 2x)
    let mut used_mult = multiplier;
    let try_process = |mult: u8| -> Result<(), String> {
        let mult_str = mult.to_string();
        let bnd_proc = "----WaBotIloveImgProc4d5e6f";
        let proc_body = build_multipart(
            bnd_proc,
            &[
                ("packaged_filename", "upscaled"),
                ("multiplier", &mult_str),
                ("task", &session.task_id),
                ("tool", "upscaleimage"),
                ("files[0][server_filename]", &server_filename),
                ("files[0][filename]", filename),
            ],
            None,
        );

        let mut proc_resp = agent
            .post(&format!("{base}/v1/process"))
            .header("User-Agent", USER_AGENT)
            .header("Authorization", &auth)
            .header(
                "Content-Type",
                &format!("multipart/form-data; boundary={bnd_proc}"),
            )
            .header("Origin", "https://www.iloveimg.com")
            .header("Referer", "https://www.iloveimg.com/")
            .send(&proc_body[..])
            .map_err(|e| format!("proses upscale gagal: {e}"))?;

        let proc_str = proc_resp
            .body_mut()
            .with_config()
            .limit(512 * 1024)
            .read_to_string()
            .map_err(|e| format!("gagal membaca status proses: {e}"))?;

        let proc_json: Value = serde_json::from_str(&proc_str)
            .map_err(|e| format!("respons proses tidak valid: {e}"))?;

        let status = proc_json.get("status").and_then(|s| s.as_str()).unwrap_or("");
        if status != "TaskSuccess" {
            return Err(format!("status proses: {status}"));
        }
        Ok(())
    };

    if let Err(err) = try_process(used_mult) {
        if used_mult == 4 {
            used_mult = 2;
            try_process(used_mult)?;
        } else {
            return Err(err);
        }
    }

    // 4. Unduh hasil upscale
    let mut dl_resp = agent
        .get(&format!("{base}/v1/download/{}", session.task_id))
        .header("User-Agent", USER_AGENT)
        .header("Authorization", &auth)
        .header("Referer", "https://www.iloveimg.com/")
        .call()
        .map_err(|e| format!("gagal mengunduh hasil HD: {e}"))?;

    let out_bytes = dl_resp
        .body_mut()
        .with_config()
        .limit(MAX_OUTPUT_BYTES)
        .read_to_vec()
        .map_err(|e| format!("hasil gambar terlalu besar atau gagal dibaca: {e}"))?;

    if out_bytes.is_empty() {
        return Err("hasil gambar HD kosong".to_string());
    }

    let mime = detect_output_mime(&out_bytes);
    Ok((out_bytes, mime, used_mult))
}

impl Command for Hd {
    fn name(&self) -> &'static str {
        "hd"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["upscale", "remini", "enhance"]
    }

    fn description(&self) -> &'static str {
        "Upscale gambar ke HD"
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a MessageContext,
        args: &'a str,
        bot: &'a BotContext,
    ) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let Some(img) = extract_target_image(&ctx.message) else {
                ctx.reply_quoting(
                    "Kirim atau reply foto dengan `/hd` atau `/hd 4x` untuk memperjelas gambar.",
                )
                .await?;
                return Ok(());
            };

            let multiplier = parse_multiplier(args);

            let _ = ctx.react("⏳").await;
            let _media_permit = bot
                .media_permits
                .clone()
                .acquire_owned()
                .await
                .expect("media semaphore must remain open");
            let _media_heap = super::MediaHeapGuard;

            let raw_bytes = match ctx.client.download(img, DownloadLimits::default()).await {
                Ok(b) if !b.is_empty() => b,
                Ok(_) => {
                    ctx.reply_quoting("File gambar kosong.").await?;
                    return Ok(());
                }
                Err(e) => {
                    ctx.reply_quoting(format!("Gagal mengunduh foto dari WhatsApp: {e}"))
                        .await?;
                    return Ok(());
                }
            };
            crate::media_memory_checkpoint("hd downloaded");

            let agent = bot.http.clone();
            let (hd_bytes, mimetype, used_mult) = match tokio::task::spawn_blocking(move || {
                upscale_via_iloveimg(&agent, raw_bytes, multiplier)
            })
            .await
            {
                Ok(Ok(res)) => res,
                Ok(Err(e)) => {
                    ctx.reply_quoting(format!("Gagal upscale gambar: {e}")).await?;
                    return Ok(());
                }
                Err(e) => {
                    ctx.reply_quoting(format!("Gagal memproses gambar: {e}")).await?;
                    return Ok(());
                }
            };
            crate::media_memory_checkpoint("hd upscaled");

            let size_mb = hd_bytes.len() as f64 / (1024.0 * 1024.0);
            let upload = ctx
                .client
                .upload(hd_bytes, MediaType::Image, Default::default())
                .await?;

            let mut img_msg = wa::message::ImageMessage::default();
            img_msg.url = Some(upload.url);
            img_msg.direct_path = Some(upload.direct_path);
            img_msg.media_key = Some(upload.media_key.to_vec());
            img_msg.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
            img_msg.file_sha256 = Some(upload.file_sha256.to_vec());
            img_msg.file_length = Some(upload.file_length);
            img_msg.media_key_timestamp = Some(upload.media_key_timestamp);
            img_msg.mimetype = Some(mimetype.to_string());
            img_msg.caption = Some(format!("*HD {used_mult}x* • {size_mb:.1} MB"));

            let mut message = wa::Message::default();
            message.image_message = MessageField::some(img_msg);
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
    fn parses_multiplier_variants() {
        assert_eq!(parse_multiplier(""), 2);
        assert_eq!(parse_multiplier("2"), 2);
        assert_eq!(parse_multiplier("2x"), 2);
        assert_eq!(parse_multiplier("4"), 4);
        assert_eq!(parse_multiplier("4X"), 4);
    }

    #[test]
    fn parses_iloveimg_html_session() {
        let html = r#"<script>var ilovepdfConfig = {"token":"eyJabc123","servers":["api1g","api2g"]}; var taskId = 'task_xyz_999';</script>"#;
        let s = parse_iloveimg_session(html).expect("session");
        assert_eq!(s.token, "eyJabc123");
        assert_eq!(s.task_id, "task_xyz_999");
        assert_eq!(s.server, "api1g");
    }

    #[test]
    fn builds_valid_multipart_body() {
        let body = build_multipart("BOUND", &[("tool", "upscaleimage")], Some(("file", "a.png", "image/png", b"PNG")));
        let s = String::from_utf8_lossy(&body);
        assert!(s.contains("--BOUND\r\n"));
        assert!(s.contains("name=\"tool\"\r\n\r\nupscaleimage\r\n"));
        assert!(s.contains("filename=\"a.png\""));
        assert!(s.ends_with("--BOUND--\r\n"));
    }
}
