# WebRTC Edge Gateway (WHIP)

**Status:** active
**Last verified:** 2026-12-02
**Owner:** Runtime / Transport

The **Voice Pipes WebRTC Edge Gateway** (`voice-pipes-webrtc-gateway`) is an opt-in, standalone edge proxy that bridges browser/mobile **WebRTC** clients (RFC 9725 WHIP + Opus RTP + `RTCDataChannel`) to internal `voice-pipes` worker `/ws` endpoints.

Keeping WebRTC at the edge preserves `voice-pipes`'s zero-lock, sub-500ms core loop (`ws://` / `wss://` over localhost or VPC) while giving WAN/browser clients:

- **UDP media with browser NetEQ jitter buffer** (no TCP head-of-line blocking on packet loss).
- **Hardware Acoustic Echo Cancellation (AEC)** when playing remote `<audio>` tracks in browsers.
- **20 ms Opus RTP** (`48 kHz`) and an ordered `"voice-pipes"` **`RTCDataChannel`** carrying the exact same JSON control, transcript, metrics, and client-tool frames as WebSocket.
- **Instant barge-in (`ClearAudio`) flush**: on `ServerControl::ClearAudio`, the gateway immediately drains its outbound RTP queue and resets the Opus encoder so zero stale audio leaks after interruption.

---

## Architecture

```text
Browser (Playground / SDK)
  │
  ├─ POST /api/v1/playground/whip?worker_id=<id> (SDP Offer)
  │    └─► Admin Backend (auth cookie + ephemeral JWT mint)
  │          └─► POST /whip?upstream=ws://worker:8800/ws
  │                └─► voice-pipes-webrtc-gateway (str0m + libopus)
  │                      ├─ UDP/DTLS-SRTP (Opus RTP) ◄──► Browser
  │                      ├─ RTCDataChannel ("voice-pipes") ◄──► Browser
  │                      └─ WS /ws (0x01 PCM + JSON) ◄──► voice-pipes worker
```

---

## Running the Gateway

### From source

```sh
cargo run --release -p voice-pipes-webrtc-gateway -- \
  --bind 0.0.0.0:8815 \
  --udp-ip 0.0.0.0 \
  --public-ip 127.0.0.1 \
  --upstream-ws ws://127.0.0.1:8800/ws \
  --stun-urls stun:stun.l.google.com:19302
```

### Environment variables

| Variable | Default | Description |
|---|---|---|
| `VP_WEBRTC_BIND` | `0.0.0.0:8815` | HTTP signaling bind address (`POST /whip`, `DELETE /whip/session/{id}`, `/healthz`, `/readyz`) |
| `VP_WEBRTC_UDP_IP` | `0.0.0.0` | Local UDP IP for per-session ICE/DTLS-SRTP sockets |
| `VP_WEBRTC_UDP_PORT_MIN` | `0` | Optional inclusive start of UDP media port range (`0` = OS ephemeral) |
| `VP_WEBRTC_UDP_PORT_MAX` | `0` | Optional inclusive end of UDP media port range (`0` = OS ephemeral) |
| `VP_WEBRTC_PUBLIC_IP` | `127.0.0.1` | Public/advertised IP placed in ICE host candidates (set to host/node public IP in production) |
| `VP_WEBRTC_UPSTREAM_WS` | `ws://127.0.0.1:8800/ws` | Default upstream worker `/ws` URL |
| `VP_WEBRTC_ALLOWED_UPSTREAMS` | *(empty)* | Comma-separated SSRF allowlist of `host[:port]` permitted via `?upstream=`. Empty = only `VP_WEBRTC_UPSTREAM_WS`'s host |
| `VP_WEBRTC_STUN_URLS` | *(empty)* | Comma-separated STUN URLs advertised in RFC 9725 `Link` headers |
| `VP_WEBRTC_TURN_URL` | *(empty)* | Optional TURN/TURNS URL advertised in `Link` headers |
| `VP_WEBRTC_TURN_USERNAME` | *(empty)* | Optional TURN username |
| `VP_WEBRTC_TURN_CREDENTIAL` | *(empty)* | Optional TURN password/credential |
| `VP_WEBRTC_MAX_SESSIONS` | `256` | Concurrent session cap (`503 CAPACITY_FULL` when reached) |
| `VP_WEBRTC_CORS_ORIGINS` | `*` | Comma-separated CORS allowed origins |
| `VP_CLIENT_TOKEN` | *(empty)* | Static client bearer token (if set, `POST /whip` requires auth and forwards it to `/ws`) |
| `VP_CLIENT_JWT_SECRET` | *(empty)* | HS256 secret for verifying Ephemeral Client JWTs (`webrtc:connect` or `ws:connect` scope) |
| `VP_JWT_ISSUER` | *(empty)* | Optional expected `iss` claim on client JWTs |
| `VP_WEBRTC_AUTH_REQUIRED` | `false` | Fail closed at startup if neither `VP_CLIENT_TOKEN` nor `VP_CLIENT_JWT_SECRET` is configured |

---

## Enabling WebRTC in the Admin UI Playground

The quickest way locally is via the stack launcher scripts (which build and start `voice-pipes-webrtc-gateway` with auto-detected host LAN IP and export `WEBRTC_GATEWAY_URL` automatically):

```sh
# Linux / macOS
./launch-stack.sh --webrtc

# Windows PowerShell
.\launch-stack.ps1 -WebRtc
```

Or manually:

1. Start `voice-pipes-webrtc-gateway` (with `--public-ip` reachable by the browser, and `--allowed-upstreams` matching your worker hosts, e.g. `worker-custom-gpu:8800,127.0.0.1:8800`).
2. Set `WEBRTC_GATEWAY_URL` on the Admin Backend (for example `WEBRTC_GATEWAY_URL=http://127.0.0.1:8815` or `http://host.docker.internal:8815`).
3. Open **Playground → Settings → Transport** and select **WebRTC (WHIP + Opus RTP)** (the selection persists in `localStorage` across page navigation).

When `WEBRTC_GATEWAY_URL` is unset, `GET /api/v1/playground/capabilities` returns `{"webrtc_enabled": false}` and the WebRTC option is disabled in Settings.

---

## Playout Synchronization, Karaoke & Telephony Barge-In

Because the gateway paces outbound Opus RTP frames at 1.0x real-time (one 20 ms frame = 960 ticks at `48 kHz`), it serves as the single source of truth for utterance playout across **browser WebRTC**, **SIP/PSTN telephony**, and **headless RTP** endpoints while keeping the core `voice-pipes` worker 100% transport-agnostic.

### `rtp_sync` DataChannel Envelopes

As the gateway paces the first and final Opus frames of an utterance onto RTP, it emits lightweight JSON anchors over the `"voice-pipes"` `RTCDataChannel`:

```json
{"type":"rtp_sync","payload":{"utterance_id":10001,"phase":"start","rtp_timestamp":960,"clock_rate":48000}}
{"type":"rtp_sync","payload":{"utterance_id":10001,"phase":"end","rtp_timestamp":95040,"clock_rate":48000,"duration_ms":2000}}
```

- `phase: "start"` stamps the 32-bit RTP timestamp of the first paced frame of `utterance_id`.
- `phase: "end"` stamps the 32-bit RTP timestamp of the final frame (when `FLAG_END_OF_UTTERANCE` is flushed) along with total paced `duration_ms`.

### 3-Tier Playout Clock Hierarchy

| Endpoint Type | Playout Clock Source | Barge-In `heard_ms` & `playback_complete` |
|---|---|---|
| **Browser WebSocket** (`AudioPlaybackService`) | Web Audio `AudioContext.currentTime` (sample-accurate) | Sent by browser client |
| **Browser WebRTC — Tier 1** (`WebRtcPlaybackMonitor`) | W3C `RTCRtpReceiver.getSynchronizationSources().rtpTimestamp` vs `rtp_sync` anchors (±20 ms NetEQ-exact + 60 Hz sub-frame interpolation; immune to pauses & suspended `AudioContext`) | Sent by browser client |
| **Browser WebRTC — Tier 2 (fallback)** | Read-only `AnalyserNode` acoustic onset + `RTCPeerConnection.getStats()` NetEQ drift correction | Sent by browser client |
| **Telephony / Headless RTP** (no `DataChannel`) | Gateway pacer clock (`frames_sent * 20 ms - playout_delay_ms`, default 80 ms) | Synthesized by the gateway directly to the upstream worker on `clear_audio` and after natural EOU playout tail (100 ms) |

---

## Security & Performance Best Practices

- **SSRF Protection:** Always keep `VP_WEBRTC_ALLOWED_UPSTREAMS` scoped to your internal worker hosts/ports when using the Admin Backend proxy (`?upstream=`).
- **Fail-Closed Auth in Production:** Set `VP_WEBRTC_AUTH_REQUIRED=true` alongside `VP_CLIENT_JWT_SECRET` (or `VP_CLIENT_TOKEN`). The Admin Backend automatically mints short-lived Ephemeral Client JWTs (`webrtc:connect`) per Playground session.
- **NAT Traversal (TURN):** For strict corporate firewalls that block UDP, configure `VP_WEBRTC_TURN_URL` with time-limited TURN credentials; the gateway advertises them via RFC 9725 `Link` headers.
- **No Payload Logging:** The gateway never logs transcripts or raw audio frames at `INFO` or `WARN`.
