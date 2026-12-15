"""Tests for Kick Official Public API client, alignment, cutting, and Publish Queue."""

from __future__ import annotations

import subprocess
import threading
import urllib.request
from pathlib import Path

import httpx
import pytest
import respx

from kick_clipper.display_signals import resolve_ffmpeg_bin
from kick_clipper.kick_api import (
    KICK_API_BASE,
    KICK_TOKEN_URL,
    KickApiClient,
    align_vod_offset,
    build_authorize_url,
    capture_localhost_callback,
    extract_oauth_code,
    generate_pkce_pair,
    load_app_config,
    save_app_config,
)
from kick_clipper.models import CueStatus, KickClipCue, SegmentRecord
from kick_clipper.publisher import (
    KickApiClipPublisher,
    LocalQueuePublisher,
    cut_final_mp4,
    load_queue,
    mark_cue_status,
)


def _build_local_ts(dest: Path, duration_sec: int = 12) -> Path:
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
            f"testsrc=size=320x180:rate=30:duration={duration_sec}",
            "-f",
            "lavfi",
            "-i",
            f"sine=frequency=440:sample_rate=48000:duration={duration_sec}",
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
            str(dest),
        ],
        check=True,
        timeout=30,
    )
    return dest


def test_pkce_and_vod_offset_alignment() -> None:
    verifier, challenge = generate_pkce_pair()
    assert len(verifier) >= 43
    assert "=" not in challenge
    url = build_authorize_url("cid_1", "http://localhost:8765/cb", "st_1", challenge)
    assert "code_challenge_method=S256" in url
    assert "scope=user%3Aread+channel%3Aread+chat%3Awrite" in url

    # TuckFeed started 15s after Kick stream started -> offset 30s maps to 45s on Kick VOD.
    aligned = align_vod_offset(30.0, "2026-12-11T10:00:15Z", "2026-12-11T10:00:00Z")
    assert aligned == 45.0

    # Kick API returns Go zero-time when offline -> must ignore and return TuckFeed offset.
    assert align_vod_offset(30.0, "2026-12-11T10:00:15Z", "0001-01-01T00:00:00Z") == 30.0


@respx.mock
def test_kick_api_client_happy_and_error_paths() -> None:
    respx.post(KICK_TOKEN_URL).mock(
        return_value=httpx.Response(
            200,
            json={"access_token": "tok_live", "refresh_token": "ref_1", "expires_in": 3600},
        )
    )
    respx.get(f"{KICK_API_BASE}/channels").mock(
        return_value=httpx.Response(
            200,
            json={
                "data": [
                    {
                        "broadcaster_user_id": 999,
                        "slug": "krish_live",
                        "stream_title": "Ranked Mobile Grind",
                        "stream": {"is_live": True, "start_time": "2026-12-11T10:00:00Z"},
                    }
                ]
            },
        )
    )
    respx.post(f"{KICK_API_BASE}/chat").mock(
        return_value=httpx.Response(200, json={"data": {"is_sent": True}})
    )

    with KickApiClient() as api:
        tokens = api.exchange_code("cid", "csec", "http://localhost/cb", "code1", "ver1")
        assert tokens["access_token"] == "tok_live"
        ch = api.get_channel("krish_live")
        assert ch.broadcaster_user_id == 999
        assert ch.is_live is True
        chat_res = api.send_chat_message(999, "Clip ready!")
        assert chat_res["data"]["is_sent"] is True

    respx.get(f"{KICK_API_BASE}/channels").mock(
        return_value=httpx.Response(401, json={"message": "Unauthorized"})
    )
    with KickApiClient(access_token="bad_tok") as bad_api:
        with pytest.raises(httpx.HTTPStatusError):
            bad_api.get_channel("krish_live")


def test_cut_final_mp4_and_publish_queue_lifecycle(tmp_path) -> None:
    seg_path = _build_local_ts(tmp_path / "seg_00000.ts", duration_sec=12)
    seg = SegmentRecord(filename="seg_00000.ts", path=seg_path, start_sec=0.0, end_sec=12.0)

    mp4 = cut_final_mp4(
        [seg],
        start_sec=0.0,
        end_sec=11.0,
        out_path=tmp_path / "out" / "clip_0_11.mp4",
        workdir=tmp_path / "work",
    )
    assert mp4.is_file() and mp4.stat().st_size > 1000

    cue = KickClipCue(
        clip_id="clip_0_11",
        start_sec=0.0,
        end_sec=11.0,
        duration_sec=11.0,
        title="Insane Play",
        hook_reason="Audio + scene burst",
        confidence=0.9,
        triggers=["audio_rms_spike"],
        kick_vod_timestamp="00:00:00",
        kick_vod_end_timestamp="00:00:11",
        local_mp4_path=mp4,
    )
    pub = LocalQueuePublisher(tmp_path / "out", notify=False, clipboard=False)
    pub.publish_cue(cue)

    assert (tmp_path / "out" / "publish_guide.md").is_file()
    loaded = load_queue(tmp_path / "out" / "publish_queue.json")
    assert len(loaded) == 1
    assert loaded[0].status == CueStatus.PENDING

    updated = mark_cue_status(tmp_path / "out", "clip_0_11", CueStatus.PUBLISHED)
    assert updated.status == CueStatus.PUBLISHED

    with pytest.raises(NotImplementedError, match="KickDevDocs#71"):
        KickApiClipPublisher().publish_cue(cue)


def test_cut_final_mp4_spans_multi_segment_boundary_verified_with_ffprobe(
    tmp_path: Path,
) -> None:
    seg0 = _build_local_ts(tmp_path / "seg_00000.ts", duration_sec=10)
    seg1 = _build_local_ts(tmp_path / "seg_00001.ts", duration_sec=10)
    recs = [
        SegmentRecord(filename="seg_00000.ts", path=seg0, start_sec=0.0, end_sec=10.0),
        SegmentRecord(filename="seg_00001.ts", path=seg1, start_sec=10.0, end_sec=20.0),
    ]

    out_mp4 = cut_final_mp4(
        recs,
        start_sec=5.0,
        end_sec=17.0,
        out_path=tmp_path / "out" / "cross_seg.mp4",
        workdir=tmp_path / "work",
    )
    assert out_mp4.is_file()

    probe = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type",
            "-of",
            "json",
            str(out_mp4),
        ],
        capture_output=True,
        text=True,
        check=True,
        timeout=10,
    )
    import json

    info = json.loads(probe.stdout)
    codec_types = {st["codec_type"] for st in info["streams"]}
    dur = float(info["format"]["duration"])
    assert codec_types == {"video", "audio"}
    assert 10.5 <= dur <= 13.5


def test_capture_localhost_callback_receives_code_and_validates_state() -> None:
    import socket

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]

    redirect_uri = f"http://localhost:{port}/callback"
    expected_state = "state_xyz_123"

    def _hit_callback() -> None:
        import time

        for _ in range(20):
            try:
                urllib.request.urlopen(
                    f"http://127.0.0.1:{port}/callback?code=auth_code_99&state={expected_state}",
                    timeout=2,
                ).read()
                return
            except OSError:
                time.sleep(0.05)

    t = threading.Thread(target=_hit_callback, daemon=True)
    t.start()
    captured = capture_localhost_callback(redirect_uri, timeout_sec=5.0)
    t.join(timeout=2.0)

    assert captured is not None
    assert extract_oauth_code(captured, expected_state) == "auth_code_99"
    with pytest.raises(ValueError, match="state mismatch"):
        extract_oauth_code(captured, "wrong_state")


def test_save_and_load_app_config_sets_private_permissions(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    cfg_path = tmp_path / "kick-clipper" / "app.json"
    saved = save_app_config("cid_test", "sec_test", channel_slug="krish", path=cfg_path)
    assert saved == cfg_path
    assert (cfg_path.parent.stat().st_mode & 0o777) == 0o700
    assert (cfg_path.stat().st_mode & 0o777) == 0o600
    loaded = load_app_config(cfg_path)
    assert loaded is not None
    assert loaded["client_id"] == "cid_test"
    assert loaded["channel_slug"] == "krish"


def test_extract_oauth_code_reports_oauth_error_and_align_handles_naive_iso() -> None:
    with pytest.raises(ValueError, match="OAuth authorization failed: access_denied"):
        extract_oauth_code(
            "http://localhost:8765/callback?error=access_denied&error_description=User+denied",
            "expected_st",
        )
    assert align_vod_offset(30.0, "2026-12-15T10:01:00", "2026-12-15T10:00:00Z") == 90.0


def test_publisher_escapes_markdown_cells_and_locks_queue(tmp_path: Path) -> None:
    out_dir = tmp_path / "clips"
    pub = LocalQueuePublisher(out_dir, notify=False, clipboard=False)
    cue = KickClipCue(
        clip_id="clip_0_15",
        start_sec=0.0,
        end_sec=15.0,
        duration_sec=15.0,
        title="Insane | Clutch\nPlay",
        hook_reason="Loud | Call\nWin",
        confidence=0.9,
        triggers=["manual_mark"],
        kick_vod_timestamp="00:00:00",
        kick_vod_end_timestamp="00:00:15",
        local_mp4_path=out_dir / "clip_0_15.mp4",
    )
    pub.publish_cue(cue)
    guide = (out_dir / "publish_guide.md").read_text(encoding="utf-8")
    assert "Insane \\| Clutch Play" in guide
    assert "Loud \\| Call Win" in guide
    assert len(load_queue(out_dir / "publish_queue.json")) == 1


def test_private_json_rejects_symlinks_and_insecure_perms(tmp_path: Path) -> None:
    from kick_clipper.kick_api import load_tokens, save_tokens

    tok = tmp_path / "tokens.json"
    save_tokens({"access_token": "tok"}, tok)
    assert load_tokens(tok) == {"access_token": "tok"}

    tok.chmod(0o644)
    with pytest.raises(PermissionError, match="0600"):
        load_tokens(tok)

    sym = tmp_path / "sym_tokens.json"
    sym.symlink_to(tok)
    with pytest.raises(PermissionError, match="symlink"):
        load_tokens(sym)


def test_concurrent_queue_lock_preserves_all_cues_and_handles_missing_lookup(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from kick_clipper.publisher import copy_to_clipboard, send_desktop_notification

    out_dir = tmp_path / "conc_clips"
    barrier = threading.Barrier(4)

    def _worker(idx: int) -> None:
        pub = LocalQueuePublisher(out_dir, notify=False, clipboard=False)
        cue = KickClipCue(
            clip_id=f"clip_{idx}_{idx + 10}",
            start_sec=float(idx * 10),
            end_sec=float(idx * 10 + 10),
            duration_sec=10.0,
            title=f"Play #{idx}",
            hook_reason="Concurrent save",
            confidence=0.9,
            triggers=["manual_mark"],
            kick_vod_timestamp="00:00:00",
            kick_vod_end_timestamp="00:00:10",
            local_mp4_path=out_dir / f"clip_{idx}.mp4",
        )
        barrier.wait(timeout=3.0)
        pub.publish_cue(cue)

    threads = [threading.Thread(target=_worker, args=(i,)) for i in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=5.0)

    assert len(load_queue(out_dir / "publish_queue.json")) == 4
    with pytest.raises(LookupError):
        mark_cue_status(out_dir, "missing_clip", CueStatus.PUBLISHED)

    monkeypatch.setattr("kick_clipper.publisher.shutil.which", lambda _cmd: "/usr/bin/true")
    monkeypatch.setattr(
        "kick_clipper.publisher.subprocess.run",
        lambda *a, **kw: (_ for _ in ()).throw(subprocess.TimeoutExpired(["x"], 5)),
    )
    assert copy_to_clipboard("hi") is False
    assert send_desktop_notification("t", "b") is False
