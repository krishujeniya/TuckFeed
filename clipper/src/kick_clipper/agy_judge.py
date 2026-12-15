"""agy CLI multimodal display & audio judge (zero external AI APIs)."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path

from kick_clipper.display_signals import low_priority_preexec
from kick_clipper.models import (
    KICK_CLIP_COOLDOWN_SEC,
    KICK_MAX_CLIP_SEC,
    KICK_MIN_CLIP_SEC,
    CandidateWindow,
    ClipVerdict,
)

DEFAULT_AGY_MODEL = "gemini-4-hydrogen-medium"


def resolve_agy_bin() -> str:
    found = shutil.which("agy")
    if found:
        return found
    local = Path.home() / ".local" / "bin" / "agy"
    if local.is_file():
        return str(local)
    return "agy"


def ensure_verdict_schema(workdir: Path) -> Path:
    workdir.mkdir(parents=True, exist_ok=True)
    schema_path = workdir / "clip_verdict.schema.json"
    schema_path.write_text(
        json.dumps(ClipVerdict.model_json_schema(), indent=2),
        encoding="utf-8",
    )
    return schema_path


def parse_agy_output(raw_stdout: str) -> ClipVerdict:
    """Parse direct or envelope JSON emitted by `agy --print --output-format json`."""
    stripped = raw_stdout.strip()
    if not stripped:
        raise ValueError("agy returned empty output")
    payload = json.loads(stripped)
    if isinstance(payload, dict):
        if payload.get("status") == "ERROR":
            raise RuntimeError(str(payload.get("error") or "agy returned ERROR status"))
        for key in ("structured_output", "result", "response", "data"):
            if key in payload and key not in ClipVerdict.model_fields:
                inner = payload[key]
                if inner is None or (isinstance(inner, str) and not inner.strip()):
                    continue
                if isinstance(inner, str):
                    payload = json.loads(inner)
                    break
                if isinstance(inner, dict):
                    payload = inner
                    break
    return ClipVerdict.model_validate(payload)


def build_judge_prompt(
    window: CandidateWindow,
    contact_sheet: Path,
    preview_mp4: Path,
) -> str:
    dur = round(window.duration_sec, 1)
    triggers = ", ".join(window.triggers)
    return (
        f"You are judging a live Kick.com stream candidate window ({dur}s long, "
        f"triggers: {triggers}, scene cuts: {window.scene_cuts}, "
        f"peak audio: {window.peak_rms_db} dBFS).\n"
        f"Inspect the display contact sheet at {contact_sheet} and "
        f"preview clip at {preview_mp4} using read_file.\n"
        "Rules:\n"
        "1. Set keep=false if the display shows a 'COMING SOON' / 'STARTING STREAM' / "
        "'THANKS FOR WATCHING' slate, a static/idle screen, or an accidental terminal screen.\n"
        "2. Otherwise set keep=true ONLY if there is a clear highlight moment worth clipping.\n"
        f"3. Pick start_offset_sec and end_offset_sec relative to 0..{dur}s "
        "so duration is between 10 and 180 seconds.\n"
        "4. Write a concise, exciting kick_title (3-100 chars) grounded in the display."
    )


def clamp_clip_bounds(
    verdict: ClipVerdict,
    window: CandidateWindow,
    last_approved_end_sec: float | None,
    cooldown_sec: float = KICK_CLIP_COOLDOWN_SEC,
) -> tuple[float, float] | None:
    """Convert window-relative verdict offsets into Kick-valid [start, end] stream seconds."""
    if not verdict.keep:
        return None
    if window.duration_sec < KICK_MIN_CLIP_SEC:
        return None

    abs_start = max(window.start_sec, window.start_sec + verdict.start_offset_sec)
    abs_end = min(window.end_sec, window.start_sec + verdict.end_offset_sec)
    if abs_end <= abs_start:
        abs_start = window.start_sec
        abs_end = min(window.end_sec, window.start_sec + min(45.0, window.duration_sec))

    dur = abs_end - abs_start
    if dur < KICK_MIN_CLIP_SEC:
        needed = KICK_MIN_CLIP_SEC - dur
        abs_start = max(window.start_sec, abs_start - needed / 2.0)
        abs_end = min(window.end_sec, abs_start + KICK_MIN_CLIP_SEC)
        if abs_end - abs_start < KICK_MIN_CLIP_SEC:
            abs_start = max(window.start_sec, abs_end - KICK_MIN_CLIP_SEC)
    elif dur > KICK_MAX_CLIP_SEC:
        abs_end = abs_start + KICK_MAX_CLIP_SEC

    if abs_end - abs_start < KICK_MIN_CLIP_SEC:
        return None
    if last_approved_end_sec is not None and abs_start < (last_approved_end_sec + cooldown_sec):
        return None
    return round(abs_start, 2), round(abs_end, 2)


def judge_candidate_with_agy(
    window: CandidateWindow,
    contact_sheet: Path,
    preview_mp4: Path,
    workdir: Path,
    model: str | None = None,
    timeout_sec: int = 90,
) -> ClipVerdict:
    """Invoke `agy -p` locally to evaluate display + audio and return a structured ClipVerdict."""
    agy_bin = resolve_agy_bin()
    chosen_model = model or os.environ.get("KICK_CLIPPER_AGY_MODEL", DEFAULT_AGY_MODEL)
    schema_path = ensure_verdict_schema(workdir)
    prompt = build_judge_prompt(window, contact_sheet, preview_mp4)

    proc = subprocess.run(
        [
            agy_bin,
            "--model",
            chosen_model,
            "--mode",
            "plan",
            "--sandbox",
            "--disable-slash-commands",
            "--output-format",
            "json",
            "--json-schema",
            str(schema_path),
            f"--print={prompt}",
        ],
        capture_output=True,
        text=True,
        timeout=timeout_sec,
        check=False,
        preexec_fn=low_priority_preexec,
    )
    if proc.returncode != 0:
        err = (proc.stderr or proc.stdout).strip()[:300]
        raise RuntimeError(f"agy -p failed (exit {proc.returncode}): {err}")
    return parse_agy_output(proc.stdout)
