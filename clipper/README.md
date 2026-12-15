# kick-clipper

Real-time display-aware Kick livestream clipper for [`tuckfeed`](../streamer), powered exclusively by **`agy` CLI** and **`ffmpeg`**—zero external AI services and zero cross-posting to other platforms.

## Workflow

1. Start your Kick livestream with `tuckfeed --record-session` (press `m` anytime to manually mark a highlight; terminal `[1] Coming Soon` slates are automatically excluded from clipping).
2. In a second terminal (or after the stream), run:
   ```bash
   uv run kick-clipper watch
   ```
   `kick-clipper watch` tails each completed 20s segment, scores display scene-change/motion (`scdet`) + audio loudness (`astats`) + `m` markers, asks `agy -p` to inspect the `5x5` display contact sheet and `640p` preview video, cuts 10–180s `.mp4` clips locally, sends a desktop notification, and copies the Kick title to your clipboard.
3. Publish queued clips on Kick:
   ```bash
   uv run kick-clipper next
   ```
   Open your Kick VOD/stream timestamp, press `C`, confirm the 10–180s range, paste the title, and click **Publish**.
