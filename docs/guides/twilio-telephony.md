# Twilio Media Streams Telephony

**Status:** active
**Last verified:** 2026-12-07
**Owner:** Runtime / Transport

Voice Pipes connects directly to PSTN phone calls via **Twilio Media Streams** using the isolated transport plugin `voice-pipes-transport-twilio` (`plugins/transport/twilio`). Like every provider crate, it depends only on `voice-pipes-sdk` and implements `MediaStreamDialectFactory` with `#![forbid(unsafe_code)]`.

---

## Architecture

```text
PSTN Caller
  │
  ▼
Twilio Voice
  ├─ 1. POST /telephony/twilio/voice
  │       • Validates X-Twilio-Signature (constant-time HMAC-SHA1)
  │       • Mints single-use HMAC-SHA256 stream token (CallSid, tenant_id, nonce, exp)
  │       • Returns XML-escaped TwiML <Connect><Stream url="wss://.../telephony/twilio/ws">
  │
  └─ 2. GET /telephony/twilio/ws  (bidirectional JSON/base64 8 kHz µ-law)
          • Verifies single-use stream token (fail-closed, bounded replay cache)
          • Transcodes 8 kHz G.711 µ-law ◄──► 16 kHz 16-bit mono PCM
          • Maps barge-in ClearAudio ──► outbound Twilio `clear` frame
          • Drives the standard Voice Pipes session loop (STT → LLM → TTS or S2S)
```

Supported Twilio Media Streams events:
- **Inbound:** `connected`, `start`, `media`, `mark`, `dtmf`, `stop`
- **Outbound:** `media`, `mark`, `clear` (instant barge-in playback flush)

---

## Building with Twilio Support

Enable the `transport-twilio` Cargo feature when building `voice-pipes-cli`:

```sh
cargo build --release -p voice-pipes-cli --features transport-twilio,stt-parakeet,tts-piper
```

---

## Configuration

Add `[transport.media_streams.twilio]` to your worker's `pipeline.toml` (or worker config):

```toml
[transport.media_streams.twilio]
# Twilio Account Auth Token (or supply via env var / secret injection).
auth_token = "${TWILIO_AUTH_TOKEN}"

# Canonical public HTTPS URL configured in the Twilio Console for the Voice webhook.
# Never derived from untrusted Host headers.
public_webhook_url = "https://voice.example.com/telephony/twilio/voice"

# Public wss:// URL embedded in the TwiML <Connect><Stream> response.
stream_ws_url = "wss://voice.example.com/telephony/twilio/ws"

# Optional dedicated secret for signing short-lived stream tokens.
# Defaults to a domain-separated key derived from auth_token.
# stream_signing_secret = "${VP_TWILIO_STREAM_SECRET}"

# Optional default tenant_id attached to calls handled by this webhook.
# default_tenant_id = "acme"

# Stream token TTL in seconds (default: 30).
token_ttl_secs = 30

# Fail-closed by default: require a valid single-use stream token in
# start.customParameters.auth before accepting audio.
require_auth = true
```

### Security Invariants
- **Webhook signature verification:** `POST /telephony/twilio/voice` validates `X-Twilio-Signature` in constant time against `public_webhook_url` (never trusting `Host` or `X-Forwarded-Host`). Invalid signatures return `403 Forbidden`.
- **Single-use stream tokens:** The webhook embeds a short-lived (`token_ttl_secs`, default `30 s`) HMAC-SHA256 token bound to `(CallSid, tenant_id, nonce, exp)` in `<Parameter name="auth" .../>`. The WebSocket handler verifies it on the `start` frame and records the nonce in a bounded replay cache (16,384 entries) so captured tokens cannot be replayed.
- **Fail-closed default:** `require_auth` defaults to `true`. If `auth_token` or `public_webhook_url` / `stream_ws_url` are missing, the webhook fails closed with `503 Service Unavailable`.

---

## Twilio Console Setup

1. Expose your worker behind TLS (e.g. Caddy, Nginx, or a cloud load balancer) forwarding both `POST /telephony/twilio/voice` and WebSocket upgrades on `GET /telephony/twilio/ws`.
2. In the **Twilio Console → Phone Numbers → Manage → Active Numbers**, select your phone number.
3. Under **Voice Configuration → A call comes in**, select **Webhook**, set the URL to your `public_webhook_url` (`https://voice.example.com/telephony/twilio/voice`), and set the method to **HTTP POST**.
4. Place a test call — Twilio fetches TwiML from `/telephony/twilio/voice`, opens `/telephony/twilio/ws`, and your Voice Pipes pipeline answers with full barge-in and per-turn observability in the Admin Console.

---

## Related Docs

- [WebRTC Edge Gateway (WHIP)](webrtc-gateway.md) — browser/mobile UDP/Opus edge media gateway
- [Deployment](deployment.md) — TLS termination and production hardening
- [Cargo features](../reference/cargo-features.md) — `transport-twilio` feature flag
