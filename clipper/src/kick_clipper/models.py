"""Pydantic domain models and Kick clip-constraint invariants."""

from __future__ import annotations

from enum import StrEnum
from pathlib import Path
from typing import Literal

from pydantic import BaseModel, Field, model_validator

KICK_MIN_CLIP_SEC = 10.0
KICK_MAX_CLIP_SEC = 180.0
KICK_CLIP_COOLDOWN_SEC = 60.0

PRIVATE_SCENES = frozenset({1, 2, 3})  # coming_soon, intro, outro


class SceneEvent(BaseModel):
    type: Literal["stream_start", "scene", "mark", "stream_stop"]
    offset_sec: float = Field(ge=0.0)
    ts_ms: int = Field(ge=0)
    scene: int | None = None
    label: str | None = None
    note: str | None = None


class SegmentRecord(BaseModel):
    filename: str
    path: Path
    start_sec: float = Field(ge=0.0)
    end_sec: float = Field(gt=0.0)

    @property
    def duration_sec(self) -> float:
        return max(0.0, self.end_sec - self.start_sec)


class TimeInterval(BaseModel):
    start_sec: float = Field(ge=0.0)
    end_sec: float = Field(gt=0.0)

    @model_validator(mode="after")
    def _check_order(self) -> TimeInterval:
        if self.end_sec <= self.start_sec:
            raise ValueError("end_sec must be greater than start_sec")
        return self

    @property
    def duration_sec(self) -> float:
        return self.end_sec - self.start_sec


class CandidateWindow(BaseModel):
    window_id: str
    start_sec: float = Field(ge=0.0)
    end_sec: float = Field(gt=0.0)
    score: float = Field(ge=0.0)
    triggers: list[str] = Field(default_factory=list)
    segment_paths: list[Path] = Field(default_factory=list)
    segment_base_sec: float = Field(ge=0.0)
    has_manual_mark: bool = False
    scene_cuts: int = Field(default=0, ge=0)
    peak_rms_db: float = -90.0

    @property
    def duration_sec(self) -> float:
        return max(0.0, self.end_sec - self.start_sec)


class ClipVerdict(BaseModel):
    """Structured JSON output expected from `agy -p --json-schema`."""

    keep: bool = Field(
        description=(
            "True only if the display and audio show an engaging highlight worth clipping on Kick."
        )
    )
    start_offset_sec: float = Field(
        ge=0.0,
        description=(
            "Refined clip start time in seconds relative to the provided candidate window start."
        ),
    )
    end_offset_sec: float = Field(
        gt=0.0,
        description=(
            "Refined clip end time in seconds relative to the provided candidate window start."
        ),
    )
    kick_title: str = Field(
        min_length=3,
        max_length=100,
        description="Punchy, accurate Kick Clip title describing what happens on screen.",
    )
    hook_reason: str = Field(
        min_length=3,
        max_length=240,
        description="Short factual explanation of the visual/audio highlight observed on display.",
    )
    confidence: float = Field(ge=0.0, le=1.0)


class CueStatus(StrEnum):
    PENDING = "pending"
    PUBLISHED = "published"
    SKIPPED = "skipped"


class KickClipCue(BaseModel):
    clip_id: str
    start_sec: float = Field(ge=0.0)
    end_sec: float = Field(gt=0.0)
    duration_sec: float = Field(ge=KICK_MIN_CLIP_SEC, le=KICK_MAX_CLIP_SEC)
    title: str = Field(min_length=3, max_length=100)
    hook_reason: str
    confidence: float = Field(ge=0.0, le=1.0)
    triggers: list[str] = Field(default_factory=list)
    kick_vod_timestamp: str
    kick_vod_end_timestamp: str
    local_mp4_path: Path | None = None
    status: CueStatus = CueStatus.PENDING
    kick_clip_url: str | None = None


def format_hms(seconds: float) -> str:
    total = max(0, int(seconds))
    h, rem = divmod(total, 3600)
    m, s = divmod(rem, 60)
    return f"{h:02d}:{m:02d}:{s:02d}"
