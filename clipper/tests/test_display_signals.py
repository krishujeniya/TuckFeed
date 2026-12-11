"""Tests for ffmpeg display scdet + audio astats signal analysis and artifact generation."""

from __future__ import annotations

import subprocess
from pathlib import Path

from kick_clipper.display_signals import (
    SegmentSignal,
    analyze_segment_signals,
    build_candidate_window,
    parse_astats_output,
    parse_scdet_output,
    prepare_agy_artifacts,
    resolve_ffmpeg_bin,
)
from kick_clipper.models import SegmentRecord, TimeInterval


def _make_synthetic_ts(dest: Path, duration_sec: int = 12) -> Path:
    ff = resolve_ffmpeg_bin()
    # Combine a scene jump halfway through + loud 880Hz audio burst in the second half.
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
            f"testsrc=size=320x180:rate=30:duration={duration_sec // 2}",
            "-f",
            "lavfi",
            "-i",
            f"smptebars=size=320x180:rate=30:duration={duration_sec // 2}",
            "-f",
            "lavfi",
            "-i",
            f"anullsrc=r=48000:cl=stereo:d={duration_sec // 2}",
            "-f",
            "lavfi",
            "-i",
            f"sine=frequency=880:sample_rate=48000:duration={duration_sec // 2}",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0[v];[3:a]volume=5.0[loud];[2:a][loud]concat=n=2:v=0:a=1[a]",
            "-map",
            "[v]",
            "-map",
            "[a]",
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


def test_parse_scdet_and_astats_extract_peaks() -> None:
    scd_log = (
        "frame:0 pts:0 pts_time:0.0\n"
        "lavfi.scd.mafd=0.0\n"
        "lavfi.scd.score=0.0\n"
        "frame:1 pts:1 pts_time:4.25\n"
        "lavfi.scd.mafd=5.5\n"
        "lavfi.scd.score=14.2\n"
        "frame:2 pts:2 pts_time:6.50\n"
        "lavfi.scd.mafd=4.2\n"
        "lavfi.scd.score=9.1\n"
    )
    cuts, max_scd, mean_mafd, vis_peak = parse_scdet_output(scd_log, base_start_sec=20.0)
    assert cuts == 2
    assert max_scd == 14.2
    assert round(mean_mafd, 2) == 3.23
    assert vis_peak == 24.25

    aud_log = (
        "frame:0 pts:0 pts_time:1.0\n"
        "lavfi.astats.Overall.RMS_level=-inf\n"
        "frame:1 pts:1 pts_time:5.0\n"
        "lavfi.astats.Overall.RMS_level=-9.4\n"
    )
    peak_db, mean_db, aud_peak = parse_astats_output(aud_log, base_start_sec=20.0)
    assert peak_db == -9.4
    assert mean_db == -9.4
    assert aud_peak == 25.0


def test_analyze_real_synthetic_ts_builds_candidate_and_agy_preview(tmp_path: Path) -> None:
    seg_path = _make_synthetic_ts(tmp_path / "seg_00000.ts", duration_sec=12)
    seg = SegmentRecord(filename="seg_00000.ts", path=seg_path, start_sec=0.0, end_sec=12.0)

    sig = analyze_segment_signals(seg)
    assert sig.peak_rms_db > -15.0
    assert sig.max_scd_score > 8.0

    cand = build_candidate_window(
        recent_segments=[seg],
        signal=sig,
        manual_marks=[],
        blocked_intervals=[],
    )
    assert cand is not None
    assert "audio_rms_spike" in cand.triggers
    assert cand.duration_sec >= 10.0

    sheet, preview = prepare_agy_artifacts(cand, tmp_path / "work")
    assert sheet.is_file() and sheet.stat().st_size > 1000
    assert preview.is_file() and preview.stat().st_size > 1000


def test_build_candidate_window_drops_fully_blocked_coming_soon_segment(tmp_path: Path) -> None:
    seg = SegmentRecord(
        filename="seg_00001.ts",
        path=tmp_path / "seg_00001.ts",
        start_sec=20.0,
        end_sec=40.0,
    )
    sig = SegmentSignal(
        filename="seg_00001.ts",
        start_sec=20.0,
        end_sec=40.0,
        scene_cuts=4,
        max_scd_score=25.0,
        mean_scd_mafd=5.0,
        peak_visual_sec=28.0,
        peak_rms_db=-10.0,
        mean_rms_db=-18.0,
        peak_audio_sec=28.0,
    )
    blocked = [TimeInterval(start_sec=18.0, end_sec=35.0)]

    # Only 5 seconds remain unblocked (< 10s Kick minimum) -> must be dropped.
    assert (
        build_candidate_window([seg], sig, manual_marks=[28.0], blocked_intervals=blocked) is None
    )


def test_auto_agy_evaluates_active_segment_without_manual_mark_and_skips_dead_air(
    tmp_path: Path,
) -> None:
    seg = SegmentRecord(
        filename="seg_00002.ts",
        path=tmp_path / "seg_00002.ts",
        start_sec=40.0,
        end_sec=60.0,
    )
    steady_gameplay = SegmentSignal(
        filename="seg_00002.ts",
        start_sec=40.0,
        end_sec=60.0,
        scene_cuts=0,
        max_scd_score=4.5,
        mean_scd_mafd=1.2,
        peak_visual_sec=48.0,
        peak_rms_db=-26.0,
        mean_rms_db=-29.0,
        peak_audio_sec=49.0,
    )
    auto_cand = build_candidate_window(
        [seg],
        steady_gameplay,
        manual_marks=[],
        blocked_intervals=[],
        auto_agy=True,
    )
    assert auto_cand is not None
    assert auto_cand.triggers == ["auto_agy_scan"]
    assert (
        build_candidate_window(
            [seg],
            steady_gameplay,
            manual_marks=[],
            blocked_intervals=[],
            auto_agy=False,
        )
        is None
    )

    dead_air = SegmentSignal(
        filename="seg_00002.ts",
        start_sec=40.0,
        end_sec=60.0,
        scene_cuts=0,
        max_scd_score=0.0,
        mean_scd_mafd=0.02,
        peak_visual_sec=40.0,
        peak_rms_db=-80.0,
        mean_rms_db=-85.0,
        peak_audio_sec=40.0,
    )
    assert (
        build_candidate_window(
            [seg], dead_air, manual_marks=[], blocked_intervals=[], auto_agy=True
        )
        is None
    )
