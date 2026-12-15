"""Ingest and live-tail TuckFeed sessions with privacy-curtain exclusion."""

from __future__ import annotations

import csv
import json
import os
from pathlib import Path

from kick_clipper.models import PRIVATE_SCENES, SceneEvent, SegmentRecord, TimeInterval


def load_session_metadata(session_dir: Path) -> dict:
    meta_path = session_dir / "session.json"
    if not meta_path.is_file():
        return {}
    return json.loads(meta_path.read_text(encoding="utf-8"))


def load_events(session_dir: Path) -> list[SceneEvent]:
    events_path = session_dir / "events.jsonl"
    if not events_path.is_file():
        return []
    events: list[SceneEvent] = []
    lines = [
        raw.strip() for raw in events_path.read_text(encoding="utf-8").splitlines() if raw.strip()
    ]
    for idx, line in enumerate(lines):
        try:
            events.append(SceneEvent.model_validate_json(line))
        except ValueError:
            if idx == len(lines) - 1:
                break
            raise
    events.sort(key=lambda e: e.offset_sec)
    return events


def load_segments(session_dir: Path) -> list[SegmentRecord]:
    csv_path = session_dir / "segments.csv"
    if not csv_path.is_file():
        return []
    records: list[SegmentRecord] = []
    with csv_path.open("r", encoding="utf-8", newline="") as handle:
        rows = list(csv.reader(handle))
    for idx, row in enumerate(rows):
        if len(row) < 3:
            continue
        try:
            name = Path(row[0].strip()).name
            start_sec = max(0.0, float(row[1]))
            end_sec = float(row[2])
        except ValueError:
            if idx == len(rows) - 1:
                break
            raise
        if end_sec <= start_sec:
            continue
        seg_path = session_dir / name
        if seg_path.is_file():
            records.append(
                SegmentRecord(
                    filename=name,
                    path=seg_path,
                    start_sec=start_sec,
                    end_sec=end_sec,
                )
            )
    records.sort(key=lambda r: r.start_sec)
    return records


def merge_intervals(intervals: list[TimeInterval]) -> list[TimeInterval]:
    if not intervals:
        return []
    ordered = sorted(intervals, key=lambda iv: (iv.start_sec, iv.end_sec))
    merged = [ordered[0]]
    for current in ordered[1:]:
        last = merged[-1]
        if current.start_sec <= last.end_sec:
            merged[-1] = TimeInterval(
                start_sec=last.start_sec,
                end_sec=max(last.end_sec, current.end_sec),
            )
        else:
            merged.append(current)
    return merged


def compute_private_intervals(
    events: list[SceneEvent],
    stream_end_sec: float,
    padding_sec: float = 2.0,
) -> list[TimeInterval]:
    """Return merged intervals covering Coming Soon, Intro, and Outro scenes."""
    blocked: list[TimeInterval] = []
    active_private_start: float | None = None

    for ev in events:
        if ev.type == "scene" and ev.scene is not None:
            is_private = ev.scene in PRIVATE_SCENES
            if is_private and active_private_start is None:
                active_private_start = ev.offset_sec
            elif not is_private and active_private_start is not None:
                start = max(0.0, active_private_start - padding_sec)
                end = min(stream_end_sec, ev.offset_sec + padding_sec)
                if end > start:
                    blocked.append(TimeInterval(start_sec=start, end_sec=end))
                active_private_start = None
        elif ev.type == "stream_stop" and active_private_start is not None:
            start = max(0.0, active_private_start - padding_sec)
            end = max(start + 0.01, min(stream_end_sec, ev.offset_sec + padding_sec))
            blocked.append(TimeInterval(start_sec=start, end_sec=end))
            active_private_start = None

    if active_private_start is not None and stream_end_sec >= active_private_start:
        start = max(0.0, active_private_start - padding_sec)
        end = max(start + 0.01, stream_end_sec)
        blocked.append(TimeInterval(start_sec=start, end_sec=end))

    return merge_intervals(blocked)


def subtract_intervals(
    window: TimeInterval,
    blocked: list[TimeInterval],
) -> list[TimeInterval]:
    """Subtract blocked privacy intervals from a candidate window."""
    pieces = [window]
    for blk in blocked:
        next_pieces: list[TimeInterval] = []
        for piece in pieces:
            if blk.end_sec <= piece.start_sec or blk.start_sec >= piece.end_sec:
                next_pieces.append(piece)
                continue
            if blk.start_sec > piece.start_sec:
                next_pieces.append(TimeInterval(start_sec=piece.start_sec, end_sec=blk.start_sec))
            if blk.end_sec < piece.end_sec:
                next_pieces.append(TimeInterval(start_sec=blk.end_sec, end_sec=piece.end_sec))
        pieces = next_pieces
        if not pieces:
            break
    return pieces


def extract_manual_marks(events: list[SceneEvent]) -> list[float]:
    return [ev.offset_sec for ev in events if ev.type == "mark"]


def find_latest_session_dir(sessions_root: Path | None = None) -> Path | None:
    if sessions_root is not None:
        root = sessions_root
    else:
        xdg_data = os.environ.get("XDG_DATA_HOME", "").strip()
        data_base = Path(xdg_data) if xdg_data else (Path.home() / ".local" / "share")
        root = data_base / "tuckfeed" / "sessions"
    if not root.is_dir():
        return None
    candidates = [p for p in root.iterdir() if p.is_dir() and p.name.startswith("session_")]
    if not candidates:
        return None
    candidates.sort(key=lambda p: p.stat().st_mtime, reverse=True)
    return candidates[0]
