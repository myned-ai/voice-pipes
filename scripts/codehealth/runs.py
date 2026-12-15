"""What the tools launched: agents and probes, and how each ended.

The change check itself runs nothing. A person can ask it to launch a
reviewer agent, a follow-up scenario or a probe; each such launch is one
entry in `target/code-health/runs.json`, which the viewer shows, so that a
run that failed, timed out or never started is as visible as one that
finished.
"""

from __future__ import annotations

import glob
import json
import os
import shutil
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from .repo import ToolError, git

SCHEMA_VERSION = 1
OUT_DIR = Path("target") / "code-health"
RUNS_FILE = OUT_DIR / "runs.json"
KEPT = 200  # entries kept in the log
EXCERPT = 6000  # characters of a run's output kept in the log itself

DONE, FAILED, TIMED_OUT, NOT_INSTALLED = "done", "failed", "timed_out", "not_installed"


def _kill_tree(process: subprocess.Popen) -> None:
    """Stop the process and everything it started: an agent CLI is a shim
    around other processes, and killing the shim alone leaves them running."""
    try:
        if os.name == "nt":
            subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"],
                           capture_output=True, timeout=30, check=False)
        else:
            import signal

            os.killpg(process.pid, signal.SIGKILL)
    except (OSError, subprocess.SubprocessError):
        pass
    try:
        process.kill()
    except OSError:
        pass


def locate(command: str, find: list[str] | None = None) -> str | None:
    """Where a command is: on PATH, or failing that the newest file matching
    one of the `find` globs. An editor extension ships its agent's program in
    a folder named after its version, which no fixed path survives; `~` is
    the home directory."""
    found = shutil.which(command)
    if found:
        return found
    matches = [m for pattern in find or [] for m in glob.glob(os.path.expanduser(pattern)) if os.path.isfile(m)]
    return max(matches, key=os.path.getmtime) if matches else None


def launch(argv: list[str], cwd: Path, timeout: int, stdin_text: str | None = None,
           env: dict[str, str] | None = None, find: list[str] | None = None) -> dict:
    """Run `argv` (never a shell line) and say how it ended.

    Returns `status` (done, failed, timed_out or not_installed), `exit_code`,
    `stdout`, `stderr` and `seconds`. It raises nothing for a command that
    fails: a failed run is a result to record, not an error of this tool.
    `find` is where to look for the command when it is not on PATH.
    """
    started = time.monotonic()
    program = locate(argv[0], find) if argv else None
    if program is None:
        return {"status": NOT_INSTALLED, "exit_code": None, "stdout": "",
                "stderr": f"{argv[0] if argv else '(no command)'} is not on PATH"
                + (" and nothing matches its `find` patterns" if find else ""), "seconds": 0.0}
    options: dict = {"start_new_session": True} if os.name != "nt" else {}
    try:
        process = subprocess.Popen(
            [program, *argv[1:]], cwd=cwd, env={**os.environ, **(env or {})},
            stdin=subprocess.PIPE if stdin_text is not None else subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, **options,
        )
    except OSError as e:
        return {"status": FAILED, "exit_code": None, "stdout": "", "stderr": str(e), "seconds": 0.0}
    try:
        out, err = process.communicate(stdin_text.encode("utf-8") if stdin_text is not None else None, timeout=timeout)
        status = DONE if process.returncode == 0 else FAILED
    except subprocess.TimeoutExpired:
        _kill_tree(process)
        try:
            out, err = process.communicate(timeout=30)
        except subprocess.TimeoutExpired:
            out, err = b"", b""
        status = TIMED_OUT
    return {
        "status": status,
        "exit_code": process.returncode if status != TIMED_OUT else None,
        "stdout": (out or b"").decode("utf-8", errors="replace"),
        "stderr": (err or b"").decode("utf-8", errors="replace"),
        "seconds": round(time.monotonic() - started, 1),
    }


def new_entry(kind: str, name: str, root: Path) -> dict:
    """The start of a log entry; the caller fills in how the run ended."""
    stamp = time.strftime("%Y%m%d-%H%M%S")
    try:
        sha = git("rev-parse", "HEAD", cwd=root).strip()
        dirty = bool(git("status", "--porcelain", cwd=root).strip())
    except ToolError:
        sha, dirty = None, False
    return {
        "id": f"{stamp}-{kind}-{name}-{os.getpid()}-{time.monotonic_ns() % 100000}",
        "type": kind,  # review, followup or probe
        "name": name,
        "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "head": sha,
        "uncommitted_work": dirty,
        "status": None,
        "seconds": None,
    }


def save_output(root: Path, entry: dict, text: str) -> None:
    """Keep a run's whole output beside the log, and its start in the log."""
    folder = root / OUT_DIR / "runs"
    folder.mkdir(parents=True, exist_ok=True)
    target = folder / f"{entry['id']}.txt"
    target.write_text(text, encoding="utf-8")
    entry["output_file"] = target.relative_to(root).as_posix()
    entry["output"] = text[:EXCERPT]
    entry["output_cut"] = len(text) > EXCERPT


def read_log(root: Path) -> dict:
    file = root / RUNS_FILE
    if file.is_file():
        try:
            doc = json.loads(file.read_text(encoding="utf-8"))
            if isinstance(doc, dict) and isinstance(doc.get("runs"), list):
                return doc
        except (OSError, json.JSONDecodeError):
            pass  # an unreadable log starts again; the runs' outputs are still on disk
    return {"schema_version": SCHEMA_VERSION, "kind": "runs", "repo_root": root.as_posix(), "runs": []}


def record(root: Path, entry: dict) -> None:
    """Add one finished run to the log, newest first. Two launches that end
    at the same moment can lose one entry; each run's output file is still kept."""
    doc = read_log(root)
    doc["repo_root"] = root.as_posix()
    doc["runs"] = [entry, *doc["runs"]][:KEPT]
    file = root / RUNS_FILE
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(json.dumps(doc, indent=1), encoding="utf-8")


@contextmanager
def worktree(root: Path, rev: str):
    """A throwaway checkout of `rev`, removed afterwards whatever happened in it."""
    folder = Path(tempfile.mkdtemp(prefix="code-health-"))
    target = folder / "checkout"
    try:
        git("worktree", "add", "--detach", str(target), rev, cwd=root)
        yield target
    finally:
        git("worktree", "remove", "--force", str(target), cwd=root, check=False)
        git("worktree", "prune", cwd=root, check=False)
        shutil.rmtree(folder, ignore_errors=True)
