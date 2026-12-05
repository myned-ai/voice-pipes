# Whisper (STT, local ONNX)

**Status:** active
**Last verified:** 2026-12-05
**Owner:** Docs

## What it is

OpenAI's Whisper encoder-decoder speech model run in-process in pure safe Rust
(`#![forbid(unsafe_code)]`) through ONNX Runtime, with CPU and CUDA builds
available.

Whisper is a **batch / utterance-level** model (30-second encoder window) rather
than a low-latency streaming recogniser. It is built for:

- **Gold-standard TTS round-trip WER/CER benchmarking** (`--tts-scorer-config`)
  directly inside the Voice Pipes orchestrator and Admin Console — no Python
  sidecar required.
- **Multilingual transcription** (99 languages, `transcribe` or `translate`).
- **Non-realtime / post-VAD batch transcription** (`voice-pipes stt` or
  utterance-buffered pipelines).

For <500 ms live conversational streaming, use [Parakeet TDT](parakeet.md),
[Nemotron 3.5](nemotron-3.5.md), or [Moonshine](moonshine.md) instead.

## Cargo feature

`stt-whisper` on `voice-pipes-cli`, which links `voice-pipes-stt-whisper`.
`stt-whisper-cuda` adds the ONNX Runtime CUDA execution provider (enable at
runtime with `VP_ORT_EP=cuda`).

```sh
# CPU build
cargo build --release -p voice-pipes-cli --features stt-whisper

# NVIDIA GPU (CUDA) build
cargo build --release -p voice-pipes-cli --features stt-whisper-cuda
```

## Config

Example: [`voice-pipes/examples/stt/whisper.toml`](../../../voice-pipes/examples/stt/whisper.toml).

```toml
[stt]
provider = "whisper"
model_dir = "models/whisper"

[stt.options]
language = "en"          # lowercase ISO 639-1 code (99 languages supported)
task = "transcribe"      # "transcribe" or "translate" (to English)
pool_size = 1            # ONNX session sets; keep 1 for large models to limit RAM/VRAM
threads = 4              # intra-op threads per session (0 lets ORT choose)
max_new_tokens = 224     # max generated tokens per 30-second window
```

### Model files

Download a ready-to-use ONNX export with the helper script:

```sh
# Default: whisper-large-v3-turbo (quantized, ~1.0 GB) into models/whisper
uv run --no-project --with huggingface_hub python scripts/download_whisper.py

# Or specify model size / precision (e.g. fp16 for CUDA GPUs)
uv run --no-project --with huggingface_hub python scripts/download_whisper.py \
  --model large-v3-turbo --precision fp16 --out voice-pipes/models/whisper
```

Or place `tokenizer.json`, `encoder_model.onnx`, and `decoder_model_merged.onnx`
(or their `_fp16` / `_quantized` / `_int8` variants) manually in `model_dir` or
`model_dir/onnx/`. Standard Hugging Face Optimum / `onnx-community` exports work
directly:

- `onnx-community/whisper-large-v3-turbo` (recommended on GPU — fast & accurate)
- `onnx-community/whisper-large-v3` (highest accuracy, Kyutai/Seed-TTS reference)
- `onnx-community/whisper-small` / `whisper-base` / `whisper-tiny` (lightweight CPU)

Both **80 mel bins** (Whisper v1/v2) and **128 mel bins** (Whisper v3 /
`large-v3-turbo`) are auto-detected from the encoder ONNX input shape or
tokenizer vocabulary size (`51,866` → 128 mels, `<= 51,865` → 80 mels).

`decoder_model_merged.onnx` runs with a key/value cache (`use_cache_branch`);
a non-merged `decoder_model.onnx` is also supported as a full-prefix fallback.

## Using Whisper as a TTS Benchmark Judge

```sh
VP_ORT_EP=cuda ./target/release/voice-pipes orchestrate \
  --tts-scorer-config voice-pipes/examples/stt/whisper.toml \
  --tts-scorer-config voice-pipes/examples/stt/parakeet.toml
```

Whisper then appears automatically in the Admin Console's ASR Judge dropdown,
multi-judge consensus WER/CER, `/rescore`, and backend-computed word diffs.

## Environment

`VP_ORT_EP=cuda` runs both encoder and decoder sessions on the GPU in a build
compiled with `stt-whisper-cuda`; in a CPU-only build, sessions stay on the CPU
and `device_info()` reports CPU.

## Capabilities

| | |
|---|---|
| Input sample rate | 16 kHz mono PCM (auto-resampled by `transcribe()`) |
| Streaming | Utterance-buffered (transcribes on `is_last` / EOF; no interim results) |
| Long audio | Automatically chunked into 30-second windows |
| Word timestamps | No (timestamp tokens suppressed via `<|notimestamps|>`) |
| End-of-turn signal | No; pair with VAD when used in a live pipeline |
| Languages | 99 languages (multilingual models) or English (`.en` models) |

## Limitations

- Not intended for real-time streaming partials: the encoder always processes a
  full 30-second log-Mel window.
- `whisper-large-v3` (~3 GB ONNX) is slow on CPU; use `stt-whisper-cuda` with
  `VP_ORT_EP=cuda` on an NVIDIA GPU, or `whisper-large-v3-turbo` / smaller sizes
  on CPU.
- The GPU build requires CUDA 12 and cuDNN at runtime; see
  [GPU and CUDA](../../gpu-and-cuda.md).

## Upstream

`github.com/openai/whisper`; ONNX exports at
`huggingface.co/onnx-community` (e.g. `onnx-community/whisper-large-v3-turbo`,
`onnx-community/whisper-large-v3`).
