# Architecture

`TuckFeed` uses a single long-lived TLS-verified RTMPS VA-API pipeline in FFmpeg controlled dynamically over ZeroMQ IPC, paired with an isolated `scrcpy` MKV pipe and an on-demand X11 window feeder.

## Scene Pipeline (`streamselect@privacy=inputs=5`)

| Scene Index | Source | Notes |
| --- | --- | --- |
| `0` | `[live]` | `scrcpy` isolated H.264/AAC MKV FIFO (`--fit contain` pins video at `y = 0` above bottom bar `banner_bot.png`) |
| `1` | `[slate]` | Borderless `#000000` / `#28e0f8` `COMING SOON` slate + muted audio |
| `2` | `[intro]` | Auto `STARTING STREAM` slate on stream start (`--intro-sec`, default `4s`) |
| `3` | `[outro]` | Auto `THANKS FOR WATCHING` slate on `q` (`--outro-sec`, default `5s`) |
| `4` | `[win]` | Persistent `1280x720 yuv420p` `win.yuv` FIFO fed by `WindowPipeFeeder` |

## Zero-Disconnect Switching & Low CPU Design
- Selecting **`[1] Coming Soon`** or **`[2] Mobile Screen`** runs **zero `x11grab` captures**; `WindowPipeFeeder` emits a `2 fps` pre-allocated black frame so `[win]` timestamps remain valid at `<0.1%` CPU.
- Selecting **`[3]`–`[9]`** launches an on-demand `ffmpeg -f x11grab -window_id <wid> -framerate 24` helper writing black-padded `1280x720 yuv420p` frames into `win.yuv`. Main FFmpeg scales with `flags=fast_bilinear` into `1080p60` CBR VA-API without interrupting RTMPS.
- `ZmqFilterController` dynamically loads `libzmq.so.5` via `dlopen` (`ZMQ_REQ_CORRELATE`, `ZMQ_REQ_RELAXED`) with automatic socket reconnect recovery to eliminate `EFSM` deadlocks.

## Strict Terminal Privacy Guard
- `X11Inspector` reads `WM_CLASS` (`_NET_CLIENT_LIST_STACKING` + `_NET_ACTIVE_WINDOW`), filtering out terminals from `[3]`–`[9]` and sanitizing open apps to generic labels (`Web Browser`, `Code Editor`, `File Manager`, etc.).
- Whenever **any** terminal window opens, gains focus, or covers the active/selected window, `evaluate_scene_policy` switches immediately to **`[1] Coming Soon`**.
