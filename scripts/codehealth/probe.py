"""Probes: what a change does to the numbers the product is judged by.

A `[[probe]]` names a command that prints JSON. The tool runs it on the
old side of the change (in a throwaway checkout) and on the working tree,
and sets the numbers side by side. Tests say whether code is correct; a
probe shows the author what the change did.

It informs and never blocks: wall-clock numbers are noisy, and a noisy
gate is ignored. Run a probe several times (`runs`) and a difference
inside the spread of the runs is reported as noise. A number missing on
one side is shown as missing, never as zero.
"""

from __future__ import annotations

import json
import statistics
from pathlib import Path

from .repo import Config, ToolError, glob_regex
from .runs import DONE, launch, new_entry, record, save_output, worktree

DEFAULT_TIMEOUT = 600


def probes_of(config: Config) -> dict[str, dict]:
    out = {}
    for spec in config.raw.get("probe", []):
        argv = spec.get("command")
        if not spec.get("name") or not isinstance(argv, list) or not argv or not all(isinstance(a, str) for a in argv):
            raise ToolError("a [[probe]] entry needs a `name` and a `command` (a list of strings)")
        out[spec["name"]] = spec
    return out


def flatten(doc, prefix: str = "") -> dict[str, float]:
    """Every number in a JSON document, by its dotted path. `null` is left out: it means not measured."""
    out: dict[str, float] = {}
    if isinstance(doc, bool) or doc is None:
        return out
    if isinstance(doc, (int, float)):
        out[prefix or "value"] = doc
    elif isinstance(doc, dict):
        for key, value in doc.items():
            out.update(flatten(value, f"{prefix}.{key}" if prefix else str(key)))
    elif isinstance(doc, list):
        for i, value in enumerate(doc):
            out.update(flatten(value, f"{prefix}.{i}" if prefix else str(i)))
    return out


def read_numbers(stdout: str) -> dict[str, float] | None:
    """The numbers a probe printed: its whole output as JSON, or its last line that is."""
    for candidate in [stdout.strip(), *reversed([line for line in stdout.splitlines() if line.lstrip().startswith(("{", "["))])]:
        try:
            return flatten(json.loads(candidate))
        except json.JSONDecodeError:
            continue
    return None


def _side(spec: dict, cwd: Path) -> dict:
    """Run the probe `runs` times in `cwd` and keep every number of every run."""
    samples: dict[str, list[float]] = {}
    last = None
    for _ in range(max(1, int(spec.get("runs", 1)))):
        last = launch(list(spec["command"]), cwd, int(spec.get("timeout", DEFAULT_TIMEOUT)), env=spec.get("env"))
        if last["status"] != DONE:
            return {"status": last["status"], "problem": (last["stderr"].strip() or last["stdout"].strip())[-400:],
                    "samples": {}, "seconds": last["seconds"], "stdout": last["stdout"]}
        numbers = read_numbers(last["stdout"])
        if numbers is None:
            return {"status": "failed", "problem": "The probe printed no JSON.", "samples": {},
                    "seconds": last["seconds"], "stdout": last["stdout"]}
        for key, value in numbers.items():
            samples.setdefault(key, []).append(value)
    return {"status": DONE, "problem": None, "samples": samples, "seconds": last["seconds"], "stdout": last["stdout"]}


def _spread(values: list[float] | None) -> dict | None:
    if not values:
        return None
    return {"min": min(values), "median": statistics.median(values), "max": max(values), "n": len(values)}


def compare(base: dict[str, list[float]], head: dict[str, list[float]], exact: list[str]) -> list[dict]:
    """One row per number either side printed, with what the difference is worth."""
    exact_patterns = [glob_regex(g) for g in exact]
    rows = []
    for key in sorted(set(base) | set(head)):
        b, h = _spread(base.get(key)), _spread(head.get(key))
        row = {"key": key, "base": b, "head": h, "delta": None, "percent": None,
               "exact": any(p.match(key) for p in exact_patterns)}
        if b is None:
            row["verdict"] = "new"  # not measured before the change
        elif h is None:
            row["verdict"] = "missing"  # no longer measured: a fault to look at, not a zero
        else:
            row["delta"] = h["median"] - b["median"]
            row["percent"] = round(100 * row["delta"] / b["median"], 1) if b["median"] else None
            if row["delta"] == 0:
                row["verdict"] = "same"
            elif row["exact"]:
                row["verdict"] = "changed"
            elif b["n"] < 2 or h["n"] < 2:
                row["verdict"] = "unknown"  # one run a side: the noise was not measured
            elif h["min"] <= b["max"] and b["min"] <= h["max"]:
                row["verdict"] = "noise"
            else:
                row["verdict"] = "changed"
        rows.append(row)
    order = {"missing": 0, "changed": 1, "new": 2, "unknown": 3, "noise": 4, "same": 5}
    return sorted(rows, key=lambda r: (order[r["verdict"]], -abs(r["percent"] or 0), r["key"]))


def run_probe(root: Path, spec: dict, base_rev: str, head_rev: str | None = None) -> dict:
    """Run one probe before and after the change and record the comparison.

    The old side is a throwaway checkout of `base_rev`. The new side is a
    checkout of `head_rev` when the change under review is a commit or a
    branch, and the working tree when it is uncommitted work. A checkout
    holds only what git tracks: a probe that needs git-ignored files (models,
    a local `.env`) has to be told where they are through its `env`.
    """
    entry = new_entry("probe", spec["name"], root)
    entry.update({"command": spec["command"][0], "base": base_rev, "after": head_rev or "working tree",
                  "runs_per_side": max(1, int(spec.get("runs", 1)))})
    with worktree(root, base_rev) as checkout:
        before = _side(spec, checkout)
    if before["status"] != DONE:
        after = None
    elif head_rev:
        with worktree(root, head_rev) as checkout:
            after = _side(spec, checkout)
    else:
        after = _side(spec, root)
    failed = before if before["status"] != DONE else after if after["status"] != DONE else None
    entry["seconds"] = round(before["seconds"] + (after["seconds"] if after else 0), 1)
    if failed:
        entry["status"] = failed["status"]
        entry["problem"] = ("Before the change: " if failed is before else "After the change: ") + (failed["problem"] or "")
        save_output(root, entry, failed["stdout"] or failed["problem"] or "")
    else:
        entry["status"] = DONE
        entry["metrics"] = compare(before["samples"], after["samples"], spec.get("exact", []))
        save_output(root, entry, after["stdout"])
    record(root, entry)
    return entry


def _show(spread: dict | None) -> str:
    if spread is None:
        return "not measured"
    if spread["n"] > 1 and spread["min"] != spread["max"]:
        return f"{spread['median']:g} ({spread['min']:g} to {spread['max']:g})"
    return f"{spread['median']:g}"


def render(entry: dict) -> str:
    out = [f"  probe {entry['name']}: {entry['status'].replace('_', ' ')} in {entry['seconds']}s"]
    if entry.get("problem"):
        out.append(f"      {entry['problem']}")
    words = {"missing": "no longer measured", "changed": "changed", "new": "new",
             "unknown": "differs; one run a side, so the noise is unknown", "noise": "within the spread of the runs"}
    shown = [r for r in entry.get("metrics", []) if r["verdict"] != "same"]
    for r in shown[:20]:
        percent = f" ({r['percent']:+g}%)" if r["percent"] is not None else ""
        out.append(f"      {r['key']}: {_show(r['base'])} -> {_show(r['head'])}{percent}  [{words[r['verdict']]}]")
    if len(shown) > 20:
        out.append(f"      ... and {len(shown) - 20} more; see the Runs tab of the viewer")
    if entry["status"] == DONE and not shown:
        out.append(f"      All {len(entry['metrics'])} numbers are the same before and after.")
    return "\n".join(out)
