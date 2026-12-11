# Changelog

All notable changes to this project will be documented in this file.

## [0.5.0] - 2026-12-11
### Added
- Reorganized repository into `streamer/` (`tuckfeed` Rust CLI) and `clipper/` (`kick-clipper` Python `uv` CLI).
- Added `--record-session`, `--clip-dir`, `--segment-sec`, FFmpeg `-f tee` live MPEG-TS segment recording (`segments.csv`), privacy-curtain scene logging (`events.jsonl`), and the `m` highlight-marker hotkey in `streamer/`.
- Added real-time live-stream display (`scdet`) + audio (`astats`) highlight detection, `agy` CLI multimodal judging, lossless `10–180s` `.mp4` cutting, Kick OAuth 2.1 PKCE timestamp alignment, and interactive Kick Publish Queue in `clipper/`.

## [0.4.0] - 2026-12-06
### Changed
- Rebranded project, crate, binary, launcher, and UI to **TuckFeed** (`tuckfeed`).
- Removed top bar completely (`y = 0` flush gameplay framing) and expanded borderless bottom social bar to match `2340:1080` landscape framing with zero top/bottom gap.
- Styled bottom bar with keyed left channel emblem, bolded center wordmark, and right-aligned social handles.

## [0.3.0] - 2026-12-06
### Added
- Migrated full codebase to pure Rust modular architecture (`tuckfeed`).
- Interactive terminal switcher (`1`–`9` shortcuts) covering Coming Soon, Mobile Screen, and live open desktop windows with generic privacy-safe labels.
- On-demand `win.yuv` persistent rawvideo feeder preventing FFmpeg/RTMPS disconnects across window switches.
- Strict auto-Coming Soon privacy guard triggered whenever any terminal window opens, focuses, or overlaps active output.
- Clean uncluttered terminal dashboard with secret/title redaction.

## [0.2.0] - 2026-12-06
### Added
- Automatic branded Intro (`STARTING STREAM`) and `q`-triggered Outro (`THANKS FOR WATCHING`) slates on pure `#000000` background with `#28e0f8` logo-blue titles.
- EFSM recovery and `ctypes` signatures for ZeroMQ live scene updates.
- Automated top/bottom live banner generation (`1920x98`) with banner-safe facecam positioning.

## [0.1.0] - 2026-12-06
### Added
- Initial isolated `scrcpy` MKV pipe + AMD VA-API `1080p60` CBR streamer with TLS verification and X11 privacy shield.
