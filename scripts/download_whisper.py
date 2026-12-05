#!/usr/bin/env python3
"""
Download OpenAI Whisper ONNX models and tokenizer from Hugging Face
(`onnx-community/whisper-*`) into a local directory for `voice-pipes-stt-whisper`.

Examples:
    # Default: whisper-large-v3-turbo (quantized, ~1.0 GB, great accuracy on CPU & GPU)
    uv run --no-project --with huggingface_hub python scripts/download_whisper.py

    # Full fp16 for NVIDIA CUDA GPUs:
    uv run --no-project --with huggingface_hub python scripts/download_whisper.py \\
        --model large-v3-turbo --precision fp16

    # Lightweight CPU smoke-test model (~150 MB):
    uv run --no-project --with huggingface_hub python scripts/download_whisper.py \\
        --model tiny --precision fp32
"""

from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path

from huggingface_hub import hf_hub_download

MODELS: dict[str, str] = {
    "large-v3-turbo": "onnx-community/whisper-large-v3-turbo",
    "large-v3": "onnx-community/whisper-large-v3",
    "small": "onnx-community/whisper-small",
    "base": "onnx-community/whisper-base",
    "tiny": "onnx-community/whisper-tiny",
}

PRECISION_SUFFIX: dict[str, str] = {
    "quantized": "_quantized",
    "int8": "_int8",
    "fp16": "_fp16",
    "fp32": "",
}


def files_for(model: str, precision: str) -> list[str]:
    suffix = PRECISION_SUFFIX[precision]
    files = [
        "tokenizer.json",
        f"onnx/encoder_model{suffix}.onnx",
        f"onnx/decoder_model_merged{suffix}.onnx",
    ]
    # Large fp32/fp16 exports may store weights in external `.onnx_data` sidecars.
    if model in {"large-v3-turbo", "large-v3"} and precision == "fp32":
        files.append("onnx/encoder_model.onnx_data")
    if model == "large-v3" and precision in {"fp32", "fp16"}:
        files.append(f"onnx/decoder_model_merged{suffix}.onnx_data")
    return files


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--model",
        default="large-v3-turbo",
        choices=sorted(MODELS.keys()),
        help="Whisper model size (default: large-v3-turbo)",
    )
    parser.add_argument(
        "--precision",
        default="quantized",
        choices=sorted(PRECISION_SUFFIX.keys()),
        help="ONNX weight precision (default: quantized)",
    )
    parser.add_argument(
        "--out",
        default=os.path.join("models", "whisper"),
        help="Target model directory (default: models/whisper)",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="Re-download even if target files already exist",
    )
    args = parser.parse_args()

    repo_id = MODELS[args.model]
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)

    print(f"Model : {repo_id} (precision={args.precision})")
    print(f"Target: {out_dir.resolve()}")

    for repo_file in files_for(args.model, args.precision):
        dest = out_dir / repo_file
        if dest.exists() and not args.force:
            size_mb = dest.stat().st_size / (1024 * 1024)
            print(f"  [skip] {repo_file} already exists ({size_mb:.1f} MB)")
            continue

        print(f"  [fetch] {repo_file} ...")
        try:
            downloaded = hf_hub_download(
                repo_id=repo_id,
                filename=repo_file,
                local_dir=str(out_dir),
            )
            size_mb = Path(downloaded).stat().st_size / (1024 * 1024)
            print(f"  [ok]    {downloaded} ({size_mb:.1f} MB)")
        except Exception as exc:
            print(f"  [error] Failed to download {repo_file}: {exc}", file=sys.stderr)
            sys.exit(1)

    print("\nWhisper ONNX files ready. Example usage:")
    print(
        "  voice-pipes orchestrate --tts-scorer-config examples/stt/whisper.toml"
    )


if __name__ == "__main__":
    main()
