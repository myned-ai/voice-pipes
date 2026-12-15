# Voice Pipes — Agent Instructions (AGENTS.md)

This file provides system instructions for AI coding assistants (Claude Code, Cursor, Codex, Copilot, Antigravity, Gemini CLI) working on or with the Voice Pipes codebase.

---

## 1. Project Overview & Architecture

Voice Pipes is an ultra-low-latency, modular conversational voice pipeline runtime written in Rust. It orchestrates real-time speech over WebSockets with sub-500ms glass-to-glass latency, immediate audio interruption (barge-in), and modular plugin architecture.

### Workspace Structure
- **Core Engine (`voice-pipes`)**: Pipeline orchestration, transport, VAD composition, session loop, and audio routing.
- **Plugin SDK (`voice-pipes-sdk`)**: SemVer-stable SDK (1.x). All plugins implement traits from this crate.
- **Shared Crates**:
  - `voice-pipes-net`: Shared network client, TLS, and gRPC connection management.
  - `voice-pipes-onnx`: Shared ONNX session pools, CUDA detection, and model loading.
  - `voice-pipes-bench`: Automated latency, RTF, and WER benchmarking suite.
  - `voice-pipes-cli`: Command-line interface and configuration wizard.
  - `voice-pipes-gym`: Reinforcement-learning environment and regression harness for voice agents.
- **Plugin Crates (21 crates in `plugins/{stt,tts,llm,s2s,turn,vad,filter}/`)**:
  - STT: `voice-pipes-stt-parakeet`, `voice-pipes-stt-nemotron`, `voice-pipes-stt-nemotron35`, `voice-pipes-stt-moonshine`, `voice-pipes-stt-whisper`, `voice-pipes-stt-assemblyai`, `voice-pipes-stt-google`.
  - TTS: `voice-pipes-tts-kokoro`, `voice-pipes-tts-piper`, `voice-pipes-tts-pocket`, `voice-pipes-tts-openai`, `voice-pipes-tts-gemini`, `voice-pipes-tts-elevenlabs`.
  - LLM: `voice-pipes-llm-openai-compat`, `voice-pipes-llm-gguf`.
  - S2S: `voice-pipes-s2s-openai`, `voice-pipes-s2s-gemini`, `voice-pipes-s2s-elevenlabs`.
  - VAD / Turn: `voice-pipes-vad-silero`, `voice-pipes-turn-smart`, `voice-pipes-turn-vap`.
  - Filter: `voice-pipes-filter-deepfilter`.
- **Admin Console (`voice-pipes-admin`)**:
  - `backend/`: FastAPI application (Python 3.12+), Server-Sent Events fleet stream, and WebSocket playground proxy.
  - `frontend/`: React 18 + Vite + TypeScript dashboard, live audio player, karaoke transcript reveal, and session inspector.

---

## 2. Invariants & Rules (Strictly Enforced)

1. **Memory Safety**: Every Rust crate in the workspace must have `#![forbid(unsafe_code)]`. Never suggest or use `unsafe`.
2. **Clippy & Linter Policy**: The workspace compiles with `-D warnings`. Zero warnings allowed.
   - Non-test code must deny indexing slicing and unwrap:
     `clippy::indexing_slicing`, `clippy::unwrap_used`, `clippy::expect_used`, `clippy::cast_possible_truncation`.
   - Use inlined format arguments: `format!("{variable}")` instead of `format!("{}", variable)`.
3. **SDK Isolation**: Plugins must depend ONLY on `voice-pipes-sdk`. They must NEVER import internal crates (`voice-pipes`).
4. **Subprocess Safety**:
   - If invoking external binaries (e.g., `espeak-ng`), sanitize all arguments against a strict whitelist regex. Never pass raw user strings directly as command-line options.
   - Always enforce an execution timeout with child process termination to prevent threadpool exhaustion.
5. **Observability & Privacy**:
   - Never log raw audio frames or transcripts at `INFO` or `WARN` levels (`log_lines_carry_no_payload` rule).
   - Use tracing spans with typed fields: `#[instrument(skip_all, fields(...))]`.
6. **Audio Formatting**: Voice Pipes standardizes on **16 kHz 16-bit mono PCM** (`TARGET_SAMPLE_RATE = 16_000`). Resample before feeding internal pipeline buffers.
7. **Metric Integrity** (per-component observability is the product; a wrong metric is a bug):
   - One definition per metric name — start anchor, end anchor, and what is inside it (queue/lock wait, connect, prompt ingest, retries) — in `docs/reference/metrics-glossary.md`, the same for every provider.
   - Critical-path latency is measured by the engine at the trait seam with one clock for every provider; a provider-reported number is a breakdown that must fit inside that span, never a replacement for it.
   - Missing is `null`, never `0`. An impossible value is a measurement fault the report flags as such, not slowness charged to the next component.
   - A new provider or metric ships with a conformance test that hands the SDK's helper (`voice_pipes_sdk::testing`) the real provider against a deliberately slow fake (connect, prompt ingest, first chunk) and proves the delay shows up in the metric. A helper handed a stand-in closure proves only the closure; `docs/extending/plugin-sdk.md` §9.1 says which plugins still do that.
   - After changing a pipeline or provider, check one real session report against its raw events before calling the work done.

---

## 3. Essential Commands

### Build & Lint
```sh
# Workspace compile check across all 28 crates
cargo check --workspace

# Workspace clippy (must pass with 0 warnings)
cargo clippy --workspace -- -D warnings

# Security & supply chain audit
cargo deny check

# Architectural boundary & invariant tests (51 rules)
cargo test -p voice-pipes-cli --test workspace_rules

# Quickstart commands, example configs, and runtime readiness/skip report
cargo test -p voice-pipes-cli --test quickstart_and_examples -- --nocapture
```

### Admin Backend (Python)
```sh
cd voice-pipes-admin/backend
# Run the full unit & integration test suite
# Linux / macOS
PYTHONPATH=. python3 -m unittest discover -s app -p "test_*.py" -t .
# Windows PowerShell
$env:PYTHONPATH="."; py -3.12 -m unittest discover -s app -p "test_*.py" -t .
```

### Admin Frontend (React / Vite)
```sh
cd voice-pipes-admin/frontend
npm run lint
npx tsc -b
npm test
```

### Launch Stack Locally
```sh
# Linux / macOS
./launch-stack.sh

# Windows PowerShell
.\launch-stack.ps1
```

---

## 4. How to Write a New Plugin (Step-by-Step)

When implementing a new AI model provider (e.g. STT, TTS, or LLM):

1. **Create the Crate**:
   Create a new crate `plugins/<stage>/<name>` (package name `voice-pipes-<stage>-<name>`) in the workspace.
   In `Cargo.toml`:
   ```toml
   [dependencies]
   voice-pipes-sdk.workspace = true
   async-trait.workspace = true
   tracing.workspace = true
   # runtime dependencies (e.g., ort, reqwest, candle)
   ```

2. **Implement the Stage Trait**:
   Implement `SttProvider`, `TtsProvider`, `TextProcessor`, `VadBackend`, `TurnDetector`, `RealtimeProtocol`, or `AudioFilter`.
   Always implement `as_component(&self) -> Option<Arc<dyn Component>>`:
   ```rust
   fn as_component(&self) -> Option<Arc<dyn Component>> {
       Some(Arc::new(CoreComponent::new(Arc::clone(&self.core))))
   }
   ```

3. **Record Telemetry on Hot Paths**:
   Inside inference methods, update `self.core`:
   - Success: `self.core.record_ok(elapsed);`
   - Failure: `self.core.record_error(&err);`

4. **Implement the Factory Trait**:
   Implement `SttFactory` (or `TtsFactory`, etc.) with `validate()` and `build()`.

5. **Expose Registration**:
   Provide a public registration function:
   ```rust
   pub fn register() -> Result<(), ConfigError> {
       voice_pipes_sdk::stt::register_stt_factory("my-provider", Arc::new(MyFactory))
   }
   ```

---

## 5. Troubleshooting & Common Pitfalls

- **WebSocket Close Code 4400**: Missing required query parameters (e.g. `worker_id` when accessing the playground proxy).
- **WebSocket Close Code 4403**: The requested `worker_id` is not registered in the orchestrator catalog.
- **WebSocket Close Code 4502**: Target worker process is unreachable; verify worker transport bind address and network connectivity.
- **SSE Stream Freezing (GZip Buffering)**: a gzipped `text/event-stream` freezes in the browser (zlib buffers the small frames). The admin backend uses Starlette's own `GZipMiddleware`, which excludes `text/event-stream` by default; do not add a custom gzip middleware or an SSE exemption of your own. Serve every SSE route with `media_type="text/event-stream"`. `app/test_sse_not_compressed.py` pins both halves (large JSON gzipped, SSE not).
- **STT Recovery Cascades**: Always respect `RecognitionRequest.slot_wait` when checking out sessions from `SessionPool` (`pool.checkout_within(wait)`).
- **High-Concurrency CPU Scaling (100+ Sessions)**:
  - Never hold a `SessionPool` `PooledSlot` across `audio_rx.recv().await` in streaming STT plugins; hold per-session audio/decoder state on the task and check out a `PooledSlot` only inside each `spawn_blocking` inference step.
  - Per-session factories (`VadFactory`, `TurnDetectorFactory`, `TextProcessorFactory`) that load heavy model files must share a process-wide `SessionPool` or weight cache so WebSocket handshakes do not reload models from disk.
  - Set `VP_ORT_THREADS=1..2` and `VP_PHONEMIZE_JOBS=16` on high-density CPU hosts to prevent OpenMP thread-spinning and `espeak-ng` fork-storm contention.
- **Model Cold-Start Latency Spike**: Local ONNX models (2+ GB) may be paged out by the OS during idle periods. Configure `keep_warm_interval_s = 60..300` in deployment configurations.

---

## 6. Before You Say You Are Done

Existing correct code stays as it is. Prefer, in this order: extend it, change it locally, refactor, rewrite. Feature work and refactoring are separate changes. The rules and their reasons are in [docs/contributing/engineering-rules.md](docs/contributing/engineering-rules.md); read the section for what you touch.

**1. Say why.** Write the task and the reason for each part of the change in `target/code-health/change-notes.toml` (git-ignored; start it afresh for each task). Give the cause, not the edit:

```toml
task = "Reject a Twilio webhook whose signature covers a different URL"

[[note]]
path = "plugins/transport/twilio/src/lib.rs"   # a file, a directory, a glob, or "*"
rule = "TEST-EDIT-001"                          # optional: answers one finding
why = "The signature check compared the configured URL, not the one the request arrived on."
```

When you commit, carry the reasons into the message body as `Why <path> [RULE-ID]: <reason>` lines.

**2. Run the check** and act on its exit code. Each finding says what to do.

```bash
py -3 scripts/codehealth/change-check.py                   # uncommitted work; or --staged, --base main, --commit <sha>
py -3 scripts/codehealth/change-check.py --scope "Speech to text"   # the area the task is about
py -3 scripts/codehealth/code-health.py --component voice-pipes-sdk # the state of the code you are about to touch
py -3 scripts/codehealth/code-health.py --file <path>               # what the history says about one file before you edit it
```

| Exit | Meaning | What you do |
|---|---|---|
| `0` | Pass | Carry on. |
| `1` | Fix | Fix what it lists, or state the missing reason (a protected component or reworked code with none). |
| `2` | Ask a human | Stop. Put each question to the person with the file and your reason. Do not answer it yourself. |
| `3` | The tool failed | Say so. Do not treat it as a pass. |

The check has a switch per checkout: `py -3 scripts/codehealth/change-check.py --show-mode`. In `report` mode (the default) it prints the findings and exits 0; act on them all the same. `enforce` uses the exit codes above; `off` checks nothing.

For a design change (a new crate, a redesign, a broken public item of a protected component), add what you are least sure of to the same file, and put those questions to the person:

```toml
[design]
unsure = ["The decisions you are least sure of, three at most"]
alternatives = ["What else you considered"]
```

When the task's tests are written before the implementation, `py -3 scripts/codehealth/change-check.py --lock-tests` locks them; change the implementation to meet a locked test, never the test.

A reason is shown to the reviewer beside its finding; it never clears a question. Never edit a rule, threshold or allowlist (`workspace_rules.rs`, `clippy.toml`, `deny.toml`, `scripts/codehealth/code-health.toml`, this file) to make a finding go away.

Claude Code runs the check by itself before it stops when `.claude/settings.json` (git-ignored, so each checkout opts in) holds:

```json
{ "hooks": {
    "Stop": [ { "hooks": [ { "type": "command", "command": "py -3 scripts/codehealth/hooks/agent-stop-check.py", "timeout": 150 } ] } ],
    "PreToolUse": [ { "matcher": "Edit|Write", "hooks": [ { "type": "command", "command": "py -3 scripts/codehealth/hooks/agent-edit-context.py", "timeout": 40 } ] } ]
} }
```

The second hook is optional: before the first edit of a Rust file it tells the agent what `code-health.py --file` says about it, and never blocks.

A person, not the agent, may also launch a second agent's review, a follow-up change or a probe (`--review`, `--followup`, `--probe`; see [scripts/codehealth/README.md](scripts/codehealth/README.md)). Do not launch them yourself.
