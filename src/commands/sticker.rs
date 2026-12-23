use std::time::Duration;

use ab_glyph::{FontRef, PxScale};
use image::codecs::webp::WebPEncoder;
use image::imageops::{resize, FilterType};
use image::{ExtendedColorType, Rgba};
use imageproc::drawing::{draw_text_mut, text_size};

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::{sticker_video, BotContext, BoxFut, Command, CommandResult, FONT_DATA};

pub struct Sticker;

fn wrap_text(s: &str, max_chars_per_line: usize) -> String {
    let s = s.to_uppercase();
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }

    let mut lines = Vec::new();
    let mut current_line = String::new();

    for word in words {
        if current_line.is_empty() {
            current_line.push_str(word);
        } else if current_line.len() + 1 + word.len() <= max_chars_per_line {
            current_line.push(' ');
            current_line.push_str(word);
        } else {
            lines.push(current_line);
            current_line = word.to_string();
        }
    }
    if !current_line.is_empty() {
        lines.push(current_line);
    }
    lines.join("\n")
}

/// Pisahkan flag `--mute` dari teks overlay.
fn split_mute_flag(args: &str) -> (String, bool) {
    let mut mute = false;
    let mut kept = Vec::new();
    for token in args.split_whitespace() {
        match token.to_ascii_lowercase().as_str() {
            "--mute" | "--no-audio" | "--tanpa-suara" => mute = true,
            _ => kept.push(token),
        }
    }
    (kept.join(" "), mute)
}

fn parse_text_params(args: &str) -> (Option<String>, Option<String>) {
    let args = args.trim();
    if args.is_empty() {
        return (None, None);
    }

    if let Some((top_raw, bot_raw)) = args.split_once('|') {
        let top = top_raw.trim();
        let bot = bot_raw.trim();
        let top_opt = if top.is_empty() {
            None
        } else {
            Some(wrap_text(top, 16))
        };
        let bot_opt = if bot.is_empty() {
            None
        } else {
            Some(wrap_text(bot, 16))
        };
        (top_opt, bot_opt)
    } else {
        (None, Some(wrap_text(args, 16)))
    }
}

enum MediaTarget<'a> {
    Image(&'a wa::message::ImageMessage),
    Video(&'a wa::message::VideoMessage, Option<u32>),
}

fn video_seconds(vid: &wa::message::VideoMessage) -> Option<u32> {
    vid.seconds.filter(|s| *s > 0)
}

fn extract_media_target(msg: &wa::Message) -> Option<MediaTarget<'_>> {
    let base = msg.get_base_message();
    // 1. Direct media message (caption command)
    if let Some(img) = base.image_message.as_option() {
        return Some(MediaTarget::Image(img));
    }
    if let Some(vid) = base.video_message.as_option() {
        return Some(MediaTarget::Video(vid, video_seconds(vid)));
    }

    // 2. Quoted message in extended_text_message (reply command)
    if let Some(ext) = base.extended_text_message.as_option() {
        if let Some(ctx_info) = ext.context_info.as_option() {
            if let Some(quoted) = ctx_info.quoted_message.as_option() {
                let q_base = quoted.get_base_message();
                if let Some(img) = q_base.image_message.as_option() {
                    return Some(MediaTarget::Image(img));
                }
                if let Some(vid) = q_base.video_message.as_option() {
                    return Some(MediaTarget::Video(vid, video_seconds(vid)));
                }
            }
        }
    }

    // 3. Quoted message in other media message
    if let Some(img) = base.image_message.as_option() {
        if let Some(ctx_info) = img.context_info.as_option() {
            if let Some(quoted) = ctx_info.quoted_message.as_option() {
                let q_base = quoted.get_base_message();
                if let Some(q_img) = q_base.image_message.as_option() {
                    return Some(MediaTarget::Image(q_img));
                }
                if let Some(q_vid) = q_base.video_message.as_option() {
                    return Some(MediaTarget::Video(q_vid, video_seconds(q_vid)));
                }
            }
        }
    }
    if let Some(vid) = base.video_message.as_option() {
        if let Some(ctx_info) = vid.context_info.as_option() {
            if let Some(quoted) = ctx_info.quoted_message.as_option() {
                let q_base = quoted.get_base_message();
                if let Some(q_img) = q_base.image_message.as_option() {
                    return Some(MediaTarget::Image(q_img));
                }
                if let Some(q_vid) = q_base.video_message.as_option() {
                    return Some(MediaTarget::Video(q_vid, video_seconds(q_vid)));
                }
            }
        }
    }

    None
}

fn render_text_block(
    img: &mut image::RgbaImage,
    font: &FontRef,
    text: &str,
    is_top: bool,
) {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return;
    }

    let max_len = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    let line_count = lines.len();

    let font_size: f32 = if max_len <= 11 && line_count == 1 {
        62.0
    } else if max_len <= 16 && line_count <= 2 {
        52.0
    } else if max_len <= 20 && line_count <= 2 {
        44.0
    } else {
        36.0
    };

    let scale = PxScale::from(font_size);
    let outline_width = (font_size * 0.08).max(2.0).round() as i32;
    let line_spacing = (font_size * 0.15) as i32;

    let text_color = Rgba([255, 255, 255, 255]);
    let outline_color = Rgba([0, 0, 0, 255]);

    let mut total_block_height = 0;
    let mut line_heights = Vec::new();

    for line in &lines {
        let (_, h) = text_size(scale, font, line);
        line_heights.push(h);
        total_block_height += h as i32;
    }
    if line_count > 1 {
        total_block_height += (line_count as i32 - 1) * line_spacing;
    }

    let start_y = if is_top {
        24
    } else {
        512 - total_block_height - 24
    };

    let mut cur_y = start_y;
    for (idx, line) in lines.iter().enumerate() {
        let (w, _) = text_size(scale, font, line);
        let x = (512 - w as i32) / 2;

        for dy in -outline_width..=outline_width {
            for dx in -outline_width..=outline_width {
                if dx == 0 && dy == 0 {
                    continue;
                }
                if dx * dx + dy * dy <= outline_width * outline_width {
                    draw_text_mut(img, outline_color, x + dx, cur_y + dy, scale, font, line);
                }
            }
        }
        draw_text_mut(img, text_color, x, cur_y, scale, font, line);
        cur_y += line_heights[idx] as i32 + line_spacing;
    }
}

fn convert_to_webp(
    image_bytes: &[u8],
    top_text: Option<&str>,
    bot_text: Option<&str>,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let dynamic_img = image::load_from_memory(image_bytes)?;
    let mut img_rgba = resize(
        &dynamic_img,
        512,
        512,
        FilterType::CatmullRom,
    );
    drop(dynamic_img);

    if top_text.is_some() || bot_text.is_some() {
        let font = FontRef::try_from_slice(FONT_DATA)?;
        if let Some(top) = top_text {
            render_text_block(&mut img_rgba, &font, top, true);
        }
        if let Some(bot) = bot_text {
            render_text_block(&mut img_rgba, &font, bot, false);
        }
    }

    let mut webp_bytes = Vec::new();
    let encoder = WebPEncoder::new_lossless(&mut webp_bytes);
    encoder.encode(
        img_rgba.as_raw(),
        512,
        512,
        ExtendedColorType::Rgba8,
    )?;

    Ok(webp_bytes)
}

fn build_sticker_message(
    sticker: wa::message::StickerMessage,
    audio: Option<wa::message::AudioMessage>,
) -> wa::Message {
    let mut message = wa::Message::default();

    if let Some(audio) = audio {
        let mut sticker = sticker;
        sticker.audio = Some(wa::message::sticker_message::Audio::AudioMessage(Box::new(
            audio,
        )));

        // Sound sticker dikirim sebagai Message.audioStickerMessage (field 134)
        // yang membungkus stickerMessage berisi audioMessage (field 26).
        let mut inner = wa::Message::default();
        inner.sticker_message = MessageField::some(sticker);

        let mut wrapper = wa::message::FutureProofMessage::default();
        wrapper.message = MessageField::some(inner);
        message.audio_sticker_message = MessageField::some(wrapper);
    } else {
        message.sticker_message = MessageField::some(sticker);
    }

    message
}

enum VideoStickerPrep {
    TooLong,
    Ready {
        sticker: sticker_video::VideoSticker,
        sound: Option<sticker_video::SoundAudio>,
    },
}

async fn send_sticker(
    ctx: &MessageContext,
    webp_bytes: Vec<u8>,
    is_animated: bool,
    sound: Option<sticker_video::SoundAudio>,
    width: u32,
    height: u32,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (sticker_upload_res, audio_upload_res) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(45),
            ctx.client
                .upload(webp_bytes, MediaType::Sticker, Default::default()),
        ),
        async {
            match sound {
                Some(sound) => {
                    let res = tokio::time::timeout(
                        Duration::from_secs(30),
                        ctx.client
                            .upload(sound.bytes, MediaType::Audio, Default::default()),
                    )
                    .await;
                    Some((res, sound.seconds))
                }
                None => None,
            }
        }
    );

    let upload = sticker_upload_res
        .map_err(|_| "upload stiker ke WhatsApp timeout (45 detik)")?
        .map_err(|e| format!("gagal upload stiker: {e}"))?;

    let mut sticker = wa::message::StickerMessage::default();
    sticker.url = Some(upload.url);
    sticker.direct_path = Some(upload.direct_path);
    sticker.media_key = Some(upload.media_key.to_vec());
    sticker.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
    sticker.file_sha256 = Some(upload.file_sha256.to_vec());
    sticker.file_length = Some(upload.file_length);
    sticker.media_key_timestamp = Some(upload.media_key_timestamp);
    sticker.mimetype = Some("image/webp".to_string());
    sticker.height = Some(height);
    sticker.width = Some(width);
    if is_animated {
        sticker.is_animated = Some(true);
    }

    let audio_upload = match audio_upload_res {
        Some((Ok(Ok(upload)), seconds)) => Some((upload, seconds)),
        Some((Ok(Err(err)), _)) => {
            // Audio gagal diunggah: tetap kirim stiker animasi tanpa suara.
            eprintln!("gagal upload audio stiker: {err}");
            None
        }
        Some((Err(_), _)) => {
            eprintln!("upload audio stiker timeout (30 detik), kirim stiker tanpa suara");
            None
        }
        None => None,
    };

    let audio_message = audio_upload.map(|(audio_upload, seconds)| {
        let mut audio = wa::message::AudioMessage::default();
        audio.url = Some(audio_upload.url);
        audio.direct_path = Some(audio_upload.direct_path);
        audio.media_key = Some(audio_upload.media_key.to_vec());
        audio.file_sha256 = Some(audio_upload.file_sha256.to_vec());
        audio.file_enc_sha256 = Some(audio_upload.file_enc_sha256.to_vec());
        audio.file_length = Some(audio_upload.file_length);
        audio.media_key_timestamp = Some(audio_upload.media_key_timestamp);
        audio.streaming_sidecar = audio_upload.streaming_sidecar;
        audio.mimetype = Some("audio/ogg; codecs=opus".to_string());
        audio.seconds = Some(seconds.max(1));
        audio.ptt = Some(true);
        audio
    });

    let message = build_sticker_message(sticker, audio_message);

    tokio::time::timeout(Duration::from_secs(30), ctx.send_message(message))
        .await
        .map_err(|_| "pengiriman stiker timeout (30 detik)")??;
    Ok(())
}

impl Command for Sticker {
    fn name(&self) -> &'static str {
        "s"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["sticker", "stiker"]
    }

    fn description(&self) -> &'static str {
        "Buat stiker foto/video; video bersuara jadi sound sticker (teks: /s atas | bawah, --mute untuk tanpa audio)"
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a MessageContext,
        args: &'a str,
        bot: &'a BotContext,
    ) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let media = match extract_media_target(&ctx.message) {
                Some(m) => m,
                None => {
                    ctx.reply_quoting("❌ Kirim foto/video dengan caption `/s` atau balas/reply foto/video dengan `/s`.\nVideo bersuara otomatis jadi sound sticker. Pakai `--mute` untuk stiker tanpa audio.").await?;
                    return Ok(());
                }
            };

            let (text_args, mute) = split_mute_flag(args);
            let (top_opt, bot_opt) = parse_text_params(&text_args);

            let _ = ctx.react("⏳").await;
            let _media_permit = match tokio::time::timeout(
                Duration::from_secs(60),
                bot.media_permits.clone().acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => {
                    let _ = ctx.react("❌").await;
                    return Err("antrean media tertutup".into());
                }
                Err(_) => {
                    let _ = ctx.react("❌").await;
                    return Err("antrean proses media penuh (timeout 60 detik), silakan coba lagi".into());
                }
            };
            let _media_heap = super::MediaHeapGuard;

            let work_res: Result<bool, Box<dyn std::error::Error + Send + Sync>> = async {
                match media {
                    MediaTarget::Image(img) => {
                        let image_bytes = tokio::time::timeout(
                            Duration::from_secs(60),
                            ctx.client.download(img, DownloadLimits::default()),
                        )
                        .await
                        .map_err(|_| "unduh gambar timeout (60 detik)")??;

                        let webp_bytes = tokio::time::timeout(
                            Duration::from_secs(45),
                            tokio::task::spawn_blocking(move || {
                                convert_to_webp(
                                    &image_bytes,
                                    top_opt.as_deref(),
                                    bot_opt.as_deref(),
                                )
                            }),
                        )
                        .await
                        .map_err(|_| "konversi stiker gambar timeout (45 detik)")?
                        .map_err(|e| format!("task konversi gambar gagal: {e}"))??;

                        send_sticker(ctx, webp_bytes, false, None, 512, 512).await?;
                        Ok(true)
                    }
                    MediaTarget::Video(vid, wa_seconds) => {
                        if let Some(s) = wa_seconds.filter(|s| *s > 10) {
                            eprintln!("[StickerVideo] rejected before download: {s}s > 10s");
                            ctx.reply_quoting("❌ Durasi video maksimal 10 detik untuk stiker.").await?;
                            return Ok(false);
                        }

                        let video_bytes = tokio::time::timeout(
                            Duration::from_secs(60),
                            ctx.client.download(vid, DownloadLimits::default()),
                        )
                        .await
                        .map_err(|_| "unduh video timeout (60 detik)")??;

                        let prep = tokio::time::timeout(
                            Duration::from_secs(90),
                            tokio::task::spawn_blocking(move || -> Result<VideoStickerPrep, String> {
                                let mut info = sticker_video::inspect(&video_bytes)?;
                                // Kontainer WhatsApp tidak selalu punya mvhd.duration yang valid;
                                // metadata pesan biasanya lebih akurat untuk durasi.
                                if let Some(s) = wa_seconds.filter(|s| *s > 0) {
                                    info.seconds = s.clamp(1, 60);
                                }
                                eprintln!(
                                    "[StickerVideo] info: {}s {}x{} audio={}",
                                    info.seconds, info.width, info.height, info.has_audio
                                );
                                if info.seconds > 10 {
                                    return Ok(VideoStickerPrep::TooLong);
                                }
                                let sticker = sticker_video::convert(&video_bytes, info)?;
                                let sound_secs = sticker.seconds.clamp(1, 10);

                                sticker_video::dbg("sticker: convert done, audio next");
                                let sound = if mute || !info.has_audio {
                                    drop(video_bytes);
                                    None
                                } else {
                                    let res = match sticker_video::audio(&video_bytes, sound_secs) {
                                        Ok(audio) => Some(audio),
                                        Err(e) => {
                                            sticker_video::dbg(&format!("audio failed: {e}"));
                                            eprintln!("gagal membuat audio stiker: {e}");
                                            None
                                        }
                                    };
                                    drop(video_bytes);
                                    res
                                };
                                Ok(VideoStickerPrep::Ready { sticker, sound })
                            }),
                        )
                        .await
                        .map_err(|_| "proses stiker video timeout (90 detik)")?
                        .map_err(|e| format!("task stiker video gagal: {e}"))?
                        .map_err(Box::<dyn std::error::Error + Send + Sync>::from)?;

                        match prep {
                            VideoStickerPrep::TooLong => {
                                ctx.reply_quoting("❌ Durasi video maksimal 10 detik untuk stiker.").await?;
                                Ok(false)
                            }
                            VideoStickerPrep::Ready { sticker, sound } => {
                                sticker_video::dbg("sticker: sending");
                                send_sticker(
                                    ctx,
                                    sticker.bytes,
                                    true,
                                    sound,
                                    sticker.width,
                                    sticker.height,
                                )
                                .await?;
                                sticker_video::dbg("sticker: sent");
                                Ok(true)
                            }
                        }
                    }
                }
            }
            .await;

            match work_res {
                Ok(true) => {
                    let _ = ctx.react("✅").await;
                    Ok(())
                }
                Ok(false) => {
                    let _ = ctx.react("❌").await;
                    Ok(())
                }
                Err(e) => {
                    let _ = ctx.react("❌").await;
                    Err(e)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_mute_flag_from_overlay_text() {
        assert_eq!(split_mute_flag(""), (String::new(), false));
        assert_eq!(
            split_mute_flag("atas | bawah --mute"),
            ("atas | bawah".to_string(), true)
        );
        assert_eq!(
            split_mute_flag("--tanpa-suara halo"),
            ("halo".to_string(), true)
        );
        assert_eq!(split_mute_flag("halo"), ("halo".to_string(), false));
    }

    #[test]
    fn sound_sticker_uses_field_134_wrapper() {
        let message = build_sticker_message(
            wa::message::StickerMessage::default(),
            Some(wa::message::AudioMessage::default()),
        );
        assert!(!message.sticker_message.is_set());
        let wrapper = message
            .audio_sticker_message
            .as_option()
            .expect("wrapper audioStickerMessage");
        let inner = wrapper.message.as_option().expect("pesan di dalam wrapper");
        let sticker = inner
            .sticker_message
            .as_option()
            .expect("sticker di dalam wrapper");
        assert!(matches!(
            sticker.audio,
            Some(wa::message::sticker_message::Audio::AudioMessage(_))
        ));
    }

    #[test]
    fn sticker_without_audio_stays_plain() {
        let message = build_sticker_message(wa::message::StickerMessage::default(), None);
        assert!(message.sticker_message.is_set());
        assert!(!message.audio_sticker_message.is_set());
    }

}
