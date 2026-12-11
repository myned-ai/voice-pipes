# Plan: WebRTC-to-WS Edge Gateway (`voice-pipes-webrtc-gateway`)

**Branch:** `feat/webrtc-edge-gateway`  
**Status:** In progress  
**Scope:** Standalone Rust WHIP/WebRTC-to-WebSocket edge gateway (`voice-pipes-webrtc-gateway`), Admin Backend WHIP proxy, Admin UI Playground `Transport` setting + `WebRtcAdapter`, and documentation.

---

## 1. Why a Decoupled Edge Gateway

Plain WebSocket (+ Opus) remains the default transport for `voice-pipes` workers: it works over standard TCP `443`, needs zero TURN relays, and is ideal for server-to-server, telephony, and broadband web.

For **mobile browsers, speakerphone calls, and lossy cellular networks**, WebRTC provides two capabilities that TCP WebSockets cannot match in a browser sandbox:
1. **Native OS/Browser Hardware AEC + NetEQ adaptive jitter buffer** (eliminating speakerphone self-barge-in on iOS Safari / mobile Chrome).
2. **UDP/SRTP media transport** (no TCP head-of-line stalling under 2–5% packet loss).

By placing a lightweight **WebRTC-to-WS Edge Gateway** in front of `/ws`, workers stay untouched inside the private VPC/LAN while browsers get full WebRTC media termination at the edge—**strictly opt-in** per deployment, per tenant (via JWT scopes), or per Playground session.

```mermaid
flowchart LR
    Browser["Browser / Mobile<br/>(Hardware AEC + NetEQ + Opus)"]
    Gateway["voice-pipes-webrtc-gateway<br/>(WHIP POST /whip + str0m ICE/DTLS/SRTP + DataChannel)"]
    Worker["voice-pipes Worker<br/>(Existing /ws Pipeline)"]

    Browser <-- "WebRTC (UDP/SRTP Opus + DataChannel)" --> Gateway
    Gateway <-- "WebSocket (/ws)<br/>Private VPC / LAN" --> Worker
```

---

## 2. Industry Best Practices (Security & Performance)

### Security
1. **No `aws-lc-rs` / `openssl` drift:** `str0m` is built with `default-features = false, features = ["rust-crypto"]` so it complies with `deny.toml` (`ring` / pure-Rust crypto only).
2. **Fail-closed WHIP AuthN (`POST /whip` & `DELETE /whip/session/{id}`):**
   - Supports Ephemeral Client JWTs (`VP_CLIENT_JWT_SECRET`, HS256) and/or static `VP_CLIENT_TOKEN`, reusing the same fail-closed `[auth]` semantics as `voice-pipes`.
   - Enforces `webrtc:connect` (or `ws:connect` / `*`) scope on JWTs and forwards the verified `Authorization` / `X-Tenant-Id` upstream to the worker `/ws`.
   - Session teardown (`DELETE /whip/session/{id}`) requires either the matching session bearer token or the admin/client token.
3. **SSRF Protection on Upstream Target Resolution:**
   - Never allow arbitrary `ws://` URLs from untrusted clients.
   - Support either a configured `upstream_ws_url` / `orchestrator_url` (resolving `worker_id` via orchestrator `/api/v1/workers`), or an explicit `allowed_upstream_hosts` allowlist.
4. **DTLS-SRTP & ICE Hardening:**
   - Ephemeral per-process / per-session self-signed DTLS certificate generated via `str0m`, verified by the browser via SDP `a=fingerprint:sha-256`.
   - Single-port UDP multiplexing (one bound UDP socket per gateway or bounded session cap `max_sessions`) so firewall rules stay minimal (`1` UDP port, e.g. `3478` or `50000`) and port-exhaustion DoS is prevented.
   - Strict SDP offer size limit (64 KiB) and DataChannel message size limit (1 MiB, matching `MAX_CLIENT_MESSAGE_BYTES`).
   - Hard idle/ICE-disconnect timeout so abandoned peer connections reclaim UDP/WS resources promptly.

### Performance
1. **Zero-copy / Minimal-transcode Media Path:**
   - **Browser → Gateway → Worker:** Inbound WebRTC Opus RTP (48 kHz) is decoded via `voice-pipes-codec-opus` (`libopus`) or forwarded cleanly to the worker `/ws` at its negotiated sample rate.
   - **Worker → Gateway → Browser:** Outbound worker audio is encoded to 20 ms Opus frames (`libopus`, `Application::Voip`, `Signal::Voice`, `32 kbps VBR`, `DTX=false`) and packetized onto the `str0m` audio `StreamTx` with monotonic RTP timestamps (`960` samples @ 48 kHz per 20 ms frame).
2. **Instant `ClearAudio` Barge-in Flush:**
   - When the worker sends `ServerControl::ClearAudio` over `/ws`, the gateway **immediately drops all queued outbound audio packets** before forwarding `ClearAudio` over the `RTCDataChannel`, preventing 100–300 ms of stale buffered speech from leaking to the speaker.
3. **Reliable Ordered DataChannel (`"voice-pipes"`):**
   - All JSON control, `configure`, `session_ready`, `state_changed`, `transcript`, `client_tools`, and `playback_report` frames ride over one ordered, reliable SCTP DataChannel, preserving exact wire-protocol semantics.
4. **Sans-I/O Single-Task Event Loop per Session:**
   - Each WHIP session runs in one Tokio task driving `str0m::Rtc` (`poll_output` → UDP send / DataChannel / audio decode, `tokio::select!` on UDP recv, upstream WS recv, and `Rtc::timeout`), with zero locks held across `.await`.

---

## 3. Implementation Components

### A. Rust Gateway Crate (`voice-pipes-webrtc-gateway/`)
- **`Cargo.toml`**: Workspace member depending on `voice-pipes-sdk`, `voice-pipes-net`, `voice-pipes-codec-opus`, `str0m` (`rust-crypto`), `axum`, `tokio`, `tokio-tungstenite`, `serde`, `serde_json`, `tracing`, `clap`.
- **Binary (`voice-pipes-webrtc-gateway`)**:
  - `POST /whip` — RFC 9725 WHIP signaling endpoint (`Content-Type: application/sdp` offer → `201 Created` SDP answer + `Location` + `Link` STUN/TURN headers).
  - `DELETE /whip/session/{id}` — Tear down an active WebRTC session.
  - `GET /healthz`, `GET /readyz` — Kubernetes liveness/readiness probes.
  - `src/whip.rs` — SDP offer/answer handling, ICE candidate injection (`public_ip` / `udp_port`), STUN/TURN `Link` headers.
  - `src/bridge.rs` — Sans-I/O `str0m` loop bridging Opus RTP ↔ `voice-pipes-codec-opus` ↔ worker `/ws` (`0x01` PCM / `0x02` Opus) and `RTCDataChannel` ↔ `/ws` JSON text frames + `ClearAudio` flush.
  - `src/config.rs` — CLI flags + env vars (`VP_WEBRTC_BIND`, `VP_WEBRTC_UDP_BIND`, `VP_WEBRTC_PUBLIC_IP`, `VP_WEBRTC_UPSTREAM_WS`, `VP_WEBRTC_STUN_URLS`, `VP_WEBRTC_TURN_URL`, `VP_CLIENT_TOKEN`, `VP_CLIENT_JWT_SECRET`, `VP_WEBRTC_MAX_SESSIONS`).
- **Docker Compose integration**: Optional `webrtc` profile in `voice-pipes/deploy/docker/docker-compose.yml` + `voice-pipes-webrtc-gateway/Dockerfile` so it is zero-overhead when not selected.

### B. Admin Backend WHIP Proxy (`voice-pipes-admin/backend/`)
- Add `POST /api/v1/playground/whip?worker_id=...` (and `DELETE /api/v1/playground/whip/{session_id}`) in `app/routers/playground.py` (authenticated by `ADMIN_UI_TOKEN` cookie/header, forwarding `VP_CLIENT_TOKEN` to `WEBRTC_GATEWAY_URL`, default `http://host.docker.internal:8815` / `http://127.0.0.1:8815`).
- Expose `webrtc_enabled: bool` in `GET /api/v1/config` (and/or `GET /api/v1/playground/capabilities`) so the UI knows whether a gateway is configured.

### C. Admin UI Playground (`voice-pipes-admin/frontend/`)
1. **Separate Transport Setting (`SettingsPanel.tsx` & `Playground.tsx`):**
   - Add `transport: "websocket" | "webrtc"` to `Settings` (default `"websocket"`), rendered as a **Transport** dropdown (`WebSocket (Direct)` vs `WebRTC (Edge Gateway)`) in `SettingsPanel.tsx`, alongside **Wire Audio Codec**.
   - When `transport === "webrtc"`, disable WebSocket-only `Wire Audio Codec` (WebRTC always uses Opus over SRTP) and `Playback Prebuffer (ms)` (WebRTC uses browser NetEQ).
2. **Full `WebRtcAdapter` (`src/lib/transport/webrtc-adapter.ts`):**
   - Implement `TransportAdapter`:
     - `connect(url, config)`: opens `RTCPeerConnection` (with optional `iceServers`), adds `sendrecv` audio transceiver from `getUserMedia` (or attaches local mic track), creates ordered `"voice-pipes"` `RTCDataChannel`, creates SDP offer, `POST`s SDP to WHIP endpoint, applies SDP answer, waits for DataChannel open, and exposes inbound `MediaStream` via `onRemoteStream` / `<audio>` element.
     - `sendText` / `sendControl` / `sendMessage` / `sendTimingReport` / `sendPlaybackReport` / `sendPlaybackQuality` / `sendPlaybackComplete`: JSON envelopes sent over the `"voice-pipes"` `RTCDataChannel` (matching `WebSocketAdapter`).
     - `sendAudio`: no-op / ignored in WebRTC mode because mic audio flows over the `RTCRtpTransceiver` track.
     - `disconnect()`: closes DataChannel + `RTCPeerConnection`, sends `DELETE` to WHIP resource URL.
   - Update `createTransport("webrtc")` in `src/lib/transport/index.ts` so `WebRtcAdapter` is enabled without throwing an experimental-stub error.
   - Update `VoicePipesSessionCore.ts`:
     - When `transportType === "webrtc"`, attach the remote `MediaStream` to a hidden `<audio>` element (for native browser AEC + NetEQ playback) instead of scheduling PCM buffers in `AudioPlaybackService`, and let `WebRtcAdapter` own the `getUserMedia` mic track in `startMic()`.

---

## 4. Documentation Plan

1. **New Guide: `docs/guides/webrtc-gateway.md`**
   - Architecture diagram (Browser ↔ WHIP Edge ↔ VPC `/ws` Worker) and comparison with WebSocket + Opus.
   - Security model (JWT auth, SSRF allowlisting, DTLS-SRTP, single-port UDP mux, TURN over TLS 443).
   - Quickstart: running `voice-pipes-webrtc-gateway` locally, in Docker Compose (`--profile webrtc`), and in Kubernetes.
   - Using WebRTC in the Admin UI Playground (**Settings → Transport → WebRTC (Edge Gateway)**).
   - Configuration reference (env vars, CLI flags, STUN/TURN).
2. **Updates to Existing Docs:**
   - `docs/SUMMARY.md` — add `guides/webrtc-gateway.md`.
   - `docs/guides/deployment.md` — add the `webrtc` compose profile and UDP port note.
   - `docs/reference/http-api.md` — document `POST /whip` and `DELETE /whip/session/{id}`.
   - `docs/roadmap.md` — move WebRTC Edge Gateway from Later to Done recently.

---

## 5. Verification Plan

1. **Rust unit & integration tests (`voice-pipes-webrtc-gateway`)**:
   - Config validation & SSRF upstream allowlist tests.
   - WHIP SDP offer → answer negotiation test (`POST /whip` returning `201` + valid SDP answer + `Location` + `DELETE` teardown).
   - `workspace_rules` (`cargo test -p voice-pipes-cli --test workspace_rules`) and `cargo clippy --workspace -- -D warnings`.
   - `cargo deny check` (verifying `str0m` with `rust-crypto` introduces zero banned crypto crates or license/duplicate issues).
2. **Admin Backend tests**:
   - `POST /api/v1/playground/whip` auth, worker validation (`403`/`404`), and proxy forwarding tests.
3. **Admin Frontend checks**:
   - `npm run lint`, `npx tsc -b`, `npm test` (including `WebRtcAdapter` unit tests and `SettingsPanel` transport selector tests).
