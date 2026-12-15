"""Official Kick Public API client (OAuth 2.1 PKCE, channel sync, chat notifications)."""

from __future__ import annotations

import base64
import hashlib
import http.server
import json
import os
import secrets
import threading
import time
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from urllib.parse import parse_qs, parse_qsl, urlencode, urlparse, urlunparse

import httpx

KICK_AUTH_URL = "https://id.kick.com/oauth/authorize"
KICK_TOKEN_URL = "https://id.kick.com/oauth/token"  # noqa: S105
KICK_API_BASE = "https://api.kick.com/public/v1"
DEFAULT_SCOPES = "user:read channel:read chat:write"


@dataclass(frozen=True)
class KickChannelState:
    broadcaster_user_id: int
    slug: str
    is_live: bool
    start_time: str | None
    stream_title: str


def generate_pkce_pair() -> tuple[str, str]:
    verifier = secrets.token_urlsafe(64)
    digest = hashlib.sha256(verifier.encode("ascii")).digest()
    challenge = base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")
    return verifier, challenge


def build_authorize_url(
    client_id: str,
    redirect_uri: str,
    state: str,
    code_challenge: str,
    scopes: str = DEFAULT_SCOPES,
) -> str:
    params = urlencode(
        {
            "response_type": "code",
            "client_id": client_id,
            "redirect_uri": redirect_uri,
            "scope": scopes,
            "code_challenge": code_challenge,
            "code_challenge_method": "S256",
            "state": state,
        }
    )
    return f"{KICK_AUTH_URL}?{params}"


def default_config_dir() -> Path:
    xdg_cfg = os.environ.get("XDG_CONFIG_HOME", "").strip()
    base = Path(xdg_cfg) if xdg_cfg else (Path.home() / ".config")
    return base / "kick-clipper"


def default_token_path() -> Path:
    return default_config_dir() / "tokens.json"


def default_app_config_path() -> Path:
    return default_config_dir() / "app.json"


def _write_private_json(payload: dict, dest: Path) -> Path:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.parent.is_symlink():
        raise ValueError(f"Refusing to write into symlink directory: {dest.parent}")
    os.chmod(dest.parent, 0o700)
    if dest.is_symlink():
        raise ValueError(f"Refusing to overwrite symlink file: {dest}")
    tmp_path = dest.parent / f".{dest.name}.tmp.{os.getpid()}"
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW
    fd = os.open(tmp_path, flags, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(json.dumps(payload, indent=2))
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp_path, 0o600)
        os.replace(tmp_path, dest)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise
    os.chmod(dest, 0o600)
    return dest


def _read_private_json(src: Path) -> dict | None:
    if src.parent.is_symlink() or src.is_symlink():
        raise PermissionError(f"Refusing symlink private file: {src}")
    if not src.is_file():
        return None
    st = src.stat()
    if st.st_uid != os.geteuid():
        raise PermissionError(f"Refusing untrusted owner on private file: {src}")
    if (st.st_mode & 0o077) != 0:
        raise PermissionError(f"Insecure permissions on private file (expected 0600): {src}")
    return json.loads(src.read_text(encoding="utf-8"))


def save_tokens(tokens: dict, path: Path | None = None) -> Path:
    return _write_private_json(tokens, path or default_token_path())


def load_tokens(path: Path | None = None) -> dict | None:
    return _read_private_json(path or default_token_path())


def save_app_config(
    client_id: str,
    client_secret: str,
    redirect_uri: str = "http://localhost:8765/callback",
    channel_slug: str | None = None,
    path: Path | None = None,
) -> Path:
    payload = {
        "client_id": client_id.strip(),
        "client_secret": client_secret.strip(),
        "redirect_uri": redirect_uri.strip(),
    }
    if channel_slug:
        payload["channel_slug"] = channel_slug.strip()
    return _write_private_json(payload, path or default_app_config_path())


def load_app_config(path: Path | None = None) -> dict | None:
    return _read_private_json(path or default_app_config_path())


def align_vod_offset(
    tuckfeed_offset_sec: float,
    tuckfeed_started_iso: str | None,
    kick_stream_start_iso: str | None,
) -> float:
    """Shift a TuckFeed stream offset to match Kick's VOD timeline when both timestamps exist."""
    if not tuckfeed_started_iso or not kick_stream_start_iso:
        return max(0.0, tuckfeed_offset_sec)
    if kick_stream_start_iso.startswith("0001-"):
        return max(0.0, tuckfeed_offset_sec)
    try:
        tf_dt = datetime.fromisoformat(tuckfeed_started_iso.replace("Z", "+00:00"))
        kick_dt = datetime.fromisoformat(kick_stream_start_iso.replace("Z", "+00:00"))
        if tf_dt.tzinfo is None:
            tf_dt = tf_dt.replace(tzinfo=UTC)
        if kick_dt.tzinfo is None:
            kick_dt = kick_dt.replace(tzinfo=UTC)
    except ValueError:
        return max(0.0, tuckfeed_offset_sec)
    if kick_dt.year <= 1:
        return max(0.0, tuckfeed_offset_sec)
    try:
        delta = (tf_dt - kick_dt).total_seconds()
    except TypeError:
        return max(0.0, tuckfeed_offset_sec)
    if abs(delta) > 86_400:
        return max(0.0, tuckfeed_offset_sec)
    return max(0.0, tuckfeed_offset_sec + delta)


def capture_localhost_callback(
    redirect_uri: str,
    timeout_sec: float = 180.0,
) -> str | None:
    """Listen briefly on localhost:<port> to capture Kick's OAuth redirect automatically."""
    parsed = urlparse(redirect_uri)
    if parsed.scheme != "http" or parsed.hostname not in {"localhost", "127.0.0.1", "::1"}:
        return None
    port = parsed.port or 80
    expected_path = parsed.path or "/"
    captured: dict[str, str] = {}
    done = threading.Event()

    class _Handler(http.server.BaseHTTPRequestHandler):
        timeout = 2.0

        def do_GET(self) -> None:  # noqa: N802
            req = urlparse(self.path)
            if req.path != expected_path:
                self.send_response(404)
                self.end_headers()
                return
            params = parse_qs(req.query)
            if "code" not in params and "error" not in params:
                self.send_response(400)
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.end_headers()
                self.wfile.write(b"Missing OAuth code or error parameter")
                return
            captured["query"] = req.query
            if "error" in params:
                self.send_response(400)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.end_headers()
                self.wfile.write(
                    b"<html><body><h2>Kick authorization declined.</h2>"
                    b"<p>Return to kick-clipper to view details.</p></body></html>"
                )
            else:
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.end_headers()
                self.wfile.write(
                    b"<html><body><h2>Kick authorization received.</h2>"
                    b"<p>You can close this tab and return to kick-clipper.</p></body></html>"
                )
            done.set()

        def log_message(self, format: str, *args: object) -> None:  # noqa: A002
            return

    bind_host = "127.0.0.1"
    server_cls: type[http.server.HTTPServer] = http.server.HTTPServer
    if parsed.hostname == "::1":
        import socket

        class _HTTPServerV6(http.server.HTTPServer):
            address_family = socket.AF_INET6

        server_cls = _HTTPServerV6
        bind_host = "::1"

    try:
        server = server_cls((bind_host, port), _Handler)
    except OSError:
        return None

    server.timeout = 0.5
    thread = threading.Thread(
        target=_serve_until_done, args=(server, done, timeout_sec), daemon=True
    )
    thread.start()
    done.wait(timeout=timeout_sec)
    done.set()
    thread.join(timeout=2.0)
    server.server_close()
    query = captured.get("query")
    if not query:
        return None
    merged_params = parse_qsl(parsed.query, keep_blank_values=True) + parse_qsl(
        query, keep_blank_values=True
    )
    return urlunparse(parsed._replace(query=urlencode(merged_params)))


def _serve_until_done(
    server: http.server.HTTPServer,
    done: threading.Event,
    timeout_sec: float,
) -> None:
    deadline = time.monotonic() + timeout_sec
    while not done.is_set() and time.monotonic() < deadline:
        server.handle_request()


def extract_oauth_code(callback_url_or_query: str, expected_state: str) -> str:
    parsed = urlparse(callback_url_or_query)
    raw_query = parsed.query if parsed.scheme else callback_url_or_query.lstrip("?")
    params = parse_qs(raw_query)
    err = params.get("error", [""])[0]
    if err:
        desc = params.get("error_description", [""])[0]
        detail = f" ({desc})" if desc else ""
        raise ValueError(f"OAuth authorization failed: {err}{detail}")
    if not secrets.compare_digest(params.get("state", [""])[0], expected_state):
        raise ValueError("OAuth state mismatch")
    code = params.get("code", [""])[0]
    if not code:
        raise ValueError("Missing authorization code in callback URL")
    return code


class KickApiClient:
    """Thin typed HTTP client for Kick's official Public API v1."""

    def __init__(
        self,
        access_token: str | None = None,
        client: httpx.Client | None = None,
    ) -> None:
        self.access_token = access_token
        self._owns_client = client is None
        self._client = client or httpx.Client(timeout=10.0)

    def close(self) -> None:
        if self._owns_client:
            self._client.close()

    def __enter__(self) -> KickApiClient:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    def exchange_code(
        self,
        client_id: str,
        client_secret: str,
        redirect_uri: str,
        code: str,
        code_verifier: str,
    ) -> dict:
        resp = self._client.post(
            KICK_TOKEN_URL,
            data={
                "grant_type": "authorization_code",
                "client_id": client_id,
                "client_secret": client_secret,
                "redirect_uri": redirect_uri,
                "code": code,
                "code_verifier": code_verifier,
            },
            headers={"Content-Type": "application/x-www-form-urlencoded"},
        )
        resp.raise_for_status()
        tokens = resp.json()
        self.access_token = tokens.get("access_token")
        return tokens

    def refresh_access_token(
        self,
        client_id: str,
        client_secret: str,
        refresh_token: str,
    ) -> dict:
        resp = self._client.post(
            KICK_TOKEN_URL,
            data={
                "grant_type": "refresh_token",
                "client_id": client_id,
                "client_secret": client_secret,
                "refresh_token": refresh_token,
            },
            headers={"Content-Type": "application/x-www-form-urlencoded"},
        )
        resp.raise_for_status()
        tokens = resp.json()
        if not tokens.get("refresh_token"):
            tokens["refresh_token"] = refresh_token
        self.access_token = tokens.get("access_token")
        return tokens

    def _auth_headers(self) -> dict[str, str]:
        if not self.access_token:
            raise ValueError("Kick access token is required")
        return {"Authorization": f"Bearer {self.access_token}"}

    def get_channel(self, slug: str) -> KickChannelState:
        resp = self._client.get(
            f"{KICK_API_BASE}/channels",
            params={"slug": slug},
            headers=self._auth_headers(),
        )
        resp.raise_for_status()
        items = resp.json().get("data") or []
        if not items:
            raise LookupError(f"Kick channel not found: {slug}")
        ch = items[0]
        stream = ch.get("stream") or {}
        is_live = bool(stream.get("is_live", False))
        raw_start = stream.get("start_time") or None
        start_time = (
            raw_start
            if (is_live and raw_start and not str(raw_start).startswith("0001-"))
            else None
        )
        return KickChannelState(
            broadcaster_user_id=int(ch["broadcaster_user_id"]),
            slug=str(ch["slug"]),
            is_live=is_live,
            start_time=start_time,
            stream_title=str(ch.get("stream_title") or ""),
        )

    def send_chat_message(self, broadcaster_user_id: int, content: str) -> dict:
        resp = self._client.post(
            f"{KICK_API_BASE}/chat",
            json={
                "broadcaster_user_id": broadcaster_user_id,
                "content": content[:500],
                "type": "user",
            },
            headers=self._auth_headers(),
        )
        resp.raise_for_status()
        return resp.json()
