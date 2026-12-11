"""Official Kick Public API client (OAuth 2.1 PKCE, channel sync, chat notifications)."""

from __future__ import annotations

import base64
import hashlib
import json
import os
import secrets
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from urllib.parse import urlencode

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


def default_token_path() -> Path:
    return Path.home() / ".config" / "kick-clipper" / "tokens.json"


def save_tokens(tokens: dict, path: Path | None = None) -> Path:
    dest = path or default_token_path()
    dest.parent.mkdir(parents=True, exist_ok=True)
    os.chmod(dest.parent, 0o700)
    dest.write_text(json.dumps(tokens, indent=2), encoding="utf-8")
    os.chmod(dest, 0o600)
    return dest


def load_tokens(path: Path | None = None) -> dict | None:
    src = path or default_token_path()
    if not src.is_file():
        return None
    return json.loads(src.read_text(encoding="utf-8"))


def align_vod_offset(
    tuckfeed_offset_sec: float,
    tuckfeed_started_iso: str | None,
    kick_stream_start_iso: str | None,
) -> float:
    """Shift a TuckFeed stream offset to match Kick's VOD timeline when both timestamps exist."""
    if not tuckfeed_started_iso or not kick_stream_start_iso:
        return max(0.0, tuckfeed_offset_sec)
    try:
        tf_dt = datetime.fromisoformat(tuckfeed_started_iso.replace("Z", "+00:00"))
        kick_dt = datetime.fromisoformat(kick_stream_start_iso.replace("Z", "+00:00"))
    except ValueError:
        return max(0.0, tuckfeed_offset_sec)
    delta = (tf_dt - kick_dt).total_seconds()
    return max(0.0, tuckfeed_offset_sec + delta)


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
        return KickChannelState(
            broadcaster_user_id=int(ch["broadcaster_user_id"]),
            slug=str(ch["slug"]),
            is_live=bool(stream.get("is_live", False)),
            start_time=stream.get("start_time") or None,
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
