# TuckFeed

**Stream Android gameplay and desktop windows live to Kick and YouTube—with an automatic terminal privacy curtain and a real-time Kick live clipper powered by `agy` CLI.**

TuckFeed is organized into two focused modules:
- **`streamer/` (`tuckfeed`):** Lightweight Rust Linux `1080p60` streamer (`scrcpy` + desktop windows over hardware VA-API/NVENC/QSV/x264 RTMPS) with terminal privacy curtain and zero-reencode session recording (`--record-session`).
- **`clipper/` (`kick-clipper`):** Real-time Python (`uv`) live stream analyzer (`ffmpeg` display `scdet` + audio `astats`) that filters out privacy screens, evaluates live moments with **`agy` CLI** (`--print --output-format json`), cuts `10–180s` `.mp4` clips, and builds a **Kick Clip Publish Queue** (zero external AI APIs, zero cross-posting).

---

## One-Line Install

```bash
curl -fsSL https://raw.githubusercontent.com/krishujeniya/TuckFeed/main/scripts/install.sh | bash
```

---

## Quick Start

1. **Connect your Kick stream key:**
   ```bash
   tuckfeed -i
   tuckfeed -c
   ```
2. **Go live on Kick with zero-touch `agy` auto-clipping:**
   Run `tuckfeed` and press `x` in the live terminal controls (or launch directly with `tuckfeed --auto-clip`):
   ```bash
   tuckfeed
   ```
   Toggling `x` (or `--auto-clip`) records 20s segments and runs `kick-clipper watch` in the background using `agy` CLI—no `m` keypress or second terminal required.
3. **Publish queued clips on Kick.com** *(required until Kick ships [KickDevDocs#71](https://github.com/KickEngineering/KickDevDocs/issues/71))*:
   ```bash
   kick-clipper next
   ```
   Open the printed Kick timestamp in your logged-in Kick browser, press `C`, confirm the `10–180s` slider, paste the clipboard-copied title, and click **Publish**.

---

## Repository Layout

- [`streamer/`](streamer) — Rust `tuckfeed` CLI, X11 privacy guard, FFmpeg `tee` segment recorder, and assets.
- [`clipper/`](clipper) — Python `kick-clipper` CLI (`watch`, `process`, `next`, `auth`, `status`), Kick OAuth 2.1 PKCE client, and `agy` multimodal judge.
- [`docs/`](docs) — [Architecture](docs/architecture.md) and [Setup & Usage Guide](docs/setup.md).
- [`scripts/`](scripts) — Unified installer for both `tuckfeed` and `kick-clipper`.

---

## Live Keyboard Controls (`tuckfeed`)

| Key | Action |
| --- | --- |
| `1` | Switch to **Coming Soon** privacy screen |
| `2` | Switch to **Mobile Screen** |
| `3`–`9` | Switch to an open **Desktop Window** |
| `c` | Toggle **Face Cam** (`ON` / `OFF`) |
| `a` | Mute / unmute **Stream Audio** |
| `v` | Mute / unmute **Microphone** |
| `x` | Toggle **Auto-Clipper** (`kick-clipper watch`) |
| `m` | Mark a manual highlight timestamp in `events.jsonl` |
| `r` | Refresh the open window list |
| `q` | Play **Outro** and end stream cleanly (press `q` twice to skip outro) |
| `Ctrl+C` | Stop immediately |

See [Setup & Usage Guide](docs/setup.md) and [Architecture](docs/architecture.md) for full options.
