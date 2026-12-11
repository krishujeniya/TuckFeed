"""Typer CLI entrypoints for kick-clipper."""

from __future__ import annotations

import os
import secrets
import time
import webbrowser
from pathlib import Path
from typing import Annotated

import typer
from rich.console import Console
from rich.table import Table

from kick_clipper.agy_judge import clamp_clip_bounds, judge_candidate_with_agy
from kick_clipper.display_signals import (
    analyze_segment_signals,
    build_candidate_window,
    prepare_agy_artifacts,
)
from kick_clipper.kick_api import (
    KickApiClient,
    align_vod_offset,
    build_authorize_url,
    capture_localhost_callback,
    extract_oauth_code,
    generate_pkce_pair,
    load_app_config,
    load_tokens,
    save_app_config,
    save_tokens,
)
from kick_clipper.models import (
    KICK_CLIP_COOLDOWN_SEC,
    CueStatus,
    KickClipCue,
    SegmentRecord,
    format_hms,
)
from kick_clipper.publisher import (
    LocalQueuePublisher,
    copy_to_clipboard,
    cut_final_mp4,
    load_queue,
    mark_cue_status,
)
from kick_clipper.tuckfeed_watch import (
    compute_private_intervals,
    extract_manual_marks,
    find_latest_session_dir,
    load_events,
    load_segments,
    load_session_metadata,
)

app = typer.Typer(
    help="Kick-only live stream clipper for TuckFeed via agy CLI and ffmpeg.",
    no_args_is_help=True,
)
console = Console()


def _resolve_session_and_out(
    session_dir: Path | None,
    output_dir: Path | None,
) -> tuple[Path, Path]:
    sess = session_dir or find_latest_session_dir()
    if sess is None or not sess.is_dir():
        raise typer.BadParameter(
            "No TuckFeed session directory found. "
            "Start `tuckfeed --record-session` or pass --session-dir."
        )
    out = output_dir or (sess / "clips_output")
    return sess, out


def _lookup_kick_stream_start(channel: str | None) -> tuple[str | None, int | None]:
    app_cfg = load_app_config() or {}
    slug = (
        channel or os.environ.get("KICK_CHANNEL_SLUG", "") or app_cfg.get("channel_slug", "")
    ).strip()
    tokens = load_tokens()
    if not slug or not tokens or not tokens.get("access_token"):
        return None, None
    try:
        with KickApiClient(access_token=tokens["access_token"]) as api:
            try:
                state = api.get_channel(slug)
            except Exception:
                refresh = tokens.get("refresh_token")
                cid = os.environ.get("KICK_CLIENT_ID") or app_cfg.get("client_id")
                csec = os.environ.get("KICK_CLIENT_SECRET") or app_cfg.get("client_secret")
                if not (refresh and cid and csec):
                    raise
                refreshed = api.refresh_access_token(cid, csec, refresh)
                save_tokens(refreshed)
                state = api.get_channel(slug)
            return state.start_time, state.broadcaster_user_id
    except Exception as exc:  # noqa: BLE001
        console.print(f"[yellow][warn] Kick channel lookup skipped: {exc}[/yellow]")
        return None, None


def _process_segment_batch(
    seg: SegmentRecord,
    all_segments: list[SegmentRecord],
    session_dir: Path,
    output_dir: Path,
    kick_start_iso: str | None,
    broadcaster_id: int | None,
    announce_chat: bool,
    model: str | None,
    last_approved_end: float | None,
    baseline_rms_db: float,
    publisher: LocalQueuePublisher,
    auto_agy: bool = True,
) -> tuple[float | None, float]:
    events = load_events(session_dir)
    meta = load_session_metadata(session_dir)
    blocked = compute_private_intervals(events, stream_end_sec=seg.end_sec + 2.0)
    marks = extract_manual_marks(events)

    signal = analyze_segment_signals(seg)
    next_baseline = baseline_rms_db
    if signal.mean_rms_db > -80.0:
        next_baseline = round(0.7 * baseline_rms_db + 0.3 * signal.mean_rms_db, 2)

    if last_approved_end is not None and seg.end_sec < last_approved_end + KICK_CLIP_COOLDOWN_SEC:
        return last_approved_end, next_baseline

    recent = [s for s in all_segments if s.end_sec <= seg.end_sec][-3:]
    candidate = build_candidate_window(
        recent,
        signal,
        marks,
        blocked,
        baseline_rms_db=baseline_rms_db,
        auto_agy=auto_agy,
    )
    if candidate is None:
        return last_approved_end, next_baseline

    workdir = output_dir / ".work"
    contact_sheet, preview_mp4 = prepare_agy_artifacts(candidate, workdir)
    verdict = judge_candidate_with_agy(candidate, contact_sheet, preview_mp4, workdir, model=model)
    bounds = clamp_clip_bounds(verdict, candidate, last_approved_end)
    if bounds is None:
        console.print(f"[dim][-] Skipped {candidate.window_id}: {verdict.hook_reason}[/dim]")
        return last_approved_end, next_baseline

    start_sec, end_sec = bounds
    clip_id = f"clip_{int(start_sec)}_{int(end_sec)}"
    mp4_path = cut_final_mp4(
        all_segments, start_sec, end_sec, output_dir / f"{clip_id}.mp4", workdir
    )

    vod_start = align_vod_offset(start_sec, meta.get("started_iso"), kick_start_iso)
    vod_end = align_vod_offset(end_sec, meta.get("started_iso"), kick_start_iso)
    cue = KickClipCue(
        clip_id=clip_id,
        start_sec=start_sec,
        end_sec=end_sec,
        duration_sec=round(end_sec - start_sec, 2),
        title=verdict.kick_title,
        hook_reason=verdict.hook_reason,
        confidence=verdict.confidence,
        triggers=candidate.triggers,
        kick_vod_timestamp=format_hms(vod_start),
        kick_vod_end_timestamp=format_hms(vod_end),
        local_mp4_path=mp4_path,
    )
    publisher.publish_cue(cue)
    console.print(
        f"[green][+] Kick Clip Ready:[/green] [bold]{cue.title}[/bold] "
        f"@ {cue.kick_vod_timestamp}→{cue.kick_vod_end_timestamp} ({cue.duration_sec:.0f}s)"
    )

    if announce_chat and broadcaster_id is not None:
        tokens = load_tokens() or {}
        if tokens.get("access_token"):
            try:
                with KickApiClient(access_token=tokens["access_token"]) as api:
                    msg = (
                        f'[Clip Ready] "{cue.title}" @ '
                        f"{cue.kick_vod_timestamp} ({cue.duration_sec:.0f}s)"
                    )
                    api.send_chat_message(broadcaster_id, msg)
            except Exception as exc:  # noqa: BLE001
                console.print(f"[yellow][warn] Chat announce failed: {exc}[/yellow]")

    return end_sec, next_baseline


@app.command()
def watch(
    session_dir: Annotated[
        Path | None, typer.Option(help="TuckFeed session directory to tail live.")
    ] = None,
    output_dir: Annotated[
        Path | None, typer.Option(help="Output directory for clips and publish queue.")
    ] = None,
    channel: Annotated[
        str | None, typer.Option(help="Kick channel slug for live timestamp alignment.")
    ] = None,
    model: Annotated[
        str | None, typer.Option(help="agy model override (default: gemini-4-hydrogen-medium).")
    ] = None,
    poll_sec: Annotated[
        float, typer.Option(min=0.5, max=30.0, help="Polling interval in seconds.")
    ] = 2.0,
    announce_chat: Annotated[
        bool, typer.Option(help="Post clip-ready notice to Kick chat.")
    ] = False,
    triggers_only: Annotated[
        bool,
        typer.Option(
            help="Only call agy on audio/visual spikes instead of auto-scanning active segments."
        ),
    ] = False,
) -> None:
    """Watch a live `tuckfeed --record-session` stream and auto-clip highlights via `agy -p`."""
    sess, out = _resolve_session_and_out(session_dir, output_dir)
    kick_start, broadcaster_id = _lookup_kick_stream_start(channel)
    publisher = LocalQueuePublisher(out, notify=True, clipboard=True)
    seen: set[str] = set()
    last_approved_end: float | None = None
    baseline_rms_db = -28.0

    console.print(f"[cyan][*] Watching live TuckFeed session:[/cyan] {sess}")
    try:
        while True:
            segments = load_segments(sess)
            for seg in segments:
                if seg.filename in seen:
                    continue
                seen.add(seg.filename)
                try:
                    last_approved_end, baseline_rms_db = _process_segment_batch(
                        seg=seg,
                        all_segments=segments,
                        session_dir=sess,
                        output_dir=out,
                        kick_start_iso=kick_start,
                        broadcaster_id=broadcaster_id,
                        announce_chat=announce_chat,
                        model=model,
                        last_approved_end=last_approved_end,
                        baseline_rms_db=baseline_rms_db,
                        publisher=publisher,
                        auto_agy=not triggers_only,
                    )
                except Exception as exc:  # noqa: BLE001
                    console.print(f"[red][err] {seg.filename}: {exc}[/red]")

            events = load_events(sess)
            if any(ev.type == "stream_stop" for ev in events):
                remaining = [s for s in load_segments(sess) if s.filename not in seen]
                if not remaining:
                    console.print("[cyan][*] Stream stopped and all segments processed.[/cyan]")
                    break
            time.sleep(poll_sec)
    except KeyboardInterrupt:
        console.print("\n[*] Stopped live watcher.")


@app.command()
def process(
    session_dir: Annotated[Path | None, typer.Option(help="TuckFeed session directory.")] = None,
    output_dir: Annotated[
        Path | None, typer.Option(help="Output directory for clips and publish queue.")
    ] = None,
    channel: Annotated[
        str | None, typer.Option(help="Kick channel slug for VOD timestamp alignment.")
    ] = None,
    model: Annotated[str | None, typer.Option(help="agy model override.")] = None,
    triggers_only: Annotated[
        bool,
        typer.Option(
            help="Only call agy on audio/visual spikes instead of auto-scanning active segments."
        ),
    ] = False,
) -> None:
    """Process all completed segments in a TuckFeed session directory once."""
    sess, out = _resolve_session_and_out(session_dir, output_dir)
    kick_start, broadcaster_id = _lookup_kick_stream_start(channel)
    publisher = LocalQueuePublisher(out, notify=False, clipboard=False)
    segments = load_segments(sess)
    if not segments:
        console.print(f"[yellow][warn] No finalized segments found in {sess}[/yellow]")
        raise typer.Exit(code=1)

    last_approved_end: float | None = None
    baseline_rms_db = -28.0
    for seg in segments:
        last_approved_end, baseline_rms_db = _process_segment_batch(
            seg=seg,
            all_segments=segments,
            session_dir=sess,
            output_dir=out,
            kick_start_iso=kick_start,
            broadcaster_id=broadcaster_id,
            announce_chat=False,
            model=model,
            last_approved_end=last_approved_end,
            baseline_rms_db=baseline_rms_db,
            publisher=publisher,
            auto_agy=not triggers_only,
        )
    console.print(f"[green][ok] Publish queue saved:[/green] {out / 'publish_guide.md'}")


@app.command("next")
def publish_next(
    session_dir: Annotated[Path | None, typer.Option(help="TuckFeed session directory.")] = None,
    output_dir: Annotated[Path | None, typer.Option(help="Clips output directory.")] = None,
) -> None:
    """Show the next pending Kick clip, copy its title, and update queue status."""
    _, out = _resolve_session_and_out(session_dir, output_dir)
    cues = load_queue(out / "publish_queue.json")
    pending = [c for c in cues if c.status == CueStatus.PENDING]
    if not pending:
        console.print("[green]All clips in the Kick publish queue have been handled.[/green]")
        return

    cue = pending[0]
    copied = copy_to_clipboard(cue.title)
    table = Table(title=f"Next Kick Clip ({len(pending)} pending)")
    table.add_column("Field", style="cyan")
    table.add_column("Value")
    table.add_row("Title", cue.title + (" (copied to clipboard)" if copied else ""))
    table.add_row(
        "Kick Timestamp",
        f"{cue.kick_vod_timestamp} → {cue.kick_vod_end_timestamp} ({cue.duration_sec:.0f}s)",
    )
    table.add_row("Reason", cue.hook_reason)
    table.add_row("Local MP4", str(cue.local_mp4_path or "-"))
    console.print(table)
    console.print(
        "On Kick.com: press [bold]C[/bold] in your player -> "
        "match slider -> paste title -> Publish."
    )

    action = (
        typer.prompt("Mark as [p]ublished, [s]kipped, or [k]eep pending", default="p")
        .strip()
        .lower()
    )
    if action.startswith("p"):
        mark_cue_status(out, cue.clip_id, CueStatus.PUBLISHED)
    elif action.startswith("s"):
        mark_cue_status(out, cue.clip_id, CueStatus.SKIPPED)


@app.command()
def auth(
    client_id: Annotated[
        str | None,
        typer.Option(envvar="KICK_CLIENT_ID", help="Kick App Client ID."),
    ] = None,
    client_secret: Annotated[
        str | None,
        typer.Option(envvar="KICK_CLIENT_SECRET", help="Kick App Client Secret."),
    ] = None,
    redirect_uri: Annotated[str | None, typer.Option(envvar="KICK_REDIRECT_URI")] = None,
    manual: Annotated[
        bool,
        typer.Option(help="Paste redirected callback URL manually instead of listening locally."),
    ] = False,
) -> None:
    """Authenticate with Kick Official Public API (OAuth 2.1 PKCE)."""
    app_cfg = load_app_config() or {}
    cid = (client_id or app_cfg.get("client_id") or "").strip()
    if not cid:
        cid = typer.prompt("Kick App Client ID").strip()
    csec = (client_secret or app_cfg.get("client_secret") or "").strip()
    if not csec:
        csec = typer.prompt("Kick App Client Secret", hide_input=True).strip()
    redir = (
        redirect_uri or app_cfg.get("redirect_uri") or "http://localhost:8765/callback"
    ).strip()

    save_app_config(cid, csec, redir, channel_slug=app_cfg.get("channel_slug"))

    verifier, challenge = generate_pkce_pair()
    state = secrets.token_urlsafe(24)
    url = build_authorize_url(cid, redir, state, challenge)
    console.print("Open this Kick OAuth URL in your browser and approve access:\n")
    console.print(url)
    webbrowser.open(url)

    callback_url: str | None = None
    if not manual:
        console.print(f"\n[cyan][*] Waiting for callback on {redir} ...[/cyan]")
        callback_url = capture_localhost_callback(redir)
    if callback_url is None:
        callback_url = typer.prompt("\nPaste the full redirected callback URL")

    try:
        code = extract_oauth_code(callback_url, state)
    except ValueError as exc:
        raise typer.BadParameter(str(exc)) from exc

    with KickApiClient() as api:
        tokens = api.exchange_code(cid, csec, redir, code, verifier)
    dest = save_tokens(tokens)
    console.print(f"[green][ok] Saved Kick OAuth tokens (0600):[/green] {dest}")


@app.command()
def status(
    channel: Annotated[str, typer.Argument(help="Kick channel slug to query.")],
) -> None:
    """Check Kick channel live status and stream start_time using official API."""
    tokens = load_tokens()
    if not tokens or not tokens.get("access_token"):
        console.print("[red]Not authenticated. Run `kick-clipper auth` first.[/red]")
        raise typer.Exit(code=1)
    with KickApiClient(access_token=tokens["access_token"]) as api:
        state = api.get_channel(channel)
    console.print(
        f"Channel: [bold]{state.slug}[/bold] | Live: {state.is_live} | "
        f"Start: {state.start_time or '-'} | Title: {state.stream_title}"
    )
