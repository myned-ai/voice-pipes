# Ephemeral Client JWT Authentication

**Status:** Stable

Short-lived, HS256-signed JSON Web Tokens (RFC 7519) let browser and mobile clients connect to Voice Pipes workers without ever holding the long-lived `VP_CLIENT_TOKEN`. They also cryptographically bind each session's identity (`sub`), `tenant_id`, allowed `pipeline`, `scopes`, and maximum duration (`max_session_duration_s`) so callers cannot spoof headers or query parameters.

---

## Why Use Ephemeral Client JWTs?

| Mode | Static `VP_CLIENT_TOKEN` | Ephemeral Client JWT (`VP_CLIENT_JWT_SECRET`) |
|---|---|---|
| Browser / mobile safety | Must never be shipped to browsers; requires a proxy | Safe to hand directly to a browser or mobile app for one session |
| Lifetime | Long-lived until manual rotation | Short-lived (default **5 minutes**, configurable up to `jwt_max_ttl_s`) |
| Tenant & pipeline isolation | Relies on `X-Tenant-Id` / `?tenant_id=` headers | Cryptographically bound in the signed token; spoofing returns `403` |
| Session duration ceiling | Worker-wide only | Optional per-token `max_session_duration_s` ceiling |
| Migration | Works alongside JWTs in dual-mode | Enable with one env var; zero downtime |

---

## How It Works

```mermaid
sequenceDiagram
    participant App as App Backend / Admin BFF
    participant Orch as Orchestrator (:9090)
    participant Client as Browser / Mobile / Proxy
    participant Worker as Worker /ws (:8800)

    App->>Orch: POST /api/v1/tokens (Bearer VP_ADMIN_TOKEN)
    Note right of Orch: Signs HS256 JWT with<br/>VP_CLIENT_JWT_SECRET
    Orch-->>App: { token, expires_at, expires_in_s, jti }
    App-->>Client: Short-lived JWT
    Client->>Worker: WS /ws (Bearer JWT or ?token=JWT)
    Note right of Worker: Verifies HS256 signature, exp/nbf,<br/>iss, scopes, pipeline, tenant_id
    Worker-->>Client: WebSocket session established
```

1. Your application backend (or the Voice Pipes Admin Backend) authenticates the end user and calls `POST /api/v1/tokens` on the orchestrator using `VP_ADMIN_TOKEN`.
2. The orchestrator signs a short-lived HS256 JWT with `VP_CLIENT_JWT_SECRET`.
3. The client opens `/ws` on the worker presenting the JWT as `Authorization: Bearer <jwt>` (or `?token=<jwt>` for browser WebSocket APIs).
4. The worker verifies the signature in constant time, enforces `exp`/`nbf`/`iss`, checks `scopes`, `pipeline`, and `tenant_id`, and binds `sub` and `max_session_duration_s` onto the session.

---

## Quick Setup

### 1. Set the shared signing secret

Add a strong random secret (32+ bytes) to `voice-pipes/.env`:

```env
VP_CLIENT_JWT_SECRET=replace-with-a-long-random-secret
```

The secret must be at least 32 bytes (the HS256 hash size); `openssl rand -base64 48` makes one. A shorter secret is a startup error on the orchestrator and on every worker.

`voice-pipes/deploy/docker/docker-compose.yml` automatically passes `VP_CLIENT_JWT_SECRET` to the `orchestrator` and every worker container.

### 2. Dual-mode vs. JWT-only mode

Voice Pipes supports three modes on the worker's `/ws` surface:

- **Dual-mode (default during migration)**: Both `VP_CLIENT_TOKEN` and `VP_CLIENT_JWT_SECRET` are set. Workers accept either the static token or a valid HS256 JWT.
- **JWT-only mode**: Only `VP_CLIENT_JWT_SECRET` is set (`VP_CLIENT_TOKEN` unset). `[auth] required = true` is satisfied by `VP_CLIENT_JWT_SECRET` alone — static shared tokens are disabled.
- **Static-only mode**: `VP_CLIENT_JWT_SECRET` is unset. `POST /api/v1/tokens` returns `503 SERVICE_UNAVAILABLE` (`JWT_NOT_CONFIGURED`) and workers authenticate with `VP_CLIENT_TOKEN`.

### 3. Optional `[auth]` tuning in TOML

Both the orchestrator and worker configs accept these optional fields under `[auth]`:

```toml
[auth]
required = true
client_jwt_secret_env = "VP_CLIENT_JWT_SECRET"  # env var holding the HS256 secret
jwt_issuer = "my-voice-app"                     # optional: require matching `iss` claim
jwt_audience = "prod-eu"                         # optional: stamp and require this `aud` claim
jwt_leeway_s = 30                               # clock-skew leeway for exp / nbf
jwt_default_ttl_s = 300                         # default token lifetime (seconds)
jwt_max_ttl_s = 3600                            # upper bound on requested ttl_s
```

---

## Minting a Token (`POST /api/v1/tokens`)

The minting endpoint lives on the orchestrator admin API (`:9090`) and requires `Authorization: Bearer $VP_ADMIN_TOKEN`.

### Request

```bash
curl -sS -X POST http://localhost:9090/api/v1/tokens \
  -H "Authorization: Bearer $VP_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "sub": "user-42",
    "tenant_id": "acme",
    "pipeline": "custom-classic",
    "ttl_s": 120,
    "max_session_duration_s": 600,
    "scopes": ["ws:connect"]
  }'
```

| Field | Required | Description |
|---|---|---|
| `sub` | Yes | Non-empty user or client identifier. Recorded on the session as `auth_identity`. |
| `tenant_id` | No | Cryptographically bound tenant ID (validated against `TenantId` rules). |
| `pipeline` | No | Restricts the token to a worker serving this exact `[pipeline] name`. |
| `ttl_s` | No | Token lifetime in seconds (`1..=jwt_max_ttl_s`; defaults to `jwt_default_ttl_s`). |
| `max_session_duration_s` | No | Per-session duration cap; the worker enforces the stricter limit between this value and its own configured ceiling. |
| `scopes` | No | Capability list (defaults to `["ws:connect"]`). |

### Response (`200 OK`)

```json
{
  "data": {
    "token": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9...",
    "token_type": "Bearer",
    "expires_at": "2026-11-29T10:52:00Z",
    "expires_in_s": 120,
    "jti": "c9f8b88a-9b1c-4d3e-8f2a-1234567890ab"
  },
  "error": null
}
```

### Error responses

- **`400 BAD_REQUEST`**: Empty `sub`, invalid `tenant_id`, or `ttl_s` outside `1..=jwt_max_ttl_s`.
- **`503 SERVICE_UNAVAILABLE`** (`JWT_NOT_CONFIGURED`): `VP_CLIENT_JWT_SECRET` is not set on the orchestrator.

---

## Worker Enforcement on `/ws`

When a connection authenticates with a JWT, the worker enforces every claim before upgrading the WebSocket:

- **Algorithm & size**: Rejects tokens > 8 KiB, malformed JWS, and any `alg` other than `"HS256"` (including `"none"`).
- **Expiration (`exp` / `nbf`)**: Expired tokens receive `401 UNAUTHORIZED` with `error.code = "TOKEN_EXPIRED"`.
- **Scopes**: If `scopes` is non-empty, it must include `"ws:connect"` or `"*"` — otherwise `403 FORBIDDEN`.
- **Pipeline restriction**: If `pipeline` is set and does not match the worker's `[pipeline] name` — `403 FORBIDDEN`.
- **Tenant binding**: The JWT's `tenant_id` is authoritative. If the client also sends an `X-Tenant-Id` header or `?tenant_id=` query parameter with a different value, the worker rejects the connection with `403 FORBIDDEN`.
- **Session duration**: If `max_session_duration_s` is set, the worker applies `min(worker_max_duration, jwt_max_duration)`.

---

## Admin UI Playground Integration

You do not need any extra Admin UI configuration to use ephemeral JWTs in the Playground:

1. When you click **Start session** in the Admin UI, the Admin Backend's `/api/v1/playground/ws` proxy calls `POST /api/v1/tokens` on the orchestrator (binding the resolved `tenant_id` and target worker's `pipeline_name`).
2. If the orchestrator returns a JWT, the proxy presents `Authorization: Bearer <jwt>` to the worker.
3. If `VP_CLIENT_JWT_SECRET` is not configured (`503 JWT_NOT_CONFIGURED`), the proxy falls back transparently to `VP_CLIENT_TOKEN`.

---

## See Also

- [Deployment › Authentication](deployment.md#authentication)
- [Multi-tenancy and data isolation](multi-tenancy.md)
- [Configuration reference › `[auth]`](../reference/config.md#auth)
- [HTTP API reference](../reference/http-api.md)
