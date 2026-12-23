//! Video-sticker pipeline tanpa ffmpeg/ffprobe.
//!
//! mp4 (demux) -> openh264 (decode) -> image (resize) -> webp (anim)
//! fdk-aac (AAC termasuk HE-AAC) -> opus -> ogg (sound sticker)

use std::io::Cursor;

use mp4::{Mp4Reader, TrackType};
use fdk_aac::dec::{Decoder as FdkDecoder, DecoderError, Transport};
use ogg::writing::{PacketWriteEndInfo, PacketWriter};
use openh264::decoder::{DecodedYUV, Decoder, DecoderConfig, Flush};
use openh264::OpenH264API;
use openh264::formats::YUVSource;
use opus::{Application, Channels, Encoder as OpusEncoder};

use webp::{AnimEncoder, AnimFrame, WebPConfig};

const MAX_WEBP_BYTES: usize = 1024 * 1024;
const ASPECT_MIN: f64 = 0.75;
const ASPECT_MAX: f64 = 1.35;
const MAX_ANIM_FRAMES: usize = 48;
const OPUS_RATE: u32 = 48_000;
const FRAME_SAMPLES: usize = 960;
const MAX_DEBUG_LOG_BYTES: u64 = 256 * 1024;

pub type VResult<T> = Result<T, String>;

fn debug_log_enabled() -> bool {
    std::env::var("WA_STICKER_DEBUG")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Debug log ke file hanya saat WA_STICKER_DEBUG=1 (dibatasi 256 KB).
pub fn dbg(msg: &str) {
    if !debug_log_enabled() {
        return;
    }
    use std::io::Write;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = crate::cli::data_file("sticker-debug.log");
    let truncate = std::fs::metadata(&path)
        .map(|m| m.len() >= MAX_DEBUG_LOG_BYTES)
        .unwrap_or(false);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!truncate)
        .truncate(truncate)
        .open(path)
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

fn target_dimensions_max(width: u32, height: u32, max_dim: u32) -> (u32, u32, bool) {
    let (w, h) = (width.max(1), height.max(1));
    let max_f = max_dim as f64;
    let ratio = w as f64 / h as f64;
    if (ASPECT_MIN..=ASPECT_MAX).contains(&ratio) {
        if w >= h {
            let nh = ((max_f * h as f64 / w as f64).round() as u32).clamp(1, max_dim);
            (max_dim, nh, true)
        } else {
            let nw = ((max_f * w as f64 / h as f64).round() as u32).clamp(1, max_dim);
            (nw, max_dim, true)
        }
    } else {
        (max_dim, max_dim, false)
    }
}

#[cfg(test)]
fn target_dimensions(width: u32, height: u32) -> (u32, u32, bool) {
    target_dimensions_max(width, height, 512)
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

#[cfg(test)]
fn annex_b_start_vec(nal: &[u8], out: &mut Vec<u8>) {
    annex_b_start(nal, out);
}

fn annex_b_start(nal: &[u8], out: &mut Vec<u8>) {
    if nal.is_empty() {
        return;
    }
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(nal);
}

/// AVCC (4-byte length prefix) di MP4 -> Annex B yang dipakai openh264.
#[cfg(test)]
fn avcc_to_annex_b(sample: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sample.len() + 16);
    let mut pos = 0usize;
    while pos + 4 <= sample.len() {
        let n = u32::from_be_bytes([sample[pos], sample[pos + 1], sample[pos + 2], sample[pos + 3]])
            as usize;
        if n == 0 || pos + 4 + n > sample.len() {
            break;
        }
        annex_b_start_vec(&sample[pos + 4..pos + 4 + n], &mut out);
        pos += 4 + n;
    }
    out
}

fn effective_fps_and_limit(seconds: u32) -> (u32, usize) {
    let secs = seconds.clamp(1, 10);
    let fps = if secs <= 5 {
        8
    } else if secs <= 7 {
        6
    } else {
        5
    };
    let limit = ((secs * fps) as usize).clamp(1, MAX_ANIM_FRAMES);
    (fps, limit)
}

#[allow(clippy::too_many_arguments)]
fn yuv420_to_target_rgba(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    sw: usize,
    sh: usize,
    ys: usize,
    us: usize,
    vs: usize,
    tw: u32,
    th: u32,
    keep_aspect: bool,
) -> VResult<Vec<u8>> {
    if sw == 0 || sh == 0 || tw == 0 || th == 0 {
        return Err("dimensi frame tidak valid".to_string());
    }
    let cw = (sw + 1) / 2;
    let ch = (sh + 1) / 2;
    let min_y_len = (sh - 1).saturating_mul(ys).saturating_add(sw);
    let min_u_len = (ch - 1).saturating_mul(us).saturating_add(cw);
    let min_v_len = (ch - 1).saturating_mul(vs).saturating_add(cw);
    if y_plane.len() < min_y_len || u_plane.len() < min_u_len || v_plane.len() < min_v_len {
        return Err("ukuran buffer plane YUV tidak sesuai dimensi".to_string());
    }

    let tw_u = tw as usize;
    let th_u = th as usize;
    let (crop_x0, crop_y0, crop_w, crop_h) = if keep_aspect {
        (0usize, 0usize, sw, sh)
    } else if sw * th_u > tw_u * sh {
        let cw_src = ((sh * tw_u) / th_u).clamp(1, sw);
        ((sw - cw_src) / 2, 0, cw_src, sh)
    } else {
        let ch_src = ((sw * th_u) / tw_u).clamp(1, sh);
        (0, (sh - ch_src) / 2, sw, ch_src)
    };

    // Precompute koordinat X sekali per frame agar inner loop bebas pembagian.
    let mut x_map: Vec<(usize, usize, u32, usize)> = Vec::with_capacity(tw_u);
    let crop_x0_fp = (crop_x0 as u64) << 16;
    let crop_w_fp = (crop_w as u64) << 16;
    for dx in 0..tw_u {
        let sx_fp = crop_x0_fp + (dx as u64 * crop_w_fp) / (tw_u as u64);
        let sx0 = ((sx_fp >> 16) as usize).min(sw - 1);
        let sx1 = (sx0 + 1).min(sw - 1);
        let fx = ((sx_fp >> 8) & 0xFF) as u32;
        let cx = (sx0 >> 1).min(cw - 1);
        x_map.push((sx0, sx1, fx, cx));
    }

    let mut out = vec![0u8; tw_u * th_u * 4];
    let crop_y0_fp = (crop_y0 as u64) << 16;
    let crop_h_fp = (crop_h as u64) << 16;

    for dy in 0..th_u {
        let sy_fp = crop_y0_fp + (dy as u64 * crop_h_fp) / (th_u as u64);
        let sy0 = ((sy_fp >> 16) as usize).min(sh - 1);
        let sy1 = (sy0 + 1).min(sh - 1);
        let fy = ((sy_fp >> 8) & 0xFF) as u32;
        let iy = 256 - fy;

        let y_row0 = &y_plane[sy0 * ys..sy0 * ys + sw];
        let y_row1 = &y_plane[sy1 * ys..sy1 * ys + sw];
        let cy = (sy0 >> 1).min(ch - 1);
        let u_row = &u_plane[cy * us..cy * us + cw];
        let v_row = &v_plane[cy * vs..cy * vs + cw];
        let dst_row = &mut out[dy * tw_u * 4..(dy + 1) * tw_u * 4];

        for (dx, &(sx0, sx1, fx, cx)) in x_map.iter().enumerate() {
            let ix = 256 - fx;
            let y00 = y_row0[sx0] as u32;
            let y10 = y_row0[sx1] as u32;
            let y01 = y_row1[sx0] as u32;
            let y11 = y_row1[sx1] as u32;
            let y_interp =
                (y00 * ix * iy + y10 * fx * iy + y01 * ix * fy + y11 * fx * fy + 32_768) >> 16;

            let c = (y_interp as i32) - 16;
            let d = (u_row[cx] as i32) - 128;
            let e = (v_row[cx] as i32) - 128;

            let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;

            let off = dx * 4;
            dst_row[off] = r;
            dst_row[off + 1] = g;
            dst_row[off + 2] = b;
            dst_row[off + 3] = 255;
        }
    }

    Ok(out)
}

fn frame_rgba(yuv: &DecodedYUV<'_>, tw: u32, th: u32, keep_aspect: bool) -> VResult<Vec<u8>> {
    let (sw, sh) = yuv.dimensions();
    let (ys, us, vs) = yuv.strides();
    yuv420_to_target_rgba(
        yuv.y(),
        yuv.u(),
        yuv.v(),
        sw,
        sh,
        ys,
        us,
        vs,
        tw,
        th,
        keep_aspect,
    )
}

/// Decode H.264 dan encode animated WebP dengan retry kualitas untuk batas 1 MB.
///
/// Mengikuti contoh resmi crate `openh264` (examples/mp4): satu `decode()` per
/// access-unit utuh, SPS/PPS dari avcC disisipkan sebelum keyframe, dan
/// decoder memakai `Flush::NoFlush`.
pub fn convert(video_bytes: &[u8], info: VideoInfo) -> VResult<VideoSticker> {
    let seconds = info.seconds.clamp(1, 10);
    let max_dim = if seconds <= 5 { 512 } else { 416 };
    let (tw, th, keep_aspect) = target_dimensions_max(info.width, info.height, max_dim);
    let (target_fps, limit_frames) = effective_fps_and_limit(seconds);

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
    let mut step = (src_fps / target_fps as f64).round().max(1.0) as usize;
    if !src_fps.is_finite() || src_fps < 1.0 || src_fps > 240.0 {
        step = 1;
    }
    dbg(&format!(
        "convert track={track_id} samples={sample_count} track_secs={track_secs:.2} src_fps={src_fps:.1} target_fps={target_fps} step={step} len_size={length_size}"
    ));

    let dec_config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
    let mut decoder = Decoder::with_api_config(OpenH264API::from_source(), dec_config)
        .map_err(|e| format!("gagal init decoder H.264: {e}"))?;

    let mut frames: Vec<(Vec<u8>, i32)> = Vec::with_capacity(limit_frames);
    let mut decoded_idx = 0usize;
    let mut decode_errs = 0usize;
    let mut au_buf: Vec<u8> = Vec::new();

    let mut push_yuv = |yuv: &DecodedYUV<'_>, frames: &mut Vec<(Vec<u8>, i32)>| -> VResult<()> {
        if decoded_idx % step != 0 {
            decoded_idx += 1;
            return Ok(());
        }
        if frames.len() >= limit_frames {
            decoded_idx += 1;
            return Ok(());
        }
        let rgba = frame_rgba(yuv, tw, th, keep_aspect)?;
        let ts = (frames.len() as i32 * 1000) / target_fps as i32;
        frames.push((rgba, ts));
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

    drop(decoder);
    drop(reader);
    drop(au_buf);
    drop(sps_list);
    drop(pps_list);

    dbg(&format!(
        "decoded frames={} decoded_idx={decoded_idx} decode_errs={decode_errs}",
        frames.len()
    ));
    if frames.is_empty() {
        return Err("tidak ada frame video yang berhasil di-decode".to_string());
    }

    // Turunkan kualitas jika melebihi 1 MB, mulai dari method cepat (1) agar hemat CPU.
    for (quality, method) in [(52.0f32, 1i32), (36.0, 1), (24.0, 2)] {
        let mut config = WebPConfig::new().map_err(|_| "gagal init WebPConfig".to_string())?;
        config.quality = quality;
        config.method = method;
        config.pass = 1;
        config.preprocessing = 0;
        let mut encoder = AnimEncoder::new(tw, th, &config);
        encoder.set_loop_count(0);
        for (rgba, ts) in &frames {
            encoder.add_frame(AnimFrame::from_rgba(rgba, tw, th, *ts));
        }
        let encoded = encoder.try_encode().map_err(|e| format!("encode WebP gagal: {e:?}"))?;
        let bytes = encoded.to_vec();
        dbg(&format!("webp quality={quality} method={method} bytes={}", bytes.len()));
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

/// Decode AAC (termasuk HE-AAC) dengan FDK AAC, encode Opus, lalu mux OGG.
///
/// Sample diambil langsung dari track audio MP4; ASC di-rebuild dari
/// field esds (profile/freq_index/chan_conf) karena crate `mp4` tidak
/// menyimpan byte ASC mentah.
pub fn audio(video_bytes: &[u8], max_seconds: u32) -> VResult<SoundAudio> {
    dbg(&format!("audio start bytes={} max={max_seconds}s", video_bytes.len()));
    let mut reader = Mp4Reader::read_header(Cursor::new(video_bytes), video_bytes.len() as u64)
        .map_err(|e| format!("gagal membaca MP4 (audio): {e}"))?;

    let (track_id, asc_candidates, sample_count) = {
        let track = reader
            .tracks()
            .values()
            .find(|t| matches!(t.track_type(), Ok(TrackType::Audio)))
            .ok_or_else(|| "track audio tidak ditemukan".to_string())?;
        let tid = track.track_id();
        let mp4a = track
            .trak
            .mdia
            .minf
            .stbl
            .stsd
            .mp4a
            .as_ref()
            .ok_or_else(|| "konfigurasi mp4a tidak ditemukan".to_string())?;
        let dec = &mp4a
            .esds
            .as_ref()
            .ok_or_else(|| "esds tidak ditemukan".to_string())?
            .es_desc
            .dec_config
            .dec_specific;
        if dec.profile >= 32 {
            return Err(format!("profile AAC tidak didukung: {}", dec.profile));
        }
        // Kandidat ASC: as-is, varian output-rate untuk HE (freq 44100),
        // dan varian inti LC. FDK menolak sebagian kombinasi; coba bergantian.
        let mk_asc = |profile: u8, freq_index: u8, chan: u8| -> Vec<u8> {
            vec![
                (profile << 3) | (freq_index >> 1),
                ((freq_index & 1) << 7) | (chan << 3),
            ]
        };
        let mut candidates: Vec<Vec<u8>> = vec![mk_asc(dec.profile, dec.freq_index, dec.chan_conf)];
        if dec.profile == 5 {
            // HE implicit: freq_index sebaiknya output rate (44100 -> 4).
            candidates.push(mk_asc(5, 4, dec.chan_conf));
            // Inti LC pada core rate apa adanya.
            candidates.push(mk_asc(2, dec.freq_index, dec.chan_conf));
        }
        candidates.dedup();
        dbg(&format!(
            "audio track={tid} profile={} freq_index={} chan={} samplerate={} candidates={candidates:02x?}",
            dec.profile,
            dec.freq_index,
            dec.chan_conf,
            mp4a.samplerate.value()
        ));
        let count = reader
            .sample_count(tid)
            .map_err(|e| format!("gagal menghitung sample audio: {e}"))?;
        (tid, candidates, count)
    };

    let mut decoder = FdkDecoder::new(Transport::Raw);
    let _ = decoder.set_max_output_channels(2);
    let mut configured = false;
    for asc in &asc_candidates {
        match decoder.config_raw(asc) {
            Ok(()) => {
                dbg(&format!("audio fdk config ok asc={asc:02x?}"));
                configured = true;
                break;
            }
            Err(e) => {
                dbg(&format!("audio fdk config gagal asc={asc:02x?}: {e}"));
                decoder = FdkDecoder::new(Transport::Raw);
                let _ = decoder.set_max_output_channels(2);
            }
        }
    }
    if !configured {
        return Err("FDK config gagal untuk semua kandidat ASC".to_string());
    }
    dbg("audio fdk ready");

    let limit = (max_seconds.max(1) as usize) * 96_000;
    let init_cap = ((sample_count as usize).saturating_mul(1024))
        .min((max_seconds.max(1) as usize) * 48_000);
    let mut mono = Vec::<f32>::with_capacity(init_cap);
    let mut out_rate: u32 = 44_100;
    let mut pcm = vec![0i16; 16_384];
    'outer: for id in 1..=sample_count {
        let sample = reader
            .read_sample(track_id, id)
            .map_err(|e| format!("gagal membaca sample audio {id}: {e}"))?
            .ok_or_else(|| format!("sample audio {id} kosong"))?;
        if let Err(e) = decoder.fill(&sample.bytes[..]) {
            dbg(&format!("audio fill error sample {id}: {e}"));
            break;
        }
        loop {
            match decoder.decode_frame(&mut pcm) {
                Ok(()) => {
                    let info = decoder.stream_info();
                    if info.sampleRate > 0 {
                        out_rate = info.sampleRate as u32;
                    }
                    let frames = info.frameSize as usize;
                    if frames == 0 {
                        break;
                    }
                    let ch = (info.numChannels as usize).max(1);
                    let take = (frames * ch).min(pcm.len());
                    for f in 0..frames {
                        if f * ch >= take {
                            break;
                        }
                        let mut sum = 0f32;
                        for c in 0..ch {
                            sum += pcm[f * ch + c] as f32 / 32_768.0;
                        }
                        mono.push(sum / ch as f32);
                    }
                    if mono.len() >= (max_seconds.max(1) as usize) * out_rate as usize {
                        break 'outer;
                    }
                    if mono.len() >= limit {
                        break 'outer;
                    }
                }
                Err(e) if e == DecoderError::NOT_ENOUGH_BITS => break,
                Err(e) => {
                    dbg(&format!("audio decode_frame error sample {id}: {e}"));
                    break;
                }
            }
        }
    }

    drop(decoder);
    drop(reader);
    drop(pcm);

    dbg(&format!("audio decoded samples={} rate={out_rate}", mono.len()));
    if mono.is_empty() {
        return Err("audio tidak mengandung sample".to_string());
    }
    let pcm48 = resample_linear(&mono, out_rate, OPUS_RATE);
    drop(mono);
    let seconds = ((pcm48.len() as u32) / OPUS_RATE).clamp(1, max_seconds.max(1));

    let mut encoder =
        OpusEncoder::new(OPUS_RATE, Channels::Mono, Application::Audio).map_err(|e| format!("gagal init Opus: {e}"))?;
    let _ = encoder.set_complexity(4);
    let mut packets: Vec<Vec<u8>> = Vec::with_capacity(pcm48.len() / FRAME_SAMPLES + 1);
    for chunk in pcm48.chunks(FRAME_SAMPLES) {
        let mut frame = [0f32; FRAME_SAMPLES];
        frame[..chunk.len()].copy_from_slice(chunk);
        let packet = encoder
            .encode_vec_float(&frame, 4000)
            .map_err(|e| format!("encode Opus gagal: {e}"))?;
        packets.push(packet);
    }
    drop(pcm48);
    drop(encoder);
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
        let mut granule = 0u64;
        let last = packets.len() - 1;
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

    #[test]
    fn yuv_direct_crop_and_scale_matches_target_size() {
        let sw = 16usize;
        let sh = 8usize;
        let y = vec![235u8; sw * sh];
        let u = vec![128u8; (sw / 2) * (sh / 2)];
        let v = vec![128u8; (sw / 2) * (sh / 2)];
        let rgba = yuv420_to_target_rgba(&y, &u, &v, sw, sh, sw, sw / 2, sw / 2, 10, 10, false)
            .expect("valid yuv");
        assert_eq!(rgba.len(), 10 * 10 * 4);
        assert!(rgba[0] >= 250 && rgba[1] >= 250 && rgba[2] >= 250 && rgba[3] == 255);
    }

    #[test]
    fn adaptive_fps_caps_total_frames() {
        assert_eq!(effective_fps_and_limit(4), (8, 32));
        assert_eq!(effective_fps_and_limit(10), (5, 48));
    }
}
