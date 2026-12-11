"""End-to-end CLI tests for kick-clipper process and next workflows."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest
from typer.testing import CliRunner

from kick_clipper.cli import app
from kick_clipper.display_signals import resolve_ffmpeg_bin
from kick_clipper.models import ClipVerdict


def test_cli_process_and_next_end_to_end(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    sess = tmp_path / "session_20261211_160000_1"
    sess.mkdir()
    seg = sess / "seg_00000.ts"
    ff = resolve_ffmpeg_bin()
    subprocess.run(
        [
            ff,
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=30:duration=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:sample_rate=48000:duration=12",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "30",
            "-c:a",
            "aac",
            "-f",
            "mpegts",
            str(seg),
        ],
        check=True,
        timeout=30,
    )
    (sess / "session.json").write_text(
        json.dumps({"version": 1, "started_iso": "2026-12-11T10:00:00Z"}),
        encoding="utf-8",
    )
    (sess / "segments.csv").write_text("seg_00000.ts,0.0,12.0\n", encoding="utf-8")
    (sess / "events.jsonl").write_text(
        '{"type":"stream_start","offset_sec":0.0,"ts_ms":1}\n'
        '{"type":"mark","offset_sec":6.0,"scene":0,"note":"manual_hotkey","ts_ms":6001}\n',
        encoding="utf-8",
    )

    monkeypatch.setattr(
        "kick_clipper.cli.judge_candidate_with_agy",
        lambda *args, **kwargs: ClipVerdict(
            keep=True,
            start_offset_sec=1.0,
            end_offset_sec=11.5,
            kick_title="Live Highlight Moment",
            hook_reason="Marked play with strong audio",
            confidence=0.95,
        ),
    )

    runner = CliRunner()
    out_dir = tmp_path / "clips"
    res = runner.invoke(app, ["process", "--session-dir", str(sess), "--output-dir", str(out_dir)])
    assert res.exit_code == 0, res.output
    assert "Kick Clip Ready" in res.output
    assert (out_dir / "publish_queue.json").is_file()
    assert (out_dir / "clip_1_11.mp4").is_file()

    next_res = runner.invoke(
        app,
        ["next", "--session-dir", str(sess), "--output-dir", str(out_dir)],
        input="p\n",
    )
    assert next_res.exit_code == 0, next_res.output
    queue_data = json.loads((out_dir / "publish_queue.json").read_text(encoding="utf-8"))
    assert queue_data[0]["status"] == "published"
