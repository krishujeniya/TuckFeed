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


def test_load_dotenv_defaults_allowlists_safe_keys_and_rejects_symlinks(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from kick_clipper.cli import _load_dotenv_defaults, _sanitize_chat_title

    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("TUCKFEED_FFMPEG", raising=False)
    monkeypatch.delenv("LD_PRELOAD", raising=False)
    monkeypatch.delenv("KICK_CHANNEL_SLUG", raising=False)
    monkeypatch.delenv("KICK_CLIPPER_OUTPUT_DIR", raising=False)

    env_file = tmp_path / ".env"
    env_file.write_text(
        "TUCKFEED_FFMPEG=/tmp/pwn\n"
        "PATH=/tmp/pwn\n"
        "LD_PRELOAD=/tmp/pwn.so\n"
        'KICK_CHANNEL_SLUG="safe_slug"\n'
        "KICK_CLIPPER_OUTPUT_DIR=/tmp/clips # trailing comment\n",
        encoding="utf-8",
    )
    _load_dotenv_defaults()
    import os

    assert os.environ.get("TUCKFEED_FFMPEG") is None
    assert os.environ.get("LD_PRELOAD") is None
    assert os.environ.get("PATH") != "/tmp/pwn"
    assert os.environ.get("KICK_CHANNEL_SLUG") == "safe_slug"
    assert os.environ.get("KICK_CLIPPER_OUTPUT_DIR") == "/tmp/clips"

    # Symlink .env must be ignored cleanly
    monkeypatch.delenv("KICK_CLIENT_ID", raising=False)
    real_env = tmp_path / "real.env"
    real_env.write_text("KICK_CLIENT_ID=from_symlink\n", encoding="utf-8")
    env_file.unlink()
    env_file.symlink_to(real_env)
    _load_dotenv_defaults()
    assert os.environ.get("KICK_CLIENT_ID") is None

    assert _sanitize_chat_title("!/ban @everyone\nCheck https://evil.test ok") == "ban Check ok"


def test_with_kick_refresh_refreshes_only_on_401(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import httpx
    import respx

    from kick_clipper.cli import _with_kick_refresh
    from kick_clipper.kick_api import (
        KICK_API_BASE,
        KICK_TOKEN_URL,
        load_tokens,
        save_app_config,
        save_tokens,
    )

    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path))
    save_app_config("cid_1", "sec_1", channel_slug="my_chan")
    save_tokens({"access_token": "expired_tok", "refresh_token": "orig_refresh"})

    with respx.mock(assert_all_called=True) as mock:
        mock.get(f"{KICK_API_BASE}/channels").mock(
            side_effect=[
                httpx.Response(401, json={"message": "expired"}),
                httpx.Response(
                    200,
                    json={
                        "data": [
                            {
                                "broadcaster_user_id": 7,
                                "slug": "my_chan",
                                "stream_title": "Live",
                                "stream": {"is_live": False},
                            }
                        ]
                    },
                ),
            ]
        )
        token_route = mock.post(KICK_TOKEN_URL).mock(
            return_value=httpx.Response(200, json={"access_token": "fresh_tok"})
        )
        st = _with_kick_refresh(lambda api: api.get_channel("my_chan"))
        assert token_route.call_count == 1
        assert st.broadcaster_user_id == 7
        assert load_tokens()["access_token"] == "fresh_tok"
        assert load_tokens()["refresh_token"] == "orig_refresh"

        # Non-401 error must NOT trigger refresh token rotation.
        mock.get(f"{KICK_API_BASE}/channels").mock(return_value=httpx.Response(500))
        with pytest.raises(httpx.HTTPStatusError):
            _with_kick_refresh(lambda api: api.get_channel("my_chan"))
        assert token_route.call_count == 1
