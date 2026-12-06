---
type: adr
title: "ADR-0001: Remove OS ffmpeg from video sticker pipeline"
description: "Use Rust crates (mp4, openh264, image, webp, symphonia, opus) instead of ffmpeg/ffprobe for /s video stickers"
tags: [sticker, ffmpeg, dependencies, musl]
timestamp: 2026-12-06
status: Accepted
owner: azziz1601
---

# ADR-0001: Remove OS ffmpeg from video sticker pipeline

**Status:** Accepted
**Owner:** azziz1601
**Date:** 2026-12-06

## Context

`/s` video stickers currently spawn `ffprobe` and `ffmpeg` processes (`src/commands/sticker.rs:291,406,458`). The bot is deployed as a single auto-updated musl binary (`.github/workflows/build.yml:93-119`, `src/commands/autoupdate.rs:313-319`), so runtime tools on the VPS are a deployment dependency. ffmpeg is heavy for short sticker conversions and the user requires no ffmpeg for this feature, including audio.

Research: [`docs/research/ffmpeg-free-video-sticker.md`](../research/ffmpeg-free-video-sticker.md).

## Decision

Use a crate pipeline for video stickers:

- `mp4` for duration/dimensions and sample extraction (already a dependency, `Cargo.toml:21`).
- `openh264` with bundled Cisco OpenH264 source (`source` feature) for H.264 decode to YUV.
- `image` for resize/color conversion (already a dependency, `Cargo.toml:15`).
- `webp::AnimEncoder` for animated WebP (vendored, statically linked libwebp).
- `symphonia` (`isomp4` + `aac`) for AAC-LC decode and `opus` for OGG Opus sound-sticker audio.

No `ffmpeg` or `ffprobe` process is spawned anywhere in the `/s` video path.

## Consequences

- **Positive:** No ffmpeg/ffprobe installed on VPS; single-binary auto-update contract unchanged; conversion stays in-process and avoids process startup overhead.
- **Negative:** Adds statically compiled C dependencies (OpenH264, libwebp, possibly libopus) and requires `cc`/`CXX`/`nasm` handling in the musl CI job. Binary grows. There is no pure-Rust H.264 decoder, so "no ffmpeg" does not mean "no C".
- **Risk:** HEVC/VP9 inputs and unusual timestamp/B-frame layouts need explicit handling or rejection.

## Alternatives considered

- **Static ffmpeg bundled:** no OS install, but ffmpeg engine and multi-file updater remain. Rejected because the requirement is no ffmpeg engine for this feature.
- **Hybrid crate encode + ffmpeg decode:** smaller change, but still depends on ffmpeg OS. Rejected.

## Compliance checks

- CI must build and test the crate pipeline on `x86_64-unknown-linux-musl` in GitHub Actions.
- No local `cargo` runs are used for verification (project rule).
