"""Authentication for the Admin BFF's own callers.

The BFF already holds ``VP_ADMIN_TOKEN`` (``core/config.py``) — that is the
credential it presents *to the orchestrator*.  Nothing protected the BFF's own
HTTP/SSE/WebSocket surface, so anyone who could reach port 8000 got session
transcripts and audio, live worker re-configuration and a WebSocket proxy into
the transport.  This module closes that hole with one ASGI middleware.

Configuration (environment):

``ADMIN_UI_TOKEN``
    Bearer token the browser (or any client) must present.  Distinct from
    ``VP_ADMIN_TOKEN`` on purpose: the two credentials have different scopes
    and rotating one must not require rotating the other.
``ADMIN_UI_AUTH_REQUIRED``
    Default ``true``.  When true and ``ADMIN_UI_TOKEN`` is unset the app
    refuses to start (fail closed).  Set to ``false`` only for a loopback dev
    setup; the app then logs a warning and runs open.

The credential is accepted from three carriers, in this order:

1. ``Authorization: Bearer <token>`` header — used by ``fetch``.
2. ``token`` query parameter — the only carrier the browser offers for
   ``EventSource``, ``WebSocket`` and ``<audio src>``, so it is accepted on
   those routes alone (``QUERY_TOKEN_PATHS`` and every WebSocket); a URL
   is written to access logs, and nothing else needs it there.
3. ``vp_admin_ui`` cookie — set by ``POST /api/v1/auth/login`` so ``<audio>``
   elements and SSE work without a token in every URL.  ``HttpOnly``,
   ``SameSite=Lax``; ``Secure`` when the request arrived over HTTPS.  The
   cookie never carries the token itself: it is an HMAC-signed, expiring
   session (``op.<expiry>.<signature>``) derived from the token, so a leaked
   cookie is a session to revoke by rotating the token, not the credential.
   A request that presents the token in the header gets the cookie renewed
   once less than half its lifetime is left, so a tab that keeps the token
   does not outlive the cookie its ``<audio>`` elements depend on.

Comparison is constant time (``hmac.compare_digest``).  Paths under
``EXEMPT_PATHS`` (liveness probe, login) are always open.

Login is rate limited per client address (``LOGIN_FAILURE_LIMIT`` failures
in ``LOGIN_FAILURE_WINDOW_S`` seconds, then 429 until the window passes), and
so is guest-session minting in multi-tenant mode.

Multi-tenant mode fails closed on two settings: ``ADMIN_SESSION_SECRET`` must
be set (a per-process random secret would log every user out on restart and
differ between replicas; reusing the OAuth client secret or the admin token
would make one secret serve two purposes), and at least one way to sign in
must be enabled (Hugging Face OAuth, or guests with ``ADMIN_ALLOW_GUEST=true``;
guests are off unless asked for).
"""
from __future__ import annotations

import hashlib
import hmac
import logging
import os
import re
import secrets
import time
from urllib.parse import parse_qs

from starlette.requests import HTTPConnection
from starlette.responses import Response
from starlette.types import ASGIApp, Message, Receive, Scope, Send

log = logging.getLogger("admin.auth")

ADMIN_UI_TOKEN: str = os.getenv("ADMIN_UI_TOKEN", "").strip()
ADMIN_UI_AUTH_REQUIRED: bool = os.getenv("ADMIN_UI_AUTH_REQUIRED", "true").strip().lower() not in (
    "0",
    "false",
    "no",
    "off",
)

# Multi-tenant mode (e.g. shared Hugging Face Space): every user authenticates
# via Hugging Face OAuth or an isolated guest session and receives an
# HMAC-signed ``vp_tenant_session`` cookie binding all requests strictly to
# their own ``tenant_id``.
ADMIN_MULTI_TENANT: bool = os.getenv("ADMIN_MULTI_TENANT", "false").strip().lower() in (
    "1",
    "true",
    "yes",
    "on",
)
OAUTH_CLIENT_ID: str = os.getenv("OAUTH_CLIENT_ID", "").strip()
OAUTH_CLIENT_SECRET: str = os.getenv("OAUTH_CLIENT_SECRET", "").strip()
OPENID_PROVIDER_URL: str = os.getenv("OPENID_PROVIDER_URL", "https://huggingface.co").strip().rstrip("/")
OAUTH_SCOPES: str = os.getenv("OAUTH_SCOPES", "openid").strip() or "openid"
SPACE_HOST: str = os.getenv("SPACE_HOST", "").strip()

# Guests are an explicit choice: an isolated throw-away tenant for anyone who
# can reach the page is right for a public demo and wrong for everything else.
ADMIN_ALLOW_GUEST: bool = os.getenv("ADMIN_ALLOW_GUEST", "").strip().lower() in ("1", "true", "yes", "on")
ADMIN_SESSION_TTL_SECONDS: int = max(300, int(os.getenv("ADMIN_SESSION_TTL_SECONDS", "43200")))

ADMIN_SESSION_SECRET_SET: bool = bool(os.getenv("ADMIN_SESSION_SECRET", "").strip())


def _derive_session_secret() -> str:
    """The key every signed cookie uses.

    ``ADMIN_SESSION_SECRET`` when set. In single-tenant mode the key is
    derived from ``ADMIN_UI_TOKEN`` through SHA-256 with a fixed label, so the
    admin cookie survives a restart without a second secret to manage and the
    token itself is never an HMAC key. With neither (auth disabled) a random
    per-process value: no cookie is issued then.
    """
    explicit = os.getenv("ADMIN_SESSION_SECRET", "").strip()
    if explicit:
        return explicit
    if ADMIN_UI_TOKEN:
        return hashlib.sha256(b"voice-pipes-admin-session:" + ADMIN_UI_TOKEN.encode("utf-8")).hexdigest()
    return secrets.token_hex(32)


_SESSION_SECRET: str = _derive_session_secret()

# Login: this many failed attempts from one client address in the window
# lock that address out of ``/auth/login`` until the window has passed.
LOGIN_FAILURE_LIMIT: int = max(1, int(os.getenv("ADMIN_LOGIN_FAILURE_LIMIT", "10")))
LOGIN_FAILURE_WINDOW_S: float = max(1.0, float(os.getenv("ADMIN_LOGIN_FAILURE_WINDOW_S", "60")))
# Reverse proxies of ours in front of this process; 0 ignores X-Forwarded-For.
TRUSTED_PROXY_HOPS: int = max(0, int(os.getenv("ADMIN_TRUSTED_PROXY_HOPS", "0")))
# Guest minting: new tenants one address may create in the same window.
GUEST_MINT_LIMIT: int = max(1, int(os.getenv("ADMIN_GUEST_MINT_LIMIT", "20")))

COOKIE_NAME = "vp_admin_ui"
TENANT_COOKIE_NAME = "vp_tenant_session"
OAUTH_STATE_COOKIE_NAME = "vp_oauth_state"

# The signed admin cookie's subject and HMAC scope; the subject is fixed
# because the cookie identifies a role (the operator), not a user.
_ADMIN_COOKIE_SUBJECT = "op"
_ADMIN_COOKIE_SCOPE = "admin-session:"

_VALID_TENANT_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$")

# Paths that never require a credential.  Keep this list short: a liveness
# probe for the container orchestrator and the login/check endpoints the UI
# uses before it has a token.
EXEMPT_PATHS: frozenset[str] = frozenset(
    {
        "/livez",
        "/api/v1/auth/login",
        "/api/v1/auth/check",
        "/api/v1/auth/guest",
        "/api/v1/auth/hf/login",
        "/api/v1/auth/hf/callback",
        "/api/v1/auth/hf/exchange",
        "/api/v1/auth/hf/poll",
    }
)

# HTTP routes that accept the token as a ``token`` query parameter: the SSE
# streams and the audio files an ``<audio>`` element plays. WebSocket
# upgrades accept it too (``query_token_allowed``). Every other route takes
# the header or the cookie only.
QUERY_TOKEN_PATHS: tuple[re.Pattern[str], ...] = (
    re.compile(r"^/api/v1/stream/[^/]+$"),
    re.compile(r"^/api/v1/sessions/[^/]+/audio/.+$"),
    re.compile(r"^/api/v1/workers/[^/]+/probe/audio/[^/]+$"),
    re.compile(
        r"^/api/v1/benchmark/experiments/[^/]+/variants/[^/]+/scenarios/[^/]+/entries/[^/]+/audio$"
    ),
)


class AuthConfigError(RuntimeError):
    """Raised at import when auth is required but no token is configured."""


def hf_oauth_enabled() -> bool:
    return bool(OAUTH_CLIENT_ID and OAUTH_CLIENT_SECRET)


def auth_mode() -> str:
    if ADMIN_MULTI_TENANT:
        return "hf_oauth" if hf_oauth_enabled() else "guest"
    return "token"


def sanitize_tenant_id(raw: str) -> str:
    """Convert any username / subject into a path-safe ``TenantId`` matching
    ``^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$``."""
    cleaned = re.sub(r"[^A-Za-z0-9_-]+", "-", raw.strip()).lstrip("_-")[:64]
    if cleaned and _VALID_TENANT_RE.fullmatch(cleaned):
        return cleaned
    digest = hashlib.sha256(raw.encode("utf-8")).hexdigest()[:16]
    return f"u-{digest}"


def _hmac_sig(payload: str) -> str:
    return hmac.new(
        _SESSION_SECRET.encode("utf-8"),
        payload.encode("utf-8"),
        hashlib.sha256,
    ).hexdigest()


def _sign_scoped_token(tenant_id: str, ttl_s: int, scope_prefix: str = "") -> str:
    safe_tid = sanitize_tenant_id(tenant_id)
    exp = int(time.time()) + ttl_s
    payload = f"{safe_tid}.{exp}"
    return f"{payload}.{_hmac_sig(f'{scope_prefix}{payload}')}"


def _verify_scoped_token(value: str | None, scope_prefix: str = "") -> str | None:
    if not value:
        return None
    parts = value.split(".")
    if len(parts) != 3:
        return None
    tenant_id, exp_str, sig = parts
    if not _VALID_TENANT_RE.fullmatch(tenant_id):
        return None
    try:
        exp = int(exp_str)
    except ValueError:
        return None
    if exp < int(time.time()):
        return None
    expected = _hmac_sig(f"{scope_prefix}{tenant_id}.{exp_str}")
    if not hmac.compare_digest(sig, expected):
        return None
    return tenant_id


def sign_tenant_cookie(tenant_id: str, ttl_s: int | None = None) -> str:
    ttl = ttl_s if ttl_s is not None else ADMIN_SESSION_TTL_SECONDS
    return _sign_scoped_token(tenant_id, ttl)


def verify_tenant_cookie(value: str | None) -> str | None:
    return _verify_scoped_token(value)


def sign_oauth_handoff(tenant_id: str, ttl_s: int = 120) -> str:
    """Short-lived token handed from the HF OAuth popup to the parent iframe."""
    return _sign_scoped_token(tenant_id, ttl_s, scope_prefix="oauth-handoff:")


def verify_oauth_handoff(value: str | None) -> str | None:
    """Verify an OAuth popup handoff token and return its sanitized tenant_id."""
    return _verify_scoped_token(value, scope_prefix="oauth-handoff:")


def sign_admin_cookie(ttl_s: int | None = None) -> str:
    """The value ``POST /auth/login`` sets: a signed, expiring operator session.

    Never the token. Verifying it needs the session secret, which in
    single-tenant mode is derived from the token, so rotating the token
    invalidates every cookie at once.
    """
    ttl = ttl_s if ttl_s is not None else ADMIN_SESSION_TTL_SECONDS
    return _sign_scoped_token(_ADMIN_COOKIE_SUBJECT, ttl, scope_prefix=_ADMIN_COOKIE_SCOPE)


def verify_admin_cookie(value: str | None) -> bool:
    """Whether ``value`` is an unexpired admin session signed by this deployment."""
    if not ADMIN_UI_TOKEN:
        return False
    return _verify_scoped_token(value, scope_prefix=_ADMIN_COOKIE_SCOPE) == _ADMIN_COOKIE_SUBJECT


def cookie_secure(request: HTTPConnection) -> bool:
    """Whether the browser reached us over HTTPS, directly or through a proxy."""
    proto = request.headers.get("x-forwarded-proto", request.url.scheme)
    return proto.split(",")[0].strip().lower() == "https"


def set_admin_cookie(response: Response, request: HTTPConnection) -> None:
    """Put a fresh operator session cookie on ``response``."""
    response.set_cookie(
        key=COOKIE_NAME,
        value=sign_admin_cookie(),
        max_age=ADMIN_SESSION_TTL_SECONDS,
        httponly=True,
        samesite="lax",
        secure=cookie_secure(request),
        path="/",
    )


class RateLimiter:
    """Fixed-window counter per key, in memory, for one process.

    Enough to turn a credential-guessing loop against ``/auth/login`` from
    thousands of tries a minute into ``limit`` per window per address. Not
    shared between replicas: each replica enforces its own window, which
    multiplies the ceiling by the replica count and no more.
    """

    def __init__(self, limit: int, window_s: float) -> None:
        self.limit = limit
        self.window_s = window_s
        self._hits: dict[str, tuple[float, int]] = {}

    def _prune(self, now: float) -> None:
        if len(self._hits) < 4096:
            return
        for k in [k for k, (start, _) in self._hits.items() if now - start >= self.window_s]:
            self._hits.pop(k, None)

    def blocked(self, key: str, now: float | None = None) -> bool:
        now = time.monotonic() if now is None else now
        entry = self._hits.get(key)
        if entry is None:
            return False
        start, count = entry
        if now - start >= self.window_s:
            self._hits.pop(key, None)
            return False
        return count >= self.limit

    def record(self, key: str, now: float | None = None) -> None:
        now = time.monotonic() if now is None else now
        self._prune(now)
        start, count = self._hits.get(key, (now, 0))
        if now - start >= self.window_s:
            start, count = now, 0
        self._hits[key] = (start, count + 1)

    def clear(self, key: str) -> None:
        self._hits.pop(key, None)

    def reset(self) -> None:
        self._hits.clear()


LOGIN_LIMITER = RateLimiter(LOGIN_FAILURE_LIMIT, LOGIN_FAILURE_WINDOW_S)
GUEST_LIMITER = RateLimiter(GUEST_MINT_LIMIT, LOGIN_FAILURE_WINDOW_S)


def client_key(request: HTTPConnection) -> str:
    """The client address a rate limit is keyed on.

    The TCP peer, unless ``ADMIN_TRUSTED_PROXY_HOPS`` says how many proxies of
    ours sit in front. Each of those appends the address it saw to
    ``X-Forwarded-For``, so the client is that many entries from the right;
    everything further left was sent by the client and would let it pick a
    new key for every attempt.
    """
    peer = request.client.host if request.client else "unknown"
    if TRUSTED_PROXY_HOPS == 0:
        return peer
    entries = [e.strip() for e in ",".join(request.headers.getlist("x-forwarded-for")).split(",")]
    return entries[-TRUSTED_PROXY_HOPS] or peer if len(entries) >= TRUSTED_PROXY_HOPS else peer


def validate_startup_config() -> None:
    """Fail closed: required + unset token is a configuration error."""
    if ADMIN_MULTI_TENANT:
        if not ADMIN_SESSION_SECRET_SET:
            raise AuthConfigError(
                "ADMIN_MULTI_TENANT=true requires ADMIN_SESSION_SECRET: every tenant session "
                "cookie is signed with it, so it must be one explicit value shared by all "
                "replicas and kept across restarts (e.g. `openssl rand -hex 32`)."
            )
        if not hf_oauth_enabled() and not ADMIN_ALLOW_GUEST:
            raise AuthConfigError(
                "ADMIN_MULTI_TENANT=true but nobody can sign in: set OAUTH_CLIENT_ID and "
                "OAUTH_CLIENT_SECRET for Hugging Face OAuth, or ADMIN_ALLOW_GUEST=true to "
                "hand every visitor an isolated guest tenant (public demos only)."
            )
        log.info(
            "admin BFF running in MULTI-TENANT mode (auth_mode=%s, allow_guest=%s)",
            auth_mode(),
            ADMIN_ALLOW_GUEST,
        )
        return
    if ADMIN_UI_AUTH_REQUIRED and not ADMIN_UI_TOKEN:
        raise AuthConfigError(
            "ADMIN_UI_TOKEN is not set but ADMIN_UI_AUTH_REQUIRED=true. "
            "Set ADMIN_UI_TOKEN to a random secret (e.g. `openssl rand -hex 32`) "
            "or, for a loopback-only dev setup, set ADMIN_UI_AUTH_REQUIRED=false."
        )
    if not ADMIN_UI_TOKEN:
        log.warning(
            "admin BFF auth is DISABLED (ADMIN_UI_AUTH_REQUIRED=false, no ADMIN_UI_TOKEN); "
            "every route is reachable without credentials"
        )


def auth_enabled() -> bool:
    return ADMIN_MULTI_TENANT or bool(ADMIN_UI_TOKEN)


def token_matches(candidate: str | None) -> bool:
    if not candidate or not ADMIN_UI_TOKEN:
        return False
    return hmac.compare_digest(candidate.encode("utf-8"), ADMIN_UI_TOKEN.encode("utf-8"))


def operator_from_scope(scope: Scope) -> bool:
    """Whether the request carries the operator credential on any carrier:
    the token in the header or (where allowed) the query, or a signed admin
    session cookie. A raw token in the cookie is not a credential."""
    if token_matches(_bearer_from_scope(scope)):
        return True
    if query_token_allowed(scope) and token_matches(_query_token(scope)):
        return True
    return verify_admin_cookie(_cookie_token(scope))


def _header(scope: Scope, name: bytes) -> str | None:
    for k, v in scope.get("headers", ()):
        if k.lower() == name:
            return v.decode("latin-1")
    return None


def _bearer_from_scope(scope: Scope) -> str | None:
    auth = _header(scope, b"authorization")
    if auth and auth[:7].lower() == "bearer ":
        return auth[7:].strip()
    return None


def _query_token(scope: Scope) -> str | None:
    raw = scope.get("query_string", b"")
    if not raw:
        return None
    vals = parse_qs(raw.decode("latin-1")).get("token")
    return vals[0] if vals else None


def _cookie_value(scope: Scope, name: str) -> str | None:
    cookie = _header(scope, b"cookie")
    if not cookie:
        return None
    for part in cookie.split(";"):
        k, _, v = part.strip().partition("=")
        if k == name:
            return v
    return None


def _cookie_token(scope: Scope) -> str | None:
    return _cookie_value(scope, COOKIE_NAME)


def admin_cookie_needs_renewal(scope: Scope) -> bool:
    """Whether this caller proved the token in the header but holds no operator
    cookie, or one in the second half of its life.

    The header only: a cookie must not extend itself, or a leaked one would
    never expire.
    """
    if scope.get("type") != "http" or not token_matches(_bearer_from_scope(scope)):
        return False
    cookie = _cookie_token(scope)
    if cookie is None or not verify_admin_cookie(cookie):
        return True
    return int(cookie.split(".")[1]) - time.time() < ADMIN_SESSION_TTL_SECONDS / 2


def _renewing_send(scope: Scope, send: Send) -> Send:
    """``send`` that adds a fresh operator cookie to the response, unless the
    route sets or deletes that cookie itself (login, logout)."""
    prefix = f"{COOKIE_NAME}=".encode("latin-1")

    async def wrapped(message: Message) -> None:
        if message["type"] == "http.response.start":
            headers = list(message.get("headers", ()))
            if not any(k.lower() == b"set-cookie" and v.startswith(prefix) for k, v in headers):
                carrier = Response()
                set_admin_cookie(carrier, HTTPConnection(scope))
                headers += [(k, v) for k, v in carrier.raw_headers if k == b"set-cookie"]
                message = {**message, "headers": headers}
        await send(message)

    return wrapped


def tenant_from_scope(scope: Scope) -> str | None:
    """Return the verified tenant_id from the signed session cookie or Bearer/query token."""
    from_cookie = verify_tenant_cookie(_cookie_value(scope, TENANT_COOKIE_NAME))
    if from_cookie is not None:
        return from_cookie
    return verify_tenant_cookie(credential_from_scope(scope))


def resolve_request_tenant(request, query_tenant: str | None = None) -> str | None:
    """Authoritative tenant resolution for HTTP and WebSocket endpoints.

    When ``AdminAuthMiddleware`` verified a signed multi-tenant session cookie
    and bound ``request.state.tenant_id``, that verified tenant ALWAYS wins —
    client-supplied headers or query parameters can never spoof another user.
    """
    if request is not None and hasattr(request, "state"):
        bound = getattr(request.state, "tenant_id", None)
        if isinstance(bound, str) and bound:
            return bound
    if ADMIN_MULTI_TENANT:
        if request is not None and hasattr(request, "scope"):
            return tenant_from_scope(request.scope)
        return None
    if isinstance(query_tenant, str):
        return query_tenant
    if request is not None and hasattr(request, "headers"):
        return request.headers.get("x-tenant-id")
    return None


def require_operator(request) -> None:
    """Reject global operator/mutation endpoints for non-admin users in multi-tenant mode."""
    import sys

    live_auth = sys.modules.get("app.core.auth")
    multi_tenant = getattr(live_auth, "ADMIN_MULTI_TENANT", ADMIN_MULTI_TENANT)
    if not multi_tenant:
        return
    is_operator = getattr(live_auth, "operator_from_scope", operator_from_scope)
    if request is not None and hasattr(request, "scope") and is_operator(request.scope):
        return
    from fastapi import HTTPException

    raise HTTPException(
        status_code=403,
        detail="Operator action is disabled in multi-tenant mode",
    )


def query_token_allowed(scope: Scope) -> bool:
    """Whether this request may carry the token in its URL.

    Only a WebSocket, an SSE stream or an audio file: what ``WebSocket``,
    ``EventSource`` and ``<audio src>`` request cannot carry a header. On any
    other route a ``?token=`` is ignored, so a ``curl`` user who puts the
    token in a URL is refused rather than having it written to access logs
    on every call.
    """
    if scope.get("type") == "websocket":
        return True
    path = scope.get("path", "")
    return any(p.match(path) for p in QUERY_TOKEN_PATHS)


def credential_from_scope(scope: Scope) -> str | None:
    """First credential found, header > query (where allowed) > cookie."""
    query = _query_token(scope) if query_token_allowed(scope) else None
    return _bearer_from_scope(scope) or query or _cookie_token(scope)


def is_authorized(scope: Scope) -> bool:
    if not auth_enabled():
        return True
    if scope.get("path", "") in EXEMPT_PATHS:
        return True
    if ADMIN_MULTI_TENANT:
        tid = tenant_from_scope(scope)
        if tid is not None:
            scope.setdefault("state", {})["tenant_id"] = tid
            return True
    return operator_from_scope(scope)


_UNAUTHORIZED_BODY = b'{"data":null,"error":{"code":"UNAUTHORIZED","message":"missing or invalid ADMIN_UI_TOKEN"}}'


class AdminAuthMiddleware:
    """Pure ASGI middleware so HTTP, SSE and WebSocket share one gate.

    A rejected WebSocket is closed with 4401 *before* accept, so the client
    sees a failed handshake rather than an open-then-closed socket.
    """

    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        kind = scope.get("type")
        if kind not in ("http", "websocket") or is_authorized(scope):
            if admin_cookie_needs_renewal(scope):
                send = _renewing_send(scope, send)
            await self.app(scope, receive, send)
            return

        if kind == "websocket":
            await send({"type": "websocket.close", "code": 4401, "reason": "unauthorized"})
            return

        # CORS preflights carry no credentials by design; let CORSMiddleware
        # (outer) answer them.  Any other unauthenticated request is refused.
        if scope.get("method") == "OPTIONS":
            await self.app(scope, receive, send)
            return

        await send(
            {
                "type": "http.response.start",
                "status": 401,
                "headers": [
                    (b"content-type", b"application/json"),
                    (b"www-authenticate", b'Bearer realm="voice-pipes-admin"'),
                    (b"cache-control", b"no-store"),
                ],
            }
        )
        await send({"type": "http.response.body", "body": _UNAUTHORIZED_BODY})
