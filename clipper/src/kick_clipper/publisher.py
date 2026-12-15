"""Clip cutting, local Kick Publish Queue, clipboard/toast helpers, and future API adapter."""

from __future__ import annotations

import contextlib
import fcntl
import json
import os
import shutil
import subprocess
import tempfile
from collections.abc import Iterator
from pathlib import Path
from typing import Protocol

from kick_clipper.display_signals import (
    _ffmpeg_env,
    low_priority_preexec,
    resolve_ffmpeg_bin,
    write_concat_manifest,
)
from kick_clipper.models import CueStatus, KickClipCue, SegmentRecord


class KickPublisher(Protocol):
    def publish_cue(self, cue: KickClipCue) -> KickClipCue: ...


def cut_final_mp4(
    segments: list[SegmentRecord],
    start_sec: float,
    end_sec: float,
    out_path: Path,
    workdir: Path,
    ffmpeg_bin: str | None = None,
) -> Path:
    """Cut a full-quality MP4 clip from TuckFeed MPEG-TS segments."""
    ff = ffmpeg_bin or resolve_ffmpeg_bin()
    ff_env = _ffmpeg_env(ff)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    workdir.mkdir(parents=True, exist_ok=True)

    covering = [s for s in segments if s.end_sec > start_sec and s.start_sec < end_sec]
    if not covering:
        raise ValueError(f"No segments cover {start_sec}..{end_sec}")

    manifest = write_concat_manifest(
        [s.path for s in covering], workdir / f"cut_{out_path.stem}.ffconcat"
    )
    rel_start = max(0.0, start_sec - covering[0].start_sec)
    duration = max(10.0, min(180.0, end_sec - start_sec))

    copy_proc = subprocess.run(
        [
            ff,
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            str(manifest),
            "-ss",
            f"{rel_start:.3f}",
            "-t",
            f"{duration:.3f}",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
            str(out_path),
        ],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
        env=ff_env,
        preexec_fn=low_priority_preexec,
    )
    if copy_proc.returncode == 0 and out_path.is_file() and out_path.stat().st_size > 0:
        return out_path

    subprocess.run(
        [
            ff,
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            str(manifest),
            "-threads",
            "2",
            "-ss",
            f"{rel_start:.3f}",
            "-t",
            f"{duration:.3f}",
            "-c:v",
            "libx264",
            "-preset",
            "fast",
            "-crf",
            "18",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
            str(out_path),
        ],
        check=True,
        timeout=120,
        env=ff_env,
        preexec_fn=low_priority_preexec,
    )
    return out_path


def copy_to_clipboard(text: str) -> bool:
    for tool, args in (
        ("wl-copy", ["wl-copy"]),
        ("xclip", ["xclip", "-selection", "clipboard"]),
        ("xsel", ["xsel", "--clipboard", "--input"]),
    ):
        if shutil.which(tool):
            try:
                proc = subprocess.run(args, input=text, text=True, timeout=5, check=False)
                if proc.returncode == 0:
                    return True
            except OSError, subprocess.SubprocessError:
                continue
    return False


def send_desktop_notification(title: str, body: str) -> bool:
    if not shutil.which("notify-send"):
        return False
    try:
        proc = subprocess.run(
            ["notify-send", "--app-name=kick-clipper", title, body],
            timeout=5,
            check=False,
        )
        return proc.returncode == 0
    except OSError, subprocess.SubprocessError:
        return False


def _atomic_write_text(dest: Path, content: str) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{dest.name}.", dir=dest.parent)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, dest)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise


def _ensure_private_dir(path: Path) -> None:
    existed = path.exists()
    path.mkdir(parents=True, exist_ok=True)
    if path.is_symlink():
        raise PermissionError(f"Refusing symlink directory: {path}")
    if not existed:
        os.chmod(path, 0o700)


@contextlib.contextmanager
def _queue_lock(output_dir: Path) -> Iterator[None]:
    _ensure_private_dir(output_dir)
    lock_path = output_dir / ".queue.lock"
    if lock_path.is_symlink():
        raise PermissionError(f"Refusing symlink lock file: {lock_path}")
    flags = os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW
    fd = os.open(lock_path, flags, 0o600)
    with os.fdopen(fd, "a+", encoding="utf-8") as lock_file:
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def _md_cell(value: str) -> str:
    return value.replace("\r", " ").replace("\n", " ").replace("|", "\\|").strip()


def load_queue(queue_path: Path) -> list[KickClipCue]:
    if not queue_path.is_file():
        return []
    raw = json.loads(queue_path.read_text(encoding="utf-8"))
    return [KickClipCue.model_validate(item) for item in raw]


def _write_queue_files(output_dir: Path, cues: list[KickClipCue]) -> tuple[Path, Path]:
    output_dir.mkdir(parents=True, exist_ok=True)
    queue_json = output_dir / "publish_queue.json"
    guide_md = output_dir / "publish_guide.md"

    _atomic_write_text(
        queue_json,
        json.dumps([c.model_dump(mode="json") for c in cues], indent=2),
    )

    lines = [
        "# Kick Clip Publish Queue",
        "",
        "Open your live Kick stream or VOD in your logged-in browser, press **`C`**, "
        "align the slider to the timestamps below, paste the title, and click **Publish**.",
        "",
        "| Status | VOD Start → End | Dur | Title | Reason | Local MP4 |",
        "| :--- | :--- | :--- | :--- | :--- | :--- |",
    ]
    for cue in cues:
        mp4_name = _md_cell(cue.local_mp4_path.name) if cue.local_mp4_path else "-"
        lines.append(
            f"| {cue.status.value} | `{cue.kick_vod_timestamp}` → `{cue.kick_vod_end_timestamp}` "
            f"| {cue.duration_sec:.0f}s | {_md_cell(cue.title)} "
            f"| {_md_cell(cue.hook_reason)} | `{mp4_name}` |"
        )
    _atomic_write_text(guide_md, "\n".join(lines) + "\n")
    return queue_json, guide_md


def save_queue(output_dir: Path, cues: list[KickClipCue]) -> tuple[Path, Path]:
    with _queue_lock(output_dir):
        return _write_queue_files(output_dir, cues)


class LocalQueuePublisher:
    """Active Kick-compliant publisher: writes queue, copies title, and notifies desktop."""

    def __init__(self, output_dir: Path, notify: bool = True, clipboard: bool = True) -> None:
        self.output_dir = output_dir
        self.notify = notify
        self.clipboard = clipboard
        self.queue_path = output_dir / "publish_queue.json"

    def publish_cue(self, cue: KickClipCue) -> KickClipCue:
        with _queue_lock(self.output_dir):
            cues = load_queue(self.queue_path)
            if not any(existing.clip_id == cue.clip_id for existing in cues):
                cues.append(cue)
            _write_queue_files(self.output_dir, cues)
        if self.clipboard:
            copy_to_clipboard(cue.title)
        if self.notify:
            send_desktop_notification(
                f"Kick Clip Ready ({cue.duration_sec:.0f}s)",
                f"{cue.title}\nKick @ {cue.kick_vod_timestamp} (title copied!)",
            )
        return cue


class KickApiClipPublisher:
    """Adapter slot for future official `POST /public/v1/clips` (KickDevDocs#71)."""

    def publish_cue(self, cue: KickClipCue) -> KickClipCue:
        raise NotImplementedError(
            "KickEngineering/KickDevDocs#71 is still open: "
            "Kick Public API has no clip creation endpoint yet."
        )


def mark_cue_status(output_dir: Path, clip_id: str, status: CueStatus) -> KickClipCue:
    queue_path = output_dir / "publish_queue.json"
    with _queue_lock(output_dir):
        cues = load_queue(queue_path)
        for idx, cue in enumerate(cues):
            if cue.clip_id == clip_id:
                updated = cue.model_copy(update={"status": status})
                cues[idx] = updated
                _write_queue_files(output_dir, cues)
                return updated
    raise LookupError(f"Clip cue not found: {clip_id}")
