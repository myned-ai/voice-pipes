# Benchmarking Quickstart (A/B TTS & Multi-Judge WER)

**Status:** active
**Last verified:** 2026-12-06
**Owner:** Docs

Drop in any two TTS models, voices, HTTP endpoints, or pipeline TOMLs and run a
head-to-head A/B benchmark with automated multi-judge round-trip WER/CER
scoring, side-by-side audio/diff review, and a self-contained offline HTML
report — all from one native `voice-pipes` command.

> For the full REST API schema, E2E / barge-in / synthetic-caller scenarios, and
> storage layout, see [Benchmarking and Evals](benchmarking-and-evals.md) and
> [TTS Benchmarking Reference](../reference/tts-benchmarking.md).

---

## Fastest Way: One Command (`voice-pipes bench-ab`)

No Python, no manual worker TOMLs, no port juggling, and no Admin Console
required to listen to A/B audio. `voice-pipes bench-ab` starts lightweight
TTS-only workers (zero unused STT/VAD model loading), runs a curated or custom
corpus, scores with Whisper + Parakeet judges, prints the winner table, and
writes a standalone `--report report.html` with embedded playable WAVs.

### 1. Build `voice-pipes` once (with your TTS & ASR judge plugins)

**PowerShell (Windows):**

```powershell
# CPU build (Parakeet + Whisper judges, Piper + Kokoro TTS)
cargo build --release -p voice-pipes-cli `
  --features stt-parakeet,stt-whisper,tts-piper,tts-kokoro

# With NVIDIA CUDA for fast Whisper large-v3 / large-v3-turbo judging
cargo build --release -p voice-pipes-cli `
  --features stt-parakeet,stt-whisper-cuda,tts-piper,tts-kokoro
```

**Bash / `sh` (Linux / macOS):**

```sh
# CPU build (Parakeet + Whisper judges, Piper + Kokoro TTS)
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper,tts-piper,tts-kokoro

# With NVIDIA CUDA for fast Whisper large-v3 / large-v3-turbo judging
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper-cuda,tts-piper,tts-kokoro
```

Optional — fetch the Whisper ONNX judge model (`whisper-large-v3-turbo` quantized, ~1 GB) on any OS:

```sh
voice-pipes models fetch whisper
```

### 2. Run a single-model or A/B benchmark in one command

Omit `--b` to benchmark a single TTS model, or pass both `--a` and `--b` for a head-to-head A/B comparison.

Pass `--reps 3` or more when you compare two voices. Many voices say a sentence
a little differently each time, so WER and latency change from run to run.
`bench-ab` measures that variation from the repeated takes and names a winner
only when the gap is more than three standard errors, and at least 1 pp of WER
or 20% (and 20 ms) of latency. It looks at WER first and at the average
(audible) TTFB of the warm takes second. The latency floor is that high because
the two variants run one after the other, and a busier machine slows every take
of one of them. With single takes it names no winner. The verdict is about
the sentences in the corpus: a short preset says little about other text.

**PowerShell (Windows):**

```powershell
# Benchmark a single local Piper voice:
.\target\release\voice-pipes.exe bench-ab `
  --a piper:models/en_US-lessac-medium.onnx `
  --preset hard-numerics `
  --report report.html

# Compare two local Piper voices (built-in hard-numerics preset + offline HTML report):
.\target\release\voice-pipes.exe bench-ab `
  --a piper:models/en_US-lessac-medium.onnx `
  --b piper:models/en_US-amy-medium.onnx `
  --preset hard-numerics `
  --report report.html

# Compare Piper vs. Kokoro on the full stress-test preset:
.\target\release\voice-pipes.exe bench-ab `
  --a piper:models/en_US-lessac-medium.onnx `
  --b kokoro:models/kokoro --voice-b af_heart `
  --preset full-stress `
  --report report.html

# Compare two HTTP / sidecar endpoints (e.g. OpenAI-compatible or Pocket-HTTP) or TOMLs:
.\target\release\voice-pipes.exe bench-ab `
  --a openai:http://127.0.0.1:8001 `
  --b openai:http://127.0.0.1:8002 `
  --corpus my-corpus.toml `
  --judges whisper,parakeet `
  --reps 3 `
  --report report.html
```

**Bash / `sh` (Linux / macOS):**

```sh
# Compare two local Piper voices (built-in hard-numerics preset + offline HTML report):
./target/release/voice-pipes bench-ab \
  --a piper:models/en_US-lessac-medium.onnx \
  --b piper:models/en_US-amy-medium.onnx \
  --preset hard-numerics \
  --report report.html

# Compare Piper vs. Kokoro on the full stress-test preset:
./target/release/voice-pipes bench-ab \
  --a piper:models/en_US-lessac-medium.onnx \
  --b kokoro:models/kokoro --voice-b af_heart \
  --preset full-stress \
  --report report.html

# Compare two HTTP / sidecar endpoints (e.g. OpenAI-compatible or Pocket-HTTP) or TOMLs:
./target/release/voice-pipes bench-ab \
  --a openai:http://127.0.0.1:8001 \
  --b openai:http://127.0.0.1:8002 \
  --corpus my-corpus.toml \
  --judges whisper,parakeet \
  --reps 3 \
  --report report.html
```

Supported `--a` / `--b` specs:
- `piper:<model.onnx>` — local Piper VITS voice.
- `kokoro:<model_dir>` — local Kokoro-82M voice (default voice `af_heart`, override with `--voice-a`/`--voice-b`).
- `openai:<http://url>` — any OpenAI-compatible TTS endpoint (default voice `alloy`).
- `pocket-http:<http://url>` — any running Pocket-TTS HTTP sidecar endpoint.
- `elevenlabs:<voice>` / `gemini:<voice>` — hosted TTS providers.
- `<path.toml>` — any full Voice Pipes pipeline TOML (its `[transport].port` is automatically reassigned so A and B never collide).

Built-in `--preset` options (matching the Admin UI wizard):
- `plain` (4 utterances: short/medium/long conversational baseline)
- `hard-numerics` (6 utterances: order IDs, phone numbers, currencies, IBANs, routing/PINs, flight codes — default)
- `full-stress` (10 utterances: plain + hard numerics + multilingual names + acronyms + punctuation)

Double-click `report.html` to listen to every utterance side by side with inline
diffs — or open the Admin Console URL printed automatically if the Admin UI is
running.

---

## Docker Fleet Mode (`launch-stack`)

If you run the Docker fleet, pass `-Bench` (PowerShell) or `--bench` (`sh`)
to automatically wire `VP_BENCH_TTS_SCORER_CONFIG` on the orchestrator from the
local models under `voice-pipes/models/`:

**PowerShell (Windows):**

```powershell
.\launch-stack.ps1 -Bench -SkipWizard
```

**Bash / `sh` (Linux / macOS):**

```sh
./launch-stack.sh --bench --skip-wizard
```

Then open **http://localhost:3000/benchmarks** and click **New A/B TTS Test**.

---

## Custom Corpus Format (`--corpus`)

To pass your own corpus instead of `--preset`, create a TOML file (`schema_version = 1`):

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

---

## Interpret & Share Results

In the Admin Console **Results** tab (and in `--report report.html`):

- **Head-to-Head Comparison Banner:** Overall winner verdict, per-metric win
  counts, exact deltas (WER, Human-Adjusted WER, P50/P95 TTFB, P50 Audible
  TTFB, Avg RTF, Failures), and per-metric **Better** badges.
- **Side-by-Side Utterance Comparison (default for 2+ variants):**
  - Every utterance is pivoted side by side with **WER %**, **TTFB / Audible TTFB**,
    **RTF**, inline **Play `<audio>`** players, and a **Better** badge per row.
  - **Filter pills:** `All`, `Differences`, and per-variant win counts, plus
    automatic client-side pagination (`10 / 25 / 50 / All` rows per page).
  - **ASR Judge selector:** Switch between `Consensus` (median across judges)
    and any individual judge (`whisper`, `parakeet-tdt`, `moonshine`).
  - **Human Review (`👍` / `👎`):** Override any utterance after listening
    (`PATCH .../entries/{entry_id}/review`). Updates **Human-Adjusted WER**
    (`pass` → `0%`, `fail` → `100%`) immediately while keeping automated WER
    reproducible.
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
  - **Export HTML** (or `--report report.html` from CLI): Self-contained offline
    `.html` report with base64-embedded WAV `<audio>` players.

---

## Manual Multi-Terminal Setup (Advanced)

If you want to run each process manually instead of using `voice-pipes bench-ab`:

**PowerShell (Windows):**

```powershell
# 1. Orchestrator with Whisper + Parakeet judges
$env:VP_ORT_EP = "cuda"
.\target\release\voice-pipes.exe orchestrate `
  --tts-scorer-config voice-pipes\examples\stt\whisper.toml `
  --tts-scorer-config voice-pipes\examples\stt\parakeet.toml

# 2. Variant A & B workers
.\target\release\voice-pipes.exe --config variant-a.toml serve --worker-config variant-a.worker.toml
.\target\release\voice-pipes.exe --config variant-b.toml serve --worker-config variant-b.worker.toml

# 3. Admin Console backend & frontend
cd voice-pipes-admin\backend
$env:ORCHESTRATOR_URL = "http://127.0.0.1:9090"
$env:ADMIN_UI_AUTH_REQUIRED = "false"
uvicorn app.main:app --host 127.0.0.1 --port 8000

cd ..\frontend
npm run dev -- --host 127.0.0.1 --port 5173
```

**Bash / `sh` (Linux / macOS):**

```sh
# 1. Orchestrator with Whisper + Parakeet judges
VP_ORT_EP=cuda ./target/release/voice-pipes orchestrate \
  --tts-scorer-config voice-pipes/examples/stt/whisper.toml \
  --tts-scorer-config voice-pipes/examples/stt/parakeet.toml

# 2. Variant A & B workers
./target/release/voice-pipes --config variant-a.toml serve --worker-config variant-a.worker.toml
./target/release/voice-pipes --config variant-b.toml serve --worker-config variant-b.worker.toml

# 3. Admin Console backend & frontend
cd voice-pipes-admin/backend
ORCHESTRATOR_URL=http://127.0.0.1:9090 ADMIN_UI_AUTH_REQUIRED=false \
  uvicorn app.main:app --host 127.0.0.1 --port 8000

cd ../frontend
npm run dev -- --host 127.0.0.1 --port 5173
```
