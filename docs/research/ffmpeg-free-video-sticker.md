---
type: research
title: "Research: Remove OS ffmpeg from /s video sticker pipeline"
description: "Can Rust crates replace ffmpeg/ffprobe for MP4 -> animated WebP stickers in wa-bot?"
tags: [sticker, ffmpeg, dependencies, musl]
timestamp: 2026-12-06
status: Decided
owner: azziz1601
---

# Research: Remove OS ffmpeg from `/s` video sticker pipeline

**Status:** Decided
**Owner:** azziz1601
**Decision:** **Option A — full crate pipeline** (decided 2026-12-06). No ffmpeg/ffprobe for `/s` video stickers; audio is mandatory; binary size may grow if runtime performance stays good and processing is lighter than spawning ffmpeg.

## Context

- `/s` video stickers currently shell out to `ffprobe` to read duration/width/height (`src/commands/sticker.rs:291`) and to `ffmpeg` three times: animated WebP encode (`:406`), audio extraction (`:458`), and previously probe/encode were hard-coded to 4s (now up to 10s at `:349-428`).
- The resulting WebP is uploaded as `MediaType::Sticker` with `is_animated = true` (`src/commands/sticker.rs:531-559`).
- `image` is already a dependency with the `webp` feature (`Cargo.toml:15`), but `image::codecs::webp::WebPEncoder` is **static, lossless only** — it cannot produce animated WebP (`src/commands/sticker.rs:2,238`; docs: https://docs.rs/image/latest/image/codecs/webp/struct.WebPEncoder.html). So `image` alone is not enough.
- `mp4 = "0.14"` is already a dependency (`Cargo.toml:21`), but it only reads ISO-BMFF boxes/samples; it does **not** decode H.264 frames (docs: https://docs.rs/mp4/latest/mp4/).
- Runtime deployment is a single auto-updated musl binary: artifact path is one file (`.github/workflows/build.yml:93-97`), release ships one binary + `release.json` (`:99-119`), and the auto-updater swaps only `current_exe()` (`src/commands/autoupdate.rs:313-319`). Adding sidecar binaries would change this contract.
- No ADRs, `CONTEXT.md`, feature docs, or known-issues ledger exist in the repo at time of writing (`find docs` returned nothing). This note creates the first entry in `docs/research/`.

External crate facts gathered 2026-12-06:

- `webp` 0.3.1 provides `AnimEncoder` / `AnimFrame` / `try_encode` (https://docs.rs/webp/latest/webp/struct.AnimEncoder.html). It is a safe wrapper around `libwebp-sys`.
- `libwebp-sys` vendors libwebp source and statically links by default; `system-dylib` is opt-in (Cargo.toml source: https://docs.rs/crate/libwebp-sys/latest/source/Cargo.toml).
- `h264-decoder` 0.2.5 only exposes `sps`, `pps`, `errors`, `utils` modules — parameter-set parsing, not frame decode (https://docs.rs/h264-decoder/latest/h264_decoder/). The `h264` crate name is reserved/empty (https://docs.rs/h264/latest/h264/). There is no mature pure-Rust H.264 frame decoder today.
- `openh264` 0.9.10 provides H.264 decode to YUV and bundles Cisco OpenH264 source via `openh264-sys2` (`source` feature, default), compiled with `cc`; cross-compilation needs a correct `CXX`, `nasm` gives ~3x speedup (https://docs.rs/openh264/latest/openh264/).
- `symphonia` 0.6.1 is 100% pure Rust for container demux + AAC-LC decode with `isomp4`/`aac` features (https://docs.rs/symphonia/latest/symphonia/).
- `opus` 0.4.0 is a safe wrapper over libopus via `opusic-sys` (https://docs.rs/opus/latest/opus/); vendoring/build behaviour of `opusic-sys` still needs validation before claiming zero system deps for audio.

## Options

### Option A — Full crate pipeline (mp4 + openh264 + image + webp AnimEncoder, symphonia + opus for audio)

- **Approach:** Demux MP4 with `mp4`; feed H.264 NAL units to `openh264::decoder::Decoder`; convert YUV→RGBA and resize with `image`; encode frames with `webp::AnimEncoder`. Replace `ffprobe` with `mp4::Mp4Reader::duration()`/track dimensions. Replace the ffmpeg audio path with `symphonia` (AAC-LC, `isomp4`) + `opus`/OGG muxing.
- **Pros:** No `ffmpeg`/`ffprobe` binary or shared lib on the VPS. Stays a single static binary if all sys crates vendored. Uses `mp4` and `image` already present; `webp` gives real animated WebP with tunable quality/size. OpenH264 decode benchmarks are reasonable (docs.rs numbers: ~2.8 ms/frame at 1080p with nasm).
- **Cons:** There is no pure-Rust H.264 decoder, so "Rust crate" still means statically compiled C (OpenH264, libwebp, possibly libopus). Significant new code: NAL extraction, timestamp/fps scheduling, B-frame/SEI handling, YUV→RGB conversion, OGG page muxing, and size-retry loop. Must validate musl cross-build (`CXX`, `nasm`, bundled C sources) in GitHub Actions. HEVC/VP9 inputs would need additional crates or a fallback.
- **Fit with project:** `mp4` and `image` already fit; adding `cc`-based sys crates is a new build constraint for the musl workflow (`.github/workflows/build.yml:38-60` installs musl-tools + nightly). Auto-update contract stays unchanged (single binary).
- **Main tradeoff:** Runtime dependency on OS ffmpeg is removed, but implementation complexity and static C build surface grow sharply.

### Option B — Static ffmpeg bundled in the release artifact

- **Approach:** Keep the current ffmpeg-based code, but ship a musl-compatible static `ffmpeg`/`ffprobe` alongside the bot (downloaded or built in CI) and have the bot invoke the bundled path. Auto-updater gains sidecar handling.
- **Pros:** Minimal code change to sticker logic; preserves all codecs (H.264/HEVC/VP9/AAC) and current quality behaviour. Fastest path to "no ffmpeg installed on VPS".
- **Cons:** Still ffmpeg internally (licensing: LGPL/GPL depending on build flags; binary size + security updates). Breaks the single-file auto-update assumption (`.github/workflows/build.yml:93-97`, `src/commands/autoupdate.rs:313-319`) — must ship/upgrade companion files atomically. Static ffmpeg builds for musl are non-trivial.
- **Fit with project:** Matches current code style but expands release/deploy shape; auto-update logic becomes multi-file.
- **Main tradeoff:** Deployment portability improves with little code churn, but the heavy engine remains and the updater becomes more complex.

### Option C — Hybrid: crate-based WebP encode + probe, keep ffmpeg only for decode/audio

- **Approach:** Replace `ffprobe` with `mp4::Mp4Reader` and replace `ffmpeg -vcodec libwebp_anim` with `webp::AnimEncoder`; continue calling system `ffmpeg` for H.264 frame extraction and AAC/OGG.
- **Pros:** Removes one external process (`ffprobe`) and gives finer control over animated WebP size/quality using `webp::WebPConfig`, while avoiding OpenH264/Opus work. Smaller step than Option A.
- **Cons:** Does **not** satisfy "tidak bergantung pada ffmpeg di OS" — ffmpeg is still required. Two partially overlapping pipelines are harder to reason about than one.
- **Fit with project:** Low-risk incremental refactor; good as a spike before Option A, but fails the stated goal on its own.
- **Main tradeoff:** Better encoder control today, but the OS ffmpeg dependency remains.

## Recommendation

**Option A — full crate pipeline** — if the requirement is literally "no ffmpeg binary/shared lib on the VPS". It is the only option that removes the ffmpeg engine entirely.

**Reasoning:** `webp` already supplies the missing animated-WebP encoder; `mp4` is already a dependency and can replace `ffprobe`; `openh264` and `symphonia` cover the remaining decode work with statically linked or pure-Rust code. The project ships a single musl binary, so avoiding sidecars (Option B) preserves the existing auto-update contract.

**Tradeoff being accepted:** We accept a large implementation surface and new C build dependencies (`cc`, `CXX`, optional `nasm`) in CI. There is no pure-Rust H.264 decoder, so this removes the *OS ffmpeg dependency*, not all C code.

If the user's real goal is only "jangan install ffmpeg di VPS", Option B is the cheaper answer and should be reconsidered.

## Open Questions

- Does `openh264-sys2` cross-compile to `x86_64-unknown-linux-musl` in the existing GitHub Actions job without adding system packages beyond `musl-tools`?
- Is `webp` 0.3.1 (libwebp-sys 0.9.3) compatible with the project's nightly/musl toolchain, or should we depend on `libwebp-sys` 0.14 directly and skip the wrapper?
- Does `opusic-sys` vendor libopus, or will Option A still need a system opus package for sound stickers?
- How do we map MP4 sample timestamps to WebP frame delays without ffmpeg's `fps` filter, and keep output under 1 MB for 10s clips?
- HEVC/VP9 WhatsApp videos: fallback to ffmpeg, transcode, or reject?

## Checkpoint Questions

1. Apakah "tidak bergantung pada ffmpeg di OS" berarti **tidak ada ffmpeg sama sekali** (pilih A), atau cukup **tidak perlu install ffmpeg di VPS** (pilih B boleh)?
2. Bolehkah build CI menambah toolchain C (`CXX`, `nasm`, source C statis) dan menerima kenaikan ukuran biner?
3. Apakah sound sticker (audio) wajib dipertahankan di fase pertama, atau boleh mulai dengan video tanpa suara dulu?
4. Target platform tetap `x86_64-unknown-linux-musl` saja, atau juga Android/Termux?

## Out of Scope

- Tidak mengubah format sticker WhatsApp (tetap animated WebP, batas 1 MB).
- Tidak mengubah fitur `/ww`, auto-update, atau systemd service.
- Tidak memutuskan detail ADR/feature-doc sampai opsi dipilih.
- Tidak menyelidiki transcoding HEVC/VP9 secara mendalam — hanya dicatat sebagai follow-up Option A.

## Handoff

Once a direction is picked:
- Update **Status** to `Decided` and fill in the **Decision** line.
- Write an ADR if Option A is chosen (hard-to-reverse build dependency change).
- Run `feature-doc` for the chosen pipeline before implementation.
