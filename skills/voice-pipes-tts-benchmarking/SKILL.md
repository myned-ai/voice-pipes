---
name: voice-pipes-tts-benchmarking
description: Run end-to-end A/B TTS and voice-pipeline benchmarks in Voice Pipes with multi-judge round-trip WER/CER (Whisper, Parakeet, Moonshine), side-by-side comparison, human review overrides, and shareable HTML/Markdown reports.
---

# Voice Pipes TTS & Multi-Judge WER Benchmarking

Use this skill when a user wants to:
- Compare two TTS models, fine-tuned checkpoints, voices, or pipeline configs side by side (e.g. Pocket-TTS base vs. fine-tuned YAML, Piper vs. Kokoro, OpenAI vs. local).
- Measure TTFA / TTFB, Audible TTFB (after leading silence), RTF, cold vs. warm synthesis latency, and round-trip WER/CER.
- Set up or re-score benchmarks with Whisper, Parakeet, or Moonshine ASR judges.
- Launch the Admin Console benchmarking UI or export shareable reports.

---

## 1. Prerequisites & Build

Build `voice-pipes` once with the TTS providers you want to compare plus local STT judges:

```sh
# CPU build (Parakeet + Whisper judges, Piper + Kokoro + Pocket-TTS)
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper,tts-piper,tts-kokoro,tts-pocket

# NVIDIA GPU (CUDA) build for fast Whisper large-v3 / large-v3-turbo judging
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper-cuda,tts-piper,tts-kokoro,tts-pocket
```

If the Whisper ONNX judge model is not yet downloaded (`voice-pipes/models/whisper/`):

```sh
uv run --no-project --with huggingface_hub python scripts/download_whisper.py \
  --out voice-pipes/models/whisper
```

---

## 2. Fastest Way: One-Command Native Runner (`voice-pipes bench-ab`)

Use `voice-pipes bench-ab` (built directly into the Rust CLI, no Python wrapper required) whenever the user wants to drop in two models/endpoints and compare them immediately without writing worker TOMLs or managing ports:

```sh
# Pocket-TTS base vs. a fine-tuned YAML checkpoint
./target/release/voice-pipes bench-ab \
  --a pocket:english_2026-10 \
  --b pocket:./my-finetuned.yaml \
  --ui

# Two local Piper voices
./target/release/voice-pipes bench-ab \
  --a piper:models/piper/en_US-lessac-medium.onnx \
  --b piper:models/piper/en_US-amy-medium.onnx \
  --ui

# Two existing pipeline TOMLs with custom corpus, judges, and repetitions
./target/release/voice-pipes bench-ab \
  --a variant-a.toml \
  --b variant-b.toml \
  --corpus my-corpus.toml \
  --judges whisper,parakeet \
  --reps 3 \
  --ui
```

### Supported `--a` / `--b` specs
- `pocket:<language|config.yaml|http://url>`: auto-launches `uvx pocket-tts serve` on a free port (or connects to an existing sidecar). For HF YAML checkpoints with `weights_path: hf://...`, `bench-ab` automatically derives the matching `embeddings/alba.safetensors` voice URL.
- `piper:<model.onnx>`: local Piper VITS voice.
- `kokoro:<model_dir>`: local Kokoro-82M model directory.
- `openai:<http://url>`: any OpenAI-compatible TTS endpoint.
- `<path.toml>`: any full Voice Pipes pipeline TOML (its `[transport].port` is automatically reassigned to avoid port collisions).

### What `voice-pipes bench-ab` handles automatically
1. Allocates free ephemeral ports for sidecars, workers, and debug servers.
2. Starts `voice-pipes orchestrate` with `--tts-scorer-config` for the requested `--judges` (`whisper`, `parakeet`, `moonshine`, or `none`) — or reuses an already-running orchestrator on `--orchestrator-url`.
3. Generates temporary pipeline + worker TOMLs and starts both workers.
4. Creates the `TtsOnlyCorpus` suite (from `--corpus` or the built-in 8-utterance suite covering plain prose, numbers, currencies, dates, phone numbers, and codes), runs the experiment, and prints the summary table.
5. With `--ui`, ensures the Admin Console (`:8000` backend + `:5173` frontend) is running and prints the direct URL (`http://127.0.0.1:5173/benchmarks/<experiment_id>`).

---

## 3. Docker Fleet Mode (`launch-stack`)

When running the Docker Compose stack, pass `-Bench` (Windows) or `--bench` (Linux/macOS):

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

Keep model-specific corpora and configs (e.g. a particular vendor's checkpoints) in a separate repo rather than committing them into `voice-pipes`.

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
- **Hugging Face Xet CAS failures over proxies:** Set `HF_HUB_DISABLE_XET=1` when downloading models (`download_whisper.py`, `pocket-tts serve`).
- **SSE progress stream buffering:** Keep `media_type="text/event-stream"` on FastAPI SSE routes so Starlette's `GZipMiddleware` does not buffer progress events.
- **Session audit (`no_turns`):** `TtsOnlyCorpus` sessions carry tag `tts_only` and 0 conversational turns; they are excluded from `failed_sessions` unless `errors_total > 0`.
