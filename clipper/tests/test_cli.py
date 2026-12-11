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


def test_cli_watch_live_skips_coming_soon_and_cuts_marked_segment(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    sess = tmp_path / "session_20261211_163000_2"
    sess.mkdir()
    ff = resolve_ffmpeg_bin()
    for idx in (0, 1):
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
                "sine=frequency=520:sample_rate=48000:duration=12",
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
                str(sess / f"seg_{idx:05d}.ts"),
            ],
            check=True,
            timeout=30,
        )

    (sess / "session.json").write_text(
        json.dumps({"version": 1, "started_iso": "2026-12-11T10:00:00Z"}),
        encoding="utf-8",
    )
    # Segment 0 is entirely Coming Soon; segment 1 is Live with a manual 'm' mark.
    (sess / "events.jsonl").write_text(
        '{"type":"stream_start","offset_sec":0.0,"ts_ms":1}\n'
        '{"type":"scene","offset_sec":0.0,"scene":1,"label":"coming_soon","ts_ms":2}\n'
        '{"type":"scene","offset_sec":12.0,"scene":0,"label":"live","ts_ms":12000}\n'
        '{"type":"mark","offset_sec":18.0,"scene":0,"note":"manual_hotkey","ts_ms":18000}\n',
        encoding="utf-8",
    )
    (sess / "segments.csv").write_text("seg_00000.ts,0.0,12.0\n", encoding="utf-8")

    judged_windows: list[str] = []

    def fake_judge(window, *args, **kwargs):
        judged_windows.append(window.window_id)
        return ClipVerdict(
            keep=True,
            start_offset_sec=0.0,
            end_offset_sec=11.0,
            kick_title="Live Watch Highlight",
            hook_reason="Marked live play",
            confidence=0.93,
        )

    monkeypatch.setattr("kick_clipper.cli.judge_candidate_with_agy", fake_judge)
    monkeypatch.setattr("kick_clipper.publisher.send_desktop_notification", lambda *a: True)
    monkeypatch.setattr("kick_clipper.publisher.copy_to_clipboard", lambda *a: True)

    poll_count = 0

    def fake_sleep(_sec: float) -> None:
        nonlocal poll_count
        poll_count += 1
        if poll_count == 1:
            # Second segment closes live + stream_stop arrives.
            (sess / "segments.csv").write_text(
                "seg_00000.ts,0.0,12.0\nseg_00001.ts,12.0,24.0\n",
                encoding="utf-8",
            )
            with (sess / "events.jsonl").open("a", encoding="utf-8") as fd:
                fd.write('{"type":"stream_stop","offset_sec":24.0,"ts_ms":24000}\n')

    monkeypatch.setattr("kick_clipper.cli.time.sleep", fake_sleep)

    runner = CliRunner()
    out_dir = tmp_path / "watch_out"
    res = runner.invoke(
        app,
        ["watch", "--session-dir", str(sess), "--output-dir", str(out_dir), "--poll-sec", "0.5"],
    )
    assert res.exit_code == 0, res.output
    assert len(judged_windows) == 1
    assert judged_windows[0].startswith("win_14_")
    assert (out_dir / "publish_queue.json").is_file()
    q = json.loads((out_dir / "publish_queue.json").read_text(encoding="utf-8"))
    assert len(q) == 1
    assert q[0]["title"] == "Live Watch Highlight"


def test_cli_status_requires_auth_and_auth_rejects_bad_state(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("HOME", str(tmp_path))
    runner = CliRunner()
    res = runner.invoke(app, ["status", "krish_live"])
    assert res.exit_code == 1
    assert "Not authenticated" in res.output

    monkeypatch.setattr("kick_clipper.cli.webbrowser.open", lambda *_a: False)
    bad_auth = runner.invoke(
        app,
        ["auth", "--client-id", "cid", "--client-secret", "sec", "--manual"],
        input="http://localhost:8765/callback?code=abc&state=wrong_state\n",
    )
    assert bad_auth.exit_code != 0
    assert "state mismatch" in bad_auth.output.lower()
