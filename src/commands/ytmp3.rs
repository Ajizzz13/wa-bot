use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};

use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::youtube::{extract_video_id, resolve_video_stream, MAX_VIDEO_BYTES};
use super::{BotContext, BoxFut, Command, CommandResult};

pub struct YtMp3;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Ekstrak track audio AAC dari file MP4 menjadi M4A murni secara pure-Rust ke file disk
/// (tanpa re-encode, tanpa beban RAM penuh, dan tanpa bergantung pada ffmpeg di OS).
fn remux_mp4_audio_pure_rust(src_path: &Path, out_path: &Path) -> Result<(), String> {
    let src_file = File::open(src_path).map_err(|e| format!("gagal membuka MP4: {e}"))?;
    let size = src_file
        .metadata()
        .map_err(|e| format!("gagal membaca metadata MP4: {e}"))?
        .len();
    let reader = BufReader::with_capacity(64 * 1024, src_file);

    let mut mp4_reader =
        mp4::Mp4Reader::read_header(reader, size).map_err(|e| format!("gagal parse MP4: {e}"))?;

    // Cari track audio AAC
    let (src_track_id, track_conf) = {
        let mut found = None;
        for (&tid, track) in mp4_reader.tracks() {
            if matches!(track.track_type(), Ok(mp4::TrackType::Audio))
                && matches!(track.media_type(), Ok(mp4::MediaType::AAC))
            {
                let media_conf = mp4::MediaConfig::AacConfig(mp4::AacConfig {
                    bitrate: track.bitrate(),
                    profile: track
                        .audio_profile()
                        .map_err(|e| format!("audio profile error: {e}"))?,
                    freq_index: track
                        .sample_freq_index()
                        .map_err(|e| format!("sample freq error: {e}"))?,
                    chan_conf: track
                        .channel_config()
                        .map_err(|e| format!("channel config error: {e}"))?,
                });
                let conf = mp4::TrackConfig {
                    track_type: mp4::TrackType::Audio,
                    timescale: track.timescale(),
                    language: track.language().to_string(),
                    media_conf,
                };
                found = Some((tid, conf));
                break;
            }
        }
        found.ok_or_else(|| "track audio AAC tidak ditemukan di MP4".to_string())?
    };

    let out_file = File::create(out_path).map_err(|e| format!("gagal membuat M4A: {e}"))?;
    let writer = BufWriter::with_capacity(64 * 1024, out_file);

    let mut mp4_writer = mp4::Mp4Writer::write_start(
        writer,
        &mp4::Mp4Config {
            major_brand: str::parse("M4A ").unwrap_or(*mp4_reader.major_brand()),
            minor_version: mp4_reader.minor_version(),
            compatible_brands: vec![
                mp4::FourCC::from(*b"M4A "),
                mp4::FourCC::from(*b"isom"),
                mp4::FourCC::from(*b"mp42"),
            ],
            timescale: mp4_reader.timescale(),
        },
    )
    .map_err(|e| format!("gagal inisialisasi M4A writer: {e}"))?;

    mp4_writer
        .add_track(&track_conf)
        .map_err(|e| format!("gagal menambah track audio: {e}"))?;

    let sample_count = mp4_reader
        .sample_count(src_track_id)
        .map_err(|e| format!("gagal membaca jumlah sample: {e}"))?;

    for sample_idx in 0..sample_count {
        let sample_id = sample_idx + 1;
        if let Some(sample) = mp4_reader
            .read_sample(src_track_id, sample_id)
            .map_err(|e| format!("gagal membaca sample #{sample_id}: {e}"))?
        {
            // Track tunggal di writer selalu memiliki track_id = 1
            mp4_writer
                .write_sample(1, &sample)
                .map_err(|e| format!("gagal menulis sample #{sample_id}: {e}"))?;
        }
    }

    mp4_writer
        .write_end()
        .map_err(|e| format!("gagal menutup M4A: {e}"))?;

    let mut writer = mp4_writer.into_writer();
    writer
        .flush()
        .map_err(|e| format!("gagal flush M4A: {e}"))?;
    drop(writer);

    let out_len = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
    if out_len == 0 {
        return Err("hasil remux M4A kosong".to_string());
    }
    Ok(())
}

/// Unduh stream Android MP4 ke file sementara (64 KB buffer), lalu remux ke M4A pure-Rust (~20-50 ms).
/// Jika pure-Rust gagal pada container tak biasa, fallback otomatis ke ffmpeg (-vn -c:a copy).
fn download_and_extract_m4a(
    agent: &ureq::Agent,
    stream_url: &str,
    user_agent: &str,
) -> Result<(PathBuf, &'static str, &'static str), String> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_dir = std::env::temp_dir();
    let in_path = tmp_dir.join(format!("wabot_yt_{pid}_{seq}.mp4"));
    let out_m4a = tmp_dir.join(format!("wabot_yt_{pid}_{seq}.m4a"));

    let mut resp = agent
        .get(stream_url)
        .header("User-Agent", user_agent)
        .call()
        .map_err(|e| format!("gagal mengunduh stream: {e}"))?;

    let mut total_bytes: u64 = 0;
    {
        let file = File::create(&in_path)
            .map_err(|e| format!("gagal membuat file sementara: {e}"))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let mut reader = resp.body_mut().as_reader().take(MAX_VIDEO_BYTES + 1);
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("gagal membaca stream: {e}"))?;
            if n == 0 {
                break;
            }
            total_bytes += n as u64;
            if total_bytes > MAX_VIDEO_BYTES {
                let _ = std::fs::remove_file(&in_path);
                return Err("ukuran video sumber melebihi batas 60 MB".to_string());
            }
            writer
                .write_all(&buf[..n])
                .map_err(|e| format!("gagal menulis file sementara: {e}"))?;
        }
        writer
            .flush()
            .map_err(|e| format!("gagal flush file sementara: {e}"))?;
    }

    if total_bytes == 0 {
        let _ = std::fs::remove_file(&in_path);
        return Err("stream audio kosong".to_string());
    }

    // 1. Jalur utama: pure-Rust MP4 -> M4A remux (tanpa ffmpeg, ~20-50 ms)
    match remux_mp4_audio_pure_rust(&in_path, &out_m4a) {
        Ok(()) => {
            let _ = std::fs::remove_file(&in_path);
            return Ok((out_m4a, "audio/mp4", "M4A"));
        }
        Err(e) => {
            let _ = std::fs::remove_file(&out_m4a);
            eprintln!("[ytmp3] pure-rust remux fallback ke ffmpeg: {e}");
        }
    }

    // 2. Fallback opsional: ffmpeg stream-copy AAC (-vn -c:a copy)
    let mut ff_cmd = StdCommand::new("ffmpeg");
    ff_cmd
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&in_path)
        .args(["-vn", "-c:a", "copy", "-movflags", "+faststart"])
        .arg(&out_m4a);
    let m4a_ok = super::run_command_status_timeout(&mut ff_cmd, std::time::Duration::from_secs(30));

    let _ = std::fs::remove_file(&in_path);
    if m4a_ok && std::fs::metadata(&out_m4a).map(|m| m.len()).unwrap_or(0) > 0 {
        return Ok((out_m4a, "audio/mp4", "M4A"));
    }
    let _ = std::fs::remove_file(&out_m4a);

    Err("gagal mengekstrak audio dari stream YouTube".to_string())
}

impl Command for YtMp3 {
    fn name(&self) -> &'static str {
        "ytmp3"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["yta", "ytaudio"]
    }

    fn description(&self) -> &'static str {
        "Download audio YouTube M4A"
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
                ctx.reply_quoting("Masukkan URL YouTube yang valid.\nContoh: `/ytmp3 https://www.youtube.com/watch?v=...`").await?;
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

            let agent = bot.http.clone();
            let vid_owned = video_id.clone();
            let (title, out_m4a, final_mime, fmt_label) = match tokio::task::spawn_blocking(
                move || -> Result<_, String> {
                    let resolved = resolve_video_stream(&agent, &vid_owned)?;
                    let (path, mime, label) =
                        download_and_extract_m4a(&agent, &resolved.url, resolved.user_agent)?;
                    Ok((resolved.title, path, mime, label))
                },
            )
            .await
            {
                Ok(Ok(res)) => res,
                Ok(Err(e)) => {
                    ctx.reply_quoting(format!("Gagal mengunduh audio: {e}")).await?;
                    return Ok(());
                }
                Err(e) => {
                    ctx.reply_quoting(format!("Gagal memproses audio: {e}")).await?;
                    return Ok(());
                }
            };

            let upload = super::stream_file_and_upload(
                &ctx.client,
                out_m4a,
                MAX_VIDEO_BYTES,
                MediaType::Audio,
                true,
            )
            .await?;
            let size_mb = upload.file_length as f64 / (1024.0 * 1024.0);

            let mut audio = wa::message::AudioMessage::default();
            audio.url = Some(upload.url);
            audio.direct_path = Some(upload.direct_path);
            audio.media_key = Some(upload.media_key.to_vec());
            audio.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
            audio.file_sha256 = Some(upload.file_sha256.to_vec());
            audio.file_length = Some(upload.file_length);
            audio.media_key_timestamp = Some(upload.media_key_timestamp);
            audio.mimetype = Some(final_mime.to_string());
            audio.ptt = Some(false);

            let mut message = wa::Message::default();
            message.audio_message = MessageField::some(audio);

            ctx.reply_quoting(format!("*{title}*\n{fmt_label} • {size_mb:.1} MB")).await?;
            ctx.send_message(message).await?;
            let _ = ctx.react("✅").await;
            Ok(())
        })
    }
}
