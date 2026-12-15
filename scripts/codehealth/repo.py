"""The repository as the tools see it: config, crates, files and git history."""

from __future__ import annotations

import json
import re
import subprocess
import tomllib
from dataclasses import dataclass, field
from pathlib import Path

# The repository that holds this script: the default one to measure.
ROOT = Path(__file__).resolve().parents[2]
# Where a repository keeps its configuration, first match wins. Everything
# the tool knows about one project lives in that file; with none, the tool
# measures any Rust workspace with its defaults.
CONFIG_NAMES = ("code-health.toml", ".config/code-health.toml")
# The folder that holds this tool. A repository that carries the tool keeps
# its configuration there too, so the whole kit is one folder to copy.
KIT = Path(__file__).resolve().parent

# Seconds a `git` or `cargo` call may take before it is killed.
TIMEOUT = 120

_TEST_DIRS = {"tests", "benches", "examples", "fuzz"}
_TEST_FILES = {"test_support.rs", "tests.rs"}


class ToolError(Exception):
    """A tool this script needs is missing, failed or timed out."""


def run(args: list[str], cwd: Path | None = None, check: bool = True) -> str:
    """Run a command and return its output; the arguments are never a shell line."""
    try:
        done = subprocess.run(
            args,
            cwd=cwd or ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=TIMEOUT,
        )
    except FileNotFoundError as e:
        raise ToolError(f"{args[0]} is not installed or not on PATH") from e
    except subprocess.TimeoutExpired as e:
        raise ToolError(f"{' '.join(args[:3])} ... took longer than {TIMEOUT}s") from e
    if check and done.returncode != 0:
        raise ToolError(f"{' '.join(args[:4])} failed: {done.stderr.strip()[:400]}")
    return done.stdout


def git(*args: str, cwd: Path | None = None, check: bool = True) -> str:
    return run(["git", "-c", "core.quotepath=off", *args], cwd=cwd, check=check)


def glob_regex(pattern: str) -> re.Pattern[str]:
    """A path glob as a regex: `**` crosses directories, `*` does not."""
    out, i = [], 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out.append("(?:.*/)?")
            i += 3
        elif pattern.startswith("**", i):
            out.append(".*")
            i += 2
        elif pattern[i] == "*":
            out.append("[^/]*")
            i += 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    return re.compile("".join(out) + r"\Z")


def matches(path: str, patterns: list[re.Pattern[str]]) -> bool:
    return any(p.match(path) for p in patterns)


def kind_of(path: str) -> str:
    """`prod`, `test` or `other` for a tracked path."""
    if not path.endswith(".rs"):
        return "other"
    parts = path.split("/")
    name = parts[-1]
    if (
        any(p in _TEST_DIRS for p in parts[:-1])
        or name in _TEST_FILES
        or name.endswith(("_test.rs", "_tests.rs"))
    ):
        return "test"
    return "prod"


@dataclass
class Crate:
    name: str
    dir: str  # relative to the root, forward slashes
    depends_on: list[str] = field(default_factory=list)  # workspace members
    dev_depends_on: list[str] = field(default_factory=list)
    external_deps: int = 0
    layer: str = ""
    kind: str = ""  # plugin kind (`stt`, `tts`, ...) or empty


@dataclass
class Config:
    raw: dict
    thresholds: dict
    history: dict
    change: dict
    layers: list[dict]
    functionalities: list[tuple[str, list[re.Pattern[str]]]]
    rule_files: list[re.Pattern[str]]
    generated: list[re.Pattern[str]]
    debt_lists: list[dict] = field(default_factory=list)
    kind_dirs: list[str] = field(default_factory=list)
    source: str = "built-in defaults"  # the file this was read from

    def functionality_of(self, path: str) -> str | None:
        for name, patterns in self.functionalities:
            if matches(path, patterns):
                return name
        return None


def find_config(root: Path, explicit: Path | None = None) -> Path | None:
    """The configuration for the repository at `root`, or None to use defaults."""
    if explicit is not None:
        if not explicit.is_file():
            raise ToolError(f"no configuration file at {explicit}")
        return explicit
    places = [root / name for name in CONFIG_NAMES]
    if KIT.is_relative_to(root.resolve()):  # not for another repository measured with --repo
        places.append(KIT / "code-health.toml")
    return next((p for p in places if p.is_file()), None)


def load_config(text: str | None = None, path: Path | None = None) -> Config:
    """Read a configuration from `text`, from `path`, or (with neither) the
    defaults: no layers, no functionalities, no protected paths."""
    try:
        if text is None:
            text = path.read_text(encoding="utf-8") if path else ""
        raw = tomllib.loads(text)
    except (OSError, tomllib.TOMLDecodeError) as e:
        raise ToolError(f"cannot read {path or 'the configuration'}: {e}") from e
    change = raw.get("change", {})
    return Config(
        raw=raw,
        thresholds=raw.get("thresholds", {}),
        history=raw.get("history", {}),
        change=change,
        layers=raw.get("layers", []),
        functionalities=[
            (f["name"], [glob_regex(p) for p in f.get("paths", [])])
            for f in raw.get("functionality", [])
        ],
        rule_files=[glob_regex(p) for p in change.get("rule_files", [])],
        generated=[glob_regex(p) for p in raw.get("generated", {}).get("paths", [])],
        debt_lists=raw.get("debt_list", []),
        kind_dirs=raw.get("workspace", {}).get("kind_dirs", []),
        source=path.as_posix() if path else "built-in defaults",
    )


def load_crates(config: Config, root: Path = ROOT) -> list[Crate]:
    """The workspace members, from `cargo metadata`."""
    meta = json.loads(
        run(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=root)
    )
    members = {p["name"] for p in meta["packages"]}
    root_posix = Path(meta["workspace_root"]).as_posix().rstrip("/") + "/"
    crates = []
    for p in meta["packages"]:
        manifest = Path(p["manifest_path"]).as_posix()
        rel = manifest[len(root_posix) :] if manifest.startswith(root_posix) else manifest
        crate = Crate(name=p["name"], dir=rel.rsplit("/", 1)[0] if "/" in rel else "")
        external = set()
        for d in p["dependencies"]:
            if d["name"] in members and d.get("path"):
                target = crate.dev_depends_on if d.get("kind") == "dev" else crate.depends_on
                if d["name"] not in target:
                    target.append(d["name"])
            elif d.get("kind") is None:
                external.add(d["name"])
        crate.external_deps = len(external)
        parts = crate.dir.split("/")
        # A crate at `<kind_dir>/<kind>/<name>` is of that kind (`plugins/stt/whisper`).
        if parts[0] in config.kind_dirs and len(parts) >= 3:
            crate.kind = parts[1]
        for layer in config.layers:
            dirs = [glob_regex(g) for g in layer.get("dirs", [])]
            if crate.name in layer.get("crates", []) or matches(crate.dir, dirs):
                crate.layer = layer["name"]
                break
        crates.append(crate)
    return sorted(crates, key=lambda c: c.name)


def crate_of(path: str, crates: list[Crate]) -> Crate | None:
    """The crate whose directory holds `path` (the deepest one)."""
    best = None
    for c in crates:
        if c.dir and (path == c.dir or path.startswith(c.dir + "/")):
            if best is None or len(c.dir) > len(best.dir):
                best = c
    return best


def tracked_rust_files(root: Path = ROOT) -> list[str]:
    return [p for p in git("ls-files", "*.rs", cwd=root).split("\n") if p]


@dataclass
class Commit:
    sha: str
    time: int
    subject: str
    files: dict[str, tuple[int, int]]  # path -> (added, deleted)


def history(
    since_days: int | None = None,
    max_count: int | None = None,
    root: Path = ROOT,
    rev: str = "HEAD",
) -> list[Commit]:
    """Non-merge commits reachable from `rev`, newest first, with the lines each changed per file.

    `rev` may also be a range such as `main..HEAD`.
    """
    args = ["log", "--no-merges", "--no-renames", "--numstat", "--format=%x01%H%x02%ct%x02%s", rev]
    if since_days is not None:
        args.append(f"--since={since_days}.days")
    if max_count is not None:
        args.append(f"--max-count={max_count}")
    commits = []
    for block in git(*args, cwd=root).split("\x01")[1:]:
        head, _, body = block.partition("\n")
        sha, time, subject = head.split("\x02", 2)
        files = {}
        for line in body.split("\n"):
            cols = line.split("\t")
            if len(cols) == 3:
                added = int(cols[0]) if cols[0].isdigit() else 0  # `-` for a binary file
                deleted = int(cols[1]) if cols[1].isdigit() else 0
                files[cols[2]] = (added, deleted)
        commits.append(Commit(sha, int(time), subject, files))
    return commits


def repo_root(start: Path) -> Path:
    """The top of the git repository that holds `start`."""
    return Path(git("rev-parse", "--show-toplevel", cwd=start).strip())


def head_info(root: Path = ROOT) -> dict:
    return {
        "sha": git("rev-parse", "HEAD", cwd=root).strip(),
        "branch": git("rev-parse", "--abbrev-ref", "HEAD", cwd=root).strip(),
    }


MODES = ("off", "report", "enforce")


def mode_of(config: "Config", root: Path) -> tuple[str, str]:
    """Whether the change check is off, only reports, or enforces, and where
    that was decided. A checkout's own switch (`git config codehealth.mode`)
    wins over the committed configuration, so one person can try the tool, or
    silence it, without changing it for anyone else. Unset, it only reports."""
    import os

    for value, source in (
        (os.environ.get("CODE_HEALTH_MODE"), "the CODE_HEALTH_MODE environment variable"),
        (run(["git", "config", "--get", "codehealth.mode"], cwd=root, check=False).strip(), "git config codehealth.mode"),
        (config.change.get("mode"), f"`mode` in {config.source}"),
    ):
        if value:
            if value not in MODES:
                raise ToolError(f"{source} is \"{value}\"; it must be one of {', '.join(MODES)}")
            return value, source
    return "report", "the default"


def set_mode(root: Path, mode: str) -> None:
    """Switch this checkout's mode. It is stored in `.git/config`: local, not committed."""
    git("config", "codehealth.mode", mode, cwd=root)


def default_root() -> Path:
    """The repository to measure when none is named: the one the command is
    run in, or failing that the one holding this script."""
    try:
        return repo_root(Path.cwd())
    except ToolError:
        return ROOT


def _rule_list(text: str, name: str) -> list[tuple[str, list[str]]]:
    """A `const NAME: &[..] = &[ .. ];` list from the rule file: each entry's
    strings, with the comment written above it."""
    try:
        block = text[text.index(f"const {name}") :]
        block = block[block.index("= &[") + 4 : block.index("];")]
    except ValueError:
        return []
    entries: list[tuple[str, list[str]]] = []
    note: list[str] = []
    code = ""

    def flush() -> None:
        nonlocal code, note
        # One entry ends at each comma outside a tuple's parentheses.
        depth, start = 0, 0
        for i, ch in enumerate(code + ","):
            depth += (ch == "(") - (ch == ")")
            if ch == "," and depth == 0:
                strings = re.findall(r'"([^"]+)"', code[start:i])
                if strings:
                    entries.append((" ".join(note), strings))
                    note = []
                start = i + 1
        code = ""

    for line in block.split("\n"):
        if line.strip().startswith("//"):
            flush()
            note.append(line.strip().lstrip("/").strip())
        else:
            code += line
    flush()
    return entries


def read_debt_lists(config: Config, root: Path = ROOT) -> list[tuple[dict, list[tuple[str, list[str]]]]]:
    """Each `[[debt_list]]` of the configuration with its entries: a
    shrink-only list a repository's own rule tests keep in a Rust file, of
    what does not yet meet a rule. A list that cannot be read is empty."""
    out = []
    texts: dict[str, str] = {}
    for spec in config.debt_lists:
        file = spec.get("file", "")
        if file not in texts:
            try:
                texts[file] = (root / file).read_text(encoding="utf-8")
            except (OSError, UnicodeDecodeError):
                texts[file] = ""
        out.append((spec, _rule_list(texts[file], spec.get("const", ""))))
    return out


def change_size(files: dict[str, tuple[int, int]], crates: list[Crate], config: Config | None = None) -> dict:
    """How big one change is: production files, crates, lines and functionalities, and test lines."""
    generated = config.generated if config else []
    prod = {p: n for p, n in files.items() if kind_of(p) == "prod" and not matches(p, generated)}
    touched = {c.name for c in (crate_of(p, crates) for p in prod) if c}
    return {
        "prod_files": len(prod),
        "crates": len(touched),
        "prod_lines": sum(a + d for a, d in prod.values()),
        "test_lines": sum(a + d for p, (a, d) in files.items() if kind_of(p) == "test"),
        "functionalities": len({config.functionality_of(p) or "unmapped" for p in prod}) if config else 0,
    }


def size_norms(commits: list[Commit], crates: list[Crate], config: Config | None = None) -> dict:
    """Percentiles of change size over `commits` that touched production code.

    `norm` is the percentile the change check compares against.
    """
    sizes = [s for s in (change_size(c.files, crates, config) for c in commits) if s["prod_files"]]
    norm = config.change.get("norm_percentile", 90) if config else 90
    out: dict = {"commits": len(sizes), "norm_percentile": norm}
    for key in ("prod_files", "crates", "prod_lines", "functionalities"):
        values = sorted(s[key] for s in sizes)
        out[key] = {f"p{p}": percentile(values, p) for p in (50, 75, 90, 95)}
        out[key]["max"] = values[-1] if values else None
        out[key]["norm"] = percentile(values, norm)
    return out


def percentile(sorted_values: list[int], p: float) -> int | None:
    """The nearest-rank percentile; `None` for no values."""
    if not sorted_values:
        return None
    rank = max(1, -(-len(sorted_values) * p // 100))  # ceiling
    return sorted_values[int(rank) - 1]
