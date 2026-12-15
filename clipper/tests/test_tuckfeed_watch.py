"""Tests for TuckFeed session ingestion and privacy-curtain exclusion."""

from __future__ import annotations

from pathlib import Path

import pytest

from kick_clipper.models import SceneEvent, TimeInterval
from kick_clipper.tuckfeed_watch import (
    compute_private_intervals,
    extract_manual_marks,
    find_latest_session_dir,
    load_events,
    load_segments,
    subtract_intervals,
)


def test_compute_private_intervals_pads_and_merges_privacy_scenes() -> None:
    events = [
        SceneEvent(type="stream_start", offset_sec=0.0, ts_ms=1000),
        SceneEvent(type="scene", offset_sec=0.0, scene=2, label="intro", ts_ms=1001),
        SceneEvent(type="scene", offset_sec=4.0, scene=0, label="live", ts_ms=5000),
        SceneEvent(type="scene", offset_sec=30.0, scene=1, label="coming_soon", ts_ms=31000),
        SceneEvent(type="scene", offset_sec=38.0, scene=0, label="live", ts_ms=39000),
        SceneEvent(type="mark", offset_sec=55.0, scene=0, note="manual_hotkey", ts_ms=56000),
        SceneEvent(type="scene", offset_sec=80.0, scene=3, label="outro", ts_ms=81000),
        SceneEvent(type="stream_stop", offset_sec=85.0, ts_ms=86000),
    ]

    blocked = compute_private_intervals(events, stream_end_sec=85.0, padding_sec=2.0)

    assert blocked == [
        TimeInterval(start_sec=0.0, end_sec=6.0),
        TimeInterval(start_sec=28.0, end_sec=40.0),
        TimeInterval(start_sec=78.0, end_sec=85.0),
    ]
    assert extract_manual_marks(events) == [55.0]


def test_subtract_intervals_slices_out_coming_soon_window() -> None:
    candidate = TimeInterval(start_sec=20.0, end_sec=70.0)
    blocked = [TimeInterval(start_sec=28.0, end_sec=40.0)]

    clean = subtract_intervals(candidate, blocked)

    assert clean == [
        TimeInterval(start_sec=20.0, end_sec=28.0),
        TimeInterval(start_sec=40.0, end_sec=70.0),
    ]


def test_load_segments_and_events_from_tuckfeed_session(tmp_path: Path) -> None:
    sess = tmp_path / "session_20261211_160000_123"
    sess.mkdir()
    (sess / "seg_00000.ts").write_bytes(b"ts0")
    (sess / "seg_00001.ts").write_bytes(b"ts1")
    (sess / "segments.csv").write_text(
        "seg_00000.ts,0.0,20.0\nseg_00001.ts,20.0,40.0\nmissing.ts,40.0,60.0\n",
        encoding="utf-8",
    )
    (sess / "events.jsonl").write_text(
        '{"type":"stream_start","offset_sec":0.0,"ts_ms":1}\n'
        '{"type":"mark","offset_sec":25.5,"scene":0,"note":"manual_hotkey","ts_ms":2}\n',
        encoding="utf-8",
    )

    segs = load_segments(sess)
    events = load_events(sess)

    assert [s.filename for s in segs] == ["seg_00000.ts", "seg_00001.ts"]
    assert segs[1].duration_sec == 20.0
    assert len(events) == 2
    assert find_latest_session_dir(tmp_path) == sess


def test_load_events_and_segments_tolerate_torn_trailing_lines_and_xdg(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    xdg = tmp_path / "xdg_data"
    sess = xdg / "tuckfeed" / "sessions" / "session_20261215_090000_1"
    sess.mkdir(parents=True)
    (sess / "seg_00000.ts").write_bytes(b"ts0")
    (sess / "segments.csv").write_text(
        "seg_00000.ts,0.0,20.0\nseg_00001.ts,partial",
        encoding="utf-8",
    )
    (sess / "events.jsonl").write_text(
        '{"type":"stream_start","offset_sec":0.0,"ts_ms":1}\n{"type":"scene"',
        encoding="utf-8",
    )
    monkeypatch.setenv("XDG_DATA_HOME", str(xdg))

    assert [s.filename for s in load_segments(sess)] == ["seg_00000.ts"]
    assert len(load_events(sess)) == 1
    assert find_latest_session_dir() == sess

    # Corrupt mid-file line (not trailing line) must raise ValueError instead of silent drop.
    (sess / "events.jsonl").write_text(
        '{"type":"stream_start"\n{"type":"mark","offset_sec":1.0,"ts_ms":2}\n',
        encoding="utf-8",
    )
    with pytest.raises(ValueError):
        load_events(sess)

    # Exact end-of-stream private event (stream_end_sec == active_private_start) stays blocked.
    exact_ev = [
        SceneEvent(type="stream_start", offset_sec=0.0, ts_ms=1),
        SceneEvent(type="scene", offset_sec=50.0, scene=1, label="coming_soon", ts_ms=50000),
    ]
    blocked = compute_private_intervals(exact_ev, stream_end_sec=50.0, padding_sec=2.0)
    assert blocked == [TimeInterval(start_sec=48.0, end_sec=50.0)]
