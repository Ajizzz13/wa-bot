---
type: feature
title: "ffmpeg-free video stickers"
description: "Convert `/s` video inputs to animated WebP + OGG Opus sound stickers without spawning ffmpeg"
tags: [sticker, video, ffmpeg, audio]
timestamp: 2026-12-06
status: Draft
owner: azziz1601
---

# ffmpeg-free video stickers

**Status:** Draft
**Owner:** azziz1601

## Problem

`/s` video stickers currently spawn `ffprobe` and `ffmpeg` on the VPS, which is heavy for 10-second clips and makes runtime depend on OS-installed tools. The user requires the sticker path to work without any ffmpeg binary, keep audio support, and stay within the existing single-binary auto-update contract.

## User Story

As a WhatsApp group member, I want to send a `/s` video and receive an animated sticker with its audio intact, without the bot needing ffmpeg installed on the server.

## Acceptance Criteria

- [ ] Given a ≤10s H.264/AAC MP4 sent with `/s`, when the bot processes it, then it produces an animated WebP ≤1 MB and uploads it with `is_animated = true` without spawning `ffmpeg` or `ffprobe`.
- [ ] Given the same MP4 has an audio track, when the sticker is produced, then an OGG Opus sound-sticker payload is attached with `seconds` equal to the sticker duration (clamped 1–10).
- [ ] Given a near-square video (e.g. 900×800), when the sticker is produced, then its `width`/`height` metadata follow the source aspect ratio (e.g. 512×455) and no black padding border is present.
- [ ] Given a far-from-square video (e.g. 1280×720), when the sticker is produced, then it is center-cropped to 512×512 with no black padding border.
- [ ] Given a video longer than 10s, when `/s` is used, then the bot replies with the duration error and no upload occurs.
- [ ] Given a 10s 512px clip, when conversion runs, then it completes in under 5 seconds on the GitHub Actions runner (measured in CI, not local).
- [ ] Given the musl x86_64 CI job, when `cargo test --release --target x86_64-unknown-linux-musl --bin wa-bot` runs, then all tests pass with the new crate dependencies.

## Non-Goals

- No HEVC/VP9 video decoding; such inputs are rejected with a clear message.
- No changes to image (`/s` photo) sticker behaviour.
- No changes to `/ww`, auto-update, systemd service, or release workflow shape.
- No external conversion API/service.
- No new sidecar binaries shipped with the bot.

## Related

- **ADRs:** [`ADR-0001 Remove OS ffmpeg from video sticker pipeline`](../adr/0001-ffmpeg-free-video-sticker.md)
- **Research notes:** [`ffmpeg-free video sticker`](../research/ffmpeg-free-video-sticker.md)

## Notes

Planned crate roles: `mp4` (container/duration/samples), `openh264` (H.264 decode), `image` (resize/RGBA), `webp` (animated WebP), `symphonia` (AAC decode), `opus` (Opus encode). All verification must run in GitHub Actions; no local `cargo`.

## Sign-off

- [ ] Reviewed by azziz1601
