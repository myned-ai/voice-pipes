#!/usr/bin/env python3
"""Tell a coding agent what the history says about a file it is about to edit.

Wired as a Claude Code `PreToolUse` hook on `Edit|Write` (AGENTS.md section 6
shows the settings). It never blocks an edit. For a Rust file the agent has
not edited yet in this session, and only when there is something worth
knowing (the file was fixed before, is a protected component, carries known
debt or enforces an invariant), it adds a few lines to the agent's context:

    py -3 scripts/codehealth/code-health.py --file <path> --if-notable

Once per file and session, so the same lines are not repeated on every edit.
Any failure here is silent: a broken hint never holds an edit back.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

KIT = Path(__file__).resolve().parents[1]  # scripts/codehealth
TIMEOUT_SECONDS = 30


def repository() -> Path:
    """The repository the agent is working in: the one this hook is run in."""
    done = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True,
                          encoding="utf-8", errors="replace", timeout=TIMEOUT_SECONDS, check=True)
    return Path(done.stdout.strip())


def main() -> int:
    try:
        event = json.load(sys.stdin)
        path = Path(event["tool_input"]["file_path"])
        session = re.sub(r"[^A-Za-z0-9_-]", "", str(event.get("session_id", ""))) or "session"
        root = repository()
        rel = (path if path.is_absolute() else root / path).resolve().relative_to(root.resolve()).as_posix()
    except (ValueError, KeyError, TypeError, AttributeError, OSError, subprocess.SubprocessError):
        return 0  # not an edit of a file in this repository
    if not rel.endswith(".rs"):
        return 0
    seen_dir = root / "target" / "code-health" / "seen"
    seen_file = seen_dir / f"{session}.txt"
    try:
        seen = set(seen_file.read_text(encoding="utf-8").split("\n")) if seen_file.is_file() else set()
        if rel in seen:
            return 0
        seen_dir.mkdir(parents=True, exist_ok=True)
        with seen_file.open("a", encoding="utf-8") as f:
            f.write(rel + "\n")
        brief = subprocess.run(
            [sys.executable, str(KIT / "code-health.py"), "--file", rel, "--if-notable"],
            cwd=root, capture_output=True, text=True, encoding="utf-8", errors="replace",
            timeout=TIMEOUT_SECONDS, check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return 0
    text = brief.stdout.strip()
    if brief.returncode != 0 or not text:
        return 0
    print(json.dumps({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "additionalContext": "What this repository's history says about the file you are about to edit:\n" + text,
    }}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
