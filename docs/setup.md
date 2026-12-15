# Setup & Usage Guide

## What You Need
- **Linux X11 desktop**
- **FFmpeg** (with `libzmq` and H.264 support), **scrcpy**, and **adb** (for Android mobile screen streaming)
- **Rust (`cargo`)** (`https://rustup.rs`) for `streamer/`
- **`uv`** and **`agy` CLI** for `clipper/` (`kick-clipper`)
- Your **Kick** (and/or **YouTube**) stream server URL and stream key

---

## 1. Install Both `tuckfeed` and `kick-clipper`

```bash
curl -fsSL https://raw.githubusercontent.com/krishujeniya/TuckFeed/main/scripts/install.sh | bash
```

From a local clone, run `make install` (or `make check` to run all Rust and Python tests and linters).

---

## 2. Configure Streamer (`tuckfeed`)

```bash
tuckfeed -i
tuckfeed -c
```

Credentials are stored privately in `~/.config/tuckfeed/service.json` (`0600` permissions). Pass `--allow-insecure-rtmp` only if using plain `rtmp://`.

### Branding Overrides
- Quick CLI: `tuckfeed --title "MY CHANNEL" --social "x:@myhandle"`
- Saved config: `~/.config/tuckfeed/brand.json` (see [streamer/assets/brand/brand.example.json](../streamer/assets/brand/brand.example.json))

---

## 3. Go Live & Auto-Clip on Kick (Zero-Touch)

1. **Start streaming and toggle auto-clipping live (or pass `--auto-clip`):**
   ```bash
   tuckfeed
   ```
   Press `x` in the terminal UI at any time to start/stop background `kick-clipper watch` recording (or run `tuckfeed --auto-clip`). `agy` evaluates every active live display window automatically with **no `m` keypress needed** (ignoring `[1] Coming Soon`, `[2] Intro`, `[3] Outro`, and silent/frozen dead air), cuts `10–180s` `.mp4` clips, notifies your desktop, and copies each Kick title to your clipboard.
   - Live terminal toggles: `c` (Face Cam ON/OFF), `a` (Stream Audio ON/OFF), `v` (Mic ON/OFF), `x` (Auto-Clip ON/OFF).
   - Optional: `--clip-dir <DIR>` and `--segment-sec <5..120>` (default `20s`), or run `kick-clipper watch --triggers-only` to evaluate only audio/scene spikes.
2. **Publish queued clips on Kick.com:**
   ```bash
   kick-clipper next
   ```
   Open the printed Kick timestamp in your logged-in Kick browser, press `C`, confirm the slider, paste the clipboard title, and click **Publish** *(Kick's Public API does not yet expose a `POST /clips` endpoint — tracked in [KickDevDocs#71](https://github.com/KickEngineering/KickDevDocs/issues/71))*.

### Optional: Kick Official API Sync (`kick-clipper auth`)
Configure `KICK_CLIENT_ID`, `KICK_CLIENT_SECRET`, and `KICK_CHANNEL_SLUG` (see [clipper/.env.example](../clipper/.env.example)), then run `kick-clipper auth` to align local timestamps directly against Kick's live `stream.start_time` (`kick-clipper status <slug>`) or pass `--announce-chat` to `kick-clipper watch`.

---

## 4. Live Keyboard Controls (`tuckfeed`)
By default, only the **`*`-selected** screen is streamed (`* [2] Mobile Screen` after Intro). Switching laptop windows (File Explorer, Terminal, etc.) keeps `* [2] Mobile Screen` live without showing laptop windows or triggering Coming Soon; desktop windows `[3]`–`[9]` still auto-hide if covered by a terminal (pass `--hide-on-switch` if you also want `[2]` to auto-hide on window switch).

- `1` — Lock **Coming Soon** privacy screen
- `2` — Switch to **Mobile Screen** (isolated `scrcpy` feed)
- `3`–`9` — Switch to an open desktop window
- `c` — Toggle **Face Cam** (`ON` / `OFF`)
- `a` — Mute / unmute **Stream Audio**
- `v` — Mute / unmute **Microphone**
- `x` — Toggle **Auto-Clipper** (`kick-clipper watch`)
- `m` — Mark highlight timestamp for `kick-clipper`
- `r` — Refresh open window list
- `q` — Play **Outro** and stop broadcast cleanly (`q` again skips outro)
- `Ctrl+C` — Immediate stop
