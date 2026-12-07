# Setup & Usage Guide

## What You Need
- **Linux X11 desktop**
- **FFmpeg** (with `libzmq` and H.264 support), **scrcpy**, and **adb** (for Android mobile screen streaming)
- **Rust (`cargo`)** installed for building during setup (`https://rustup.rs`)
- Your **Kick** and/or **YouTube** stream server URL and stream key

---

## 1. Install

```bash
curl -fsSL https://raw.githubusercontent.com/krishujeniya/TuckFeed/main/scripts/install.sh | bash
```

---

## 2. Configure Kick & YouTube

Run the guided setup:

```bash
tuckfeed --init
```

Choose:
- **Kick only**
- **YouTube only**
- **Kick + YouTube** (multistream to both at once)

Your credentials are saved privately in `~/.config/tuckfeed/service.json` (`0600` permissions) and are never shown in the terminal or logs.

### Using Plain `rtmp://` URLs
TuckFeed uses encrypted `rtmps://` by default. If your ingest endpoint uses plain `rtmp://`, pass `--allow-insecure-rtmp` when starting your stream:

```bash
tuckfeed --allow-insecure-rtmp
```

---

## 3. Customize Your Stream Branding

`tuckfeed --init` prompts for your display title, optional X/Instagram handles, custom logo PNG, and custom `.otf`/`.ttf` font (stored privately in `~/.config/tuckfeed/`).

You can also override branding anytime:

- **Quick CLI overrides:**
  ```bash
  tuckfeed --title "MY CHANNEL" --social "x:@myhandle" --social "instagram:@myhandle"
  ```
- **Saved profile:** Edit `~/.config/tuckfeed/brand.json` (see [assets/brand/brand.example.json](../assets/brand/brand.example.json)) and place your `logo.png` or `font.otf` / `font.ttf` in `~/.config/tuckfeed/brand/`.

---

## 4. Check & Go Live

Connect your Android phone via USB (with USB Debugging enabled), then run:

```bash
tuckfeed --check
tuckfeed
```

### Useful Flags
- `tuckfeed --mic` — Include wired/ALSA microphone
- `tuckfeed --cam` — Enable webcam overlay inside safe margins (`--cam-pos br|bl|tr|tl`)
- `tuckfeed --fit contain|zoom|blur|stretch` — Choose how mobile video fits the frame
- `tuckfeed --resolution 1920x1080 --fps 60` — Set stream resolution (`1280x720` or `1920x1080`) and FPS (`30` or `60`)
- `tuckfeed --encoder auto|vaapi|nvenc|qsv|x264` — Pick a specific hardware or software encoder
- `tuckfeed --intro-sec 4 --outro-sec 5` — Adjust intro/outro duration (`0` to disable)

---

## 5. Live Keyboard Controls
- `1` — Lock **Coming Soon** privacy screen
- `2` — Switch to **Mobile Screen**
- `3`–`9` — Switch to an open desktop window
- `r` — Refresh open window list
- `q` — Play **Outro** and stop broadcast cleanly (`q` again skips outro)
- `Ctrl+C` — Immediate stop
