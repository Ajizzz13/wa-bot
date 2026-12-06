//! Video-sticker pipeline tanpa ffmpeg/ffprobe.
//!
//! mp4 (demux) -> openh264 (decode) -> image (resize) -> webp (anim)
//! symphonia (AAC decode) -> opus -> ogg (sound sticker)

use std::io::Cursor;

use image::imageops::{crop_imm, resize, FilterType};
use image::RgbaImage;
use mp4::{Mp4Reader, TrackType};
use ogg::writing::{PacketWriteEndInfo, PacketWriter};
use openh264::decoder::{DecodedYUV, Decoder, DecoderConfig, Flush};
use openh264::OpenH264API;
use openh264::formats::YUVSource;
use opus::{Application, Channels, Encoder as OpusEncoder};
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::AudioDecoderOptions;

use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::formats::probe::Hint;
use webp::{AnimEncoder, AnimFrame, WebPConfig};

const MAX_WEBP_BYTES: usize = 1024 * 1024;
const ASPECT_MIN: f64 = 0.75;
const ASPECT_MAX: f64 = 1.35;
const TARGET_FPS: u32 = 12;
const OPUS_RATE: u32 = 48_000;
const FRAME_SAMPLES: usize = 960;

pub type VResult<T> = Result<T, String>;

/// Debug log ke file agar tidak tertelan journald suppression.
pub fn dbg(msg: &str) {
    use std::io::Write;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/root/sticker-debug.log")
    {
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}

#[derive(Clone, Copy, Debug)]
pub struct VideoInfo {
    pub seconds: u32,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
}

#[derive(Debug)]
pub struct VideoSticker {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub seconds: u32,
}

#[derive(Debug)]
pub struct SoundAudio {
    pub bytes: Vec<u8>,
    pub seconds: u32,
}

fn target_dimensions(width: u32, height: u32) -> (u32, u32, bool) {
    let (w, h) = (width.max(1), height.max(1));
    let ratio = w as f64 / h as f64;
    if (ASPECT_MIN..=ASPECT_MAX).contains(&ratio) {
        if w >= h {
            let nh = ((512.0 * h as f64 / w as f64).round() as u32).clamp(1, 512);
            (512, nh, true)
        } else {
            let nw = ((512.0 * w as f64 / h as f64).round() as u32).clamp(1, 512);
            (nw, 512, true)
        }
    } else {
        (512, 512, false)
    }
}

/// Baca durasi/dimensi dari kontainer MP4 tanpa subprocess.
pub fn inspect(video_bytes: &[u8]) -> VResult<VideoInfo> {
    let mut reader = Mp4Reader::read_header(Cursor::new(video_bytes), video_bytes.len() as u64)
        .map_err(|e| format!("gagal membaca MP4: {e}"))?;
    let duration = reader.duration().as_secs_f64();
    let mut width = 512u32;
    let mut height = 512u32;
    let mut has_audio = false;
    for track in reader.tracks().values() {
        match track.track_type() {
            Ok(TrackType::Video) => {
                width = track.width().max(1) as u32;
                height = track.height().max(1) as u32;
                if track.video_profile().is_err() {
                    return Err("codec video bukan H.264/AVC (tidak didukung)".to_string());
                }
            }
            Ok(TrackType::Audio) => has_audio = true,
            _ => {}
        }
    }
    let seconds = if duration.is_finite() && duration > 0.2 {
        duration.max(0.5).round().min(60.0) as u32
    } else {
        4
    };
    Ok(VideoInfo {
        seconds,
        width,
        height,
        has_audio,
    })
}

fn annex_b_start(nal: &[u8], out: &mut Vec<u8>) {
    if nal.is_empty() {
        return;
    }
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(nal);
}

/// AVCC (4-byte length prefix) di MP4 -> Annex B yang dipakai openh264.
fn avcc_to_annex_b(sample: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sample.len() + 16);
    let mut pos = 0usize;
    while pos + 4 <= sample.len() {
        let n = u32::from_be_bytes([sample[pos], sample[pos + 1], sample[pos + 2], sample[pos + 3]])
            as usize;
        if n == 0 || pos + 4 + n > sample.len() {
            break;
        }
        annex_b_start(&sample[pos + 4..pos + 4 + n], &mut out);
        pos += 4 + n;
    }
    out
}

fn frame_image(yuv: &DecodedYUV<'_>, tw: u32, th: u32, keep_aspect: bool) -> VResult<RgbaImage> {
    let mut rgba = vec![0u8; yuv.rgba8_len()];
    yuv.write_rgba8(&mut rgba);
    let (sw, sh) = yuv.dimensions();
    let src = RgbaImage::from_raw(sw as u32, sh as u32, rgba)
        .ok_or_else(|| "ukuran frame decode tidak valid".to_string())?;
    if keep_aspect {
        Ok(resize(&src, tw, th, FilterType::Triangle))
    } else {
        let scale = (tw as f64 / sw as f64).max(th as f64 / sh as f64);
        let nw = ((sw as f64 * scale).round() as u32).max(tw);
        let nh = ((sh as f64 * scale).round() as u32).max(th);
        let cover = resize(&src, nw, nh, FilterType::Triangle);
        let x = (nw - tw) / 2;
        let y = (nh - th) / 2;
        Ok(crop_imm(&cover, x, y, tw, th).to_image())
    }
}

/// Decode H.264 dan encode animated WebP dengan retry kualitas untuk batas 1 MB.
///
/// Mengikuti contoh resmi crate `openh264` (examples/mp4): satu `decode()` per
/// access-unit utuh, SPS/PPS dari avcC disisipkan sebelum keyframe, dan
/// decoder memakai `Flush::NoFlush`.
pub fn convert(video_bytes: &[u8], info: VideoInfo) -> VResult<VideoSticker> {
    let (tw, th, keep_aspect) = target_dimensions(info.width, info.height);
    let seconds = info.seconds.clamp(1, 10);
    let limit_frames = (seconds * TARGET_FPS) as usize;

    let mut reader = Mp4Reader::read_header(Cursor::new(video_bytes), video_bytes.len() as u64)
        .map_err(|e| format!("gagal membaca MP4: {e}"))?;
    let (track_id, sample_count, length_size, sps_list, pps_list) = {
        let track = reader
            .tracks()
            .values()
            .find(|t| matches!(t.track_type(), Ok(TrackType::Video)))
            .ok_or_else(|| "track video tidak ditemukan".to_string())?;
        let avcc = track
            .trak
            .mdia
            .minf
            .stbl
            .stsd
            .avc1
            .as_ref()
            .map(|a| &a.avcc);
        let length_size = avcc.map(|c| c.length_size_minus_one as usize + 1).unwrap_or(4);
        let mut sps_list: Vec<Vec<u8>> = avcc
            .map(|c| c.sequence_parameter_sets.iter().map(|n| n.bytes.clone()).collect())
            .unwrap_or_default();
        let mut pps_list: Vec<Vec<u8>> = avcc
            .map(|c| c.picture_parameter_sets.iter().map(|n| n.bytes.clone()).collect())
            .unwrap_or_default();
        if sps_list.is_empty() {
            if let Ok(sps) = track.sequence_parameter_set() {
                sps_list.push(sps.to_vec());
            }
        }
        if pps_list.is_empty() {
            if let Ok(pps) = track.picture_parameter_set() {
                pps_list.push(pps.to_vec());
            }
        }
        let count = reader.sample_count(track.track_id());
        (track.track_id(), count, length_size, sps_list, pps_list)
    };
    let sample_count = sample_count.map_err(|e| format!("gagal menghitung sample: {e}"))?;

    // Estimasi fps sumber dari durasi track (bukan durasi pesan WA yang bisa meleset).
    let track_secs = reader
        .tracks()
        .get(&track_id)
        .map(|t| t.duration().as_secs_f64())
        .filter(|s| *s > 0.2)
        .unwrap_or(seconds as f64);
    let src_fps = sample_count as f64 / track_secs.max(0.2);
    let mut step = (src_fps / TARGET_FPS as f64).round().max(1.0) as usize;
    if !src_fps.is_finite() || src_fps < 1.0 || src_fps > 240.0 {
        step = 1;
    }
    dbg(&format!(
        "convert track={track_id} samples={sample_count} track_secs={track_secs:.2} src_fps={src_fps:.1} step={step} len_size={length_size} sps={} pps={}",
        sps_list.len(),
        pps_list.len()
    ));

    let dec_config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
    let mut decoder = Decoder::with_api_config(OpenH264API::from_source(), dec_config)
        .map_err(|e| format!("gagal init decoder H.264: {e}"))?;

    let mut frames: Vec<(RgbaImage, i32)> = Vec::with_capacity(limit_frames);
    let mut decoded_idx = 0usize;
    let mut decode_errs = 0usize;
    let mut au_buf: Vec<u8> = Vec::new();

    let mut push_yuv = |yuv: &DecodedYUV<'_>, frames: &mut Vec<(RgbaImage, i32)>| -> VResult<()> {
        if decoded_idx % step != 0 {
            decoded_idx += 1;
            return Ok(());
        }
        if frames.len() >= limit_frames {
            decoded_idx += 1;
            return Ok(());
        }
        let img = frame_image(yuv, tw, th, keep_aspect)?;
        let ts = (frames.len() as i32 * 1000) / TARGET_FPS as i32;
        frames.push((img, ts));
        decoded_idx += 1;
        Ok(())
    };

    for id in 1..=sample_count {
        let sample = reader
            .read_sample(track_id, id)
            .map_err(|e| format!("gagal membaca sample {id}: {e}"))?
            .ok_or_else(|| format!("sample {id} kosong"))?;

        au_buf.clear();
        if sample.is_sync {
            for sps in &sps_list {
                annex_b_start(sps, &mut au_buf);
            }
            for pps in &pps_list {
                annex_b_start(pps, &mut au_buf);
            }
        }
        let data: &[u8] = &sample.bytes[..];
        let mut pos = 0usize;
        while pos + length_size <= data.len() {
            let mut nal_len = 0usize;
            for i in 0..length_size {
                nal_len = (nal_len << 8) | data[pos + i] as usize;
            }
            if nal_len == 0 || pos + length_size + nal_len > data.len() {
                break;
            }
            annex_b_start(&data[pos + length_size..pos + length_size + nal_len], &mut au_buf);
            pos += length_size + nal_len;
        }
        if au_buf.is_empty() {
            continue;
        }

        match decoder.decode(&au_buf) {
            Ok(Some(yuv)) => push_yuv(&yuv, &mut frames)?,
            Ok(None) => {}
            Err(e) => {
                decode_errs += 1;
                if decode_errs == 1 {
                    dbg(&format!("first decode error sample {id}: {e}"));
                }
            }
        }
        if frames.len() >= limit_frames {
            break;
        }
    }

    if frames.len() < limit_frames {
        match decoder.flush_remaining() {
            Ok(remaining) => {
                for yuv in &remaining {
                    if frames.len() >= limit_frames {
                        break;
                    }
                    push_yuv(yuv, &mut frames)?;
                }
            }
            Err(e) => dbg(&format!("flush error: {e}")),
        }
    }

    dbg(&format!(
        "decoded frames={} decoded_idx={decoded_idx} decode_errs={decode_errs}",
        frames.len()
    ));
    if frames.is_empty() {
        return Err("tidak ada frame video yang berhasil di-decode".to_string());
    }

    for quality in [45.0f32, 55.0, 62.0, 68.0] {
        let mut config = WebPConfig::new().map_err(|_| "gagal init WebPConfig".to_string())?;
        config.quality = quality;
        config.method = 4;
        let mut encoder = AnimEncoder::new(tw, th, &config);
        encoder.set_loop_count(0);
        for (img, ts) in &frames {
            encoder.add_frame(AnimFrame::from_rgba(img.as_raw(), tw, th, *ts));
        }
        let encoded = encoder.try_encode().map_err(|e| format!("encode WebP gagal: {e:?}"))?;
        let bytes = encoded.to_vec();
        dbg(&format!("webp quality={quality} bytes={}", bytes.len()));
        if bytes.len() <= MAX_WEBP_BYTES {
            return Ok(VideoSticker {
                bytes,
                width: tw,
                height: th,
                seconds,
            });
        }
    }
    Err("ukuran stiker video melebihi batas 1 MB WhatsApp".to_string())
}

fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if src_rate == dst_rate || input.is_empty() {
        return input.to_vec();
    }
    let ratio = src_rate as f64 / dst_rate as f64;
    let out_len = ((input.len() as f64) / ratio).round() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let lo = pos.floor() as usize;
        let hi = (lo + 1).min(input.len() - 1);
        let frac = pos - lo as f64;
        out.push(input[lo] * (1.0 - frac) as f32 + input[hi] * frac as f32);
    }
    out
}

fn opus_head() -> Vec<u8> {
    let mut p = Vec::with_capacity(19);
    p.extend_from_slice(b"OpusHead");
    p.push(1); // version
    p.push(1); // mono
    p.extend_from_slice(&0u16.to_le_bytes()); // pre-skip
    p.extend_from_slice(&OPUS_RATE.to_le_bytes());
    p.extend_from_slice(&0i16.to_le_bytes()); // gain
    p.push(0); // mapping family
    p
}

fn opus_tags() -> Vec<u8> {
    let vendor = b"wa-bot";
    let mut p = Vec::with_capacity(12 + vendor.len());
    p.extend_from_slice(b"OpusTags");
    p.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    p.extend_from_slice(vendor);
    p.extend_from_slice(&0u32.to_le_bytes());
    p
}

/// Decode AAC dengan symphonia, encode Opus, lalu mux OGG dengan crate `ogg`.
pub fn audio(video_bytes: &[u8], max_seconds: u32) -> VResult<SoundAudio> {
    dbg(&format!("audio start bytes={} max={max_seconds}s", video_bytes.len()));
    let source = Box::new(ReadOnlySource::new(Cursor::new(video_bytes))) as Box<dyn MediaSource>;
    let mss = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    hint.with_extension("mp4");
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| format!("gagal probe audio: {e}"))?;
    dbg("audio probed");

    // Pilih track audio AAC; fallback ke track audio pertama yang valid.
    let audio_track = format
        .tracks()
        .iter()
        .find(|t| {
            t.codec_params
                .as_ref()
                .and_then(|c| c.audio())
                .map(|a| a.codec == CODEC_ID_AAC)
                .unwrap_or(false)
        })
        .or_else(|| {
            format
                .tracks()
                .iter()
                .find(|t| t.codec_params.as_ref().map(|c| c.is_audio()).unwrap_or(false))
        })
        .ok_or_else(|| "track audio tidak ditemukan".to_string())?;
    let track_id = audio_track.id;
    let audio_params = audio_track
        .codec_params
        .as_ref()
        .and_then(|c| c.audio())
        .ok_or_else(|| "parameter audio tidak valid".to_string())?
        .clone();
    let src_rate = audio_params.sample_rate.unwrap_or(44_100);
    dbg(&format!("audio track={track_id} rate={src_rate}"));

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
        .map_err(|e| format!("gagal init decoder AAC: {e}"))?;
    dbg("audio decoder ready");

    let mut mono = Vec::<f32>::new();
    let limit = (max_seconds.max(1) as usize) * OPUS_RATE as usize;
    let mut iters = 0usize;
    loop {
        iters += 1;
        if iters > 200_000 {
            dbg(&format!("audio packet cap reached iters={iters} samples={}", mono.len()));
            break;
        }
        if iters % 5000 == 0 {
            dbg(&format!("audio packets loop iters={iters} samples={}", mono.len()));
        }
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => {
                dbg(&format!("audio next_packet None iters={iters}"));
                break;
            }
            Err(e) => {
                let msg = e.to_string().to_lowercase();
                if msg.contains("end of stream") || msg.contains("unexpected eof") {
                    dbg(&format!("audio packet loop end err={e} iters={iters}"));
                    break;
                }
                dbg(&format!("audio packet err={e} iters={iters}"));
                return Err(format!("gagal membaca packet audio: {e}"));
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(symphonia::core::errors::Error::DecodeError(e)) => {
                dbg(&format!("AAC decode warning packet: {e}"));
                continue;
            }
            Err(e) => return Err(format!("decode AAC gagal: {e}")),
        };
        let mut planes: Vec<Vec<f32>> = Vec::new();
        decoded.copy_to_vecs_planar::<f32>(&mut planes);
        if planes.is_empty() {
            continue;
        }
        let frames = decoded.frames();
        for i in 0..frames {
            let mut sum = 0.0f32;
            for plane in &planes {
                sum += plane.get(i).copied().unwrap_or(0.0);
            }
            mono.push(sum / planes.len() as f32);
            if mono.len() >= limit {
                break;
            }
        }
        if mono.len() >= limit {
            break;
        }
    }

    eprintln!("[StickerVideo] audio packets decoded samples={} rate={src_rate}", mono.len());
    dbg(&format!("audio track={track_id} samples={} rate={src_rate}", mono.len()));
    if mono.is_empty() {
        return Err("audio tidak mengandung sample".to_string());
    }
    mono.truncate(limit);
    let pcm = resample_linear(&mono, src_rate, OPUS_RATE);
    let seconds = ((pcm.len() as u32) / OPUS_RATE).clamp(1, max_seconds.max(1));

    let mut encoder =
        OpusEncoder::new(OPUS_RATE, Channels::Mono, Application::Audio).map_err(|e| format!("gagal init Opus: {e}"))?;
    let mut packets: Vec<Vec<u8>> = Vec::new();
    for chunk in pcm.chunks(FRAME_SAMPLES) {
        let mut frame = [0f32; FRAME_SAMPLES];
        frame[..chunk.len()].copy_from_slice(chunk);
        let packet = encoder
            .encode_vec_float(&frame, 4000)
            .map_err(|e| format!("encode Opus gagal: {e}"))?;
        packets.push(packet);
    }
    if packets.is_empty() {
        return Err("tidak ada packet Opus".to_string());
    }

    let mut out = Vec::new();
    {
        let mut writer = PacketWriter::new(&mut out);
        let serial = 0x5741_424f_u32;
        writer
            .write_packet(opus_head(), serial, PacketWriteEndInfo::EndPage, 0)
            .map_err(|e| format!("gagal menulis OpusHead: {e}"))?;
        writer
            .write_packet(opus_tags(), serial, PacketWriteEndInfo::EndPage, 0)
            .map_err(|e| format!("gagal menulis OpusTags: {e}"))?;
        let pkt_count = packets.len();
        let mut granule = 0u64;
        let last = pkt_count - 1;
        for (i, packet) in packets.into_iter().enumerate() {
            granule += FRAME_SAMPLES as u64;
            let info = if i == last {
                PacketWriteEndInfo::EndStream
            } else {
                PacketWriteEndInfo::NormalPacket
            };
            writer
                .write_packet(packet, serial, info, granule)
                .map_err(|e| format!("gagal menulis packet Opus: {e}"))?;
        }
    }
    dbg(&format!("audio ogg bytes={}", out.len()));
    if out.len() > MAX_WEBP_BYTES {
        return Err("ukuran audio stiker melebihi batas 1 MB".to_string());
    }
    Ok(SoundAudio {
        bytes: out,
        seconds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_targets() {
        assert_eq!(target_dimensions(512, 512), (512, 512, true));
        assert_eq!(target_dimensions(900, 800), (512, 455, true));
        assert_eq!(target_dimensions(600, 800), (384, 512, true));
        assert_eq!(target_dimensions(1280, 720), (512, 512, false));
        assert_eq!(target_dimensions(720, 1280), (512, 512, false));
    }

    #[test]
    fn avcc_conversion() {
        let nal = [0x65, 0x88, 0x84];
        let mut sample = Vec::new();
        sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        sample.extend_from_slice(&nal);
        assert_eq!(avcc_to_annex_b(&sample), vec![0, 0, 0, 1, 0x65, 0x88, 0x84]);
    }

    #[test]
    fn opus_headers_are_well_formed() {
        let head = opus_head();
        assert_eq!(&head[..8], b"OpusHead");
        assert_eq!(head[9], 1);
        assert_eq!(&head[12..16], &OPUS_RATE.to_le_bytes());
        let tags = opus_tags();
        assert_eq!(&tags[..8], b"OpusTags");
    }

    #[test]
    fn resamples_to_target_rate() {
        let input = vec![0.0f32, 1.0];
        let out = resample_linear(&input, 24_000, 48_000);
        assert_eq!(out.len(), 4);
    }
}
