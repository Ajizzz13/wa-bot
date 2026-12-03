use std::str::FromStr;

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

/// Parse pola `-- <platform> <url> [caption]` dari bagian teks setelah `--`.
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

/// Pisahkan argumen sebelum `--` (untuk target grup / teks biasa) dan setelah `--` (mode downloader).
fn split_downloader_args(args: &str) -> (&str, Option<&str>) {
    if let Some(rest) = args.trim_start().strip_prefix("-- ") {
        return ("", Some(rest));
    }
    if let Some((before, after)) = args.split_once(" -- ") {
        return (before.trim(), Some(after.trim()));
    }
    (args.trim(), None)
}

/// Parse target grup + sisa teks/caption.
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

                let resolved: Result<(String, ureq::Agent, &'static str, Option<&'static str>, &'static str), String> =
                    match tokio::task::spawn_blocking(move || match plat.as_str() {
                        "tt" | "tiktok" => {
                            let (stream_url, ag) = resolve_tiktok_video_url(&url_owned)?;
                            Ok((
                                stream_url,
                                ag,
                                TIKTOK_USER_AGENT,
                                Some("https://www.tiktok.com/"),
                                "TikTok Video",
                            ))
                        }
                        "ig" | "instagram" | "reel" | "reels" => {
                            let stream_url = resolve_instagram_video_url(&http, &url_owned)?;
                            Ok((
                                stream_url,
                                http,
                                IG_USER_AGENT,
                                Some("https://www.instagram.com/"),
                                "Instagram Video",
                            ))
                        }
                        "fb" | "facebook" => {
                            let stream_url = resolve_facebook_video_url(&url_owned)?;
                            Ok((stream_url, http, FB_USER_AGENT, None, "Facebook Video"))
                        }
                        _ => Err("Platform tidak didukung. Gunakan `tt`, `ig`, atau `fb`.".to_string()),
                    })
                    .await
                    {
                        Ok(r) => r,
                        Err(e) => Err(format!("task ekstraksi gagal: {e}")),
                    };

                let (stream_url, agent, ua, referer, kind_label) = match resolved {
                    Ok(v) => v,
                    Err(e) => {
                        ctx.reply_quoting(e).await?;
                        return Ok(());
                    }
                };

                let upload = match super::stream_download_and_upload(
                    &ctx.client,
                    agent,
                    stream_url,
                    ua,
                    referer,
                    MAX_SW_VIDEO_BYTES,
                    MediaType::Video,
                )
                .await
                {
                    Ok(u) => u,
                    Err(e) => {
                        ctx.reply_quoting(format!("Gagal mengunduh video untuk SW Grup: {e}"))
                            .await?;
                        return Ok(());
                    }
                };

                let mut new_vid = wa::message::VideoMessage::default();
                new_vid.url = Some(upload.url);
                new_vid.direct_path = Some(upload.direct_path);
                new_vid.media_key = Some(upload.media_key.to_vec());
                new_vid.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
                new_vid.file_sha256 = Some(upload.file_sha256.to_vec());
                new_vid.file_length = Some(upload.file_length);
                new_vid.media_key_timestamp = Some(upload.media_key_timestamp);
                new_vid.mimetype = Some("video/mp4".to_string());
                new_vid.caption = spec.caption;

                let mut inner = wa::Message::default();
                inner.video_message = MessageField::some(new_vid);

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
                    let upload = ctx
                        .client
                        .upload(bytes, MediaType::Video, Default::default())
                        .await?;

                    let mut new_vid = wa::message::VideoMessage::default();
                    new_vid.url = Some(upload.url);
                    new_vid.direct_path = Some(upload.direct_path);
                    new_vid.media_key = Some(upload.media_key.to_vec());
                    new_vid.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
                    new_vid.file_sha256 = Some(upload.file_sha256.to_vec());
                    new_vid.file_length = Some(upload.file_length);
                    new_vid.media_key_timestamp = Some(upload.media_key_timestamp);
                    new_vid.mimetype = vid
                        .mimetype
                        .clone()
                        .or_else(|| Some("video/mp4".to_string()));
                    new_vid.seconds = vid.seconds;
                    if !text_arg.is_empty() {
                        new_vid.caption = Some(text_arg);
                    }

                    let mut m = wa::Message::default();
                    m.video_message = MessageField::some(new_vid);
                    (m, "Video")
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
