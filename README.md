# TuckFeed

TuckFeed is a lightweight Rust Linux CLI streamer for **Kick and YouTube** (single or simultaneous multistream) that pipes `scrcpy` Android gameplay and desktop windows over hardware-accelerated RTMPS/RTMP with an automatic terminal privacy curtain.

Designed for low-RAM laptops (`Athlon 3050U` / `Radeon Vega`) as well as NVIDIA, Intel, and CPU setups without OBS, TuckFeed keeps your broadcast live at up to `1080p60` CBR while automatically tucking sensitive terminals, URLs, and credentials behind a `COMING SOON` slate whenever a terminal opens, gains focus, or covers an active window.

## Highlights
- **Single Native Rust Binary:** Compiles to `target/release/tuckfeed` using pure-Rust `x11rb`, `rustls`, `image`, `ab_glyph`, `clap`, `serde_json`, `libc`, and runtime-loaded `libzmq.so.5`.
- **Instant Scene Switching (`1`–`9`):** Flip smoothly between **`[1] Coming Soon`**, **`[2] Mobile Screen`** (`scrcpy`), and **`[3]..[9]` open desktop windows** over one unbroken RTMPS connection.
- **Automatic Terminal Privacy Curtain:** Detects terminal focus, creation, or window overlap via X11 `WM_CLASS` and swaps immediately to **Coming Soon** before credentials leak.
- **Generic Privacy-Safe UI:** Shows only broad app labels (`Web Browser`, `Code Editor`, `File Manager`) in the terminal dashboard—never raw window titles, paths, PIDs, or stream keys.
- **0px Top Gap + Branded Bottom Bar:** Places `scrcpy` flush from the top edge (`y = 0`) right down to a borderless bottom social bar.
- **Auto Intro & Outro:** Plays borderless `#000000` / `#28e0f8` **STARTING STREAM** (`--intro-sec 4`) on launch and **THANKS FOR WATCHING** (`--outro-sec 5`) on `q` exit.

## Build & Install

```bash
make install   # compiles release binary, sets 0700/0600 perms, links ~/.local/bin/tuckfeed
tuckfeed --init
tuckfeed --check
tuckfeed
```

### Live Keyboard Shortcuts
- `1` — Lock **Coming Soon** slate
- `2` — Arm/Switch to **Mobile Screen** (`scrcpy` pipe)
- `3`–`9` — Arm/Switch to an open non-terminal desktop window
- `r` — Refresh open window list
- `q` — Play **Outro** slate and stop stream cleanly (press `q` twice to skip outro timer)
- `Ctrl+C` — Immediate stop

See [docs/setup.md](docs/setup.md) and [docs/architecture.md](docs/architecture.md) for architecture details.
