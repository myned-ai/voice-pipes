"""Hold lint counts at or below a checked-in baseline.

Some lints are worth having and fire too often to switch on: fixing every
hit at once is a large change nobody asked for. This counts them per crate
and compares the counts with a baseline that may only shrink, so existing
hits stay as known debt and a new one is reported.

It runs `cargo clippy` with the listed lints at `warn` and changes no file
but the baseline, and that only with `--update`. Exit codes: 0 pass, 1 a
count rose (in enforce mode), 3 tool error.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import time
from collections import Counter, defaultdict
from pathlib import Path

from .repo import Config, ToolError, default_root, find_config, glob_regex, head_info, load_config, mode_of, repo_root

TIMEOUT = 1800
OUT_FILE = Path("target") / "code-health" / "lints.json"
SHOWN = 8


def lint_rules(config: Config) -> list[dict]:
    """The lints to count, each with the crates it applies to."""
    rules = []
    for entry in config.raw.get("lint_ratchet", {}).get("lint", []):
        if "name" not in entry:
            raise ToolError("a [[lint_ratchet.lint]] entry has no `name`")
        rules.append({
            "name": entry["name"],
            "why": entry.get("why", ""),
            "only": [glob_regex(g) for g in entry.get("only", [])],
            "exclude": [glob_regex(g) for g in entry.get("exclude", [])],
        })
    return rules


def applies(rule: dict, crate: str) -> bool:
    if any(p.match(crate) for p in rule["exclude"]):
        return False
    return not rule["only"] or any(p.match(crate) for p in rule["only"])


def run_cargo(root: Path, rules: list[dict], cargo_args: list[str]) -> str:
    """Clippy's JSON messages with every listed lint at `warn`."""
    args = ["cargo", "clippy", *cargo_args, "--message-format=json", "--"]
    for rule in rules:
        args += ["-W", rule["name"]]
    try:
        done = subprocess.run(args, cwd=root, capture_output=True, text=True, encoding="utf-8",
                              errors="replace", timeout=TIMEOUT)
    except FileNotFoundError as e:
        raise ToolError("cargo is not installed or not on PATH") from e
    except subprocess.TimeoutExpired as e:
        raise ToolError(f"cargo clippy took longer than {TIMEOUT}s") from e
    if done.returncode != 0:
        raise ToolError(f"cargo clippy failed, so the counts would be short: {done.stderr.strip()[-600:]}")
    return done.stdout


def count(output: str, root: Path, rules: list[dict]) -> tuple[dict, dict]:
    """Counts as {lint: {crate: n}} and places as {lint: {crate: [file:line]}}.

    A crate is named by its directory, relative to the root. A hit is counted
    once however many targets of the crate compile the file."""
    by_name = {r["name"]: r for r in rules}
    seen: set[tuple] = set()
    places: dict = defaultdict(lambda: defaultdict(list))
    for line in output.splitlines():
        if not line.startswith("{"):
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("reason") != "compiler-message":
            continue
        diagnostic = message["message"]
        name = (diagnostic.get("code") or {}).get("code")
        spans = [s for s in diagnostic.get("spans", []) if s.get("is_primary")] or diagnostic.get("spans", [])
        if name not in by_name or not spans:
            continue
        try:
            crate = Path(message["manifest_path"]).resolve().parent.relative_to(root.resolve()).as_posix()
        except (KeyError, ValueError):
            continue  # a dependency outside the repository
        if not applies(by_name[name], crate):
            continue
        span = spans[0]
        file = span["file_name"].replace("\\", "/")
        key = (name, file, span["line_start"], span["column_start"])
        if key in seen:
            continue
        seen.add(key)
        places[name][crate].append(f"{file}:{span['line_start']}")
    counts = {r["name"]: {c: len(v) for c, v in sorted(places[r["name"]].items())} for r in rules}
    return counts, {n: {c: sorted(v) for c, v in by_crate.items()} for n, by_crate in places.items()}


def compare(baseline: dict, counts: dict) -> tuple[list[dict], list[dict]]:
    """What rose above the baseline, and what fell below it."""
    rose, fell = [], []
    for name, by_crate in counts.items():
        before = baseline.get(name, {})
        for crate in sorted(set(by_crate) | set(before)):
            old, new = before.get(crate, 0), by_crate.get(crate, 0)
            if new != old:
                (rose if new > old else fell).append({"lint": name, "crate": crate, "baseline": old, "now": new})
    return rose, fell


def shrunk(baseline: dict, counts: dict, accept_rise: bool) -> dict:
    """The next baseline: every count that fell, and no count that rose
    unless a person said so. A lint counted for the first time starts where it is."""
    out = {}
    for name, by_crate in counts.items():
        if name not in baseline or accept_rise:
            out[name] = {c: n for c, n in by_crate.items() if n}
            continue
        merged = {c: min(n, by_crate.get(c, 0)) for c, n in baseline[name].items()}
        out[name] = {c: n for c, n in sorted(merged.items()) if n}
    return out


def read_baseline(path: Path) -> dict | None:
    if not path.is_file():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8")).get("counts", {})
    except (OSError, json.JSONDecodeError) as e:
        raise ToolError(f"cannot read the baseline {path}: {e}") from e


def write_baseline(path: Path, counts: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    body = {"schema_version": 1, "what": "Lint counts per crate that may only shrink; see scripts/codehealth/README.md.",
            "counts": counts}
    path.write_text(json.dumps(body, indent=2) + "\n", encoding="utf-8")


def render(report: dict) -> str:
    out = [f"Lint ratchet: {len(report['totals'])} lints counted against {report['baseline_file']}."]
    for name, total in report["totals"].items():
        base = sum(report["baseline"].get(name, {}).values())
        out.append(f"  {total:>5}  {name}" + (f"  (baseline {base})" if base != total else ""))
    for item in report["rose"]:
        out.append(f"\nROSE  {item['lint']} in {item['crate']}: {item['baseline']} -> {item['now']}")
        why = report["why"].get(item["lint"])
        if why:
            out.append(f"  {why}")
        shown = report["places"].get(item["lint"], {}).get(item["crate"], [])
        out.append("  The hits in that crate (the tool cannot tell which is new):")
        out += [f"    {p}" for p in shown[:SHOWN]]
        if len(shown) > SHOWN:
            out.append(f"    ... and {len(shown) - SHOWN} more")
    if report["fell"]:
        out.append(f"\n{len(report['fell'])} counts fell below the baseline. Lock them in with --update.")
    if report["rose"]:
        out.append("\nFix the new hit, or handle the case the lint points at. Do not add an `#[allow]` to hide it"
                   " and do not raise the baseline: that is a person's decision.")
        if report["mode"] != "enforce":
            out.append("Report mode: nothing is blocked.")
    elif not report["fell"]:
        out.append("No count rose.")
    return "\n".join(out)


def _head(root: Path) -> dict | None:
    """The commit the counts are of, or None in a repository with no commit yet."""
    try:
        return head_info(root)
    except ToolError:
        return None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--repo", type=Path, help="the repository to measure (default: the one you are in)")
    parser.add_argument("--config", type=Path, help="configuration file (default: found in the repository)")
    parser.add_argument("--update", action="store_true", help="write the counts that fell to the baseline")
    parser.add_argument("--accept-rise", action="store_true",
                        help="with --update, also write the counts that rose (a person's decision)")
    parser.add_argument("--from-json", type=Path, help="read cargo's JSON messages from a file instead of running it")
    parser.add_argument("--json", action="store_true", help="print the report as JSON")
    parser.add_argument("--mode", choices=("off", "report", "enforce"), help="override the mode for this run")
    args = parser.parse_args(argv)
    try:
        root = repo_root(args.repo) if args.repo else default_root()
        config_file = find_config(root, args.config)
        config = load_config(path=config_file) if config_file else load_config()
        if config_file:
            config.source = str(config_file)
        section = config.raw.get("lint_ratchet", {})
        rules = lint_rules(config)
        if not rules:
            print("Lint ratchet: no [[lint_ratchet.lint]] entries in the configuration; nothing to count.")
            return 0
        mode = args.mode or mode_of(config, root)[0]
        if mode == "off":
            print("Lint ratchet: off.")
            return 0
        baseline_file = root / section.get("baseline", "lint-baseline.json")
        output = (args.from_json.read_text(encoding="utf-8") if args.from_json
                  else run_cargo(root, rules, section.get("cargo_args", ["--workspace"])))
        counts, places = count(output, root, rules)
        baseline = read_baseline(baseline_file)
        first = baseline is None
        rose, fell = compare(counts if first else baseline, counts)
        if args.update or first:
            write_baseline(baseline_file, shrunk(baseline or {}, counts, args.accept_rise or first))
            if args.accept_rise or first:
                rose = []
            fell = []
            baseline = read_baseline(baseline_file)
        report = {
            "schema_version": 1, "kind": "lint-ratchet", "mode": mode,
            "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "head": _head(root),
            "repo_root": root.as_posix(),
            "baseline_file": baseline_file.relative_to(root).as_posix(),
            "totals": {r["name"]: sum(counts[r["name"]].values()) for r in rules},
            "why": {r["name"]: r["why"] for r in rules},
            "counts": counts, "baseline": baseline, "rose": rose, "fell": fell, "places": places,
        }
        out = root / OUT_FILE
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(json.dumps(report, indent=2) if args.json else render(report))
        if first:
            print(f"\nNo baseline existed: wrote {report['baseline_file']} from today's counts.")
        return 1 if rose and mode == "enforce" else 0
    except ToolError as e:
        print(f"lint-ratchet: {e}", file=sys.stderr)
        return 3


if __name__ == "__main__":
    sys.exit(main())
