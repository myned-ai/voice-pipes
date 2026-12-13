# Multi-Tenancy, Data Isolation & Retention

**Status:** active  
**Last verified:** 2026-12-12  
**Owner:** Core Runtime & Admin Console  

Voice Pipes provides native, production-grade multi-tenancy designed for multi-tenant SaaS deployments, hosted evaluation playgrounds (such as Hugging Face Spaces or web demos), and privacy-regulated environments (HIPAA, GDPR, SOC 2).

Multi-tenancy in Voice Pipes guarantees three foundational properties:
1. **Cryptographic / Path-Safe Data Isolation**: Tenant data (audit captures, audio recordings, SQLite turn indexes) are physically partitioned on disk and in database queries by a validated `TenantId`.
2. **Zero Data Retention (ZDR) Option**: Tenants requiring strict compliance can disable disk persistence of raw microphone audio and synthesized speech while preserving real-time telemetry metrics.
3. **Noisy Neighbor & Quota Protection**: Concurrency and session lifetimes can be capped per tenant to prevent one tenant from monopolizing worker capacity.

---

## 1. Tenant Identification & Ingress Routing

Voice Pipes extracts the tenant identifier from client connections using three complementary mechanisms in precedence order:

```mermaid
flowchart TD
    Client["Client / SDK / Browser"] --> Request["WebSocket Upgrade Request"]
    Request --> CheckHeader{"Header:<br><code>X-Tenant-Id</code>?"}
    CheckHeader --"Yes"--> ValidHeader["Validate TenantId"]
    CheckHeader --"No"--> CheckBearer{"Bearer Token:<br><code>vp_live_&lt;tenant&gt;_*</code>?"}
    CheckBearer --"Yes"--> ValidBearer["Extract & Validate TenantId"]
    CheckBearer --"No"--> CheckQuery{"Query Param:<br><code>?tenant_id=...</code>?"}
    CheckQuery --"Yes"--> ValidQuery["Validate TenantId"]
    CheckQuery --"No"--> DefaultTenant["Unpartitioned / Default Tenant"]
    
    ValidHeader & ValidBearer & ValidQuery --> AttachMetadata["Attach to SessionMetadata"]
    DefaultTenant --> AttachMetadata
```

### Supported Ingress Formats

1. **Explicit HTTP Header**:
   ```http
   GET /ws HTTP/1.1
   Host: worker.voice-pipes.internal:8800
   Upgrade: websocket
   Connection: Upgrade
   X-Tenant-Id: acme-corp
   ```

2. **Bearer API Key Prefix**:
   Standardized API keys with tenant namespaces (`vp_live_<tenant>_<secret>` or `vp_test_<tenant>_<secret>`):
   ```http
   Authorization: Bearer vp_live_acme-corp_9f83a02c...
   ```

3. **Query Parameter (Browser WebSocket Fallback)**:
   For environments where browser `WebSocket` APIs cannot attach custom headers:
   ```
   wss://worker.voice-pipes.internal:8800/ws?tenant_id=acme-corp
   ```

### Path-Safe Identifier Validation

Every tenant identifier is validated against the strict pattern:
`^[A-Za-z0-9][A-Za-z0-9_-]*$` (maximum length 64 bytes).

Any attempt to supply directory traversal patterns (`..`, `/`, `\`), null bytes, or special shell characters is rejected immediately at ingress with HTTP `400 Bad Request`.

---

## 2. Capture Storage Partitioning

When audit capture is enabled (`[pipeline.audit] enabled = true`), session artifacts are automatically partitioned by tenant on disk:

```
captures/
├── acme-corp/
│   └── 3f8a410b-81ea-42b7-a3d8-21d3f9543e01/
│       ├── metadata.json
│       ├── events.jsonl
│       ├── 001_mic_raw.wav
│       └── 001_tts_frag_0.wav
├── globex-industries/
│   └── 7c2a11de-3b4e-4e6f-b148-3a992bc01289/
│       ├── metadata.json
│       └── events.jsonl
└── sess-legacy-flat/           <-- Unscoped / legacy fallback
    ├── metadata.json
    └── events.jsonl
```

### Cross-Tenant Isolation Guarantees
- The admin backend enforces strict tenant scoping: a request with `X-Tenant-Id: acme-corp` querying a session belonging to `globex-industries` returns `404 Not Found`.
- Direct audio streaming routes (`/audio/turn/{utt}/tts_concat.wav`, `/audio/turn/{utt}/as-heard.wav`, etc.) resolve only within the caller's tenant directory.

---

## 3. Zero Data Retention (ZDR)

For privacy-sensitive tenants or publicly accessible shared demos, Voice Pipes supports **Zero Data Retention**:

```toml
[pipeline.audit]
enabled = true
captures_dir = "captures"
zero_data_retention = true  # Audio waveforms are never written to disk
```

When `zero_data_retention = true`:
- **Telemetry Preserved**: Event logs (`events.jsonl`), latency metrics (TTFT, TTFB, RTF), and token usage records are captured.
- **Audio Discarded**: Microphone PCM input (`*_mic_raw.wav`), processed audio (`*_mic_16k.wav`), and synthesized TTS output fragments (`*_tts_frag_*.wav`) are completely dropped at the streaming sink.

---

## 4. Multi-Tenant Retention Sweeping

The background audit retention worker runs at boot and every 6 hours, cleaning expired captures according to retention policy:
- Recursively inspects every tenant subfolder.
- Evaluates the newest modified file in each session against `retention_days`.
- Deletes expired session directories.
- Prunes empty tenant subdirectories once all their sessions have expired.

---

## 5. Orchestrator Session Store Scoping

In fleet deployments with an orchestrator:
- SQLite session metadata includes an indexed `tenant_id` column (`idx_sessions_tenant`).
- Queries to `GET /api/v1/sessions?tenant_id=<id>` filter at the database engine level.
- Orchestrator capture reconciler (`reconcile_sessions_from_captures`) walks both flat and tenant-partitioned capture directories, recovering tenant metadata automatically if the database was recreated.

---

## 6. Per-Tenant Concurrency Quotas & Queueing

To prevent a single tenant from monopolizing worker capacity or flooding the waiting queue, enable `[dispatch.admission]` in `orchestrator.toml` (or set `VP_ADMISSION_ENABLED=true` and `VP_ADMISSION_MAX_PER_TENANT=1`):

- `max_per_tenant` caps the combined total of **active + leased + queued** sessions for any single `tenant_id`.
- In multi-tenant Admin BFF mode (`ADMIN_MULTI_TENANT=true`), `GET /api/v1/capacity` automatically strips `per_tenant_active` so tenants see only aggregate slot availability and queue depth, never another tenant's identifier.
- See [Admission Control, FIFO Waiting Queue & Production Autoscaling](admission-control-and-autoscaling.md).

---

## 7. Admin Console Sign-in in Multi-Tenant Mode

The admin backend (BFF) has two modes. In the default single-tenant mode one operator credential, `ADMIN_UI_TOKEN`, opens everything. In multi-tenant mode (`ADMIN_MULTI_TENANT=true`) every browser session is bound to one `tenant_id` by an HMAC-signed `vp_tenant_session` cookie, and the operator credential is an extra, optional role on top.

| Variable | Default | Meaning |
|---|---|---|
| `ADMIN_MULTI_TENANT` | `false` | Per-user tenant sessions instead of one shared operator token. |
| `ADMIN_SESSION_SECRET` | *required in multi-tenant mode* | Signs every tenant and operator session cookie. One explicit value shared by all replicas and kept across restarts (`openssl rand -hex 32`). The backend refuses to start without it; it never falls back to the OAuth client secret, the admin token or a per-process random value. |
| `OAUTH_CLIENT_ID`, `OAUTH_CLIENT_SECRET` | unset | Hugging Face OAuth sign-in. The sanitized user name becomes the `tenant_id`. |
| `ADMIN_ALLOW_GUEST` | `false` | Hand every visitor an isolated throw-away tenant (`u-<random>`) with no sign-in. For public demos only. Off unless set; with neither OAuth nor guests enabled the backend refuses to start, because nobody could sign in. |
| `ADMIN_UI_TOKEN` | unset | The operator credential. In multi-tenant mode it unlocks the operator-only routes below; in single-tenant mode it is the only credential. |
| `ADMIN_SESSION_TTL_SECONDS` | `43200` | Lifetime of tenant and operator session cookies (minimum 300). The operator cookie is renewed while the console keeps sending its token. |
| `ADMIN_LOGIN_FAILURE_LIMIT`, `ADMIN_LOGIN_FAILURE_WINDOW_S` | `10`, `60` | Failed `POST /api/v1/auth/login` attempts one client address may make per window before it is answered `429` for the rest of the window. Keyed on the TCP peer address; counted per replica. |
| `ADMIN_TRUSTED_PROXY_HOPS` | `0` | How many reverse proxies of yours sit in front of the backend. With `n`, the client address for the limits above is the `n`th `X-Forwarded-For` entry from the right; with `0` the header is ignored, because a client can send any value. Behind a proxy, leave it at `0` and all clients share one limit: set it. |
| `ADMIN_GUEST_MINT_LIMIT` | `20` | New guest tenants one client address may create per window. A browser that already holds a tenant cookie only refreshes it and is not counted. |

**The operator cookie never carries the token.** `POST /api/v1/auth/login` answers a correct token with an `HttpOnly` `vp_admin_ui` cookie that holds a signed, expiring session (`op.<expiry>.<signature>`), signed with `ADMIN_SESSION_SECRET` or, in single-tenant mode, with a key derived from the token. A leaked cookie is a session that expires and that rotating the token revokes, not the credential. A raw token placed in the cookie is refused.

**Operator-only routes.** In multi-tenant mode a tenant session is refused (`403`) on everything that acts on or reads the shared fleet rather than the tenant's own data: worker parameter edits and probes, the usage roll-up, and all of `/api/v1/benchmark/*` (experiments, their runs, results and audio, and test suites), because experiments run against shared workers and are stored by the orchestrator without a tenant. The operator reaches them with `Authorization: Bearer <ADMIN_UI_TOKEN>` or the signed operator cookie.

**Shared by design.** Worker, component, pipeline and metrics listings are fleet-wide reads that every tenant of a shared playground sees; they carry no tenant data. Session, turn, capture, analytics and audio routes are filtered to the caller's `tenant_id` at the storage layer (§2).
