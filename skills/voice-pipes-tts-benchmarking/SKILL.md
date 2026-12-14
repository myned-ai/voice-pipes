---
name: voice-pipes-tts-benchmarking
description: Run end-to-end A/B TTS and voice-pipeline benchmarks in Voice Pipes with multi-judge round-trip WER/CER (Whisper, Parakeet, Moonshine), side-by-side comparison, human review overrides, and shareable HTML/Markdown reports.
---

# Voice Pipes TTS & Multi-Judge WER Benchmarking

Use this skill when a user wants to:
- Compare any two TTS models, fine-tuned checkpoints, voices, HTTP endpoints, or pipeline configs side by side (e.g. Piper vs. Kokoro, base vs. fine-tuned checkpoint, OpenAI-compatible vs. local).
- Measure TTFA / TTFB, Audible TTFB (after leading silence), RTF, cold vs. warm synthesis latency, and round-trip WER/CER.
- Set up or re-score benchmarks with Whisper, Parakeet, or Moonshine ASR judges.
- Generate self-contained offline HTML reports (`--report`) or inspect results in the Admin Console.

---

## 1. Prerequisites & Build

Build `voice-pipes` once with the TTS providers you want to compare plus local STT judges:

```sh
# CPU build (Parakeet + Whisper judges, Piper + Kokoro TTS)
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper,tts-piper,tts-kokoro

# NVIDIA GPU (CUDA) build for fast Whisper large-v3 / large-v3-turbo judging
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper-cuda,tts-piper,tts-kokoro
```

Fetch the Whisper ONNX judge model (`whisper-large-v3-turbo` quantized, ~1 GB) on any OS:

```sh
voice-pipes models fetch whisper
```

---

## 2. Fastest Way: One-Command Native Runner (`voice-pipes bench-ab`)

Use `voice-pipes bench-ab` (built directly into the Rust CLI, zero Python required) whenever the user wants to drop in two models/endpoints and compare them immediately without writing worker TOMLs or managing ports:

```sh
# Two local Piper voices with built-in hard-numerics preset and offline HTML report
./target/release/voice-pipes bench-ab \
  --a piper:models/en_US-lessac-medium.onnx \
  --b piper:models/en_US-amy-medium.onnx \
  --preset hard-numerics \
  --report report.html

# Local Piper vs. Kokoro on the full stress-test preset
./target/release/voice-pipes bench-ab \
  --a piper:models/en_US-lessac-medium.onnx \
  --b kokoro:models/kokoro --voice-b af_heart \
  --preset full-stress \
  --report report.html

# Two existing pipeline TOMLs or HTTP endpoints with custom corpus & judges
./target/release/voice-pipes bench-ab \
  --a variant-a.toml \
  --b variant-b.toml \
  --corpus my-corpus.toml \
  --judges whisper,parakeet \
  --reps 3 \
  --report report.html
```

### Supported `--a` / `--b` specs
- `piper:<model.onnx>`: local Piper VITS voice.
- `kokoro:<model_dir>`: local Kokoro-82M model directory (default voice `af_heart`).
- `openai:<http://url>`: any OpenAI-compatible TTS endpoint (default voice `alloy`).
- `pocket-http:<http://url>`: any running Pocket-TTS HTTP sidecar endpoint.
- `elevenlabs:<voice>` / `gemini:<voice>`: hosted TTS providers.
- `<path.toml>`: any full Voice Pipes pipeline TOML (its `[transport].port` is automatically reassigned to avoid port collisions).

### What `voice-pipes bench-ab` handles automatically
1. Allocates free ephemeral ports for workers and debug servers.
2. Starts `voice-pipes orchestrate` with `--tts-scorer-config` for the requested `--judges` (`whisper`, `parakeet`, `moonshine`, or `none`) — or reuses an already-running orchestrator on `--orchestrator-url`.
3. Generates lightweight TTS-only worker TOMLs (`[vad] mode = "energy"`, no `[stt]` block) so workers start in milliseconds without loading unused STT/VAD models, and captures stderr logs for immediate diagnostics if startup fails.
4. Runs `--preset plain|hard-numerics|full-stress` (or `--corpus <path.toml>`), prints the summary table and verdict, and writes `--report <path.html>` with embedded playable WAV audio. A winner is named only when the gap exceeds the variation between repeated takes, so pass `--reps 3` or more for an A/B comparison.

---

## 3. Docker Fleet Mode (`launch-stack`)

When running the Docker Compose stack, pass `-Bench` (PowerShell) or `--bench` (`sh`):

```powershell
.\launch-stack.ps1 -Bench -SkipWizard
```

```sh
./launch-stack.sh --bench --skip-wizard
```

This sets `VP_BENCH_TTS_SCORER_CONFIG` on the orchestrator from any local STT models under `voice-pipes/models/` (`whisper`, `parakeet-tdt`, `moonshine`), enabling the **New A/B TTS Test** wizard at `http://localhost:3000/benchmarks`.

---

## 4. Custom Corpus Format (`--corpus`)

```toml
schema_version = 1
language = "en-US"

[[entries]]
id = "plain-01"
bucket = "short"          # short | medium | long
class = "plain"           # plain | numerics | punctuation | mixed
text = "Hello there, how can I help you today?"

[[entries]]
id = "num-order-01"
bucket = "short"
class = "numerics"
text = "Your order number is 4 8 2 1 9 7."
```

Keep model-specific corpora and checkpoint configs in a separate repo rather than committing them into `voice-pipes`.

---

## 5. Multi-Judge Scoring, Re-scoring & Human Review

- **Multi-judge consensus:** Pass multiple `--tts-scorer-config` flags (or comma-separated `VP_BENCH_TTS_SCORER_CONFIG`). `voice-pipes-bench` stores every judge's WER/CER, transcript, and normalized word-level `diff`, and sets top-level `wer`/`cer` to the **median** across judges.
- **Re-score persisted WAVs without re-synthesizing:**
  `POST /api/v1/benchmark/experiments/{id}/rescore` (or click **Re-score** in the Admin UI).
- **Single-source-of-truth normalization (`voice-pipes-bench/src/scoring.rs`):**
  Case-insensitive, punctuation-stripped, MIT-licensed 1,739-entry UK→US spelling table, European ligature folds (`ß`→`ss`, `œ`→`oe`, `æ`→`ae`), spoken English cardinals (`"one hundred"` ↔ `"hundred"` ↔ `"100"`), and adjacent digit collapsing (`"4 8 2 1 9 7"` ↔ `"482197"`). `compute_word_diff` runs over the exact same normalized tokens as `compute_wer`.
- **Human-in-the-loop review (`👍` / `👎`):**
  `PATCH /api/v1/benchmark/experiments/{id}/variants/{vid}/scenarios/{sid}/entries/{eid}/review` persists `human_verdict` (`pass` / `fail`) and recomputes `avg_human_adjusted_wer` (`pass` → `0.0`, `fail` → `1.0`, unreviewed → automated `wer`) while leaving `avg_wer` untouched.

---

## 6. Common Pitfalls & Environment Gotchas

- **Localhost proxy interception (Windows / corporate proxies):** Always set `NO_PROXY=127.0.0.1,localhost` and `no_proxy=127.0.0.1,localhost` so worker registration and Admin API calls don't route through `http_proxy` (which causes HTTP 400 / 502). `voice-pipes bench-ab` sets this automatically.
- **Hugging Face Xet CAS failures over proxies:** Set `HF_HUB_DISABLE_XET=1` if downloading models via Hugging Face tools behind a proxy.
- **SSE progress stream buffering:** Keep `media_type="text/event-stream"` on FastAPI SSE routes so Starlette's `GZipMiddleware` does not buffer progress events.
- **Session audit (`no_turns`):** `TtsOnlyCorpus` sessions carry tag `tts_only` and 0 conversational turns; they are excluded from `failed_sessions` unless `errors_total > 0`.
