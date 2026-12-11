# Plan: Engine Hardening (`voice-pipes` core crate)

**Branch:** `chore/engine-hardening`  
**Status:** In progress  
**Scope:** Fix the defects and close the gaps found by the December 2026 review of the `voice-pipes` engine crate: security, metric accuracy, task cleanup, performance on the per-frame path, readability of the session loops, and test organisation.

---

## 1. Ground rules

- One phase per pull request where possible; each phase leaves `cargo clippy --workspace -- -D warnings`, the engine tests and `workspace_rules` green.
- Every fix ships with a test that fails without it. A metric fix ships with a slow-fake conformance test (invariant 6).
- A behaviour change visible to operators (config, CORS, auth) is noted in `CHANGELOG.md` and the reference docs in the same change.
- Performance work (phase 5) lands only after the benchmarks of phase 5.1 exist, so each change is measured.

Each item names the place, the fix and the test. ✅ marks an item done on this branch.

---

## 2. Phase 1 — Defects (small, isolated)

| # | Item | Fix | Test |
|---|---|---|---|
| 1.1 ✅ | `every_logging_workspace_crate_is_named_in_the_images_rust_log` fails: `voice_pipes_stt_whisper` missing from `RUST_LOG` in both Dockerfiles | Add the target | The existing test |
| 1.2 ✅ | Path traversal: `FsSessionStore` builds file names from unvalidated record ids (`audit/store.rs`) | Validate ids at the store (`valid_record_id`: no separators, no `..`, bounded length) and reject them with 400 at `/internal/events/{session,turn}` | Store ignores a hostile id; handler returns 400 |
| 1.3 ✅ | CORS fails open: empty `cors_origins` allows any origin; unparseable origins are dropped silently (`api/orchestrator/router.rs`) | Empty list = no cross-origin access; `"*"` must be explicit; a bad origin is a startup error | Unit tests on `build_cors` |
| 1.4 ✅ | No `#![forbid(unsafe_code)]` on the engine, SDK, onnx, CLI and the component-server binary | Add it; remove the `unsafe { set_var }` in `api/tests/auth.rs` by injecting the env lookup; extend the workspace rule to every crate root | Workspace rule |
| 1.5 ✅ | Duration watchdog (and the pacer it keeps alive) outlives every normally-ended session (`serve/runner/mod.rs`, `realtime_runner/mod.rs`) | Cancel `pump_cancel` on every exit path (drop guard) | Paused-clock test: after a normal end the watchdog task has finished |
| 1.6 ✅ | Session cap is check-then-act (`serve/router.rs`) | Reserve the slot atomically in the upgrade handler (`fetch_update`/semaphore permit moved into the session) | Concurrent upgrades never exceed the cap |
| 1.7 ✅ | `reap_interval_s = 0` / `heartbeat_interval_s = 0` panic `tokio::time::interval` in a spawned task; orchestrator and worker configs are never validated | `OrchestratorConfig::validate()` / `WorkerConfig::validate()` called at load; `deny_unknown_fields` on the nested tables | Table-driven validation tests |
| 1.8 ✅ | Admission "ghost sessions": entries are removed only by one un-retried session-end POST (`admission.rs`, `commands/serve.rs`) | Reaper purges sessions of dead/evicted workers; worker retries the end event with backoff | Kill a worker in a test fleet; capacity recovers |
| 1.9 ✅ | `Configure` strings (`voice`, `language`, `turn_detection_mode`) are logged and stored before any size check (`serve/setup.rs`) | Cap them (128 bytes) and count them in `handshake_extra_bytes`; log after validation | Oversized `voice` is rejected |
| 1.10 ✅ | `TtsOnlySynthesize` is unbounded and does blocking file I/O (`serve/runner/utils.rs`) | Per-session semaphore (4 in flight), text cap (5,000 chars), `spawn_blocking`. Not joined at session end: at most 4 bounded tasks outlive it | Gate and writer unit tests |
| 1.11 ✅ | Lost updates on session records: read-modify-write across awaits (`api/internal.rs`) | Atomic `increment_turn_count` / `finish_session` on `SessionStore` | Concurrent turn events keep the count |
| 1.12 ✅ | Internal bearer forwarded to worker-chosen addresses when `allowed_hosts` is empty; `name` interpolated unencoded in the probe proxy | Link-local blocked unless allowlisted; audio name restricted to a plain file name; one proxy helper and shared client. An empty `allowed_hosts` with auth required is a startup warning, not an error: registering already needs the internal credential, so the error would break deployments without closing a hole | Handler tests |
| 1.13 ✅ | JWT: no minimum secret length, no `aud`, `ct_eq` copied three times; query-string tokens accepted on admin/internal surfaces | 32-byte minimum at startup; one `ct_eq`; query tokens on `/ws` only | Extend `jwt` and `auth` tests |
| 1.14 ✅ | HF token sent on a substring host match; download without timeout (`config_wizard/registry.rs`) | Compare the parsed host; add a timeout | Unit test on the host check |
| 1.15 ✅ | MediaStream transport has no heartbeat or inbound rate limit | Share the WS heartbeat and limiter, or an inbound-idle timeout | Half-open leg is closed |

## 3. Phase 2 — Metric integrity (invariant 6)

| # | Item | Fix |
|---|---|---|
| 2.1 ✅ | `synthesis_ms`/RTF sum per-fragment spans that overlap (prefetch) and include downstream send-wait (`pipeline/tts.rs`) | One wall span, first synth start to last frame received; send-wait excluded |
| 2.2 ✅ | Bridge task aborted before it reports LLM timing, tokens and the `LlmOutput` audit (`pipeline/orchestrate.rs`) | Bounded join, abort only on timeout |
| 2.3 ✅ | Zeros where null belongs: `AuditMetrics` hard-coded `0`, `rtf`/`rtfx` fallback `0.0`, SQLite failures reported as `0` | `Option` (serialised `null`) for the probe ratios, the audit counts and the store counters. The other `SessionStore` reads still return empty on failure: moving them to `Result` changes every caller and belongs with 4.5 |
| 2.4 ✅ | gRPC TTS records a success latency sample for a cancelled synthesis (`tts/grpc.rs`) | Return before recording |
| 2.5 ✅ | Pacer drops audio at DEBUG with no counter | Counted per utterance (one WARN) and per session (`PacerDrops`, logged at session end). Not yet a field of the turn report: the pacer runs after the turn's metrics are closed |
| 2.6 ✅ | No conformance tests at the engine seam | Slow-connect / slow-ingest / slow-first-chunk fakes for the in-tree gRPC STT/TTS/text clients and the cascade; extend `every_provider_runs_the_metrics_conformance_helper` to the engine |
| 2.7 ✅ | Realtime runner drops session tags; classic keeps them | Return the tags |

## 4. Phase 3 — Lints and test organisation

| # | Item |
|---|---|
| 3.1 ✅ | Deny `unwrap_used`, `expect_used`, `indexing_slicing` outside tests in the engine (as every plugin does); convert the ~20 remaining sites to errors or `let-else` |
| 3.2 ✅ | Move the 12 inline test modules to `tests/` files; add a workspace rule that forbids inline test bodies |
| 3.3 ✅ | One crate-level test-support module: configurable fake STT/TTS/LLM (delay, fail, hang), `AudioChunk` builders. Replace the triplicated `MockStt`/`MockTts`/`EchoProcessor` |
| 3.4 ✅ | Timing tests on the paused clock (`speculative.rs`, `stt.rs`, `pipeline/tests/tts.rs`, `interrupts.rs`, session drain loops). Done in two passes: the six tests that failed under load no longer depend on wall-clock time, and 14 more tests that slept to let work settle run on the paused clock with their deadlines on the test clock. Tests that measure a real-clock metric stay on the real clock with bounds relative to the test's own stopwatch. **Found on the way:** the two `stt_latency_not_inflated` tests could not fail (each utterance was one end-flagged chunk, which started no timer); they now send real utterances and were checked by reintroducing the bug. That exposed a wrong metric, fixed here: recognition latency was `0` when never anchored, now timed for one-chunk utterances and `null` otherwise |
| 3.5 ✅ | `tempfile::tempdir()` in place of fixed-name temp directories |
| 3.6 ✅ | Tests for the untested untrusted-input surfaces: `agent/link.rs`, `api/worker_debug.rs`, media-stream decode/inbound, `tts/grpc.rs`, `grpc/params.rs`, `grpc/text_server.rs` |
| 3.7 ✅ | Property tests (`proptest`) for `ws/codec` decode, JWT verify, G.711 round-trip, media-stream decode; a `cargo fuzz` target for the WS codec |

## 5. Phase 4 — Structure and readability

| # | Item |
|---|---|
| 4.1 | `ClassicSession` / `RealtimeSession` structs replace `make_ctx!`; `run()` holds only the `select!`, each arm a one-line `self.on_*()` |
| 4.2 | `enum TurnPhase` replaces the bool flags (`going_away`, `kick_pending`, `eou_sent`, `current_cancel.is_some()` …) |
| 4.3 ✅ | `process_utterance` / `tts_task`: a context struct, metrics assembly split out, `AudioChunk::audio(..)` / `::sentinel(..)` constructors. `process_utterance` takes `TurnContext` (13 fields) and `tts_task` takes `SynthesisContext` (10), with the channels and the cancellation token left as arguments; all 46 call sites name their fields. The snapshot is assembled in `pipeline/turn_snapshot.rs` from a `TurnMeasurements` value, one function per span, awaiting nothing, with unit tests of its own (stage waits add up, skipped and interrupted stages, a missing recognition time). The constructors and `with_*` setters were already in place |
| 4.4 | Shared helpers for the duplicated blocks: warm-up tasks, mic-capture flush, post-terminal drain, the four worker-proxy handlers (one helper, one shared HTTP client). **Two of four done:** the proxy handlers share `WorkerProxy` and one client; the three warm-up blocks in the classic runner share `runner/warmup.rs` (what follows a warm-up: health mark, client warning, trace event), with tests. **Open:** mic-capture flush and post-terminal drain, both inside the session loops that 4.1 restructures |
| 4.5 | Typed errors (`thiserror`) at the library's public seams (`AuditStore`, config load, session outcome); no `msg.contains(..)` classification. **Two of three done:** `AuditStore` returns `AuditStoreError` (`InvalidKey` / `Io` / `Backend`), `config::load` returns `ConfigLoadError` (`NotFound` / `Read` / `Parse`), and `AudioPostProcessorError` carries a `kind`; the two places that classified an error by its text now match on the type. **Open:** the session outcome, which is private to the runner today (`run_session_inner` returns a tuple with an `anyhow::Error`) and goes with 4.1 |
| 4.6 ✅ | Enums for closed config sets (`dispatch.policy`, `sessions.store.provider`, `log_format`) and for drop/skip reasons. `DispatchPolicy`, `SessionStoreProvider`, `LogFormat`, `DropReason`, `SkipReason`; serialised names unchanged and pinned by tests. Found on the way: a misspelt policy meant least-connections, and `random` was honoured by `GET /dispatch` but not by the admission path — both now go through one `DispatchPolicy::pick` |
| 4.7 ✅ | Split `audit/store.rs` per backend and `api/types.rs` into wire / config / state. `api/types/` is `wire.rs`, `config.rs`, `state.rs`; `audit/store/` is `mod.rs` (the traits, filters and errors), `blob_fs.rs`, `session_fs.rs`, `session_memory.rs`, `session_sqlite.rs`, `reconcile.rs`. Both re-export everything from `mod.rs`, so no path outside them changed |
| 4.8 | Narrow the public surface to `pub(crate)` where nothing outside uses it; move `commands/` and the wizard to `voice-pipes-cli` (separate change, touches the CLI and bench). **First step done:** the 200 `pub` items in 24 files that no path from the crate root reaches (the compiler's `unreachable_pub`, hand-written code only) are `pub(crate)`. **Open:** items that are reachable and that nothing outside uses, which needs a decision on what the library's API is; and the move of `commands/` and the wizard |
| 4.9 ✅ | Doc comments attached to the wrong items (`pipeline/vad.rs`, `tts.rs`, `stt.rs`) |

### 5.1 Plan for 4.1 and the items waiting on it

**Branch:** `refactor/session-structs`. 4.1 moves code and changes no behaviour; the items after it change behaviour and each gets its own pull request.

Rules for the two 4.1 pull requests:

- The session tests are not edited. They drive whole sessions through `run_session` (`transport/serve/tests/suite`, `tests/transport_integration.rs`, `tests/realtime_plugin.rs`) and must pass as they are.
- A loop arm that no test drove gets a test first, written against the old loop: `tests/suite/loop_arms.rs` (link, timing and playback reports; direct synthesis; a refused audio injection; summary before `Closing`).
- The order of the `select!` arms and its `biased;` stay as they are. No `.await` moves from an arm's body into the future the `select!` polls, so nothing becomes cancellable that was not.
- Side effects during setup keep their order (quality reporter, setup drain, text processors, agent binding, annotators, audio pipeline, TTS session, drain hand-back, `Listening`, warm-ups).
- Each new function is under the 100-line rule, and `run_session_inner` / `run_realtime_session_inner` leave `LONG_FUNCTIONS`.

| Task | What changes | How it is checked |
|---|---|---|
| **4.1a Classic runner** ✅ | `ClassicSession` owns what `run_session_inner` held in about 55 locals. `open()` builds it in the stages setup already has; `run()` is the `select!` with one `self.on_*()` per arm; `close()` is the teardown. `ClassicSessionContext` stays as the borrowed view the handlers are written on and is built by one method instead of the macro, so handlers and the test bed are untouched | The unedited session tests; `loop_arms.rs`; clippy in the three configurations; `workspace_rules`; the benchmarks of 5.1 show no change per frame. **Done:** `runner/session.rs`; `run_session_inner` is 14 lines and off `LONG_FUNCTIONS`; 907 library tests and the integration tests pass with no test edited. **Finding:** `log_lines_carry_no_payload` does not see log lines inside a `select!` body, so the idle prompt's counter had been logged as `prompt`; it is `prompt_number` now that the rule reads it. **Measured:** 50,000 audio frames through `run_session`, release build, seven runs each: median 989 ns a frame on the new loop, 1,051 ns on `main` (the criterion benches do not reach the session loop, so a throwaway test did it). **Real session:** two turns, Silero + Parakeet + echo + Piper. Every turn metric matched its raw event: `stt_audio_duration_ms` 1,320 and 2,940 equal the recorded microphone files, `processing_ms` 100 and 168 equal sentinel-to-final in the worker log, `endpointing_ms` 1,050 and 1,011 equal the turn detector's log, TTS `audio_duration_ms` 1,323 and 2,647 equal the recorded fragments, and `total_ms` 164 and 247 equal the client's own clock within 2 ms |
| **4.1b Realtime runner** ✅ | The same for `RealtimeSession` (35 uses of the macro). Second pull request | The unedited realtime tests and `tests/realtime_plugin.rs`; a test first for any arm found undriven. **Done:** `realtime_runner/session.rs`; `run_realtime_session_inner` is off `LONG_FUNCTIONS`; two loop tests added first (controls a realtime session does not serve, a vendor that cannot be reached); 1,151 library tests and the integration tests pass with every feature on. The kick-then-drain block that stood in three arms is one method. Three more loop tests then drove queued agent speech after a response ends, the deferred kick, and the inferred-idle ending, once the loopback test provider could build text and context frames and declare an idle window; all 14 tests in the file pass on the old loop and on the new one. **Still owed:** one real realtime session checked against its raw events (needs a provider key) |
| **4.1c One struct** | Fold `ClassicSessionContext` into `ClassicSession` so handlers are methods on the session, and the test bed builds a session. Only after 4.1a and 4.1b have been in `main` without regressions, because it is the step that edits tests | Test bed changed in a commit of its own, before the handlers move |
| **4.2 `TurnPhase`** | One enum for what the flags encode together (`current_cancel.is_some()`, `metrics_emitted`, `eou_sent`, `going_away`, `kick_pending`). First a table of every combination the flags reach today and the phase each maps to; a combination that cannot be named is a finding | A test per transition; a property test that drives random event orders and asserts the session never holds two turns |
| **4.4 rest** | Mic-capture flush and post-terminal drain as shared helpers, called from the `on_*` methods of both sessions | Existing tests for both paths; one test per helper |
| **4.5 rest** | `run()` returns `Result<SessionEnd, SessionError>` (`thiserror`) instead of a tuple with `anyhow::Error`; the caller matches on why a session ended | Tests that each ending (client closed, shutdown, missing provider, setup failure, drain panic) yields its variant |
| **5.5 rest** | The context is no longer rebuilt for every frame: four `Arc`/`Option` clones per inbound audio frame go away with the macro. Measured before and after with the 5.1 benchmarks; kept only if it shows | Benchmark numbers in this table |
| **5.6 rest** | The 500 ms `collect_metrics` wait leaves the loop: the turn's ending becomes a phase of 4.2 that the loop passes through while it keeps carrying audio, barge-ins and pings, and history truncation runs when the metrics arrive or the grace ends. Depends on 4.2 | A test with a turn whose metrics never arrive: a ping sent during the grace is answered within 50 ms |

## 6. Phase 5 — Performance

| # | Item |
|---|---|
| 5.1 ✅ | `criterion` benches: resample, G.711, WS codec encode/decode, pacer, `send_fixed_chunks`, one end-to-end fake turn. `voice-pipes/benches/hot_paths.rs` (`cargo bench -p voice-pipes --bench hot_paths`). `send_fixed_chunks` is private, so it is measured through `tts_task` (`tts_turn/resampled_fixed_chunks`); the turn benchmarked is the synthesis stage on an instant fake, not a whole STT→LLM→TTS turn. First numbers (one Windows dev machine, release profile): resample 22.05→16 kHz 1.39 ms per second of audio; G.711 encode 0.33–0.38 µs and decode 0.09–0.14 µs per 20 ms frame; WS audio encode 0.25 µs, decode 0.15 µs per frame; pacer pass-through 0.68 µs per frame; TTS stage 9 µs per second of audio at native rate, 1.40 ms resampled, 1.41 ms resampled and cut into 20 ms frames. Resampling is the whole cost of the audio path; the copies are three orders of magnitude below it |
| 5.2 ✅ | Mic chunk cloned per 20 ms frame (`pipeline/stt.rs`): `tx.reserve()` then move |
| 5.3 ✅ | `send_fixed_chunks` quadratic re-copy: `chunks_exact` + one `drain` |
| 5.4 | TTS frame copied 2–3×; fragment audio buffered with audit off: `Arc<[i16]>` samples, accumulate only under audit. **Part done:** fragment audio is kept only when an audit sink will record it (otherwise counted and passed on), and the unchunked path moves the frame instead of cloning it: `tts_turn/native_rate` 9.08 → 7.67 µs per second of audio (−16%). **Not done, and the benchmark argues against it:** `Arc<[i16]>` for `AudioChunk.samples`. What is left to save is a few microseconds per second of audio, against 1.4 ms of resampling on the same path, for a change to a type every stage and plugin-facing seam touches |
| 5.5 | WS codec, realtime uplink/downlink and `make_ctx!` per-frame allocations. **Part done:** an outbound audio frame is encoded in one buffer (`BinaryHeader::encode_with_pcm`) instead of two: `ws_codec/encode_server_audio` 246 → 237 ns per frame (−5%). **Measured, and left alone:** the speech-to-speech audio path (`realtime/*` in the benchmarks). A 20 ms uplink frame at 24 kHz costs 1.4 µs from samples to the text sent (0.43 µs of it base64), and a 200 ms downlink delta 6.5 µs from text to samples: about 70 µs and 33 µs per second of audio, against 1.4 ms for resampling the same second. The copies that remain sit behind `RealtimeProtocol::build_audio_append`, which returns a `serde_json::Value` and is SDK 1.x API; changing it would cost plugin authors more than it saves. **Open:** `make_ctx!` (goes with 4.1) |
| 5.6 | Session loop blocked 500 ms on metrics at turn end; barge-in waits on the TTS lock before silencing; silence-tick timer recreated per iteration; stuck recogniser stalls the mic path. **Three of four done:** barge-in, client cancel and supersede now suppress output and send `ClearAudio` before cancelling the synthesis session (tests with a session that takes 10 s to cancel); the silence tick is an interval (test with frames arriving throughout); the stuck recogniser was already bounded by `STT_SEND_DEADLINE`. **Open:** the metrics wait. `collect_metrics` waits up to `METRICS_GRACE` inside the session loop, and callers rely on that wait as the point after which the cancelled turn's history is committed (`truncate_unheard_turn` follows it), so it cannot simply be made non-blocking; it goes with the loop restructure in 4.1/4.2. **Finding, settled:** STT `processing_ms` was measured from the utterance's first audio to the final transcript, so for a streaming recogniser it contained the time the caller spent speaking, while the glossary gave it end-of-speech anchors. The code now follows the glossary: the engine times it from the turn's last audio being handed to the recogniser to the final, for every provider; a final that comes before the end of speech is `null` with `processing_missing_reason`. Captures carry `processing_anchor: "end_of_speech"`, and the report reads ones without it under the old rules |
| 5.7 ✅ | Blocking I/O on async threads (`api/probe.rs`, `reconcile_sessions_from_captures`, `inject.rs`). WAV reads and the capture-tree walk run on the blocking pool; a probe body is decoded from memory (`read_wav_bytes`), so an upload is no longer written to a temp file |
| 5.8 | Admission O(n) work under one mutex: per-worker/tenant counters, expiry from a heap. **Measured first (`admission/*` in the benchmarks), and the cost was not where this row put it.** An admission cost 0.4 µs per registered worker and almost nothing per lease: 404 µs with 1,000 workers and 10 leases, 29 µs with 4 workers and 10,000 leases. The worker term was a full candidate record, formatted URL included, built for every worker on every request. Candidates now carry only what choosing needs and the rest is read for the one chosen: 1,000 workers 404 → 175 µs, 100 workers with 1,000 leases 51 → 28 µs. **Not done:** tenant counters and an expiry heap, which would save about 2 µs per thousand leases |
| 5.9 ✅ | `[profile.release]`: thin LTO and `codegen-units = 1`, measured against 5.1. Measured: 4–8% faster on resample, G.711, PCM codec, pacer and the TTS stage, 8–18% on admission; one path slower (`ws_codec/encode_server_audio`, +16%, about 30 ns a frame); the engine's build several times longer. Shipped binaries are built with `[profile.dist]`, which already had thin LTO, so `codegen-units = 1` went there and `release` is left alone for CI and local builds |

---

## 7. Progress

- [x] Phase 1 — all items done. Two differ from the table as first written and say so in their rows: 1.10 (tasks not joined at session end) and 1.12 (empty `allowed_hosts` is a warning).
- [x] Phase 2 — all items done. 2.1 follows the request-scoped convention (text sent to last audio received) with overlap counted once and consumer wait excluded; the TTS span end is anchored to the last audio chunk, not derived from `synthesis_ms`. 2.6 also took consumer wait out of the gRPC TTS client's latency sample. Still owed: one real session report checked against its raw events (2.1, 2.2), and `scripts/gen-reference.py --check` against a fresh CLI build.
- [x] Phase 3 — done: 3.1 (72 sites converted; five true invariants carry an `#[expect]` with its reason), 3.2 (14 inline modules moved in the engine and one in the SDK; the rule `tests_live_in_their_own_files` covers the engine and the SDK, the bench, gym, gateway, CLI and plugin crates still carry 18), 3.5 (43 sites), 3.7 (18 property tests over the WS codec, the JWT verifier, G.711 and media-stream decode, each held at 20,000 cases; `proptest` is a dev-dependency with a `safe-to-run` vet exemption; the fuzz target `voice-pipes/fuzz/fuzz_targets/ws_codec.rs` type-checks but has not been run: it needs nightly and `cargo fuzz`). 3.6 (61 tests: agent-link frame bounds and the out-of-turn limiter, the worker debug API's paging, downloads and parameter changes, the gRPC parameter service and its remote store, the gRPC text server's session table and stream endings, the gRPC TTS client's error, cancel and consumer-gone paths; media-stream decode and inbound were covered with 2.x and 3.7). Writing them tightened one check: a reserved agent message kind is now matched without regard to case or padding. 3.3 (`voice-pipes/src/tests/support.rs`: `FakeStt`, `FakeTts`, `FakeLlm`, each configured by text, delay, gate or failure; it replaces the three copies of `MockStt`/`MockTts`, the session tests' own `EchoProcessor`, and five delay and scripted LLM/TTS variants, and the integration test includes the same file. Fakes that script one scenario, such as `DeafThenHearing` or `FlushRecordingStt`, stay next to their test).
- [ ] Phase 4 — done: 4.3, 4.6, 4.7, 4.9; in part: 4.1 (both runners; 4.1c open, see 5.1), 4.4 (proxy, warm-up), 4.5 (store, config load, post-processor). 4.8 (unreachable items narrowed). Not started: 4.2.
- [ ] Phase 5 — done: 5.1, 5.2, 5.3, 5.7, 5.9; in part: 5.4, 5.5, 5.6, 5.8 (each row says what was measured and what is left).

## 8. To do later

Wanted, and deliberately not part of this branch.

- [ ] **Move `commands/` and the config wizard out of the engine into `voice-pipes-cli` (rest of 4.8).** About 8,900 lines of application code (`serve`, `live`, `batch`, `check`, `orchestrate`, the wizard) sit in the library; the CLI's `main.rs` is almost their only caller, with one use in the bench crate. In its own PR, in this order:
  1. Decide what the engine's public API is: what someone embedding it may rely on.
  2. Move `commands/` and the wizard to the CLI crate. Whatever they reach through `pub(crate)` today either joins the public API or is restructured.
  3. Narrow to `pub(crate)` what is still public and that nothing outside the engine uses.
