# Roadmap

**Status:** active
**Last verified:** 2026-12-11
**Owner:** Maintainers

What we intend to build next, in rough priority order. Nothing here is a
commitment with a date. Provider tables in the docs list only what works
today; anything "coming" lives on this page instead.

If you want to work on one of these, open a discussion first so we can agree
on the shape.

## Near term

- **Asymmetric client JWTs (RS256).** [Ephemeral client tokens](guides/ephemeral-client-jwt.md)
  are HS256 today, so the minting backend and the workers share one secret.
  Public-key verification would let workers check tokens without holding the
  signing key.
- **Admin Console SSO / OIDC & RBAC.** Corporate single sign-on (OAuth2 / OIDC
  via Google, GitHub, Okta, Keycloak) and role-based access control (Admin,
  Operator, QA Reviewer) for the FastAPI admin backend and dashboard.
- **Presigned capture audio URLs.** Captures and analytics are already
  partitioned by `tenant_id`; time-limited signed URLs for audio delivery are
  the missing piece for handing recordings to a third party.
- **More telephony carriers.** [Twilio Media Streams](guides/twilio-telephony.md)
  ship as a plugin on the media-stream dialect SDK; Telnyx and other carriers
  are further dialects on the same seam.
- **Python client.** A thin async client over the documented
  [wire protocol](clients/protocol.md) for people evaluating from Python-first
  stacks.
- **`@voice-pipes/client` on npm.** The TypeScript session core and pure FSM
  currently live inside the admin frontend; extracting them is planned.
- **`voice-pipes-sdk` on crates.io** so plugin authors can depend on a
  version instead of a git tag.
- **Curated examples directory** with one folder per use case (local-only,
  cloud stack, speech-to-speech, client tools, avatar annotators, Python
  client, gRPC agent).

## Providers

- STT: Deepgram, Azure Speech.
- TTS: further local models as they prove faster than real time on CPU.
- Speech-to-speech: keep pace with provider API changes (model ids are
  configurable, so a rename is a config edit, not a release).

See [the STT provider comparison](explanation/stt-provider-comparison.md) for
the evaluation notes behind the STT choices.

## Later

- **WebTransport.** Today's client transports are WebSocket and opt-in WebRTC
  (via `voice-pipes-webrtc-gateway` WHIP). The worker's `/wt` route answers
  `501 Not Implemented`, and the console's WebTransport adapter is a gated stub.
- **Nightly regression job** running the curated live suite against provider
  keys and diffing benchmark results against a baseline.
- **Prometheus scrape endpoint on the worker.** The orchestrator's
  `GET /metrics` exposes fleet and admission gauges; per-component latency
  metrics are still JSON only.
- **`ErrorPolicy::Fallback`** so a failing provider can hand over to a
  configured alternative instead of degrading.
- **Active health probing** of external sidecars between sessions.

## Done recently

- Ephemeral client JWTs: HS256 tokens minted by `POST /api/v1/tokens`, with
  tenant, pipeline, scope and audience claims (2026-12).
- Telephony: media-stream dialect SDK, G.711 and the Twilio plugin with
  `X-Twilio-Signature` verification (2026-11).
- Multi-tenant isolation: tenant-partitioned captures, retention and analytics,
  and a tenant-scoped admin console (2026-11).
- Orchestrator Prometheus endpoint (`GET /metrics`) with admission and scaling
  gauges (2026-11).
- Local SLA calibration (`[grading.targets]`), compact Session Summary modal,
  and LLM diagnostic guide with AI agent skills (2026-10).
- Google Cloud STT v2 (Chirp 3) streaming provider (2026-09).
- Speech-to-speech latency measured on first audio byte with anchor provenance
  on the wire (2026-08).
- Streaming-phase throughput metrics and off-path audio annotators (2026-08).
- Client-side tool calling for both cascade and speech-to-speech engines (2026-07).
