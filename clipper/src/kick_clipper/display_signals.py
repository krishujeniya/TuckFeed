"""Deterministic display (scdet) and audio (astats) signal analysis via ffmpeg."""

from __future__ import annotations

import math
import os
import re
import shutil
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path

from kick_clipper.models import (
    KICK_MAX_CLIP_SEC,
    KICK_MIN_CLIP_SEC,
    CandidateWindow,
    SegmentRecord,
    TimeInterval,
)
from kick_clipper.tuckfeed_watch import subtract_intervals

_SCD_SCORE_RE = re.compile(r"lavfi\.scd\.score=([0-9]+(?:\.[0-9]+)?)")
_SCD_MAFD_RE = re.compile(r"lavfi\.scd\.mafd=([0-9]+(?:\.[0-9]+)?)")
_PTS_TIME_RE = re.compile(r"pts_time:([0-9]+(?:\.[0-9]+)?)")
_RMS_RE = re.compile(r"lavfi\.astats\.Overall\.RMS_level=(-?[0-9]+(?:\.[0-9]+)?|-inf)")


@dataclass(frozen=True)
class SegmentSignal:
    filename: str
    start_sec: float
    end_sec: float
    scene_cuts: int
    max_scd_score: float
    mean_scd_mafd: float
    peak_visual_sec: float
    peak_rms_db: float
    mean_rms_db: float
    peak_audio_sec: float


def resolve_ffmpeg_bin() -> str:
    env_bin = os.environ.get("TUCKFEED_FFMPEG", "").strip()
    if env_bin and Path(env_bin).is_file():
        return env_bin
    found = shutil.which("ffmpeg")
    if found:
        return found
    for cand in (
        "/usr/bin/ffmpeg",
        "/usr/local/bin/ffmpeg",
        "/snap/ffmpeg-2404/current/usr/bin/ffmpeg",
    ):
        if Path(cand).is_file():
            return cand
    return "ffmpeg"


def _ffmpeg_env(ffmpeg_bin: str) -> dict[str, str]:
    env = os.environ.copy()
    if "/snap/ffmpeg-2404/" in ffmpeg_bin:
        snap_root = "/snap/ffmpeg-2404/current"
        ld_paths = [
            f"{snap_root}/usr/lib",
            f"{snap_root}/usr/lib/x86_64-linux-gnu",
        ]
        prev = env.get("LD_LIBRARY_PATH", "")
        env["LD_LIBRARY_PATH"] = ":".join(ld_paths + ([prev] if prev else []))
    return env


def _escape_filter_value(val: str) -> str:
    return (
        val.replace("\\", "\\\\")
        .replace(":", "\\:")
        .replace("'", "\\'")
        .replace(",", "\\,")
        .replace(";", "\\;")
        .replace("[", "\\[")
        .replace("]", "\\]")
    )


def _normalize_pts(raw_pts: float, first_pts: float | None, base_start_sec: float) -> float:
    if first_pts is not None and base_start_sec > 1.0 and first_pts >= base_start_sec - 2.0:
        return max(0.0, raw_pts - first_pts)
    return raw_pts


def parse_scdet_output(text: str, base_start_sec: float) -> tuple[int, float, float, float]:
    """Parse ffmpeg scdet metadata output into (cuts, max_score, mean_mafd, peak_sec)."""
    scene_cuts = 0
    max_score = 0.0
    mafd_vals: list[float] = []
    first_pts: float | None = None
    current_pts = 0.0
    peak_sec = base_start_sec

    for line in text.splitlines():
        pts_m = _PTS_TIME_RE.search(line)
        if pts_m:
            raw_pts = float(pts_m.group(1))
            if first_pts is None:
                first_pts = raw_pts
            current_pts = _normalize_pts(raw_pts, first_pts, base_start_sec)
            continue
        mafd_m = _SCD_MAFD_RE.search(line)
        if mafd_m:
            mafd_vals.append(float(mafd_m.group(1)))
            continue
        score_m = _SCD_SCORE_RE.search(line)
        if score_m:
            score = float(score_m.group(1))
            if score >= 8.0:
                scene_cuts += 1
            if score > max_score:
                max_score = score
                peak_sec = base_start_sec + current_pts

    mean_mafd = sum(mafd_vals) / len(mafd_vals) if mafd_vals else 0.0
    return scene_cuts, max_score, mean_mafd, peak_sec


def parse_astats_output(text: str, base_start_sec: float) -> tuple[float, float, float]:
    """Parse ffmpeg astats Overall.RMS_level output into (peak_db, mean_db, peak_sec)."""
    rms_vals: list[float] = []
    first_pts: float | None = None
    current_pts = 0.0
    peak_db = -90.0
    peak_sec = base_start_sec

    for line in text.splitlines():
        pts_m = _PTS_TIME_RE.search(line)
        if pts_m:
            raw_pts = float(pts_m.group(1))
            if first_pts is None:
                first_pts = raw_pts
            current_pts = _normalize_pts(raw_pts, first_pts, base_start_sec)
            continue
        rms_m = _RMS_RE.search(line)
        if rms_m:
            raw = rms_m.group(1)
            if raw == "-inf":
                continue
            val = float(raw)
            if math.isfinite(val) and val > -85.0:
                rms_vals.append(val)
                if val > peak_db:
                    peak_db = val
                    peak_sec = base_start_sec + current_pts

    mean_db = sum(rms_vals) / len(rms_vals) if rms_vals else -90.0
    return peak_db, mean_db, peak_sec


def low_priority_preexec() -> None:
    """Lower CPU priority (nice 19) so clipping never starves live streaming."""
    try:
        os.nice(19)
    except OSError:
        pass


def analyze_segment_signals(
    seg: SegmentRecord,
    ffmpeg_bin: str | None = None,
) -> SegmentSignal:
    """Single-pass low-RAM (-threads 1, 320px scdet + astats) signal measurement."""
    ff = ffmpeg_bin or resolve_ffmpeg_bin()
    ff_env = _ffmpeg_env(ff)
    with tempfile.TemporaryDirectory(prefix="kc_sig_") as tmpdir:
        scd_file = Path(tmpdir) / "scd.txt"
        scd_escaped = _escape_filter_value(str(scd_file))
        proc = subprocess.run(
            [
                ff,
                "-hide_banner",
                "-loglevel",
                "error",
                "-threads",
                "1",
                "-i",
                str(seg.path),
                "-threads",
                "1",
                "-vf",
                f"fps=2,scale=320:-1,scdet=threshold=8,metadata=print:file={scd_escaped}",
                "-af",
                "astats=metadata=1:reset=1,ametadata=print:key=lavfi.astats.Overall.RMS_level:file=-",
                "-f",
                "null",
                "-",
            ],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
            env=ff_env,
            preexec_fn=low_priority_preexec,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"ffmpeg signal analysis failed (rc={proc.returncode}): {proc.stderr.strip()}"
            )
        scd_text = scd_file.read_text(encoding="utf-8") if scd_file.is_file() else ""
    cuts, max_scd, mean_mafd, peak_vis = parse_scdet_output(scd_text, seg.start_sec)
    peak_rms, mean_rms, peak_aud = parse_astats_output(proc.stdout, seg.start_sec)

    return SegmentSignal(
        filename=seg.filename,
        start_sec=seg.start_sec,
        end_sec=seg.end_sec,
        scene_cuts=cuts,
        max_scd_score=max_scd,
        mean_scd_mafd=mean_mafd,
        peak_visual_sec=peak_vis,
        peak_rms_db=peak_rms,
        mean_rms_db=mean_rms,
        peak_audio_sec=peak_aud,
    )


def build_candidate_window(
    recent_segments: list[SegmentRecord],
    signal: SegmentSignal,
    manual_marks: list[float],
    blocked_intervals: list[TimeInterval],
    baseline_rms_db: float = -28.0,
    auto_agy: bool = True,
    min_start_sec: float | None = None,
) -> CandidateWindow | None:
    """Decide whether a newly closed segment warrants agy -p display evaluation."""
    if not recent_segments:
        return None

    marks_in_seg = [m for m in manual_marks if signal.start_sec - 5.0 <= m <= signal.end_sec + 5.0]
    has_mark = len(marks_in_seg) > 0
    audio_burst = signal.peak_rms_db >= max(-24.0, baseline_rms_db + 6.0)
    display_burst = (
        signal.scene_cuts >= 2 or signal.max_scd_score >= 12.0 or signal.mean_scd_mafd >= 3.5
    )

    triggers: list[str] = []
    score = 0.0
    if has_mark:
        triggers.append("manual_mark")
        score += 1.0
    if audio_burst:
        triggers.append("audio_rms_spike")
        score += min(0.6, max(0.2, (signal.peak_rms_db - baseline_rms_db) / 20.0))
    if display_burst:
        triggers.append("display_action")
        score += min(0.6, 0.25 + signal.scene_cuts * 0.1)

    if not triggers:
        dead_air = signal.mean_rms_db <= -65.0 and signal.mean_scd_mafd <= 0.15
        if not auto_agy or dead_air:
            return None
        triggers.append("auto_agy_scan")
        score = 0.45

    raw_start = recent_segments[0].start_sec
    raw_end = recent_segments[-1].end_sec
    if min_start_sec is not None:
        raw_start = max(raw_start, min_start_sec)
    if raw_end - raw_start > KICK_MAX_CLIP_SEC:
        raw_start = max(raw_start, raw_end - KICK_MAX_CLIP_SEC)
    if raw_end - raw_start < KICK_MIN_CLIP_SEC:
        return None

    clean_slices = subtract_intervals(
        TimeInterval(start_sec=raw_start, end_sec=raw_end),
        blocked_intervals,
    )
    valid_slices = [sl for sl in clean_slices if sl.duration_sec >= KICK_MIN_CLIP_SEC]
    if not valid_slices:
        return None

    # Pick the longest unblocked live slice overlapping the peak/mark.
    anchor = marks_in_seg[0] if marks_in_seg else signal.peak_audio_sec
    chosen = max(
        valid_slices,
        key=lambda sl: (sl.start_sec <= anchor <= sl.end_sec, sl.duration_sec),
    )

    covered_segs = [
        s for s in recent_segments if s.end_sec > chosen.start_sec and s.start_sec < chosen.end_sec
    ]
    if not covered_segs:
        return None

    return CandidateWindow(
        window_id=f"win_{int(chosen.start_sec)}_{int(chosen.end_sec)}",
        start_sec=round(chosen.start_sec, 3),
        end_sec=round(chosen.end_sec, 3),
        score=round(min(1.0, score), 3),
        triggers=triggers,
        segment_paths=[s.path for s in covered_segs],
        segment_base_sec=covered_segs[0].start_sec,
        has_manual_mark=has_mark,
        scene_cuts=signal.scene_cuts,
        peak_rms_db=round(signal.peak_rms_db, 2),
    )


def write_concat_manifest(segment_paths: list[Path], dest: Path) -> Path:
    lines = ["ffconcat version 1.0"]
    for path in segment_paths:
        resolved = str(path.resolve())
        if "\n" in resolved or "\r" in resolved:
            raise ValueError(f"Unsafe newline in segment path: {resolved!r}")
        escaped = resolved.replace("'", "'\\''")
        lines.append(f"file '{escaped}'")
    dest.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return dest


def prepare_agy_artifacts(
    window: CandidateWindow,
    workdir: Path,
    ffmpeg_bin: str | None = None,
) -> tuple[Path, Path]:
    """Create a 1fps visual contact-sheet JPEG and compact 640p preview MP4 for agy -p."""
    ff = ffmpeg_bin or resolve_ffmpeg_bin()
    ff_env = _ffmpeg_env(ff)
    workdir.mkdir(parents=True, exist_ok=True)
    concat_file = write_concat_manifest(
        window.segment_paths,
        workdir / f"{window.window_id}.ffconcat",
    )
    rel_start = max(0.0, window.start_sec - window.segment_base_sec)
    duration = max(KICK_MIN_CLIP_SEC, min(KICK_MAX_CLIP_SEC, window.duration_sec))

    contact_sheet = workdir / f"{window.window_id}_display.jpg"
    preview_mp4 = workdir / f"{window.window_id}_preview.mp4"

    cols = 5
    frames = min(25, max(5, int(math.ceil(duration / 2.0))))
    rows = max(1, math.ceil(frames / cols))
    fps_rate = max(0.05, round(frames / duration, 4))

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
            str(concat_file),
            "-threads",
            "1",
            "-ss",
            f"{rel_start:.3f}",
            "-t",
            f"{duration:.3f}",
            "-vf",
            f"fps={fps_rate},scale=320:-1,tile={cols}x{rows}",
            "-frames:v",
            "1",
            "-q:v",
            "4",
            str(contact_sheet),
        ],
        check=True,
        timeout=45,
        env=ff_env,
        preexec_fn=low_priority_preexec,
    )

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
            str(concat_file),
            "-threads",
            "2",
            "-ss",
            f"{rel_start:.3f}",
            "-t",
            f"{duration:.3f}",
            "-vf",
            "scale=640:-2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "29",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            "-movflags",
            "+faststart",
            str(preview_mp4),
        ],
        check=True,
        timeout=60,
        env=ff_env,
        preexec_fn=low_priority_preexec,
    )
    return contact_sheet, preview_mp4
