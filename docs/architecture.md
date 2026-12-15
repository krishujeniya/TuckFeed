# Architecture

TuckFeed splits live broadcasting and real-time Kick clipping into two decoupled modules under one repository:

- **`streamer/` (`tuckfeed`, Rust):** Single long-lived TLS-verified RTMPS pipeline in FFmpeg controlled dynamically over ZeroMQ IPC, paired with an isolated `scrcpy` MKV pipe, an on-demand X11 window feeder, and a zero-reencode `-f tee` segment branch (`--record-session`).
- **`clipper/` (`kick-clipper`, Python `uv`):** Real-time tailer over `streamer`'s rolling 20-second MPEG-TS segments (`segments.csv` + `events.jsonl`), combining deterministic display (`scdet`) and audio (`astats`) gates with **`agy` CLI** multimodal evaluation to cut `10–180s` Kick clips.

## 1. Streamer Scene Pipeline (`streamselect@privacy=inputs=4..6`)

| Scene Index | Source | Notes |
| --- | --- | --- |
| `0` | `[live]` | Mobile feed decoupled via `MobilePipeFeeder` (`scrcpy` MKV -> pre-fitted `mobile_v.yuv` + `mobile_a.pcm` FIFOs) so USB unplug falls back cleanly |
| `1` | `[slate]` | Borderless `#000000` / `#28e0f8` `COMING SOON` slate + muted audio |
| `2` | `[intro]` | Auto `STARTING STREAM` slate on stream start (`--intro-sec`, default `4s`) |
| `3` | `[outro]` | Auto `THANKS FOR WATCHING` slate on `q` (`--outro-sec`, default `5s`) |
| `4` | `[win]` | Optional persistent `1280x720 yuv420p` `win.yuv` FIFO fed by `WindowPipeFeeder` |
| `5` (or `4` if no `[win]`) | `[live_cam]` | Optional live camera overlay from `CamPipeFeeder` (`cam.yuv`), framed inside `banner_bot_cam.png` + `cam_frame.png` between title and socials |

### Zero-Disconnect Switching & `*`-Pinned Scene Control
- Selecting **`[1] Coming Soon`** or **`[2] Mobile Screen`** runs zero `x11grab` captures; `WindowPipeFeeder` emits a `2 fps` pre-allocated black frame at `<0.1%` CPU.
- **Mobile Screen (`* [2]`):** In default `--mode pipe` / `v4l2`, Mobile Screen reads strictly from the isolated `scrcpy` MKV pipe (never `x11grab`) and stays pinned live even when you switch to File Explorer or open a Terminal over the preview window—so laptop windows/terminals never go to the stream and Coming Soon is not triggered automatically.
- **Desktop Windows (`* [3]`–`[9]`):** Streams only the selected laptop window via `x11grab -window_id`. Switching focus elsewhere keeps that window pinned; if a terminal window physically covers that selected window on X11, `evaluate_scene_policy` temporarily shows **`[1] Coming Soon`** so terminal text never leaks (pass `--hide-on-switch` for legacy strict hiding on `[2]` as well).

## 2. Live Clipper Pipeline (`clipper/`)

1. **Zero-Reencode Segment Tee (`streamer`):** `--record-session` adds `[f=segment:segment_time=20:segment_format=mpegts:reset_timestamps=1:segment_list=segments.csv:segment_list_type=csv:segment_list_flags=+live:onfail=ignore]` to FFmpeg's `-f tee` output (only secondary/segment branches use `onfail=ignore` so disk errors never drop Kick RTMPS, while primary target failure surfaces cleanly).
2. **Privacy Exclusion (`tuckfeed_watch.py`):** Subtracts every `[1] Coming Soon`, `[2] Intro`, and `[3] Outro` interval (with `2s` padding) before any signal or AI step runs.
3. **Display + Audio Gate (`display_signals.py`):** Runs single-pass low-priority (`nice 19`) `ffmpeg` `scdet` (scene cuts/motion) and `astats` (`Overall.RMS_level` loudness spikes) plus manual `m` markers to select candidate windows and render an up-to-25-frame `5x5` display contact sheet + `640p` preview `.mp4`.
4. **`agy` Multimodal Judge (`agy_judge.py`):** Calls `agy --model gemini-4-hydrogen-medium --disable-slash-commands --output-format json --json-schema ... --print=...` exclusively (zero external AI APIs), clamps durations to Kick's `10–180s` bounds, and enforces Kick's `60s` clip cooldown.
5. **Kick Publishing Boundary (`publisher.py` & `kick_api.py`):** Kick's Official Public API (`api.kick.com/public/v1`) has no clip-creation endpoint yet (`KickEngineering/KickDevDocs#71`), so `LocalQueuePublisher` cuts lossless `.mp4` clips, aligns timestamps to Kick's `stream.start_time`, sends desktop notifications, copies titles to clipboard, and leaves a `KickApiClipPublisher` adapter ready for when Kick ships official clip creation.
