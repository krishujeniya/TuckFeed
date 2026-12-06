# Setup & Usage Guide

## Prerequisites
- Linux X11 desktop with `ffmpeg` (`7.x` with `libzmq`, `xcbgrab`, and `h264_vaapi` / `h264_nvenc` / `h264_qsv` / `libx264`)
- `scrcpy` and `adb` (auto-discovered from `PATH`, or `~/.local/bin/scrcpy` and `/usr/bin/adb`)
- Rust toolchain (`rustc` / `cargo`) for building from source
- Kick and/or YouTube stream credentials in `config/local/service.json` or `~/.config/tuckfeed/service.json` (`0600` inside `0700` dir)

## Quick Setup

```bash
make install          # compiles release binary, sets 0700/0600 perms, symlinks ~/.local/bin/tuckfeed
tuckfeed --init       # interactive setup for Kick, YouTube, or Kick + YouTube multistream
tuckfeed --check
```

### Customizing Branding
Place an optional `brand.json` (see `assets/brand/brand.example.json`) and optional `logo.png` in `~/.config/tuckfeed/brand/` or pass `--title` / `--social` on the CLI:

```bash
tuckfeed --title "MY STREAM" --social "x:@myhandle" --social "instagram:@myhandle"
```

## Running a Broadcast

```bash
tuckfeed                # Auto screen match (up to 1080p60 CBR), Intro -> Switcher -> Outro
tuckfeed --mic          # Include wired/ALSA microphone
tuckfeed --cam          # Include webcam PiP inside bottom-bar safe margins
tuckfeed --fit zoom     # Crop-fill 16:9 instead of contain + bottom bar
tuckfeed --encoder x264 # Force encoder (auto, vaapi, nvenc, qsv, x264)
tuckfeed --allow-insecure-rtmp  # Allow plain rtmp:// ingest URLs (default: rtmps:// only)
```

## Live Keyboard Controls
- `1` — Lock **Coming Soon** slate
- `2` — Arm/Switch to **Mobile Screen**
- `3`–`9` — Arm/Switch to listed desktop window (generic labels only)
- `r` — Refresh open window list
- `q` — Display **Outro** slate (`5s`) and stop broadcast cleanly (`q` again skips outro)
- `Ctrl+C` — Immediate stop
