"""Tests for agy CLI multimodal judge, structured parsing, and Kick bounds clamping."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest

from kick_clipper.agy_judge import (
    clamp_clip_bounds,
    judge_candidate_with_agy,
    parse_agy_output,
)
from kick_clipper.models import CandidateWindow, ClipVerdict


def _sample_window(start: float = 100.0, end: float = 160.0) -> CandidateWindow:
    return CandidateWindow(
        window_id=f"win_{int(start)}_{int(end)}",
        start_sec=start,
        end_sec=end,
        score=0.9,
        triggers=["manual_mark", "display_action"],
        segment_paths=[Path("/tmp/seg_00005.ts")],
        segment_base_sec=start,
        has_manual_mark=True,
        scene_cuts=3,
        peak_rms_db=-12.0,
    )


def test_parse_agy_output_handles_structured_envelope_and_error() -> None:
    raw_resp = json.dumps(
        {
            "keep": True,
            "start_offset_sec": 5.0,
            "end_offset_sec": 32.0,
            "kick_title": "1v4 Clutch",
            "hook_reason": "Squad wipe",
            "confidence": 0.92,
        }
    )
    envelope = json.dumps(
        {
            "conversation_id": "abc",
            "status": "SUCCESS",
            "response": raw_resp,
            "structured_output": {
                "keep": True,
                "start_offset_sec": 5.0,
                "end_offset_sec": 32.0,
                "kick_title": "1v4 Clutch",
                "hook_reason": "Squad wipe on screen",
                "confidence": 0.92,
            },
        }
    )
    verdict = parse_agy_output(envelope)
    assert verdict.keep is True
    assert verdict.kick_title == "1v4 Clutch"

    err_env = json.dumps({"status": "ERROR", "error": "model quota reached"})
    with pytest.raises(RuntimeError, match="quota"):
        parse_agy_output(err_env)


def test_clamp_clip_bounds_enforces_kick_min_max_and_cooldown() -> None:
    win = _sample_window(100.0, 300.0)

    short_verdict = ClipVerdict(
        keep=True,
        start_offset_sec=10.0,
        end_offset_sec=13.0,  # 3s < 10s Kick min -> must expand to 10s
        kick_title="Quick Snipe",
        hook_reason="Headshot snipe",
        confidence=0.8,
    )
    assert clamp_clip_bounds(short_verdict, win, last_approved_end_sec=None) == (106.5, 116.5)

    long_verdict = ClipVerdict(
        keep=True,
        start_offset_sec=0.0,
        end_offset_sec=195.0,  # > 180s Kick max -> must cap at 180s
        kick_title="Full Boss Fight",
        hook_reason="Full boss clear",
        confidence=0.9,
    )
    assert clamp_clip_bounds(long_verdict, win, last_approved_end_sec=None) == (100.0, 280.0)

    # Cooldown: last clip ended at 70.0 -> start 106.5 < 70 + 60 = 130 -> blocked.
    assert clamp_clip_bounds(short_verdict, win, last_approved_end_sec=70.0) is None

    # Rejected privacy/idle slate verdict -> None.
    drop_verdict = ClipVerdict(
        keep=False,
        start_offset_sec=0.0,
        end_offset_sec=15.0,
        kick_title="Coming Soon Slate",
        hook_reason="Privacy screen visible",
        confidence=0.95,
    )
    assert clamp_clip_bounds(drop_verdict, win, last_approved_end_sec=None) is None


def test_judge_candidate_with_agy_invokes_cli_with_print_flag(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    recorded_cmd: list[str] = []

    def fake_run(cmd: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
        recorded_cmd.extend(cmd)
        payload = {
            "status": "SUCCESS",
            "structured_output": {
                "keep": True,
                "start_offset_sec": 12.0,
                "end_offset_sec": 42.0,
                "kick_title": "Last Second Win",
                "hook_reason": "Final round clutch",
                "confidence": 0.91,
            },
        }
        return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(payload), stderr="")

    monkeypatch.setattr(subprocess, "run", fake_run)
    win = _sample_window()
    verdict = judge_candidate_with_agy(
        window=win,
        contact_sheet=tmp_path / "sheet.jpg",
        preview_mp4=tmp_path / "prev.mp4",
        workdir=tmp_path,
        model="gemini-4-hydrogen-medium",
    )

    assert verdict.keep is True
    assert verdict.kick_title == "Last Second Win"
    assert "--model" in recorded_cmd
    assert "gemini-4-hydrogen-medium" in recorded_cmd
    assert "--mode" in recorded_cmd
    assert "plan" in recorded_cmd
    assert "--sandbox" in recorded_cmd
    assert any(arg.startswith("--print=") for arg in recorded_cmd)
    assert "--effort" not in recorded_cmd


def test_agy_judge_negative_paths_and_response_string_fallback(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    inner = json.dumps(
        {
            "keep": True,
            "start_offset_sec": 2.0,
            "end_offset_sec": 18.0,
            "kick_title": "Fallback Parse",
            "hook_reason": "Parsed from response string",
            "confidence": 0.85,
        }
    )
    fallback_env = json.dumps({"status": "SUCCESS", "response": inner})
    assert parse_agy_output(fallback_env).kick_title == "Fallback Parse"

    with pytest.raises(ValueError, match="empty"):
        parse_agy_output("   ")

    # Window shorter than 10s Kick minimum cannot produce a clip.
    short_win = _sample_window(10.0, 18.0)
    assert (
        clamp_clip_bounds(parse_agy_output(fallback_env), short_win, last_approved_end_sec=None)
        is None
    )

    monkeypatch.setattr(
        subprocess,
        "run",
        lambda cmd, **kwargs: subprocess.CompletedProcess(cmd, 2, stdout="", stderr="bad flag"),
    )
    with pytest.raises(RuntimeError, match="exit 2"):
        judge_candidate_with_agy(
            window=_sample_window(),
            contact_sheet=tmp_path / "s.jpg",
            preview_mp4=tmp_path / "p.mp4",
            workdir=tmp_path,
        )


def test_parse_agy_output_skips_null_structured_output_and_uses_result() -> None:
    inner = json.dumps(
        {
            "keep": True,
            "start_offset_sec": 1.0,
            "end_offset_sec": 22.0,
            "kick_title": "Null Structured Output Fallback",
            "hook_reason": "Valid JSON in result field",
            "confidence": 0.9,
        }
    )
    env = json.dumps({"status": "SUCCESS", "structured_output": None, "result": inner})
    verdict = parse_agy_output(env)
    assert verdict.keep is True
    assert verdict.kick_title == "Null Structured Output Fallback"
