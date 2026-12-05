#!/usr/bin/env python3
"""
One-command A/B TTS benchmark runner for Voice Pipes.

Drop in two models, checkpoints, endpoints, or pipeline TOMLs and get a
head-to-head comparison (TTFB, Audible TTFB, RTF, and multi-judge WER/CER)
without manually writing worker TOMLs, juggling ports, or opening 5 terminals.

Examples:
    # Compare two Kyutai Pocket-TTS models (base vs fine-tuned YAML):
    python scripts/bench_ab.py \\
        --a pocket:english_2026-10 \\
        --b pocket:./my-finetuned.yaml

    # Compare two local Piper voices:
    python scripts/bench_ab.py \\
        --a piper:models/piper/en_US-lessac-medium.onnx \\
        --b piper:models/piper/en_US-amy-medium.onnx

    # Compare two existing pipeline TOMLs with a custom corpus & judges:
    python scripts/bench_ab.py \\
        --a variant-a.toml --b variant-b.toml \\
        --corpus my-corpus.toml --judges whisper,parakeet

    # Reuse an already-running orchestrator and open the Admin UI:
    python scripts/bench_ab.py \\
        --a pocket:http://127.0.0.1:8001 --b pocket:http://127.0.0.1:8002 --ui
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.error
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
VP_DIR = REPO_ROOT / "voice-pipes"

DEFAULT_CORPUS_ENTRIES = [
    {"id": "plain-01", "bucket": "short", "class": "plain", "text": "Hello there, how can I help you today?"},
    {"id": "plain-02", "bucket": "medium", "class": "plain", "text": "I checked the weather forecast for the weekend, and it looks mild with light winds."},
    {"id": "num-order-01", "bucket": "short", "class": "numerics", "text": "Your order number is 4 8 2 1 9 7."},
    {"id": "num-price-01", "bucket": "short", "class": "numerics", "text": "Your total comes to $149.95, including tax."},
    {"id": "num-date-01", "bucket": "short", "class": "numerics", "text": "Your appointment is confirmed for March 14, 2026 at 3:30 PM."},
    {"id": "num-phone-01", "bucket": "short", "class": "numerics", "text": "Please call us back at 415-890-2314."},
    {"id": "mixed-code-01", "bucket": "medium", "class": "mixed", "text": "Flight LH 402 departs at gate B12; your confirmation code is XK9-4M2."},
    {"id": "punct-01", "bucket": "short", "class": "punctuation", "text": "Wait — did you say fifteen, or fifty?"},
]

JUDGE_CONFIGS = {
    "whisper": VP_DIR / "examples" / "stt" / "whisper.toml",
    "parakeet": VP_DIR / "examples" / "stt" / "parakeet.toml",
    "moonshine": VP_DIR / "examples" / "live" / "moonshine.toml",
}


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def find_voice_pipes_bin() -> Path:
    candidates = [
        REPO_ROOT / "target" / "release" / ("voice-pipes.exe" if os.name == "nt" else "voice-pipes"),
        REPO_ROOT / "target" / "debug" / ("voice-pipes.exe" if os.name == "nt" else "voice-pipes"),
    ]
    for c in candidates:
        if c.is_file():
            return c
    which = shutil.which("voice-pipes")
    if which:
        return Path(which)
    raise FileNotFoundError(
        "Could not find `voice-pipes` binary. Build it first with:\n"
        "  cargo build --release -p voice-pipes-cli --features stt-parakeet,stt-whisper,tts-piper,tts-kokoro,tts-pocket"
    )


def local_env() -> dict[str, str]:
    env = os.environ.copy()
    env["NO_PROXY"] = "127.0.0.1,localhost"
    env["no_proxy"] = "127.0.0.1,localhost"
    env.setdefault("HF_HUB_DISABLE_XET", "1")
    return env


def http_json(method: str, url: str, payload: dict | None = None, timeout: float = 30.0) -> dict:
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def is_url_reachable(url: str) -> bool:
    try:
        with urllib.request.urlopen(url, timeout=1.5) as resp:
            return resp.status < 500
    except Exception:
        return False


def wait_for_url(url: str, label: str, timeout_s: float = 90.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if is_url_reachable(url):
            return
        time.sleep(0.5)
    raise TimeoutError(f"Timed out waiting for {label} at {url}")


def build_base_pipeline_toml(name: str, ws_port: int, tts_block: str) -> str:
    return f"""[pipeline]
name = "{name}"

[pipeline.audit]
enabled = true
captures_dir = "captures"

[transport]
enabled = true
port = {ws_port}

[vad]
mode = "silero"
model = "models/silero_vad.onnx"

[stt]
provider = "parakeet-tdt"
model_dir = "models/parakeet-tdt"

[turn_detection]
mode = "layered"
silence_timeout_ms = 1000

{tts_block}

[[text_processor]]
type = "echo"
"""


def extract_pocket_default_voice_from_yaml(yaml_path: Path) -> str | None:
    """If a Pocket-TTS YAML references a huggingface `weights_path: hf://.../...`,
    derive a matching predefined voice embedding URL if available."""
    try:
        text = yaml_path.read_text(encoding="utf-8")
    except OSError:
        return None
    m = re.search(r"weights_path:\s*(hf://\S+/)[^/\s]+", text)
    if m:
        return f"{m.group(1)}embeddings/alba.safetensors"
    return None


def prepare_variant(
    spec: str,
    label: str,
    default_name: str,
    voice: str,
    tmp_dir: Path,
    orch_url: str,
    procs: list[subprocess.Popen],
    env: dict[str, str],
) -> tuple[str, Path, Path, str]:
    """Return (display_name, pipeline_toml, worker_toml, tag)."""
    ws_port = find_free_port()
    dbg_port = find_free_port()
    tag = f"bench-{label.lower()}"
    worker_id = f"bench-worker-{label.lower()}-{ws_port}"

    if ":" in spec and not Path(spec).exists():
        kind, value = spec.split(":", 1)
        kind = kind.lower()
    else:
        kind, value = "toml", spec

    if kind == "toml":
        src_path = Path(value).resolve()
        if not src_path.is_file():
            raise FileNotFoundError(f"Pipeline TOML not found: {src_path}")
        raw = src_path.read_text(encoding="utf-8")
        # Override [transport] port so A and B never collide.
        if re.search(r"(?m)^\s*port\s*=\s*\d+", raw):
            raw = re.sub(r"(?m)^(\s*port\s*=\s*)\d+", rf"\g<1>{ws_port}", raw, count=1)
        else:
            raw += f"\n[transport]\nenabled = true\nport = {ws_port}\n"
        pipeline_toml = tmp_dir / f"variant-{label}.toml"
        pipeline_toml.write_text(raw, encoding="utf-8")
        display_name = default_name or src_path.stem
    elif kind == "pocket":
        if value.startswith(("http://", "https://")):
            endpoint = value.rstrip("/")
        else:
            sidecar_port = find_free_port()
            endpoint = f"http://127.0.0.1:{sidecar_port}"
            uvx = shutil.which("uvx") or "uvx"
            cmd = [uvx, "pocket-tts", "serve", "--host", "127.0.0.1", "--port", str(sidecar_port)]
            if value.endswith((".yaml", ".yml")):
                yaml_path = Path(value).resolve()
                if not yaml_path.is_file():
                    raise FileNotFoundError(f"Pocket-TTS config YAML not found: {yaml_path}")
                cmd.extend(["--config", str(yaml_path)])
                default_voice = extract_pocket_default_voice_from_yaml(yaml_path) or voice
                cmd.extend(["--default-voice", default_voice])
            else:
                cmd.extend(["--language", value, "--default-voice", voice])
            print(f"  Starting pocket-tts sidecar ({value}) on {endpoint} ...")
            procs.append(subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE))
            wait_for_url(f"{endpoint}/health", f"pocket-tts ({label})", timeout_s=180.0)

        tts_block = f"""[tts]
provider = "pocket-http"
endpoint = "{endpoint}"
voice = "{voice}"

[tts.options]
max_concurrent = 1"""
        pipeline_toml = tmp_dir / f"variant-{label}.toml"
        pipeline_toml.write_text(
            build_base_pipeline_toml(f"bench-{label}", ws_port, tts_block), encoding="utf-8"
        )
        display_name = default_name or f"Pocket ({Path(value).name if not value.startswith('http') else endpoint})"
    elif kind == "piper":
        model_path = Path(value)
        tts_block = f"""[tts]
provider = "piper"
model_path = "{model_path.as_posix()}" """
        pipeline_toml = tmp_dir / f"variant-{label}.toml"
        pipeline_toml.write_text(
            build_base_pipeline_toml(f"bench-{label}", ws_port, tts_block), encoding="utf-8"
        )
        display_name = default_name or f"Piper ({model_path.stem})"
    elif kind == "kokoro":
        tts_block = f"""[tts]
provider = "kokoro"
model_dir = "{Path(value).as_posix()}"
voice = "{voice}" """
        pipeline_toml = tmp_dir / f"variant-{label}.toml"
        pipeline_toml.write_text(
            build_base_pipeline_toml(f"bench-{label}", ws_port, tts_block), encoding="utf-8"
        )
        display_name = default_name or f"Kokoro ({voice})"
    elif kind in ("openai", "http"):
        tts_block = f"""[tts]
provider = "openai"
endpoint = "{value}"
voice = "{voice}" """
        pipeline_toml = tmp_dir / f"variant-{label}.toml"
        pipeline_toml.write_text(
            build_base_pipeline_toml(f"bench-{label}", ws_port, tts_block), encoding="utf-8"
        )
        display_name = default_name or f"OpenAI-Compat ({value})"
    else:
        raise ValueError(f"Unsupported variant spec {spec!r}. Use pocket:..., piper:..., kokoro:..., openai:..., or a .toml path.")

    worker_toml = tmp_dir / f"variant-{label}.worker.toml"
    worker_toml.write_text(
        f"""id = "{worker_id}"
max_concurrent = 2
debug_port = {dbg_port}
debug_bind = "127.0.0.1"
tags = ["bench", "{tag}"]

[orchestrator]
endpoint = "{orch_url}"
heartbeat_interval_s = 5
register_timeout_s = 10
""",
        encoding="utf-8",
    )
    return display_name, pipeline_toml, worker_toml, tag


def load_corpus_entries(corpus_path: str | None) -> tuple[str, list[dict]]:
    if not corpus_path:
        return "Quick A/B Corpus (8 utterances)", DEFAULT_CORPUS_ENTRIES
    path = Path(corpus_path).resolve()
    data = tomllib.loads(path.read_text(encoding="utf-8"))
    entries = data.get("entries") or []
    if not entries:
        raise ValueError(f"No [[entries]] found in corpus file: {path}")
    return data.get("name") or path.stem, entries


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--a", required=True, help="Variant A spec: pocket:<lang|yaml|url>, piper:<onnx>, kokoro:<dir>, openai:<url>, or <path.toml>")
    parser.add_argument("--b", required=True, help="Variant B spec: pocket:<lang|yaml|url>, piper:<onnx>, kokoro:<dir>, openai:<url>, or <path.toml>")
    parser.add_argument("--name-a", default="", help="Display name for Variant A")
    parser.add_argument("--name-b", default="", help="Display name for Variant B")
    parser.add_argument("--voice-a", default="alba", help="Voice name for Variant A (default: alba)")
    parser.add_argument("--voice-b", default="alba", help="Voice name for Variant B (default: alba)")
    parser.add_argument("--corpus", default=None, help="Path to corpus TOML file (defaults to built-in 8-utterance suite)")
    parser.add_argument("--judges", default="whisper,parakeet", help="Comma-separated ASR judges (whisper,parakeet,moonshine or none)")
    parser.add_argument("--reps", type=int, default=1, help="Repetitions per utterance (default: 1)")
    parser.add_argument("--orchestrator-url", default="http://127.0.0.1:9090", help="Orchestrator URL (starts one if unreachable)")
    parser.add_argument("--ui", action="store_true", help="Also ensure Admin UI (:8000 / :5173) is running and wait on Ctrl+C")
    args = parser.parse_args()

    env = local_env()
    vp_bin = find_voice_pipes_bin()
    corpus_name, entries = load_corpus_entries(args.corpus)
    orch_url = args.orchestrator_url.rstrip("/")

    procs: list[subprocess.Popen] = []
    try:
        with tempfile.TemporaryDirectory(prefix="vp-bench-ab-") as tmp:
            tmp_dir = Path(tmp)

            # 1. Start orchestrator if not already running.
            if not is_url_reachable(f"{orch_url}/api/v1/workers"):
                orch_cmd = [str(vp_bin), "orchestrate"]
                if args.judges.lower() != "none":
                    for j in [x.strip().lower() for x in args.judges.split(",") if x.strip()]:
                        cfg = JUDGE_CONFIGS.get(j)
                        if cfg and cfg.is_file():
                            orch_cmd.extend(["--tts-scorer-config", str(cfg)])
                        else:
                            print(f"  [warn] Unknown or missing judge config for {j!r}, skipping.")
                print(f"[1/4] Starting orchestrator at {orch_url} ...")
                procs.append(subprocess.Popen(orch_cmd, cwd=str(VP_DIR), env=env))
                wait_for_url(f"{orch_url}/api/v1/workers", "orchestrator", timeout_s=60.0)
            else:
                print(f"[1/4] Reusing running orchestrator at {orch_url}")

            # 2. Prepare & start both workers.
            print("[2/4] Preparing & starting Variant A and Variant B workers ...")
            name_a, toml_a, wtoml_a, tag_a = prepare_variant(args.a, "A", args.name_a, args.voice_a, tmp_dir, orch_url, procs, env)
            name_b, toml_b, wtoml_b, tag_b = prepare_variant(args.b, "B", args.name_b, args.voice_b, tmp_dir, orch_url, procs, env)

            procs.append(subprocess.Popen([str(vp_bin), "--config", str(toml_a), "serve", "--worker-config", str(wtoml_a)], cwd=str(VP_DIR), env=env))
            procs.append(subprocess.Popen([str(vp_bin), "--config", str(toml_b), "serve", "--worker-config", str(wtoml_b)], cwd=str(VP_DIR), env=env))

            deadline = time.monotonic() + 90.0
            while time.monotonic() < deadline:
                workers = http_json("GET", f"{orch_url}/api/v1/workers").get("data") or []
                active_tags = {t for w in workers if w.get("status") == "active" for t in (w.get("tags") or [])}
                if tag_a in active_tags and tag_b in active_tags:
                    break
                time.sleep(1.0)
            else:
                raise TimeoutError("Timed out waiting for Variant A & B workers to register.")

            # 3. Create suite + experiment and run.
            print(f"[3/4] Running '{corpus_name}' ({len(entries)} utterances x {args.reps} reps) ...")
            suite_res = http_json(
                "POST",
                f"{orch_url}/api/v1/benchmark/suites",
                {
                    "name": corpus_name,
                    "description": "Created by scripts/bench_ab.py",
                    "scenarios": [
                        {
                            "id": "tts-corpus",
                            "name": corpus_name,
                            "input": {"type": "tts_only_corpus", "entries": entries},
                        }
                    ],
                },
            )
            suite_id = suite_res["data"]["id"]

            exp_res = http_json(
                "POST",
                f"{orch_url}/api/v1/benchmark/experiments",
                {
                    "name": f"{name_a} vs {name_b}",
                    "description": f"Quick A/B: {args.a} vs {args.b}",
                    "test_suite_id": suite_id,
                    "repetitions": args.reps,
                    "variants": [
                        {"id": "variant-a", "name": name_a, "config_path": str(toml_a), "tags": [tag_a]},
                        {"id": "variant-b", "name": name_b, "config_path": str(toml_b), "tags": [tag_b]},
                    ],
                },
            )
            exp_id = exp_res["data"]["id"]
            http_json("POST", f"{orch_url}/api/v1/benchmark/experiments/{exp_id}/run", {})

            while True:
                status = http_json("GET", f"{orch_url}/api/v1/benchmark/experiments/{exp_id}")["data"]["status"]
                if status in ("complete", "failed"):
                    break
                time.sleep(2.0)

            # 4. Print summary.
            results = http_json("GET", f"{orch_url}/api/v1/benchmark/experiments/{exp_id}/results")["data"]
            print("\n[4/4] Results:")
            print(f"{'Variant':<34} {'TTFB ms':>8} {'Audible':>8} {'RTF':>7} {'Avg WER':>9} {'Fail%':>6}")
            print("-" * 78)
            for vr in results.get("variant_results", []):
                s = vr["summary"]
                ttfb = f"{s['p50_tts_ttfb_ms']:.0f}" if s.get("p50_tts_ttfb_ms") is not None else "—"
                aud = f"{s['p50_tts_audible_ttfb_ms']:.0f}" if s.get("p50_tts_audible_ttfb_ms") is not None else "—"
                rtf = f"{s['avg_tts_rtf']:.3f}" if s.get("avg_tts_rtf") is not None else "—"
                wer = f"{s['avg_wer']*100:.1f}%" if s.get("avg_wer") is not None else "—"
                fail = f"{(s.get('tts_failure_rate') or 0)*100:.0f}%"
                print(f"{vr['variant_name']:<34} {ttfb:>8} {aud:>8} {rtf:>7} {wer:>9} {fail:>6}")

            print(f"\nAdmin UI: http://127.0.0.1:5173/benchmarks/{exp_id}")
            print(f"JSON API: {orch_url}/api/v1/benchmark/experiments/{exp_id}/results")

            if args.ui:
                print("\nStarting Admin UI (Ctrl+C to stop) ...")
                backend_dir = REPO_ROOT / "voice-pipes-admin" / "backend"
                frontend_dir = REPO_ROOT / "voice-pipes-admin" / "frontend"
                ui_env = env.copy()
                ui_env["ORCHESTRATOR_URL"] = orch_url
                ui_env["ADMIN_UI_AUTH_REQUIRED"] = "false"
                py_exe = backend_dir / ".venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
                py_cmd = str(py_exe) if py_exe.is_file() else sys.executable
                if not is_url_reachable("http://127.0.0.1:8000/api/v1/health"):
                    procs.append(subprocess.Popen([py_cmd, "-m", "uvicorn", "app.main:app", "--host", "127.0.0.1", "--port", "8000"], cwd=str(backend_dir), env=ui_env))
                if not is_url_reachable("http://127.0.0.1:5173"):
                    npm = shutil.which("npm") or "npm"
                    procs.append(subprocess.Popen([npm, "run", "dev", "--", "--host", "127.0.0.1", "--port", "5173"], cwd=str(frontend_dir), env=env))
                print(f"Open: http://127.0.0.1:5173/benchmarks/{exp_id}")
                while True:
                    time.sleep(1.0)
    except KeyboardInterrupt:
        print("\nStopping ...")
    finally:
        for p in procs:
            if p.poll() is None:
                p.terminate()


if __name__ == "__main__":
    main()
