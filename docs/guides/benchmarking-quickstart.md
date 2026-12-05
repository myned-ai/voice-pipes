# Benchmarking Quickstart (A/B TTS & Multi-Judge WER)

**Status:** active
**Last verified:** 2026-12-05
**Owner:** Docs

Run a head-to-head A/B TTS or voice-pipeline benchmark with automated
multi-judge round-trip WER/CER scoring, live progress streaming, side-by-side
audio/diff review, and offline HTML/Markdown reports in under 5 minutes.

> For the full REST API schema, E2E / barge-in / synthetic-caller scenarios, and
> storage layout, see [Benchmarking and Evals](benchmarking-and-evals.md) and
> [TTS Benchmarking Reference](../reference/tts-benchmarking.md).

---

## 1. Build Voice Pipes with your TTS & ASR Judge plugins

Enable the TTS providers you want to compare plus one or more local STT plugins
to act as automated round-trip WER/CER judges:

```sh
# CPU build (Parakeet + Whisper judges, Piper + Kokoro TTS)
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper,tts-piper,tts-kokoro

# With NVIDIA CUDA for fast Whisper large-v3 / large-v3-turbo judging
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper-cuda,tts-piper,tts-kokoro
```

If you haven't downloaded the Whisper ONNX model yet:

```sh
uv run --no-project --with huggingface_hub python scripts/download_whisper.py \
  --out voice-pipes/models/whisper
```

---

## 2. Start the Orchestrator with ASR Judges

Pass one or more `--tts-scorer-config` flags to `voice-pipes orchestrate`.
Repeating the flag enables **multi-judge consensus** (median WER/CER across all
configured judges, preventing a single ASR model's formatting quirks from
skewing TTS rankings).

```sh
# Single judge (Parakeet TDT on CPU)
./target/release/voice-pipes orchestrate \
  --tts-scorer-config voice-pipes/examples/stt/parakeet.toml

# Multi-judge consensus (Whisper on GPU + Parakeet on CPU)
VP_ORT_EP=cuda ./target/release/voice-pipes orchestrate \
  --tts-scorer-config voice-pipes/examples/stt/whisper.toml \
  --tts-scorer-config voice-pipes/examples/stt/parakeet.toml
```

You can also configure judges via the comma-separated environment variable
`VP_BENCH_TTS_SCORER_CONFIG`.

The orchestrator listens on `http://127.0.0.1:9090` by default.

---

## 3. Register Two Workers (Variant A vs. Variant B)

Start one worker per model/configuration you want to compare, each with its own
pipeline config and worker tags:

```sh
# Variant A (e.g. Piper)
./target/release/voice-pipes --config variant-a.toml serve \
  --worker-config variant-a.worker.toml

# Variant B (e.g. Kokoro)
./target/release/voice-pipes --config variant-b.toml serve \
  --worker-config variant-b.worker.toml
```

Each worker registers with the orchestrator (`http://127.0.0.1:9090`) and
advertises its tags so the benchmark runner can route Variant A and Variant B
cleanly.

---

## 4. Start the Admin Console

```sh
# Terminal 1 — FastAPI backend (proxies orchestrator + non-gzipped SSE)
cd voice-pipes-admin/backend
ORCHESTRATOR_URL=http://127.0.0.1:9090 ADMIN_UI_AUTH_REQUIRED=false \
  uvicorn app.main:app --host 127.0.0.1 --port 8000

# Terminal 2 — React frontend
cd voice-pipes-admin/frontend
npm run dev -- --host 127.0.0.1 --port 5173
```

Open **http://127.0.0.1:5173/benchmarks**.

---

## 5. Run a Quick A/B TTS Benchmark

### Option A — From the Admin UI (Zero scripts)

1. Click **New A/B TTS Test** on the Benchmarks page.
2. Pick **Variant A** and **Variant B** from the live registered workers.
3. Choose a corpus preset (or paste custom utterances, one per line) and
   repetitions count.
4. Click **Create & Run**.

A live progress bar streams per-utterance completion, TTFB, and RTF over Server-Sent
Events (`GET /api/v1/benchmark/experiments/{id}/events`), with a **Cancel Run**
button (`POST .../cancel`) if you need to abort early.

### Option B — From a TOML Corpus File (CLI / Automation)

Create a corpus TOML file (`schema_version = 1`):

```toml
schema_version = 1
language = "en-US"

[[entries]]
id = "plain-01"
bucket = "short"
class = "plain"
text = "Hello there, how can I help you today?"

[[entries]]
id = "num-order-01"
bucket = "short"
class = "numerics"
text = "Your order number is 4 8 2 1 9 7."
```

Submit the suite and experiment to the orchestrator's `/api/v1/benchmark/suites`
and `/api/v1/benchmark/experiments` endpoints (see
[Benchmarking and Evals](benchmarking-and-evals.md#rest-api-reference)).

---

## 6. Interpret & Share Results

When the run completes, the **Results** tab opens with:

- **Head-to-Head Comparison Banner:** Overall winner verdict, per-metric win
  counts, exact deltas (WER, P50/P95 TTFB, P50 Audible TTFB, Avg RTF, Failures),
  and per-metric **Better** badges.
- **Side-by-Side Utterance Comparison (default for 2+ variants):**
  - Every utterance is pivoted side by side with **WER %**, **TTFB / Audible TTFB**,
    **RTF**, inline **Play `<audio>`** players, and a **Better** badge per row.
  - **Filter pills:** `All`, `Differences`, and per-variant win counts, plus
    automatic client-side pagination (`10 / 25 / 50 / All` rows per page).
  - **ASR Judge selector:** Switch between `Consensus` (median across judges)
    and any individual judge.
  - **Human Review (`👍` / `👎`):** Override any utterance after listening
    (`PATCH .../entries/{entry_id}/review`). Human verdicts are persisted and
    reflected in the row winner and HTML export.
  - **Single-source-of-truth word diffs:** Word-level diffs are computed in
    `voice-pipes-bench` over the exact normalized token stream used by
    `compute_wer` (case-insensitive, punctuation-stripped, UK→US spelling table,
    European ligature folds `ß`/`œ`/`æ`, spoken English cardinals `"one hundred"`
    ↔ `"hundred"` ↔ `"100"`, and adjacent digit-token collapsing `"4 8 2 1 9 7"`
    ↔ `"482197"`), so UI highlights always agree 1:1 with the WER percentage.
- **Re-score without re-synthesizing:** Click **Re-score**
  (`POST /api/v1/benchmark/experiments/{id}/rescore`) after adding or swapping
  `--tts-scorer-config` judges to re-score the persisted WAVs directly.
- **Shareable Exports:**
  - **Copy Markdown:** GitHub-flavored summary table ready for PRs and issues.
  - **Export HTML:** Self-contained offline `.html` report with base64-embedded
    WAV `<audio>` players so anyone can listen and review without running Voice
    Pipes.
