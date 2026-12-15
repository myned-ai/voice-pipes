#!/usr/bin/env python3
"""Run the change check when a coding agent is about to say it is done.

Wired as a Claude Code `Stop` hook (AGENTS.md section 6 shows the settings).
It checks the uncommitted change in the working tree and turns the check's
answer into what the hook protocol understands:

  change-check says        this script does
  0  pass                  exit 0: the agent stops
  1  fix                   exit 2: the agent is sent the findings and goes on
  2  ask a human           exit 2: the agent is told to stop and put the
                           questions to the person, not to settle them itself
  3  the tool failed       exit 0, with a line on stderr: a broken check
                           never holds a session open

It holds a session back only when this checkout enforces
(`change-check.py --set-mode enforce`). In report mode and when off it lets
the agent stop: the check passes `--mode` nothing and exits 0 by itself.

It holds a session back once. When the agent stops again the hook input
carries `stop_hook_active`, and the script lets it go, so a finding the agent
cannot clear ends with the person, not in a loop.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

KIT = Path(__file__).resolve().parents[1]  # scripts/codehealth
TIMEOUT_SECONDS = 120

FIX = (
    "The change check found things to fix before this work is done. "
    "Fix them, or say plainly which you are leaving and why, and write the "
    "reason for each change in target/code-health/change-notes.toml "
    "(AGENTS.md section 6).\n"
)
ASK = (
    "The change check found questions only a person can answer. Do not settle "
    "them yourself and do not edit the rules to make them pass. First write "
    "why each flagged change was needed in target/code-health/change-notes.toml "
    "(AGENTS.md section 6) wherever the check says `why: not stated`. Then end "
    "your turn by putting each question to the person, with the file and your "
    "reason.\n"
)


def stop_hook_active() -> bool:
    """Whether this stop follows one this hook already held back."""
    try:
        return bool(json.load(sys.stdin).get("stop_hook_active"))
    except (ValueError, AttributeError):
        return False


def main() -> int:
    if stop_hook_active():
        return 0
    try:
        check = subprocess.run(
            [sys.executable, str(KIT / "change-check.py")],  # it checks the repository this hook is run in
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=TIMEOUT_SECONDS,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        print(f"change check did not run: {error}", file=sys.stderr)
        return 0
    if check.returncode == 0:
        return 0
    # A crashed interpreter also exits 1; only a real report starts with its summary line.
    if check.returncode not in (1, 2) or not check.stdout.startswith("Change ("):
        print(f"change check failed:\n{check.stderr or check.stdout}", file=sys.stderr)
        return 0
    sys.stderr.write(FIX if check.returncode == 1 else ASK)
    sys.stderr.write(check.stdout)
    return 2


if __name__ == "__main__":
    sys.exit(main())
