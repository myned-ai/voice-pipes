"""The change check: what a change touches, and whether it needs a human.

It reads a diff and the two versions of each changed file. It runs no code
from the change. Exit codes: 0 pass, 1 fixable, 2 ask a human, 3 tool error.

Three flags launch something, and only when a person passes them: `--review`
(a second agent reads the change), `--followup` (an agent attempts a scripted
next change in a throwaway checkout) and `--probe` (a configured command is
run before and after the change). Each is recorded in
`target/code-health/runs.json` and none changes the exit code.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tomllib
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from pathlib import Path

from . import SCHEMA_VERSION
from .repo import (
    ROOT,
    TIMEOUT,
    Config,
    Crate,
    ToolError,
    crate_of,
    git,
    glob_regex,
    history,
    kind_of,
    MODES,
    default_root,
    find_config,
    load_config,
    mode_of,
    set_mode,
    load_crates,
    matches,
    repo_root,
    size_norms,
)
from .ledger import example_for, exemplars, invariants
from .source import Function, mask, measure

FIX, ASK, NOTE = "fix", "ask_human", "note"  # a note is shown and blocks nothing

# What git calls the tree with nothing in it: the old side of a first commit.
EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"

RULES = {
    "SCOPE-001": "Change larger than this repository's norm",
    "SCOPE-002": "Formatting-only edit beside real changes",
    "SCOPE-003": "File moved, or public item removed or renamed",
    "SCOPE-004": "Production change with no test change",
    "SCOPE-005": "More than one purpose",
    "TEST-EDIT-001": "Existing test weakened or removed",
    "TEST-NEW-001": "New test with a weak or missing assertion",
    "SUPPRESS-001": "New lint suppression or ignored test",
    "DEP-001": "New dependency",
    "RULE-EDIT-001": "Rule file edited",
    "ARCH-001": "New shared mutable state",
    "ARCH-002": "New task whose handle is dropped",
    "ARCH-003": "New lock or root cancellation token",
    "ARCH-004": "New unbounded queue",
    "ARCH-005": "New error that is only a string",
    "PROTECT-001": "Protected component changed",
    "REFACTOR-001": "Existing code reworked",
    "ADR-001": "Architectural change with no decision record",
    "DESIGN-001": "Design change: the decisions the author is least sure of",
    "TEST-LOCK-001": "Test edited after it was locked",
    "INV-001": "What enforces an invariant was removed",
}

# What a change adds to the architecture: one pattern per question a reviewer asks.
ARCH_PATTERNS = {
    "queues": re.compile(r"\b(?:mpsc|broadcast|watch|oneshot|flume|crossbeam_channel)::(?:sync_)?(?:channel|bounded|unbounded\w*)\b"
                         r"|\bunbounded_channel\b"),
    "tasks": re.compile(r"\b(?:tokio::|task::|thread::)?spawn(?:_blocking|_local)?\s*\("),
    "dropped_tasks": re.compile(r"^\s*(?:let\s+_\s*=\s*)?(?:tokio::)?(?:task::)?spawn\s*\("),
    "locks": re.compile(r"\b(?:Mutex|RwLock)::new\s*\("),
    "shared_state": re.compile(r"\bArc<\s*(?:\w+::)*(?:Mutex|RwLock)<"),
    "root_tokens": re.compile(r"\bCancellationToken::new\s*\("),
    "unbounded_queues": re.compile(r"\bunbounded_channel\b|::unbounded\s*\("),
    "string_errors": re.compile(r"\bErr\(\s*\"|\bResult<[^;{}]*,\s*(?:String|&(?:'static\s+)?str)\s*>"),
}
ARCH_LABELS = {
    "queues": "queue", "tasks": "task", "locks": "lock", "shared_state": "shared mutable state",
    "root_tokens": "root cancellation token",
}
# Rules that report without blocking unless the configuration's `report_only`
# says otherwise: a rule earns the right to stop someone by being measured first.
ON_TRIAL = ["ARCH-001", "ARCH-002", "ARCH-003", "ARCH-005", "ADR-001", "DESIGN-001", "TEST-LOCK-001", "INV-001"]
REFACTORING = {0: "new code only", 1: "small local modification", 2: "moderate redesign", 3: "architectural redesign"}


def architecture_added(f: FileChange) -> dict[str, list[int]]:
    """The lines where `f` adds each kind of concurrency structure, net of
    what it removes: moving a queue is not adding one."""
    out: dict[str, list[int]] = {}
    for kind, pattern in ARCH_PATTERNS.items():
        # A string literal is where `Err("..")` shows, so that one reads the raw line.
        show = (lambda line: line) if kind == "string_errors" else mask
        added = [n for n, line in f.added if not _is_comment(line) and pattern.search(show(line))]
        removed = sum(1 for _, line in f.removed if not _is_comment(line) and pattern.search(show(line)))
        if len(added) > removed:
            out[kind] = added[: len(added) - removed]
    return out


def refactoring_score(prod: list[FileChange], breaks_public: bool, config: Config) -> tuple[int, dict]:
    """How much existing production code a change reworks, from 0 (it only
    adds) to 3 (it redesigns). Counted from removed lines: a line replaced or
    deleted is existing code somebody already reviewed."""
    limits = {"small_lines": 40, "small_files": 3, "large_lines": 300, "large_files": 10,
              **config.change.get("refactoring", {})}
    reworked = [f for f in prod if f.removed and f.status != "A"]
    lines = sum(len(f.removed) for f in reworked)
    measured = {"reworked_lines": lines, "reworked_files": len(reworked)}
    if not reworked:
        return 0, measured
    if lines > limits["large_lines"] or len(reworked) > limits["large_files"] or (breaks_public and lines > limits["small_lines"]):
        return 3, measured
    if lines > limits["small_lines"] or len(reworked) > limits["small_files"]:
        return 2, measured
    return 1, measured

_ASSERT = re.compile(
    r"\b(?:debug_)?assert(?:_\w+)?!|\bprop_assert\w*!|\bpanic!|\bunreachable!"
    r"|\b(?:assert|check|verify|expect)_\w+\s*\(|\.unwrap_err\s*\("
)
# An assertion that only says "it did not fail" or "something came back".
# `is_none`, `is_err` and a plain `is_empty` are specific claims and are not weak.
_WEAK = re.compile(
    r"\bassert!\s*\(\s*(?:[\w.:&()\[\]]*?\.(?:is_ok|is_some)\(\)|!\s*[\w.:&()\[\]]*?\.is_empty\(\))\s*[,)]"
)
_ANY_ASSERT_MACRO = re.compile(r"\b(?:debug_)?assert(?:_\w+)?!|\bprop_assert\w*!")
_SUPPRESS = re.compile(r"#!?\[\s*(?:allow|expect)\s*\(|#\[\s*ignore\b|#\[\s*cfg_attr\([^\]]*\b(?:allow|ignore)\b")
_PUB_ITEM = re.compile(
    r"^\s*pub\s+(?:(?:const|async|unsafe)\s+)*(fn|struct|enum|trait|type|const|static|mod)\s+(\w+)"
)
_MANUAL_EQ = re.compile(r"^\s*impl\b[^{;]*\b(PartialEq|PartialOrd)\b[^{;]*\bfor\b")
_FN_DEF = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:const|async|unsafe)\s+)*fn\s")
_CONST_LIST = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?(?:const|static)\s+\w+\s*:\s*&\[")
_LINT = re.compile(r"[A-Za-z_][\w:]*")
_DEP_SECTIONS = ("dependencies", "dev-dependencies", "build-dependencies")


@dataclass
class FileChange:
    path: str
    status: str  # A, M, D or R
    old_path: str | None = None
    added: list[tuple[int, str]] = field(default_factory=list)  # (new line number, text)
    removed: list[tuple[int, str]] = field(default_factory=list)  # (old line number, text)


@dataclass
class Change:
    """One change: a diff, and how to read both sides of it."""

    root: Path
    mode: str
    base: str  # revision of the old side
    head: str | None  # revision of the new side; None reads the index or the working tree
    files: list[FileChange]
    commits: list[dict]

    _cache: dict[str, str | None] = field(default_factory=dict, repr=False)

    def _spec(self, f: FileChange, side: str) -> str | None:
        if side == "old":
            return None if f.status == "A" else f"{self.base}:{f.old_path or f.path}"
        if f.status == "D":
            return None
        if self.head is not None:
            return f"{self.head}:{f.path}"
        return f":{f.path}" if self.mode == "staged" else None

    def preload(self) -> None:
        """Read both sides of every changed file in one `git` call."""
        specs = {s for f in self.files for s in (self._spec(f, "old"), self._spec(f, "new")) if s}
        self._cache.update(show_many(self.root, sorted(specs)))

    def _read(self, spec: str) -> str | None:
        if spec not in self._cache:
            self._cache.update(show_many(self.root, [spec]))
        return self._cache.get(spec)

    def old(self, f: FileChange) -> str | None:
        spec = self._spec(f, "old")
        return self._read(spec) if spec else None

    def new(self, f: FileChange) -> str | None:
        if f.status == "D":
            return None
        spec = self._spec(f, "new")
        if spec:
            return self._read(spec)
        try:
            return (self.root / f.path).read_text(encoding="utf-8", errors="replace")
        except OSError:
            return None


def show_many(root: Path, specs: list[str]) -> dict[str, str | None]:
    """The content of each `rev:path`, or `None` where it does not exist."""
    if not specs:
        return {}
    try:
        done = subprocess.run(
            ["git", "cat-file", "--batch"],
            cwd=root,
            input="".join(s + "\n" for s in specs).encode("utf-8"),
            capture_output=True,
            timeout=TIMEOUT,
        )
    except (OSError, subprocess.TimeoutExpired) as e:
        raise ToolError(f"git cat-file failed: {e}") from e
    out: dict[str, str | None] = {}
    data, at = done.stdout, 0
    for spec in specs:
        end = data.find(b"\n", at)
        if end < 0:
            out[spec] = None
            continue
        header = data[at:end].split()
        at = end + 1
        if len(header) == 3 and header[2].isdigit() and header[1] == b"blob":
            size = int(header[2])
            out[spec] = data[at : at + size].decode("utf-8", errors="replace")
            at += size + 1  # the newline after the content
        else:
            out[spec] = None  # `missing`, or not a file
            if len(header) == 3 and header[2].isdigit():
                at += int(header[2]) + 1
    return out


_HUNK = re.compile(r"^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@")


def parse_diff(text: str) -> list[FileChange]:
    """The files of a `git diff -M -U0` and the lines each adds and removes."""
    files: list[FileChange] = []
    current: FileChange | None = None
    old_no = new_no = 0
    in_hunk = False
    for line in text.split("\n"):
        if line.startswith("diff --git "):
            current = FileChange(path="", status="M")
            files.append(current)
            in_hunk = False
        elif current is None:
            continue
        elif not in_hunk and line.startswith("rename from "):
            current.old_path, current.status = line[12:], "R"
        elif not in_hunk and line.startswith("rename to "):
            current.path = line[10:]
        elif not in_hunk and line.startswith("new file mode"):
            current.status = "A"
        elif not in_hunk and line.startswith("deleted file mode"):
            current.status = "D"
        elif not in_hunk and line.startswith("--- "):
            if line != "--- /dev/null" and not current.path:
                current.path = line[6:].rstrip("\t")  # after `--- a/`
        elif not in_hunk and line.startswith("+++ "):
            if line != "+++ /dev/null":
                current.path = line[6:].rstrip("\t")  # after `+++ b/`
        elif (m := _HUNK.match(line)) is not None:
            old_no, new_no, in_hunk = int(m.group(1)), int(m.group(2)), True
        elif in_hunk and line.startswith("+"):
            current.added.append((new_no, line[1:]))
            new_no += 1
        elif in_hunk and line.startswith("-"):
            current.removed.append((old_no, line[1:]))
            old_no += 1
    return [f for f in files if f.path]


def _name_status(root: Path, args: list[str]) -> dict[str, FileChange]:
    """Every changed path, including binary files and pure renames the patch text omits."""
    out: dict[str, FileChange] = {}
    cols = git("diff", "-M", "--name-status", "-z", *args, cwd=root).split("\0")
    i = 0
    while i < len(cols) and cols[i]:
        status = cols[i][0]
        if status == "R":
            out[cols[i + 2]] = FileChange(path=cols[i + 2], status="R", old_path=cols[i + 1])
            i += 3
        else:
            out[cols[i + 1]] = FileChange(path=cols[i + 1], status=status if status in "AMD" else "M")
            i += 2
    return out


def read_change(root: Path, staged: bool, base: str | None, commit: str | None) -> Change:
    if commit:
        sha = git("rev-parse", commit, cwd=root).strip()
        parents = git("rev-list", "--parents", "-n", "1", sha, cwd=root).split()[1:]
        old = parents[0] if parents else EMPTY_TREE
        mode, args, head, log_range = "commit", [old, sha], sha, None
        commits = [{"sha": sha, "subject": git("log", "-1", "--format=%s", sha, cwd=root).strip()}]
    elif base:
        old = git("merge-base", base, "HEAD", cwd=root).strip()
        head = git("rev-parse", "HEAD", cwd=root).strip()
        mode, args, log_range = "branch", [old, head], f"{old}..{head}"
        commits = [{"sha": c.sha, "subject": c.subject, "files": sorted(c.files)}
                   for c in history(root=root, rev=log_range)]
    else:
        old, head = "HEAD", None
        mode, args = ("staged", ["--cached"]) if staged else ("worktree", ["HEAD"])
        commits = []
    files = _name_status(root, args)
    for f in parse_diff(git("diff", "-M", "-U0", "--no-color", *args, cwd=root)):
        if f.path in files:
            files[f.path].added, files[f.path].removed = f.added, f.removed
    if mode == "worktree":
        # `git diff` does not show files git has never been told about.
        for path in git("ls-files", "--others", "--exclude-standard", cwd=root).split("\n"):
            if not path or path in files:
                continue
            try:
                text = (root / path).read_text(encoding="utf-8")
            except (OSError, UnicodeDecodeError):
                text = ""
            lines = text.split("\n")[:-1] if text.endswith("\n") else text.split("\n")
            files[path] = FileChange(path=path, status="A",
                                     added=[(n + 1, line) for n, line in enumerate(lines)] if text else [])
    change = Change(root=root, mode=mode, base=old, head=head, files=list(files.values()), commits=commits)
    change.preload()
    return change


# ── Rules ───────────────────────────────────────────────────


# ── The stated reasons ──────────────────────────────────────

NOTES_FILE = "target/code-health/change-notes.toml"
# In a commit message: `Why <path or glob> [RULE-ID]: <reason>`.
WHY_LINE = re.compile(r"^Why (\S+?)(?: ([A-Z]+(?:-[A-Z0-9]+)+))?: (.+)$", re.M)


@dataclass
class Note:
    """Why the author made one part of the change, in their words."""

    path: str  # a file, a directory, a glob, or `*` for the whole change
    rule: str | None  # the finding it answers, or None for any
    why: str
    source: str  # `notes file` or a commit's short sha

    def covers(self, file: str | None, rule: str | None = None) -> bool:
        if self.rule and rule and self.rule != rule:
            return False
        if self.path == "*":
            return True
        if file is None:
            return False
        return file == self.path or file.startswith(self.path.rstrip("/") + "/") or bool(glob_regex(self.path).match(file))


def read_notes(change: Change, file: Path | None = None) -> tuple[str | None, list[Note]]:
    """The task and the reasons the author wrote down: from the notes file
    while the work is uncommitted, and from `Why <path>: <reason>` lines in
    the messages of the commits under review."""
    task, notes = None, []
    if file is None and change.mode in ("worktree", "staged"):
        file = change.root / NOTES_FILE
        if not file.is_file():
            file = None
    if file is not None:
        try:
            doc = tomllib.loads(file.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as e:
            raise ToolError(f"cannot read the change notes in {file}: {e}") from e
        task = str(doc["task"]).strip() if doc.get("task") else None
        for n in doc.get("note", []):
            if not isinstance(n, dict) or not str(n.get("why", "")).strip():
                raise ToolError(f"{file}: every [[note]] needs a `why`")
            notes.append(Note(path=str(n.get("path", "*")).replace("\\", "/"), rule=n.get("rule"),
                              why=str(n["why"]).strip(), source="notes file"))
    shas = [c["sha"] for c in change.commits]
    if shas:
        log = git("log", "--no-walk", "--format=%H%x00%b%x01", *shas, cwd=change.root)
        for entry in log.split("\x01"):
            sha, _, body = entry.strip().partition("\x00")
            for path, rule, why in WHY_LINE.findall(body):
                notes.append(Note(path=path, rule=rule or None, why=why.strip(), source=sha[:8]))
    return task, notes


UNSURE_LINE = re.compile(r"^Unsure: (.+)$", re.M)
ALTERNATIVE_LINE = re.compile(r"^Alternative: (.+)$", re.M)


def read_design(change: Change, file: Path | None = None) -> dict:
    """What the author wrote about the design: the decisions they are least
    sure of, and what else they considered. From `[design]` in the notes file
    while the work is uncommitted, and from `Unsure: ...` and
    `Alternative: ...` lines in the messages of the commits under review."""
    unsure: list[str] = []
    alternatives: list[str] = []
    if file is None and change.mode in ("worktree", "staged"):
        file = change.root / NOTES_FILE
    if file is not None and file.is_file():
        try:
            design = tomllib.loads(file.read_text(encoding="utf-8")).get("design", {})
        except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as e:
            raise ToolError(f"cannot read the change notes in {file}: {e}") from e
        if not isinstance(design, dict):
            raise ToolError(f"{file}: `design` must be a table with `unsure` and `alternatives` lists")
        for key, into in (("unsure", unsure), ("alternatives", alternatives)):
            if not isinstance(design.get(key, []), list):
                raise ToolError(f"{file}: `design.{key}` must be a list of strings")
            into += [str(x).strip() for x in design.get(key, []) if str(x).strip()]
    shas = [c["sha"] for c in change.commits]
    if shas:
        body = git("log", "--no-walk", "--format=%b", *shas, cwd=change.root)
        unsure += [x.strip() for x in UNSURE_LINE.findall(body)]
        alternatives += [x.strip() for x in ALTERNATIVE_LINE.findall(body)]
    return {"unsure": list(dict.fromkeys(unsure)), "alternatives": list(dict.fromkeys(alternatives))}


# ── Locked tests ────────────────────────────────────────────
# Tests written before the implementation are the specification. Locking
# them records their content; the check then asks a human when the pass that
# implements also edits them. The lock is kept beside the checkout's mode, in
# the git directory: outside the tree an agent edits, and never committed.


def _lock_file(root: Path) -> Path:
    path = Path(git("rev-parse", "--git-path", "codehealth-test-lock.json", cwd=root).strip())
    return path if path.is_absolute() else root / path


def content_hash(text: str | None) -> str | None:
    return None if text is None else hashlib.sha256(text.replace("\r\n", "\n").encode("utf-8")).hexdigest()


def read_lock(root: Path) -> dict[str, str]:
    try:
        doc = json.loads(_lock_file(root).read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return {}
    return {k: v for k, v in doc.items() if isinstance(k, str) and isinstance(v, str)} if isinstance(doc, dict) else {}


def lock_tests(change: Change) -> list[str]:
    """Lock every test file this change adds or edits, as it is now."""
    locked = read_lock(change.root)
    added = []
    for f in change.files:
        if kind_of(f.path) == "test" and f.status != "D" and (digest := content_hash(change.new(f))):
            locked[f.path] = digest
            added.append(f.path)
    file = _lock_file(change.root)
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(json.dumps(locked, indent=1), encoding="utf-8")
    return sorted(added)


def unlock_tests(root: Path) -> int:
    count = len(read_lock(root))
    _lock_file(root).unlink(missing_ok=True)
    return count


def reason_for(notes: list[Note], file: str | None, rule: str) -> str | None:
    """What the notes say about one finding; a note that names the rule wins."""
    own = [n for n in notes if n.covers(file, rule)]
    exact = [n for n in own if n.rule == rule]
    whys = list(dict.fromkeys(n.why for n in (exact or own)))
    return " / ".join(whys) or None


def _squash(text: str) -> str:
    return "".join(text.split())


def _is_comment(line: str) -> bool:
    return line.lstrip().startswith("//")


def _not_readded(removed: list[tuple[int, str]], added: list[tuple[int, str]], pattern: re.Pattern[str]):
    """Removed lines matching `pattern` that the change does not put back unchanged."""
    back = Counter(_squash(t) for _, t in added if pattern.search(t))
    out = []
    for n, text in removed:
        if not pattern.search(text) or _is_comment(text):
            continue
        key = _squash(text)
        if back[key]:
            back[key] -= 1
        else:
            out.append((n, text))
    return out


def _function_at(functions: list[Function], line: int) -> Function | None:
    inside = [f for f in functions if f.line <= line <= f.end_line]
    return max(inside, key=lambda f: f.line, default=None)


def suppression_at(lines: list[str], line: int) -> dict:
    """The attribute that starts on `line` (1-based): its kind, lints and whether it gives a reason."""
    text, depth = "", 0
    for raw in lines[line - 1 : line + 11]:
        text += raw.split("//")[0] + " "
        depth += raw.count("[") - raw.count("]")
        if depth <= 0:
            break
    kind = "ignore" if re.search(r"\bignore\b", text) and not re.search(r"\b(?:allow|expect)\s*\(", text) else (
        "expect" if re.search(r"\bexpect\s*\(", text) else "allow")
    if kind == "ignore":
        return {"kind": kind, "inner": False, "lints": [], "reason": bool(re.search(r"ignore\s*=", text))}
    body = text[re.search(r"\b(?:allow|expect)\s*\(", text).end() :]
    lints = [t for t in _LINT.findall(mask(body.split("reason")[0])) if t not in ("clippy",)]
    return {
        "kind": kind,
        "inner": text.lstrip().startswith("#!"),
        "lints": [t.removeprefix("clippy::") for t in lints],
        "reason": bool(re.search(r"\breason\s*=", body)),
    }


def const_list_lines(text: str) -> set[int]:
    """The lines (1-based) inside top-level `const NAME: &[...] = &[ ... ];` lists."""
    inside, found = False, set()
    for n, line in enumerate(text.split("\n"), 1):
        if not inside and _CONST_LIST.match(line):
            found.add(n)
            inside = "];" not in line
        elif inside:
            found.add(n)
            inside = not line.startswith("];")
    return found


def formatting_only(old: str, new: str, rust: bool = True) -> str | None:
    """`whitespace` or `reordering` (of Rust lines, such as imports) when that is all that differs."""
    if _squash(old) == _squash(new):
        return "whitespace"
    if not rust:
        return None  # moving lines in prose or data changes what it says
    lines = lambda t: sorted(s for s in (line.strip() for line in t.split("\n")) if s)  # noqa: E731
    if lines(old) == lines(new):
        return "reordering"
    return None


def weak_test(fn: Function) -> str | None:
    """Why a test proves little, or `None` when it asserts something."""
    if not _ASSERT.search(fn.body):
        return "has no assertion"
    macros = _ANY_ASSERT_MACRO.findall(fn.body)
    others = len(_ASSERT.findall(fn.body)) - len(macros)
    if others == 0 and macros and len(_WEAK.findall(fn.body)) == len(macros):
        return "only checks is_ok(), is_some() or non-emptiness"
    return None


def dependency_names(manifest: dict) -> dict[str, dict]:
    """Every dependency a manifest names, with its table (or `{}` for a bare version)."""
    found: dict[str, dict] = {}

    def collect(table: dict) -> None:
        for section in _DEP_SECTIONS:
            for name, spec in table.get(section, {}).items():
                found.setdefault(name, spec if isinstance(spec, dict) else {})

    collect(manifest)
    collect(manifest.get("workspace", {}))
    for target in manifest.get("target", {}).values():
        if isinstance(target, dict):
            collect(target)
    return found


def _toml(text: str | None) -> dict:
    if not text:
        return {}
    try:
        return tomllib.loads(text)
    except tomllib.TOMLDecodeError:
        return {}


def check(change: Change, config: Config, crates: list[Crate], scope: list[str], norms: dict | None = None,
          task: str | None = None, notes: list[Note] | None = None, design: dict | None = None,
          locked: dict[str, str] | None = None) -> dict:
    """Apply every rule to `change` and return the report as plain data.

    `notes` are the author's stated reasons. A reason is shown beside the
    finding it answers so the reviewer can judge it; it never clears one.
    `design` is what the author wrote about the design (`read_design`), and
    `locked` the tests locked before the implementation (`read_lock`).
    """
    findings: list[dict] = []
    notes = notes or []
    design = design or {"unsure": [], "alternatives": []}
    examples = exemplars(config, change.root)

    def example(file: str | None, rule: str) -> str | None:
        crate = crate_of(file, crates) if file else None
        return example_for(examples, crate.kind if crate and crate.kind else None, rule)

    def add(rule: str, action: str, file: str | None, line: int | None, message: str,
            remediation: str, measured=None, limit=None) -> None:
        # A rule on trial reports what it sees and blocks nothing, until its
        # hit rate on real changes shows it is worth a person's attention.
        on_trial = rule in config.change.get("report_only", ON_TRIAL) and action != NOTE
        if on_trial:
            message += f" (Report only: this rule is on trial and would otherwise {'ask a human' if action == ASK else 'ask for a fix'}.)"
            action = NOTE
        findings.append({
            "rule_id": rule, "rule": RULES[rule], "action": action, "file": file, "line": line,
            "measured": measured, "limit": limit, "message": message, "remediation": remediation,
            "example": example(file, rule),  # the configured exemplar for this kind of crate, if any
        })

    # Generated code is not written by hand, so no rule about style or tests reads it.
    rust = [f for f in change.files if f.path.endswith(".rs") and not matches(f.path, config.generated)]
    prod = [f for f in rust if kind_of(f.path) == "prod"]
    tests = [f for f in rust if kind_of(f.path) == "test"]

    # Size.
    by_component: dict[str, list[FileChange]] = defaultdict(list)
    for f in change.files:
        c = crate_of(f.path, crates)
        by_component[c.name if c else "(outside the crates)"].append(f)
    prod_crates = sorted({c.name for c in (crate_of(f.path, crates) for f in prod) if c})
    size = {
        "files": len(change.files),
        "prod_files": len(prod),
        "crates": len(prod_crates),
        "prod_lines": sum(len(f.added) + len(f.removed) for f in prod),
        "test_lines": sum(len(f.added) + len(f.removed) for f in tests),
    }
    functionalities = sorted({config.functionality_of(f.path) or "unmapped" for f in prod})
    size["functionalities"] = len(functionalities)
    pct = f"{config.change.get('norm_percentile', 90)}%"

    # SCOPE-001.
    if norms is None:
        n = config.change.get("calibration_commits", 100)
        past = [c for c in history(max_count=n * 3, root=change.root, rev=change.base)
                if any(kind_of(p) == "prod" for p in c.files)][:n]
        norms = size_norms(past, crates, config)
    limits = {
        "prod_files": config.change.get("max_files") or norms["prod_files"]["norm"],
        "crates": config.change.get("max_crates") or norms["crates"]["norm"],
        "prod_lines": config.change.get("max_lines") or norms["prod_lines"]["norm"],
        "functionalities": config.change.get("max_functionalities") or norms["functionalities"]["norm"],
    }
    labels = {"prod_files": "production files", "crates": "crates", "prod_lines": "production lines"}
    for key, limit in limits.items():
        if key in labels and limit is not None and size[key] > limit:
            add("SCOPE-001", ASK, None, None,
                f"The change touches {size[key]} {labels[key]}; {pct} of recent changes touch {limit} or fewer.",
                "Ask whether to split it into smaller changes or to go ahead at this size.",
                measured=size[key], limit=limit)

    # SCOPE-002.
    cosmetic = []
    for f in change.files:
        if f.status != "M" or not (f.added or f.removed):
            continue
        old, new = change.old(f), change.new(f)
        if old is not None and new is not None and (why := formatting_only(old, new, f.path.endswith(".rs"))):
            cosmetic.append((f, why))
    if 0 < len(cosmetic) < len([f for f in change.files if f.added or f.removed]):
        for f, why in cosmetic:
            add("SCOPE-002", FIX, f.path, f.added[0][0] if f.added else None,
                f"Only {why} changed in this file, in a change that also edits real code.",
                "Revert this file; send formatting in a change of its own.")

    # SCOPE-003.
    for f in prod:
        if f.status == "R":
            add("SCOPE-003", ASK, f.path, None, f"File moved from {f.old_path}.",
                "Ask whether the move is part of the task.")
        if f.status != "M":
            continue
        new_text = change.new(f) or ""
        still = {m.group(2) for line in new_text.split("\n") if (m := _PUB_ITEM.match(line))}
        gone, seen = [], set()
        for n, text in f.removed:
            m = _PUB_ITEM.match(text)
            if m and m.group(2) not in still and m.group(2) not in seen:
                seen.add(m.group(2))
                gone.append((n, m.group(1), m.group(2)))
        for n, item, name in gone:
            add("SCOPE-003", ASK, f.path, n, f"Public {item} `{name}` was removed or renamed.",
                "Ask whether the task needs this; callers and documentation follow a public name.")

    # SCOPE-004.
    untested = config.change.get("untested_lines", 40)
    if size["prod_lines"] > untested and size["test_lines"] == 0:
        add("SCOPE-004", FIX, None, None,
            f"{size['prod_lines']} production lines changed and no test line.",
            "Add or extend a test that fails without this change.",
            measured=size["prod_lines"], limit=untested)

    # SCOPE-005.
    outside_scope: set[str] = set()
    if scope:
        for f in prod:
            if (config.functionality_of(f.path) or "unmapped") not in scope:
                outside_scope.add(f.path)
        if outside_scope:
            listed = ", ".join(sorted(outside_scope)[:5]) + (" ..." if len(outside_scope) > 5 else "")
            add("SCOPE-005", ASK, sorted(outside_scope)[0], None,
                f"{len(outside_scope)} production file(s) are outside the declared scope ({', '.join(scope)}): {listed}",
                "Revert the edits the task does not need, or ask to widen the scope.",
                measured=len(outside_scope), limit=0)
    else:
        limit = limits["functionalities"]
        if limit is not None and len(functionalities) > limit:
            add("SCOPE-005", ASK, None, None,
                f"The change spans {len(functionalities)} functionalities: {', '.join(functionalities)}.",
                "Ask whether this is one task; if not, split it by purpose.",
                measured=len(functionalities), limit=limit)

    # TEST-EDIT-001 and TEST-NEW-001.
    sides: dict[str, tuple] = {}
    for f in rust:
        is_test_file = kind_of(f.path) == "test"
        old_text, new_text = change.old(f), change.new(f)
        sides[f.path] = (
            old_text,
            new_text,
            measure(old_text, is_test_file).functions if old_text else [],
            measure(new_text, is_test_file).functions if new_text else [],
        )
    # Where each test lives after the change, to tell a moved test from a removed one.
    tests_after: dict[str, set[str]] = defaultdict(set)
    for path, (_, _, _, new_all) in sides.items():
        for fn in new_all:
            if fn.test_attr:
                tests_after[fn.name].add(path)

    for f in rust:
        is_test_file = kind_of(f.path) == "test"
        old_text, new_text, old_all, new_all = sides[f.path]
        old_fns = [fn for fn in old_all if fn.test_attr]
        new_fns = [fn for fn in new_all if fn.test_attr]
        if f.status == "D":
            # A file whose every test now lives in another changed file was moved, not deleted.
            if old_fns and not all(tests_after[fn.name] for fn in old_fns):
                add("TEST-EDIT-001", ASK, f.path, None, "Test file deleted.",
                    "Ask whether the behaviour it tested is meant to go.")
            elif is_test_file and not old_fns and f.path.rsplit("/", 1)[-1] not in ("mod.rs", "main.rs"):
                add("TEST-EDIT-001", NOTE, f.path, None, "Test support file deleted.",
                    "Nothing to do unless a test still needs it.")
            continue
        if new_text is None:
            continue
        old_names = {fn.name for fn in old_fns}
        new_by_name = {fn.name: fn for fn in new_fns}
        touched = {n for n, _ in f.added}
        for fn in new_fns:
            if fn.name in old_names or not any(fn.line <= n <= fn.end_line for n in touched):
                continue
            if why := weak_test(fn):
                add("TEST-NEW-001", FIX, f.path, fn.line, f"New test `{fn.name}` {why}.",
                    "Assert the value or the effect the test is named for.")
        if not old_fns:
            continue
        fresh_bodies = {_squash(fn.body) for fn in new_fns if fn.name not in old_names}
        for fn in old_fns:
            if fn.name in new_by_name or tests_after[fn.name]:
                continue  # still here, or moved to another file in this change
            if _squash(fn.body) in fresh_bodies:
                continue  # the same test under a new name
            add("TEST-EDIT-001", ASK, f.path, fn.line, f"Test `{fn.name}` was removed.",
                "Ask whether the behaviour it tested is meant to go.")
        # Assertions are matched on masked text, so one named in a string does not count.
        masked_old = mask(old_text).split("\n")
        masked_new = mask(new_text).split("\n")
        removed = [(n, t) for n, t in f.removed
                   if n <= len(masked_old) and _ASSERT.search(masked_old[n - 1]) and not _FN_DEF.match(t)]
        added = [(n, t) for n, t in f.added if n <= len(masked_new) and _ASSERT.search(masked_new[n - 1])]
        changed: dict[str, int] = {}
        for n, _ in _not_readded(removed, added, re.compile("")):
            owner = _function_at(old_all, n)
            if owner is not None and (owner.is_test or is_test_file):
                changed.setdefault(owner.name, n)
        for name, n in changed.items():
            if name in new_by_name:
                add("TEST-EDIT-001", ASK, f.path, n, f"An assertion in `{name}` was changed or removed.",
                    "Ask whether the old expectation or the new behaviour is right.")

    for f in rust:
        for n, text in f.added:
            if _MANUAL_EQ.match(text):
                add("TEST-EDIT-001", ASK, f.path, n,
                    "A hand-written equality or ordering was added; it changes what `assert_eq!` on this type means.",
                    "Derive it, or ask a human to review the comparison.")

    # SUPPRESS-001.
    protected = set(config.change.get("protected_lints", []))
    protected_prod = set(config.change.get("protected_in_production", []))
    for f in rust:
        new_lines = (sides[f.path][1] or "").split("\n")
        in_prod = kind_of(f.path) == "prod"
        test_fns = [(fn.line, fn.end_line) for fn in sides[f.path][3] if fn.is_test]
        back = Counter(_squash(t) for _, t in f.removed if _SUPPRESS.search(t))
        for n, text in f.added:
            if not _SUPPRESS.search(text) or _is_comment(text):
                continue
            key = _squash(text)
            if back[key]:
                back[key] -= 1
                continue
            sup = suppression_at(new_lines, n)
            prod_here = in_prod and not any(a <= n <= b for a, b in test_fns)
            lints = set(sup["lints"])
            shown = ", ".join(sup["lints"]) or sup["kind"]
            if sup["kind"] == "ignore":
                why = None if sup["reason"] else "a test is ignored without a reason"
            elif not sup["reason"]:
                why = f"`{shown}` is suppressed without a reason"
            elif lints & protected:
                why = f"`{', '.join(sorted(lints & protected))}` guards safety or the network policy"
            elif prod_here and lints & protected_prod:
                why = f"`{', '.join(sorted(lints & protected_prod))}` keeps production code from panicking"
            elif prod_here and sup["inner"]:
                why = f"`{shown}` is suppressed for a whole module"
            else:
                why = None
            if why:
                add("SUPPRESS-001", ASK, f.path, n, f"New suppression: {why}.",
                    "Fix what the lint or the test reports; if it truly cannot be fixed, ask first.")
            else:
                add("SUPPRESS-001", NOTE, f.path, n,
                    f"New suppression with a reason: {sup['kind']} `{shown}`.",
                    "Nothing to do; listed so a reviewer sees it.")

    # DEP-001.
    for f in change.files:
        name = f.path.rsplit("/", 1)[-1]
        if name == "Cargo.toml" and f.status in "AM":
            old_deps = dependency_names(_toml(change.old(f)))
            for dep, spec in sorted(dependency_names(_toml(change.new(f))).items()):
                if dep in old_deps:
                    continue
                if "path" in spec:
                    what = f"New dependency on workspace crate `{dep}`"
                elif spec.get("workspace"):
                    what = f"New use of `{dep}`, a dependency the workspace already has"
                else:
                    what = f"New external crate `{dep}`"
                add("DEP-001", ASK, f.path, None, what + ".",
                    "Ask before adding a dependency; say what it is for and what was considered instead.")
        if f.path == "scripts/dep-budget.json" and f.status == "M":
            try:
                old_counts = json.loads(change.old(f) or "{}").get("counts", {})
                new_counts = json.loads(change.new(f) or "{}").get("counts", {})
            except json.JSONDecodeError:
                old_counts, new_counts = {}, {}
            for key, value in new_counts.items():
                if key in old_counts and value > old_counts[key]:
                    add("DEP-001", ASK, f.path, None,
                        f"Dependency budget \"{key}\" raised from {old_counts[key]} to {value}.",
                        "Ask before raising the budget.", measured=value, limit=old_counts[key])

    # RULE-EDIT-001.
    additive = [glob_regex(g) for g in config.change.get("additive_rule_files", [])]
    for f in change.files:
        if matches(f.path, config.rule_files) or (f.old_path and matches(f.old_path, config.rule_files)):
            if f.status == "M" and matches(f.path, additive):
                # A file of rules written as code: a new rule tightens, and so does a shorter allowlist.
                old_lists = const_list_lines(change.old(f) or "")
                new_lists = const_list_lines(change.new(f) or "")
                rewritten = [n for n, t in f.removed if n not in old_lists and t.strip() and not _is_comment(t)]
                grown = [n for n, t in f.added if n in new_lists and t.strip() and not _is_comment(t)
                         and not _CONST_LIST.match(t) and t.strip() != "];"]
                if not rewritten and not grown:
                    add("RULE-EDIT-001", NOTE, f.path, f.added[0][0] if f.added else None,
                        "Rules were added, or an allowlist got shorter.",
                        "Nothing to do; listed so a reviewer sees it.")
                    continue
                what = ("An existing rule was changed or removed." if rewritten
                        else "An allowlist or a rule's list of names grew.")
                add("RULE-EDIT-001", ASK, f.path, (rewritten or grown)[0], what,
                    "Ask before changing a rule, a threshold or an allowlist.")
                continue
            add("RULE-EDIT-001", ASK, f.path, None, "A rule file was edited.",
                "Ask before changing a rule, a threshold or an allowlist.")
        elif f.path == "Cargo.toml":
            old_lints = _toml(change.old(f)).get("workspace", {}).get("lints")
            new_lints = _toml(change.new(f)).get("workspace", {}).get("lints")
            if old_lints != new_lints:
                add("RULE-EDIT-001", ASK, f.path, None, "The workspace lint table was edited.",
                    "Ask before changing a lint level.")
            # A profile decides whether overflow checks and debug assertions run
            # and how the shipped binary is built: one line switches them off.
            if _toml(change.old(f)).get("profile") != _toml(change.new(f)).get("profile"):
                add("RULE-EDIT-001", ASK, f.path, None, "A build profile was edited.",
                    "Ask before changing `[profile.*]`: it can switch off overflow checks or debug assertions.")

    # The architectural diff: what the change adds that a reviewer has to hold in mind.
    realtime = [glob_regex(g) for g in config.change.get("realtime_paths", [])]
    architecture: Counter[str] = Counter()
    for f in prod:
        added = architecture_added(f)
        for kind in ARCH_LABELS:
            architecture[kind] += len(added.get(kind, []))
        in_realtime = any(p.match(f.path) for p in realtime)
        for n in added.get("shared_state", []):
            add("ARCH-001", ASK, f.path, n, "A new `Arc<Mutex<..>>` or `Arc<RwLock<..>>`: state several tasks can change.",
                "Say who owns the state and why a channel or handing the value over will not do; ask before keeping it.")
        for n in added.get("dropped_tasks", []):
            add("ARCH-002", ASK, f.path, n, "A task is spawned and its handle dropped, so nothing can stop it or see it fail.",
                "Keep the `JoinHandle` (or use a `JoinSet`) with an owner that cancels and awaits it on shutdown.")
        for n in added.get("locks", []):
            add("ARCH-003", ASK if in_realtime else NOTE, f.path, n,
                "A new lock" + (" in a realtime path." if in_realtime else "."),
                "On a latency-critical path prefer a channel, ownership transfer or an atomic; "
                "say why the lock cannot stall the path.")
        for n in added.get("root_tokens", []):
            add("ARCH-003", NOTE, f.path, n, "A new root `CancellationToken`, not a child of an existing one.",
                "Derive it with `child_token()` from the session's or the caller's token unless this is the top of a tree.")
        for n in added.get("unbounded_queues", []):
            add("ARCH-004", FIX, f.path, n, "A new queue with no bound.",
                "Use `mpsc::channel(n)` and decide what the producer does when it is full.")
        for n in added.get("string_errors", []):
            add("ARCH-005", FIX, f.path, n, "A new error that is only a string.",
                "Return a variant of the crate's error type that carries what a reader needs to diagnose it.")

    # Protected components: correct, load-bearing code that changes only for a stated reason.
    protected_touched: dict[str, list[str]] = defaultdict(list)
    for entry in config.change.get("protected", []):
        patterns = [glob_regex(g) for g in entry.get("paths", [])]
        for f in prod:
            if f.status != "A" and any(p.match(f.path) for p in patterns):
                protected_touched[entry["name"]].append(f.path)
                stated = any(n.covers(f.path) for n in notes)
                add("PROTECT-001", NOTE if stated else FIX, f.path, None,
                    f"`{entry['name']}` is a protected component" + ("." if stated else ", and no reason is stated for changing it."),
                    "State why the task needs this file changed and why a smaller change will not do.")

    # How much existing code is reworked, and whether that was explained.
    breaks_public = any(x["rule_id"] == "SCOPE-003" for x in findings)
    score, reworked = refactoring_score(prod, breaks_public, config)
    if score >= 2:
        unexplained = [f.path for f in prod if f.removed and f.status != "A" and not any(n.covers(f.path) for n in notes)]
        if unexplained or not task:
            add("REFACTOR-001", FIX, None, None,
                f"Refactoring score {score} ({REFACTORING[score]}): {reworked['reworked_lines']} existing lines reworked in "
                f"{reworked['reworked_files']} files, {len(unexplained)} of them with no stated reason"
                + ("" if task else ", and no task stated") + ".",
                "State the task, and for each reworked file why the current code is insufficient and why a smaller change cannot solve it.",
                measured=score, limit=1)
        else:
            add("REFACTOR-001", NOTE, None, None,
                f"Refactoring score {score} ({REFACTORING[score]}): {reworked['reworked_lines']} existing lines reworked in "
                f"{reworked['reworked_files']} files, each with a stated reason.",
                "Read the reasons; feature work and refactoring belong in separate changes.", measured=score, limit=1)
    # A public item of a protected component removed, renamed or moved is a
    # decision about the architecture, and decisions are written down.
    decisions = [glob_regex(g) for g in config.change.get("decision_records", [])]
    protected_files = {p for paths in protected_touched.values() for p in paths}
    broken = sorted({x["file"] for x in findings if x["rule_id"] == "SCOPE-003" and x["file"] in protected_files})
    if decisions and broken and not any(p.match(f.path) for f in change.files for p in decisions):
        add("ADR-001", ASK, broken[0], None,
            f"A public item of a protected component was removed, renamed or moved in {len(broken)} file(s), "
            "and the change adds or updates no decision record.",
            f"Write the decision (context, choice, consequences) under {config.change['decision_records'][0].split('*')[0]} "
            "in the same change, or ask whether one is needed.")

    # A design change: say which decisions you are least sure of, so a person
    # can answer them. Models rarely ask unprompted; this is where they must.
    design_why = []
    if score == 3:
        design_why.append("it reworks existing code at the scale of a redesign")
    new_crates = sorted(f.path for f in change.files if f.status == "A" and f.path.endswith("Cargo.toml")
                        and "package" in _toml(change.new(f)))
    if new_crates:
        design_why.append(f"it adds a crate ({', '.join(new_crates)})")
    if broken:
        design_why.append("it removes, renames or moves a public item of a protected component")
    if design_why:
        because = "; ".join(design_why)
        if design["unsure"]:
            add("DESIGN-001", NOTE, None, None,
                f"A design change ({because}). The author is least sure of: "
                + " ".join(f"({n}) {q}" for n, q in enumerate(design["unsure"], 1)),
                "Answer these before the design is built on.")
        else:
            add("DESIGN-001", FIX, None, None,
                f"A design change ({because}), and no uncertain decision is written down.",
                f"Add `[design]` to {NOTES_FILE} with `unsure = [..]` (the decisions you are least sure of, three at "
                "most) and `alternatives = [..]` (what else you considered), then put the questions to the person.")

    # A test locked before the implementation is the specification of the task.
    # Every locked file is compared as it is now, in the diff or not: an edit
    # that was already committed, or a rename, changes it just the same.
    in_change = {f.path: f for f in change.files}
    for path, digest in sorted((locked or {}).items()):
        f = in_change.get(path)
        if f is not None:
            now = change.new(f)
        elif change.head is not None:
            now = show_many(change.root, [f"{change.head}:{path}"]).get(f"{change.head}:{path}")
        else:
            try:
                now = (change.root / path).read_text(encoding="utf-8", errors="replace")
            except OSError:
                now = None
        if content_hash(now) != digest:
            add("TEST-LOCK-001", ASK, path, f.added[0][0] if f is not None and f.added else None,
                "This test was locked before the implementation and has been "
                + ("deleted or moved." if now is None else "edited."),
                "Restore it and change the implementation; if the test itself is wrong, ask before changing it.")

    # What enforces an invariant: a type, a lint entry or a test that the change takes away.
    for inv in config.raw.get("invariant", []):
        if inv.get("enforced_by", "prose") == "prose" or not inv.get("file") or not inv.get("symbol"):
            continue
        for f in change.files:
            if inv["file"] not in (f.path, f.old_path):
                continue
            word = re.compile(r"(?<![\w])" + re.escape(inv["symbol"]) + r"(?![\w])")
            old, new = change.old(f) or "", change.new(f) or ""
            if word.search(old) and not word.search(new):
                add("INV-001", ASK, f.path, None,
                    f"`{inv['symbol']}` enforces the invariant \"{inv.get('name')}\" and is no longer in this file.",
                    "Put it back, or ask before weakening what holds the invariant; if it moved, update the `[[invariant]]` entry.")

    for f in findings:
        f["reason"] = reason_for(notes, f["file"], f["rule_id"])
    changed_paths = [f.path for f in change.files]
    unused = [n for n in notes if n.path != "*" and not any(n.covers(p) for p in changed_paths)]

    # Components, with the reason each was touched.
    components = []
    for name, own in sorted(by_component.items()):
        crate = next((c for c in crates if c.name == name), None)
        reasons = [c["subject"] for c in change.commits
                   if "files" not in c or any(p in {f.path for f in own} for p in c["files"])]
        reasons += list(dict.fromkeys(n.why for n in notes if any(n.covers(f.path) for f in own)))
        own_prod = [f for f in own if kind_of(f.path) == "prod"]
        if scope and own_prod:
            explained: bool | None = not any(f.path in outside_scope for f in own_prod)
        elif reasons:
            explained = True
        else:
            explained = None  # nothing has stated a reason yet
        components.append({
            "name": name,
            "layer": crate.layer if crate and crate.layer else None,
            "files": sorted(f.path for f in own),
            "prod_lines": sum(len(f.added) + len(f.removed) for f in own_prod),
            "test_lines": sum(len(f.added) + len(f.removed) for f in own if kind_of(f.path) == "test"),
            "other_lines": sum(len(f.added) + len(f.removed) for f in own if kind_of(f.path) == "other"),
            "functionalities": sorted({config.functionality_of(f.path) or "unmapped" for f in own_prod}),
            "reasons": reasons,
            "explained": explained,
            "findings": sum(1 for x in findings if x["file"] in {f.path for f in own}),
        })

    asks = sum(1 for f in findings if f["action"] == ASK)
    fixes = sum(1 for f in findings if f["action"] == FIX)
    exit_code = 2 if asks else 1 if fixes else 0
    # A name for this state of the change, so a review is shown only beside the change it read.
    state = [change.base, change.head or ""] + sorted(
        f"{f.path}:{f.status}:{content_hash(change.new(f))}" for f in change.files)
    return {
        "fingerprint": hashlib.sha256("\n".join(state).encode("utf-8")).hexdigest()[:16],
        "schema_version": SCHEMA_VERSION,
        "kind": "change-check",
        "repo_root": change.root.as_posix(),
        "mode": change.mode,
        "base": change.base,
        "head": change.head,
        "scope": scope,
        "status": {0: "PASS", 1: "FIX", 2: "ASK_HUMAN"}[exit_code],
        "exit_code": exit_code,
        "summary": {**size, "ask_human": asks, "fixable": fixes, "notes": len(findings) - asks - fixes,
                    "unexplained": sum(1 for f in findings if f["action"] in (ASK, FIX) and not f["reason"])},
        "refactoring": {"score": score, "label": REFACTORING[score], **reworked},
        "architecture": {kind: architecture[kind] for kind in ARCH_LABELS},
        "protected": {name: sorted(paths) for name, paths in protected_touched.items()},
        "task": task,
        "design": {"is_design": bool(design_why), "why": design_why, **design},
        "stated_reasons": [{"path": n.path, "rule": n.rule, "why": n.why, "source": n.source,
                            "matches_the_change": n not in unused} for n in notes],
        "limits": limits,
        "functionalities": functionalities,
        "components": components,
        "files": [
            {"path": f.path, "status": f.status, "old_path": f.old_path, "kind": kind_of(f.path),
             "component": (crate_of(f.path, crates).name if crate_of(f.path, crates) else None),
             "functionality": config.functionality_of(f.path) if kind_of(f.path) == "prod" else None,
             "added": len(f.added), "removed": len(f.removed)}
            for f in sorted(change.files, key=lambda f: f.path)
        ],
        "commits": [{"sha": c["sha"], "subject": c["subject"]} for c in change.commits],
        "findings": findings,
    }


# ── Output ──────────────────────────────────────────────────


def render_text(report: dict) -> str:
    s = report["summary"]
    lim = report["limits"]

    def of(key: str) -> str:
        return f"{s[key]}" + (f" (norm {lim[key]})" if lim.get(key) is not None else "")

    out = [
        f"Change ({report['mode']}): {of('prod_files')} production files, {of('crates')} crates, "
        f"{of('prod_lines')} production lines, {s['test_lines']} test lines, "
        f"{s['functionalities']} functionalities",
    ]
    if report.get("task"):
        out.append(f"  Task: {report['task']}")
    for n, q in enumerate((report.get("design") or {}).get("unsure", []), 1):
        out.append(f"  Open design question {n} (the author's words): {q}")
    if "refactoring" in report:
        r = report["refactoring"]
        added = [f"{n} {ARCH_LABELS[k]}{'s' if n != 1 and not ARCH_LABELS[k].endswith('state') else ''}"
                 for k, n in report["architecture"].items() if n]
        out.append(f"  Refactoring score {r['score']} ({r['label']}): {r['reworked_lines']} existing lines reworked in "
                   f"{r['reworked_files']} files. Adds: " + (", ".join(added) or "no queue, task, lock or shared state") + ".")
        for name, paths in report["protected"].items():
            out.append(f"  Protected component touched: {name} ({len(paths)} file(s))")
    for c in report["components"]:
        why = {True: "", False: "  [outside the declared scope]", None: "  [no reason stated yet]"}[c["explained"]]
        out.append(f"  {c['name']}: {len(c['files'])} file(s), {c['prod_lines']} production line(s){why}")
    for action, title in ((ASK, "Ask a human"), (FIX, "Fix"), (NOTE, "Notes, nothing to do")):
        own = [f for f in report["findings"] if f["action"] == action]
        if not own:
            continue
        out += ["", f"{title} ({len(own)}):"]
        grouped: dict[tuple, list[dict]] = defaultdict(list)
        for f in own:
            # Findings that say the same thing about several files print once.
            key = ((f["rule_id"], f["message"], f.get("reason")) if f["line"] is None
                   else (f["rule_id"], f["file"], f["line"], f["message"]))
            grouped[key].append(f)
        for group in grouped.values():
            f = group[0]
            if len(group) > 1:
                names = ", ".join(g["file"] for g in group[:4]) + (f" and {len(group) - 4} more" if len(group) > 4 else "")
                where = f"{len(group)} files: {names}"
            else:
                where = f"{f['file']}:{f['line']}" if f["file"] and f["line"] else f["file"] or "(whole change)"
            out += [f"  {f['rule_id']}  {where}", f"      {f['message']}"]
            if f.get("reason"):
                out.append(f"      why (the author's words): {f['reason']}")
            elif action != NOTE:
                out.append("      why: not stated")
            out.append(f"      -> {f['remediation']}")
    stale = [n for n in report.get("stated_reasons", []) if not n["matches_the_change"]]
    if stale:
        out += ["", "Stated reasons that match nothing in this change (left from an earlier task?): "
                + ", ".join(n["path"] for n in stale)]
    if s.get("unexplained"):
        out += ["", f"{s['unexplained']} finding(s) have no stated reason. Write why each change was needed in "
                f"{NOTES_FILE}, or as `Why <path>: <reason>` lines in the commit message, "
                "so the reviewer reads your reason next to the finding."]
    out += ["", {"PASS": "PASS", "FIX": "FIX: fix the findings above and run again.",
                 "ASK_HUMAN": "ASK_HUMAN: stop and ask before going further."}[report["status"]]]
    return "\n".join(out)


def render_mermaid(report: dict, crates: list[Crate]) -> str:
    """The touched crates as a Mermaid flowchart, for a pull request description."""
    touched = {c["name"]: c for c in report["components"] if c["layer"]}
    ident = {name: f"c{n}" for n, name in enumerate(sorted(touched))}
    out = ["flowchart TD"]
    layers: dict[str, list[str]] = defaultdict(list)
    for name, c in touched.items():
        layers[c["layer"]].append(name)
    for n, (layer, names) in enumerate(layers.items()):
        out.append(f'  subgraph L{n}["{layer}"]')
        for name in sorted(names):
            c = touched[name]
            lines = c["prod_lines"] + c["test_lines"] + c["other_lines"]
            why = {True: "", False: "<br/>outside the declared scope", None: "<br/>no reason stated"}[c["explained"]]
            out.append(f'    {ident[name]}["{name}<br/>{lines} lines in {len(c["files"])} files{why}"]')
        out.append("  end")
    for crate in crates:
        for dep in crate.depends_on:
            if crate.name in ident and dep in ident:
                out.append(f"  {ident[crate.name]} --> {ident[dep]}")
    flagged = [ident[name] for name, c in touched.items() if c["explained"] is False]
    if flagged:
        out += ["  classDef flagged stroke:#b42318,stroke-width:3px", f"  class {','.join(sorted(flagged))} flagged"]
    return "\n".join(out)


def replay(root: Path, config: Config, crates: list[Crate], count: int) -> str:
    """How often each rule would have fired on the last `count` commits."""
    commits = [c for c in history(max_count=count * 3, root=root) if c.files][:count]
    norms = size_norms([c for c in history(max_count=300, root=root)
                        if any(kind_of(p) == "prod" for p in c.files)][:100], crates, config)
    fired: Counter[str] = Counter()
    noted: Counter[str] = Counter()
    statuses: Counter[str] = Counter()
    for c in commits:
        report = check(read_change(root, False, None, c.sha), config, crates, [], norms)
        statuses[report["status"]] += 1
        for rule in {f["rule_id"] for f in report["findings"] if f["action"] != NOTE}:
            fired[rule] += 1
        for rule in {f["rule_id"] for f in report["findings"] if f["action"] == NOTE}:
            noted[rule] += 1
    n = len(commits)
    out = [f"Replay over the last {n} commits (size norms taken from the same history):", ""]
    for status in ("PASS", "FIX", "ASK_HUMAN"):
        out.append(f"  {status:<10} {statuses[status]:>4}  {100 * statuses[status] // max(n, 1):>3}%")
    out.append("")
    for rule in RULES:
        also = f"  (+{noted[rule]} as a note only)" if noted[rule] else ""
        out.append(f"  {rule:<14} {fired[rule]:>4}  {100 * fired[rule] // max(n, 1):>3}%  {RULES[rule]}{also}")
    return "\n".join(out)


def launched(args, root: Path, config: Config, crates: list[Crate], change: Change, report: dict) -> list[str]:
    """Run what the person asked for with --review, --followup and --probe,
    and return a few lines about each run. A run that fails is recorded and
    reported; it does not fail the check."""
    out: list[str] = []
    from . import agents, probe  # only when something is launched

    if args.review is not None:
        if not change.files:
            out.append("  review: nothing has changed, so no agent was called")
        else:
            out += [agents.render(e) for e in agents.review(root, config, change, report, args.review)]
    if args.followup is not None:
        known = agents.followups_of(config)
        if args.followup and args.followup not in known:
            raise ToolError(f"no followup named \"{args.followup}\"; configured: {', '.join(known) or 'none'}")
        if not known:
            raise ToolError("no [[followup]] is configured")
        for name in [args.followup] if args.followup else list(known):
            out.append(agents.render(agents.followup(root, config, crates, known[name], args.agent)))
    if args.probe is not None:
        known = probe.probes_of(config)
        if args.probe and args.probe not in known:
            raise ToolError(f"no probe named \"{args.probe}\"; configured: {', '.join(known) or 'none'}")
        if not known:
            raise ToolError("no [[probe]] is configured")
        for name in [args.probe] if args.probe else list(known):
            out.append(probe.render(probe.run_probe(root, known[name], change.base, change.head)))
    return out


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Check what a change touches, and whether it needs a human.")
    which = parser.add_mutually_exclusive_group()
    which.add_argument("--staged", action="store_true", help="check what is staged (default: the working tree against HEAD)")
    which.add_argument("--base", help="check this branch against its merge base with BASE, such as origin/main")
    which.add_argument("--commit", help="check one commit")
    which.add_argument("--replay", type=int, metavar="N", help="show how often each rule fires on the last N commits")
    parser.add_argument("--scope", action="append", default=[], metavar="FUNCTIONALITY",
                        help="a functionality the task is about; repeat for more than one")
    parser.add_argument("--repo", type=Path, default=None,
                        help="the repository to check (default: the one holding this script)")
    parser.add_argument("--format", choices=["text", "json", "mermaid"], default="text",
                        help="mermaid draws the touched crates, for a pull request description")
    parser.add_argument("--out", type=Path, help="also write the JSON report to this file")
    parser.add_argument("--config", type=Path, default=None,
                        help="the configuration to use (default: code-health.toml at the root, in .config/ or beside this tool, "
                        "in the checked repository; built-in defaults when it has none)")
    parser.add_argument("--mode", choices=MODES, default=None,
                        help="for this run only: off (check nothing), report (print the findings, exit 0) or "
                        "enforce (exit 1 or 2 on findings). Default: this checkout's setting, else report")
    parser.add_argument("--set-mode", choices=MODES, default=None,
                        help="switch this checkout's mode and stop; stored in .git/config, never committed")
    parser.add_argument("--show-mode", action="store_true", help="print this checkout's mode and where it is set")
    parser.add_argument("--notes", type=Path, default=None,
                        help=f"the author's reasons for the change (default: {NOTES_FILE} for uncommitted work)")
    parser.add_argument("--lock-tests", action="store_true",
                        help="lock the test files of this change as they are now and stop; "
                        "a later edit to one asks a human (write the tests, lock them, then implement)")
    parser.add_argument("--unlock-tests", action="store_true", help="forget the locked tests and stop")
    parser.add_argument("--review", nargs="?", const="", default=None, metavar="AGENTS",
                        help="after the check, have an agent that did not write the change review it; "
                        "name one or more configured agents, comma-separated (default: the first [[agent]])")
    parser.add_argument("--followup", nargs="?", const="", default=None, metavar="NAME",
                        help="have an agent attempt a configured [[followup]] change on a throwaway checkout of HEAD "
                        "and measure what it touched (default: every one)")
    parser.add_argument("--probe", nargs="?", const="", default=None, metavar="NAME",
                        help="run a configured [[probe]] before and after the change and compare its numbers "
                        "(default: every one)")
    parser.add_argument("--agent", default=None, metavar="NAME", help="the agent for --followup (default: the first [[agent]])")
    args = parser.parse_args(argv)
    try:
        root = repo_root(args.repo) if args.repo else default_root()
        config = load_config(path=find_config(root, args.config))
        known = {name for name, _ in config.functionalities} | {"unmapped"}
        for name in args.scope:
            if name not in known:
                raise ToolError(f"no functionality named \"{name}\"; known: {', '.join(sorted(known))}")
        if args.set_mode:
            set_mode(root, args.set_mode)
        mode, decided_by = (args.mode, "--mode") if args.mode else mode_of(config, root)
        if args.set_mode or args.show_mode:
            print(f"code health is {mode} (set by {decided_by})")
            return 0
        # Locking is something a person asks for by name, whatever the mode.
        if args.unlock_tests:
            print(f"Unlocked {unlock_tests(root)} test file(s).")
            return 0
        if args.lock_tests:
            locked_now = lock_tests(read_change(root, args.staged, args.base, args.commit))
            print(f"Locked {len(locked_now)} test file(s): an edit to one now asks a human."
                  + "".join(f"\n  {p}" for p in locked_now))
            return 0
        if mode == "off" and not args.replay:
            print(f"code health is off (set by {decided_by}); nothing was checked"
                  + (" and nothing was launched" if (args.review, args.followup, args.probe) != (None, None, None) else "")
                  + ". Turn it on with: change-check.py --set-mode report")
            return 0
        crates = load_crates(config, root)
        if args.replay:
            print(replay(root, config, crates, args.replay))
            return 0
        change = read_change(root, args.staged, args.base, args.commit)
        task, notes = read_notes(change, args.notes)
        report = check(change, config, crates, args.scope, task=task, notes=notes,
                       design=read_design(change, args.notes), locked=read_lock(root))
        report["mode_of_enforcement"] = mode
    except ToolError as e:
        print(f"change-check: {e}", file=sys.stderr)
        return 3
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(report, indent=1), encoding="utf-8")
    if args.format == "json":
        print(json.dumps(report, indent=1))
    elif args.format == "mermaid":
        print(render_mermaid(report, crates))
    else:
        print(render_text(report))
        if mode == "report" and report["exit_code"]:
            print(f"\nReport mode (set by {decided_by}): nothing is enforced, so this run exits 0. "
                  "Enforce with: change-check.py --set-mode enforce")
    # What the person asked to launch comes after the report is printed and
    # written: an agent can take minutes, and a launch that cannot start must
    # not cost the report. Its lines go to stderr when stdout is JSON or a diagram.
    if args.review is not None or args.followup is not None or args.probe is not None:
        say = sys.stdout if args.format == "text" else sys.stderr
        print("\nLaunching (each run is recorded in target/code-health/runs.json; see the viewer's Runs tab):",
              file=say, flush=True)
        try:
            print("\n".join(launched(args, root, config, crates, change, report)), file=say)
        except ToolError as e:
            print(f"change-check: could not launch: {e}", file=sys.stderr)
    return report["exit_code"] if mode == "enforce" else 0
