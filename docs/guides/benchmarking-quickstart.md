# Benchmarking Quickstart (A/B TTS & Multi-Judge WER)

**Status:** active
**Last verified:** 2026-12-05
**Owner:** Docs

Drop in two models, checkpoints, or endpoints and run a head-to-head A/B TTS
benchmark with automated multi-judge round-trip WER/CER scoring, side-by-side
audio/diff review, and offline HTML/Markdown reports.

> For the full REST API schema, E2E / barge-in / synthetic-caller scenarios, and
> storage layout, see [Benchmarking and Evals](benchmarking-and-evals.md) and
> [TTS Benchmarking Reference](../reference/tts-benchmarking.md).

---

## Fastest Way: One Command (`voice-pipes bench-ab`)

No Python wrapper, no manual worker TOMLs, no port juggling, and no 5 separate
terminals. `voice-pipes bench-ab` is built right into the `voice-pipes` binary:
it auto-allocates free ports, starts any needed sidecars, workers, and the
orchestrator (or reuses a running one), runs your corpus, and prints the
comparison table + Admin UI link.

### 1. Build `voice-pipes` once (with your TTS & ASR judge plugins)

**PowerShell (Windows):**

```powershell
# CPU build (Parakeet + Whisper judges, Piper + Kokoro + Pocket-TTS)
cargo build --release -p voice-pipes-cli `
  --features stt-parakeet,stt-whisper,tts-piper,tts-kokoro,tts-pocket

# With NVIDIA CUDA for Whisper large-v3 / large-v3-turbo judging
cargo build --release -p voice-pipes-cli `
  --features stt-parakeet,stt-whisper-cuda,tts-piper,tts-kokoro,tts-pocket
```

**Bash / `sh` (Linux / macOS):**

```sh
# CPU build (Parakeet + Whisper judges, Piper + Kokoro + Pocket-TTS)
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper,tts-piper,tts-kokoro,tts-pocket

# With NVIDIA CUDA for Whisper large-v3 / large-v3-turbo judging
cargo build --release -p voice-pipes-cli \
  --features stt-parakeet,stt-whisper-cuda,tts-piper,tts-kokoro,tts-pocket
```

Optional — fetch the Whisper ONNX judge model (`whisper-large-v3-turbo` quantized, ~1 GB):

**PowerShell (Windows):**

```powershell
.\scripts\download-whisper.ps1 -OutDir voice-pipes\models\whisper
```

**Bash / `sh` (Linux / macOS):**

```sh
mkdir -p voice-pipes/models/whisper/onnx
BASE="https://huggingface.co/onnx-community/whisper-large-v3-turbo/resolve/main"
curl -fL "$BASE/tokenizer.json" -o voice-pipes/models/whisper/tokenizer.json
curl -fL "$BASE/onnx/encoder_model_quantized.onnx" -o voice-pipes/models/whisper/onnx/encoder_model_quantized.onnx
curl -fL "$BASE/onnx/decoder_model_merged_quantized.onnx" -o voice-pipes/models/whisper/onnx/decoder_model_merged_quantized.onnx
```

### 2. Run an A/B benchmark in one command

**PowerShell (Windows):**

```powershell
# Compare a base Pocket-TTS model vs. your fine-tuned YAML checkpoint:
.\target\release\voice-pipes.exe bench-ab `
  --a pocket:english_2026-10 `
  --b pocket:.\my-finetuned.yaml `
  --ui

# Compare two local Piper voices:
.\target\release\voice-pipes.exe bench-ab `
  --a piper:models/piper/en_US-lessac-medium.onnx `
  --b piper:models/piper/en_US-amy-medium.onnx `
  --ui

# Compare two existing pipeline TOMLs with a custom corpus & judges:
.\target\release\voice-pipes.exe bench-ab `
  --a variant-a.toml `
  --b variant-b.toml `
  --corpus my-corpus.toml `
  --judges whisper,parakeet `
  --reps 3 `
  --ui
```

**Bash / `sh` (Linux / macOS):**

```sh
# Compare a base Pocket-TTS model vs. your fine-tuned YAML checkpoint:
./target/release/voice-pipes bench-ab \
  --a pocket:english_2026-10 \
  --b pocket:./my-finetuned.yaml \
  --ui

# Compare two local Piper voices:
./target/release/voice-pipes bench-ab \
  --a piper:models/piper/en_US-lessac-medium.onnx \
  --b piper:models/piper/en_US-amy-medium.onnx \
  --ui

# Compare two existing pipeline TOMLs with a custom corpus & judges:
./target/release/voice-pipes bench-ab \
  --a variant-a.toml \
  --b variant-b.toml \
  --corpus my-corpus.toml \
  --judges whisper,parakeet \
  --reps 3 \
  --ui
```

Supported `--a` / `--b` specs:
- `pocket:<language|config.yaml|http://url>` — auto-launches `uvx pocket-tts serve` on a free port (or connects to an already-running endpoint).
- `piper:<model.onnx>` — local Piper VITS voice.
- `kokoro:<model_dir>` — local Kokoro-82M voice.
- `openai:<http://url>` — any OpenAI-compatible TTS endpoint.
- `<path.toml>` — any full Voice Pipes pipeline TOML (its `[transport]` port is automatically reassigned so A and B never collide).

Pass `--ui` to keep the orchestrator/workers alive and open the live results link printed at the end (`http://127.0.0.1:5173/benchmarks/<experiment_id>`).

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

By default `voice-pipes bench-ab` uses a built-in 8-utterance suite (plain prose,
numbers, dates, currencies, phone numbers, and codes). To pass your own corpus,
create a TOML file (`schema_version = 1`):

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

When the run completes, the **Results** tab opens with:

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
  - **Export HTML:** Self-contained offline `.html` report with base64-embedded
    WAV `<audio>` players so anyone can listen and review without running Voice
    Pipes.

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
