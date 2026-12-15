"""The code health report: the state of the code, worst first, with suggestions.

Read-only. It always exits 0 unless a tool it needs is missing.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import time
import webbrowser
from collections import Counter, defaultdict
from pathlib import Path

from . import SCHEMA_VERSION
from .repo import (
    ROOT,
    Config,
    Crate,
    ToolError,
    crate_of,
    head_info,
    history,
    kind_of,
    default_root,
    find_config,
    glob_regex,
    read_debt_lists,
    load_config,
    load_crates,
    matches,
    percentile,
    repo_root,
    size_norms,
    tracked_rust_files,
)
from .ledger import BROKEN, ENFORCED, PROSE, example_for, exemplars, invariants
from .runs import RUNS_FILE, read_log
from .source import mask, measure

OUT_DIR = Path("target") / "code-health"  # inside the measured repository
VIEWER = Path(__file__).resolve().parent / "viewer" / "index.html"

# What each number is worth, carried into every output so that a heuristic
# is never read as a fact.
NOTES = {
    "relative_churn": "Lines changed in the window divided by the file's lines. "
    "Relative churn is an independently replicated defect predictor (Nagappan & Ball, ICSE 2005).",
    "hotspot": "Commits in the window times code lines. A prioritisation heuristic: "
    "only vendor research supports multiplying churn by size or complexity.",
    "thresholds": "Length, nesting, parameter and file-size limits are conventions. "
    "No published study supports a specific value.",
    "nesting": "Deepest block inside a function body, counted by braces; "
    "a match with block arms is two levels.",
    "coupling": "Shared commits divided by the two files' average commit count. "
    "The cut-offs are code-maat's conventions, not validated values.",
    "fan": "Fan-in and fan-out are descriptive; no defect evidence was found for them alone.",
    "functionalities": "Grouping from the `[[functionality]]` entries of the configuration, written by hand.",
    "clippy": "Clippy findings are not included in this version; all measures come from source text and git.",
    "fixes": "A fix commit is one whose subject matches `fix_pattern` (by default it starts with fix, hotfix or revert). "
    "It counts what the authors called a fix, so it depends on how commits are named here.",
    "invariants": "The `[[invariant]]` entries of the configuration, written by hand. The tool checks only that the type, "
    "lint or test each one names still exists, not that it holds the invariant.",
}

FIX_PATTERN = r"^(?:fix|hotfix|revert)\b"

REMEDIATION = {
    "LEN-FN": "Split it at its phases: a block with its own comment or its own local state is a candidate function.",
    "NEST": "Return early on the failure cases, or move the inner loop or match arm into its own function.",
    "PARAMS": "Group the parameters that travel together into a struct.",
    "FILE-LEN": "Move a cohesive group of items, such as a type and its impls, into a submodule.",
    "PANIC": "Return the error to the caller; keep `expect` only where the message states why it cannot fail.",
    "INV-PTR": "Point the `[[invariant]]` entry at what enforces the rule today, or restore what was removed. "
    "If nothing enforces it, say so with `enforced_by = \"prose\"`.",
    "EX-PTR": "Point the `[[exemplar]]` entry at code that exists, or remove it.",
}

RULE_NAMES = {
    "LEN-FN": "Long function",
    "NEST": "Deep nesting",
    "PARAMS": "Many parameters",
    "FILE-LEN": "Large file",
    "PANIC": "unwrap/expect outside tests",
    "INV-PTR": "Invariant whose enforcement cannot be found",
    "EX-PTR": "Exemplar that no longer exists",
}

def _lines_of(root: Path, path: str) -> list[str]:
    try:
        return (root / path).read_text(encoding="utf-8").split("\n")
    except (OSError, UnicodeDecodeError):
        return []


def debt_findings(lists: list, root: Path, crates: list[Crate], rust_files: list[str]) -> list[dict]:
    """The entries of the configured debt lists that are findings of their own
    (a `[[debt_list]]` with an `id`), each placed at the line it is about.

    The rule itself runs in the repository's tests; this only shows what the
    rule still lets through. `locate` says what an entry is:

    - `function`: `(file, function)`; `pattern` picks the line inside it.
    - `text`: a string to find, quoted, in the file named by `in`.
    - `crate`: a crate's name; `pattern` picks the function in its sources.
    """
    out: list[dict] = []
    by_name = {c.name: c for c in crates}
    for spec, entries in lists:
        if not spec.get("id"):
            continue
        pattern = re.compile(spec["pattern"]) if spec.get("pattern") else None
        locate = spec.get("locate", "function")
        for note, entry in entries:
            path, line, symbol, component = None, 1, entry[-1], None
            if locate == "function" and len(entry) == 2:
                path, symbol = entry
                lines = _lines_of(root, path)
                fn = next((f for f in measure("\n".join(lines), False).functions if f.name == symbol and not f.is_test), None)
                if fn:
                    line = next((i for i in range(fn.line, fn.end_line + 1)
                                 if pattern and pattern.search(lines[i - 1])), fn.line)
            elif locate == "text" and spec.get("in"):
                path = spec["in"]
                line = next((i for i, text in enumerate(_lines_of(root, path), 1) if f'"{entry[0]}"' in text), 1)
            elif locate == "crate" and entry[0] in by_name:
                crate = by_name[entry[0]]
                component, symbol = crate.name, None
                path = crate.dir + "/Cargo.toml"
                for candidate in rust_files if pattern else []:
                    if not candidate.startswith(crate.dir + "/"):
                        continue
                    lines = _lines_of(root, candidate)
                    text = "\n".join(lines)
                    if not pattern.search(text):
                        continue
                    fn = next((f for f in measure(text, True).functions
                               if pattern.search("\n".join(lines[f.line - 1 : f.end_line]))), None)
                    if fn:
                        path, line, symbol = candidate, fn.line, fn.name
                        break
            if path is None:
                continue
            detail = note or spec.get("detail", "").replace("{entry}", entry[0]).replace("{symbol}", symbol or "")
            out.append({"rule": spec["id"], "path": path, "line": line, "symbol": symbol, "component": component,
                        "detail": detail or f"Listed in `{spec.get('const')}` as not yet meeting the rule."})
    return out


# ── Modules and their imports ───────────────────────────────


def module_of(path: str, crate: Crate) -> tuple[str, ...] | None:
    """The module a source file defines, as path segments; `()` is the crate root."""
    prefix = crate.dir + "/src/"
    if not path.startswith(prefix):
        return None
    segments = path[len(prefix) : -3].split("/")
    if segments[-1] == "mod" or (len(segments) == 1 and segments[0] in ("lib", "main")):
        segments = segments[:-1]
    return tuple(segments)


_PATH = re.compile(r"\w+(?:::\w+)*")


def _leading_paths(text: str, at: int) -> list[list[str]]:
    """The module paths written at `text[at:]`: one path, or each item of a `{...}` group."""
    if at < len(text) and text[at] == "{":
        depth, end = 0, at
        for end in range(at, len(text)):
            if text[end] == "{":
                depth += 1
            elif text[end] == "}":
                depth -= 1
                if depth == 0:
                    break
        items, depth, start = [], 0, at + 1
        for i in range(at + 1, end + 1):
            c = text[i]
            if c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
            if (c == "," and depth == 0) or i == end:
                items.append(text[start:i].strip())
                start = i + 1
        found = (_PATH.match(item) for item in items)
        return [m.group(0).split("::") for m in found if m]
    m = _PATH.match(text, at)
    return [m.group(0).split("::")] if m else []


_REF = re.compile(r"\b(crate|super(?:::super)*)::")


def imports_of(masked: str, module: tuple[str, ...], known: set[tuple[str, ...]]) -> set[tuple[str, ...]]:
    """The other modules of the same crate that this module's code names."""
    found = set()
    for m in _REF.finditer(masked):
        if m.group(1) == "crate":
            base: tuple[str, ...] = ()
        else:
            ups = m.group(1).count("super")
            if ups > len(module):
                continue
            base = module[: len(module) - ups]
        for segments in _leading_paths(masked, m.end()):
            for n in range(len(segments), 0, -1):  # the longest prefix that is a module
                target = base + tuple(segments[:n])
                if target in known:
                    found.add(target)
                    break
    return found


# An item the rest of the crate can name: `pub` or `pub(crate)`, not `pub(super)`.
_PUB_ITEM = re.compile(r"\bpub(?:\(crate\))?\s+(?:async\s+)?(?:fn|struct|enum|trait|const|static|type)\s+(\w+)")
_ANY_ITEM = re.compile(r"\b(?:fn|struct|enum|trait|const|static|type)\s+(\w+)")
_GLOB_FROM_PARENT = re.compile(r"\buse\s+super::\*\s*;")


def inherit_parent_imports(mods: dict[tuple[str, ...], str], masked: dict[str, str], edges: dict[str, set[str]]) -> None:
    """A module that says `use super::*;` names everything its parent imports,
    so it depends on what the parent depends on. Parents are done first, so a
    chain of such modules inherits all the way down."""
    for mod in sorted(mods, key=len):
        parent = mods.get(mod[:-1]) if mod else None
        if parent and _GLOB_FROM_PARENT.search(masked[mods[mod]]):
            edges.setdefault(mods[mod], set()).update(edges.get(parent, set()) - {mods[mod]})


def _related(a: tuple[str, ...], b: tuple[str, ...]) -> bool:
    """Whether one module is the other, or its ancestor."""
    n = min(len(a), len(b))
    return a[:n] == b[:n]


def cycles_of(edges: dict[str, set[str]]) -> list[list[str]]:
    """Groups of two or more nodes that all reach each other (Tarjan, iterative)."""
    index, low, on_stack, stack, out = {}, {}, set(), [], []
    counter = 0
    for root in sorted(edges):
        if root in index:
            continue
        work = [(root, iter(sorted(edges.get(root, ()))))]
        index[root] = low[root] = counter
        counter += 1
        stack.append(root)
        on_stack.add(root)
        while work:
            node, it = work[-1]
            advanced = False
            for nxt in it:
                if nxt not in index:
                    index[nxt] = low[nxt] = counter
                    counter += 1
                    stack.append(nxt)
                    on_stack.add(nxt)
                    work.append((nxt, iter(sorted(edges.get(nxt, ())))))
                    advanced = True
                    break
                if nxt in on_stack:
                    low[node] = min(low[node], index[nxt])
            if advanced:
                continue
            work.pop()
            if work:
                low[work[-1][0]] = min(low[work[-1][0]], low[node])
            if low[node] == index[node]:
                group = []
                while True:
                    top = stack.pop()
                    on_stack.discard(top)
                    group.append(top)
                    if top == node:
                        break
                if len(group) > 1:
                    out.append(sorted(group))
    return sorted(out, key=lambda g: (-len(g), g))


# ── Building the report ─────────────────────────────────────


def _distribution(values: list[int], limits: list[int]) -> dict:
    values = sorted(values)
    return {
        "count": len(values),
        **{f"p{p}": percentile(values, p) for p in (50, 75, 90, 95, 99)},
        "max": values[-1] if values else None,
        "over": {str(limit): sum(1 for v in values if v > limit) for limit in limits},
    }


def build(config: Config, crates: list[Crate], root: Path = ROOT) -> dict:
    """Measure the workspace and return the report as plain data."""
    th = config.thresholds
    hist = config.history
    churn_days = hist.get("churn_days", 90)
    coupling_days = hist.get("coupling_days", 180)
    lists = read_debt_lists(config, root)
    # What the repository's own rule tests already list, per built-in rule.
    known: dict[str, set[tuple[str, ...]]] = defaultdict(set)
    for spec, entries in lists:
        if spec.get("marks"):
            known[spec["marks"]].update(tuple(entry) for _, entry in entries)
    names = {**RULE_NAMES, **{s["id"]: s.get("name", s["id"]) for s, _ in lists if s.get("id")}}
    remediation = {**REMEDIATION, **{s["id"]: s.get("remediation", "") for s, _ in lists if s.get("id")}}

    examples = exemplars(config, root)
    kind_of_crate = {c.name: c.kind or None for c in crates}

    # Files and functions.
    files: dict[str, dict] = {}
    masked_text: dict[str, str] = {}
    findings: list[dict] = []
    test_lines: Counter[str] = Counter()
    test_lines_by_functionality: Counter[str] = Counter()
    fn_lines, fn_nesting, fn_params, file_sizes = [], [], [], []

    def add_finding(rule, path, line, symbol, measured, limit, component, known=False, detail=None):
        findings.append(
            {
                "rule_id": rule,
                "rule": names[rule],
                "file": path,
                "line": line,
                "symbol": symbol,
                "measured": measured,
                "limit": limit,
                "component": component,
                "functionality": config.functionality_of(path),
                "known_debt": known,
                "detail": detail,  # what is wrong, for a rule that measures nothing
                "remediation": remediation[rule],
                "example": example_for(examples, kind_of_crate.get(component), rule),
            }
        )

    rust_files = tracked_rust_files(root)
    for path in rust_files:
        crate = crate_of(path, crates)
        if crate is None or matches(path, config.generated):
            continue  # vendored or generated code: nobody writes it by hand
        kind = kind_of(path)
        try:
            text = (root / path).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        m = measure(text, whole_file_is_test=kind == "test")
        if kind == "test":
            test_lines[crate.name] += m.code_lines
            test_lines_by_functionality[config.functionality_of(path) or "unmapped"] += m.code_lines
            continue
        masked_text[path] = mask(text)
        prod_fns = [f for f in m.functions if not f.is_test]
        entry = {
            "path": path,
            "component": crate.name,
            "functionality": config.functionality_of(path),
            "lines": m.lines,
            "code_lines": m.code_lines,
            "functions": len(prod_fns),
            "max_fn_lines": max((f.code_lines for f in prod_fns), default=0),
            "max_nesting": max((f.nesting for f in prod_fns), default=0),
            "churn": 0,
            "commits": 0,
            "fix_commits": 0,
            "fixes": [],  # the latest fix commits, newest first
            "relative_churn": 0.0,
            "hotspot": 0,
            "new_in_window": False,
            "findings": 0,
            "suggestion": None,
        }
        files[path] = entry
        file_sizes.append(m.code_lines)
        for f in prod_fns:
            fn_lines.append(f.code_lines)
            fn_nesting.append(f.nesting)
            fn_params.append(f.params)
            if f.code_lines > th.get("function_lines", 100):
                add_finding("LEN-FN", path, f.line, f.name, f.code_lines, th["function_lines"],
                            crate.name, known=(path, f.name) in known["LEN-FN"])
            if f.nesting > th.get("nesting", 6):
                add_finding("NEST", path, f.line, f.name, f.nesting, th["nesting"], crate.name,
                            known=(path, f.name) in known["NEST"])
            if f.params > th.get("params", 7):
                add_finding("PARAMS", path, f.line, f.name, f.params, th["params"], crate.name,
                            known=(path, f.name) in known["PARAMS"])
        if m.code_lines > th.get("file_lines", 800):
            add_finding("FILE-LEN", path, 1, None, m.code_lines, th["file_lines"], crate.name)
        if m.panicky:
            add_finding("PANIC", path, m.panicky[0], None, len(m.panicky), 0, crate.name)

    for d in debt_findings(lists, root, crates, rust_files):
        owner = crate_of(d["path"], crates)
        add_finding(d["rule"], d["path"], d["line"], d["symbol"], 1, 0,
                    d.get("component") or (owner.name if owner else None), known=True, detail=d["detail"])

    # What the repository says must hold, and the code it says to copy.
    ledger = invariants(config, root)
    for inv in ledger:
        if inv["status"] == BROKEN:
            path = inv["file"] or config.source
            owner = crate_of(path, crates)
            add_finding("INV-PTR", path, 1, inv["symbol"], 1, 0, owner.name if owner else None,
                        detail=f"Invariant \"{inv['name']}\" says a {inv['enforced_by']} enforces it. {inv['problem']}")
    for e in examples:
        if not e["exists"]:
            add_finding("EX-PTR", e["path"], 1, None, 1, 0, None,
                        detail=f"The exemplar for {'any crate' if e['kind'] == '*' else e['kind'] + ' crates'} points at a path that does not exist.")

    per_file = Counter(f["file"] for f in findings)
    for path, n in per_file.items():
        if path in files:  # a conformance test is a test file, not listed among the production files
            files[path]["findings"] = n

    # Churn.
    # A file's first commit is its writing, not a change to it, so it is left
    # out of churn; otherwise every recently added file would rank first.
    first_seen = _first_commit_times(root)
    churn_commits = history(since_days=churn_days, root=root)
    by_component_commits: dict[str, set[str]] = defaultdict(set)
    by_functionality_commits: dict[str, set[str]] = defaultdict(set)
    big_commits: Counter[str] = Counter()
    fix_subject = re.compile(hist.get("fix_pattern", FIX_PATTERN), re.I)
    for c in churn_commits:
        touched: Counter[str] = Counter()
        is_fix = bool(fix_subject.search(c.subject))
        for path, (added, deleted) in c.files.items():
            entry = files.get(path)
            if entry is None or first_seen.get(path) == c.time:
                continue
            entry["churn"] += added + deleted
            entry["commits"] += 1
            if is_fix:
                entry["fix_commits"] += 1
                if len(entry["fixes"]) < 3:
                    entry["fixes"].append({"sha": c.sha[:8], "subject": c.subject})
            touched[entry["component"]] += 1
            by_component_commits[entry["component"]].add(c.sha)
            by_functionality_commits[entry["functionality"] or "unmapped"].add(c.sha)
        for name, n in touched.items():
            if n >= hist.get("big_commit_files", 20):
                big_commits[name] += 1
    for entry in files.values():
        entry["relative_churn"] = round(entry["churn"] / max(entry["lines"], 1), 2)
        entry["hotspot"] = entry["commits"] * entry["code_lines"]
    cutoff = time.time() - churn_days * 86400
    for path, entry in files.items():
        entry["new_in_window"] = first_seen.get(path, 0) >= cutoff

    # Module graphs.
    by_crate = {c.name: c for c in crates}
    items_of: dict[str, set[str]] = {}

    def names_item_of(src: str, dst: str, src_mod: tuple[str, ...], dst_mod: tuple[str, ...]) -> str | None:
        """Whether `src` uses `dst` without importing it by its own path: it
        imports a module that contains `dst` (items are usually re-exported
        upwards) and names a public item `dst` defines. Returns that name."""
        file_module = {p: m for m, p in module_file[files[src]["component"]].items()}
        contains = any(file_module.get(t) and file_module[t] == dst_mod[: len(file_module[t])]
                       for t in file_edges.get(src, ()))
        if not contains:
            return None
        if dst not in items_of:
            items_of[dst] = {n for n in _PUB_ITEM.findall(masked_text[dst]) if len(n) >= 5}
        # A name `src` defines itself is its own, and `.name(` is a method on some value.
        own = set(_ANY_ITEM.findall(masked_text[src]))
        return next((n for n in sorted(items_of[dst] - own)
                     if re.search(rf"(?<![.\w]){n}\b", masked_text[src])), None)

    def defined_by_both(a: str, b: str) -> list[str]:
        """Item names both files define: the mark of two parallel implementations."""
        both = set(_ANY_ITEM.findall(masked_text[a])) & set(_ANY_ITEM.findall(masked_text[b]))
        return sorted(n for n in both if len(n) >= 8)

    module_file: dict[str, dict[tuple[str, ...], str]] = defaultdict(dict)
    for path, entry in files.items():
        mod = module_of(path, by_crate[entry["component"]])
        if mod is not None:
            module_file[entry["component"]][mod] = path
    file_edges: dict[str, set[str]] = defaultdict(set)
    modules_out, cycles_out = [], []
    for name, mods in module_file.items():
        known = set(mods)
        crate_edges: dict[str, set[str]] = defaultdict(set)
        for mod, path in mods.items():
            for target in imports_of(masked_text[path], mod, known):
                if not _related(mod, target):
                    crate_edges[path].add(mods[target])
                file_edges[path].add(mods[target])
        inherit_parent_imports(mods, masked_text, file_edges)
        fan_in: Counter[str] = Counter()
        for src, dsts in crate_edges.items():
            for d in dsts:
                fan_in[d] += 1
        for mod, path in mods.items():
            modules_out.append(
                {
                    "component": name,
                    "module": "::".join(mod) or "(crate root)",
                    "file": path,
                    "fan_out": len(crate_edges.get(path, ())),
                    "fan_in": fan_in.get(path, 0),
                }
            )
        for group in cycles_of(crate_edges):
            cycles_out.append({"component": name, "files": group})

    # Co-change.
    depends = {c.name: set(c.depends_on) | set(c.dev_depends_on) for c in crates}
    revisions: Counter[str] = Counter()
    shared: Counter[tuple[str, str]] = Counter()
    for c in history(since_days=coupling_days, root=root):
        present = sorted(p for p in c.files if p in files)
        for p in present:
            revisions[p] += 1
        if 2 <= len(present) <= hist.get("max_changeset_files", 30):
            for i, a in enumerate(present):
                for b in present[i + 1 :]:
                    shared[(a, b)] += 1
    coupling = []
    for (a, b), n in shared.items():
        ra, rb = revisions[a], revisions[b]
        if n < hist.get("min_shared_revisions", 5) or min(ra, rb) < hist.get("min_revisions", 5):
            continue
        degree = round(100 * n / ((ra + rb) / 2))
        if degree < hist.get("min_coupling_percent", 30):
            continue
        ca, cb = files[a]["component"], files[b]["component"]
        through = None
        if ca == cb:
            ma, mb = module_of(a, by_crate[ca]), module_of(b, by_crate[cb])
            if ma is None or mb is None:
                has_dep = None
            else:
                via = (_related(ma, mb) or b in file_edges.get(a, ()) or a in file_edges.get(b, ())
                       or names_item_of(a, b, ma, mb) or names_item_of(b, a, mb, ma))
                has_dep = bool(via)
                if isinstance(via, str):
                    through = via
        else:
            has_dep = cb in depends[ca] or ca in depends[cb]
        twins = defined_by_both(a, b) if ca == cb else []
        if twins and (has_dep is False or through):
            shown = ", ".join(f"`{t}`" for t in twins[:4]) + (f" and {len(twins) - 4} more" if len(twins) > 4 else "")
            hint = (f"Changed together in {n} commits, and both define {shown}: "
                    "two implementations of the same steps that have to be edited in pairs. "
                    "Move what they share into one place both call.")
        elif has_dep is False:
            hint = (f"Changed together in {n} commits with no import between them: look for a type, "
                    "constant or protocol detail that both repeat, and give it one home.")
        elif through:
            hint = (f"Changed together in {n} commits; one uses `{through}` from the other through a parent module. "
                    "The interface between them may expose detail that should stay on one side.")
        else:
            hint = (f"Changed together in {n} commits: the interface between them may expose detail "
                    "that should stay on one side.")
        coupling.append(
            {
                "a": a, "b": b, "shared": n, "revs_a": ra, "revs_b": rb, "degree": degree,
                "same_component": ca == cb, "components": sorted({ca, cb}),
                "has_dependency": has_dep, "through": through, "defined_by_both": twins, "suggestion": hint,
            }
        )
    coupling.sort(key=lambda p: (p["has_dependency"] is not False, p["same_component"], -p["degree"], -p["shared"]))

    # Suggestions per file.
    by_file_findings: dict[str, list[dict]] = defaultdict(list)
    for f in findings:
        by_file_findings[f["file"]].append(f)
    for path, entry in files.items():
        own = by_file_findings.get(path)
        if own:
            worst = max(own, key=lambda f: (bool(f["detail"]), f["rule_id"] == "LEN-FN", f["measured"]))
            what = f"`{worst['symbol']}`" if worst["symbol"] else "the file"
            entry["suggestion"] = (
                f"{worst['rule']}: " + (worst["detail"] or f"{what} measures {worst['measured']} (limit {worst['limit']}).")
                + f" {worst['remediation']}"
            )
        elif entry["commits"] >= 5:
            entry["suggestion"] = (
                f"Changed in {entry['commits']} commits with no size findings: check that its tests "
                "are strong, since code that changes often is where defects concentrate."
            )

    # Components.
    used_by: dict[str, list[str]] = defaultdict(list)
    for c in crates:
        for d in c.depends_on:
            used_by[d].append(c.name)
    components = []
    for c in crates:
        own_files = [f for f in files.values() if f["component"] == c.name]
        own_findings = [f for f in findings if f["component"] == c.name]
        prod_lines = sum(f["code_lines"] for f in own_files)
        counts = Counter(f["rule_id"] for f in own_findings)
        long_fns = [f for f in own_findings if f["rule_id"] == "LEN-FN"]
        worst = max(long_fns, key=lambda f: f["measured"], default=None)
        known_count = sum(1 for f in own_findings if f["known_debt"])
        # Whether there is anything to act on: debt the repository already
        # lists waits for the next change to that code, it is not a task.
        if own_findings and known_count == len(own_findings):
            status = " All are already listed as known debt: nothing to do now, fix one when you next change that code."
        elif known_count:
            status = f" {known_count} of the {len(own_findings)} findings are already listed as known debt."
        else:
            status = ""
        if worst:
            hint = (f"{len(long_fns)} over the function length limit; the longest is "
                    f"`{worst['symbol']}` in {worst['file']} ({worst['measured']} lines).{status}")
        elif own_findings:
            top = counts.most_common(1)[0]
            hint = f"{names[top[0]]}: {top[1]}; see the findings under Files.{status}"
        elif prod_lines and test_lines[c.name] == 0:
            hint = "No test code found for this crate."
        else:
            hint = None
        components.append(
            {
                "name": c.name, "dir": c.dir, "layer": c.layer or None, "kind": c.kind or None,
                "prod_files": len(own_files), "prod_lines": prod_lines,
                "test_lines": test_lines[c.name],
                "test_ratio": round(test_lines[c.name] / prod_lines, 2) if prod_lines else None,
                "functions": sum(f["functions"] for f in own_files),
                "findings": dict(counts), "findings_total": len(own_findings), "findings_known": known_count,
                "worst_function": (
                    {"file": worst["file"], "line": worst["line"], "name": worst["symbol"],
                     "code_lines": worst["measured"]} if worst else None
                ),
                "external_deps": c.external_deps,
                "depends_on": sorted(c.depends_on), "used_by": sorted(used_by[c.name]),
                "churn": sum(f["churn"] for f in own_files),
                "commits": len(by_component_commits[c.name]),
                "big_commits": big_commits[c.name],
                "functionalities": sorted({f["functionality"] or "unmapped" for f in own_files}),
                "suggestion": hint,
            }
        )
    components.sort(key=lambda c: (-c["findings_total"], -c["churn"], c["name"]))

    # Functionalities.
    names = [n for n, _ in config.functionalities] + ["unmapped"]
    functionalities = []
    for name in names:
        own_files = [f for f in files.values() if (f["functionality"] or "unmapped") == name]
        if not own_files and name == "unmapped":
            continue
        own_findings = [f for f in findings if (f["functionality"] or "unmapped") == name]
        prod_lines = sum(f["code_lines"] for f in own_files)
        hot = sorted(own_files, key=lambda f: -f["relative_churn"])[:3]
        spread = sorted({f["component"] for f in own_files})
        if name == "unmapped":
            hint = "Add these paths to a `[[functionality]]` in the configuration so they are counted under one."
        elif own_findings:
            per_k = round(1000 * len(own_findings) / max(prod_lines, 1), 1)
            hint = f"{per_k} findings per 1,000 code lines."
        else:
            hint = None
        functionalities.append(
            {
                "name": name, "files": len(own_files), "prod_lines": prod_lines,
                "test_lines": test_lines_by_functionality[name],
                "findings_total": len(own_findings),
                "findings": dict(Counter(f["rule_id"] for f in own_findings)),
                "churn": sum(f["churn"] for f in own_files),
                "commits": len(by_functionality_commits[name]),
                "components": spread,
                "hot_files": [f["path"] for f in hot if f["churn"]],
                "suggestion": hint,
            }
        )
    functionalities.sort(key=lambda f: (-f["findings_total"], -f["churn"]))

    calibration = history(max_count=config.change.get("calibration_commits", 100) * 3, root=root)
    norms = size_norms(
        [c for c in calibration if any(kind_of(p) == "prod" for p in c.files)]
        [: config.change.get("calibration_commits", 100)],
        crates,
        config,
    )

    return {
        "schema_version": SCHEMA_VERSION,
        "kind": "code-health",
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "repo_root": root.as_posix(),
        "head": head_info(root),
        "windows": {
            "churn_days": churn_days,
            "coupling_days": coupling_days,
            # Shorter than the windows when the repository's history is young.
            "history_days": int((time.time() - min(first_seen.values(), default=time.time())) // 86400),
        },
        "thresholds": dict(th),
        "notes": NOTES,
        "layers": [layer["name"] for layer in config.layers],
        "totals": {
            "components": len(crates), "prod_files": len(files),
            "prod_lines": sum(f["code_lines"] for f in files.values()),
            "test_lines": sum(test_lines.values()),
            "functions": len(fn_lines), "findings": len(findings),
            "known_debt": sum(1 for f in findings if f["known_debt"]),
        },
        "components": components,
        "files": sorted(files.values(), key=lambda f: (-f["relative_churn"], -f["hotspot"], f["path"])),
        "findings": sorted(findings, key=lambda f: (f["rule_id"], -f["measured"], f["file"])),
        "functionalities": functionalities,
        "invariants": ledger,
        "exemplars": examples,
        "interactions": {
            "crate_edges": [{"from": c.name, "to": d} for c in crates for d in sorted(c.depends_on)],
            "modules": sorted(modules_out, key=lambda m: (-m["fan_out"], -m["fan_in"], m["file"])),
            "cycles": cycles_out,
            "coupling": coupling,
        },
        "distributions": {
            "function_lines": _distribution(fn_lines, [60, 80, 100, 150]),
            "nesting": _distribution(fn_nesting, [4, 5, 6, 7]),
            "params": _distribution(fn_params, [5, 6, 7, 8]),
            "file_lines": _distribution(file_sizes, [400, 500, 800, 1000]),
        },
        "change_sizes": norms,
    }


def _first_commit_times(root: Path) -> dict[str, int]:
    """When each path was first added, from the commits that added files."""
    from .repo import git

    out: dict[str, int] = {}
    time_of = 0
    for line in git("log", "--no-renames", "--diff-filter=A", "--name-only", "--format=%x01%ct", cwd=root).split("\n"):
        if line.startswith("\x01"):
            time_of = int(line[1:])
        elif line:
            out[line] = time_of  # the log runs newest first, so the last write is the oldest
    return out


# ── Markdown ────────────────────────────────────────────────


def _table(headers: list[str], rows: list[list]) -> str:
    def cell(v) -> str:
        return "n/a" if v is None else str(v).replace("|", "\\|")

    lines = ["| " + " | ".join(headers) + " |", "|" + "---|" * len(headers)]
    lines += ["| " + " | ".join(cell(v) for v in row) + " |" for row in rows]
    return "\n".join(lines)


def render_markdown(report: dict, view: str = "all", top: int = 20, component: str | None = None) -> str:
    def keep(item: dict, key: str = "component") -> bool:
        return component is None or item.get(key) == component

    t, w = report["totals"], report["windows"]
    out = [
        "# Code health report",
        "",
        f"Branch `{report['head']['branch']}` at `{report['head']['sha'][:8]}`, generated {report['generated_at']}."
        + (f" Filtered to `{component}`." if component else ""),
        "",
        f"{t['components']} crates, {t['prod_files']} production files, {t['prod_lines']:,} production code lines, "
        f"{t['test_lines']:,} test code lines, {t['functions']:,} functions. "
        f"{t['findings']} findings, of which {t['known_debt']} are already listed as known debt.",
        "",
        "**How to read the numbers**",
        "",
    ]
    out += [f"- {text}" for text in report["notes"].values()]
    out.append("")

    if view in ("all", "components"):
        rows = [
            [c["name"], c["layer"], c["prod_lines"], c["test_ratio"], c["findings_total"],
             c["churn"], c["commits"], c["big_commits"], c["external_deps"],
             len(c["depends_on"]), len(c["used_by"]), c["suggestion"] or ""]
            for c in report["components"] if keep(c, "name")
        ][:top]
        out += [
            "## Components", "",
            f"Sorted by findings, then by lines changed in the last {w['churn_days']} days.", "",
            _table(["Crate", "Layer", "Code lines", "Test/prod", "Findings", "Churn", "Commits",
                    "Big commits", "External deps", "Uses", "Used by", "Suggestion"], rows), "",
        ]

    if view in ("all", "files"):
        rows = [
            [f"`{f['path']}`", f["relative_churn"], f["churn"], f["commits"], f["code_lines"],
             f["max_fn_lines"], f["max_nesting"], f["hotspot"], "new" if f["new_in_window"] else "",
             f["findings"], f["suggestion"] or ""]
            for f in report["files"] if keep(f) and f["commits"] >= 2
        ][:top]
        out += [
            "## Files", "",
            f"Sorted by relative churn over the last {w['churn_days']} days"
            + (f" (the history is only {w['history_days']} days long)" if w["history_days"] < w["churn_days"] else "")
            + ". A file's first commit is not counted as churn, and files changed only once are left out. \"New\" marks a file first committed inside the window.", "",
            _table(["File", "Relative churn", "Churn", "Commits", "Code lines", "Longest fn",
                    "Deepest nesting", "Hotspot (heuristic)", "", "Findings", "Suggestion"], rows), "",
        ]
        rows = [
            [f["rule"], f"`{f['file']}:{f['line']}`", f["symbol"] or "", f["measured"], f["limit"],
             "yes" if f["known_debt"] else "", " ".join(filter(None, [f.get("detail"), f["remediation"]]))]
            for f in report["findings"] if keep(f)
        ]
        out += [f"### Findings ({len(rows)})", ""]
        for rule in dict.fromkeys(f["rule"] for f in report["findings"]):
            own = sorted((r for r in rows if r[0] == rule), key=lambda r: -r[3])
            if own:
                out += [f"**{rule}: {len(own)}**" + (f", top {top} shown" if len(own) > top else ""), "",
                        _table(["Where", "Symbol", "Measured", "Limit", "Known debt", "Suggestion"],
                               [r[1:] for r in own[:top]]), ""]

    if view in ("all", "functionalities"):
        rows = [
            [f["name"], f["files"], f["prod_lines"], f["test_lines"], f["findings_total"], f["churn"],
             f["commits"], len(f["components"]), ", ".join(f"`{p}`" for p in f["hot_files"]),
             f["suggestion"] or ""]
            for f in report["functionalities"]
        ]
        out += [
            "## Functionalities", "",
            _table(["Functionality", "Files", "Code lines", "Test lines", "Findings", "Churn", "Commits",
                    "Crates", "Most-changed files", "Suggestion"], rows), "",
        ]

    if view in ("all", "interactions"):
        inter = report["interactions"]
        pairs = [p for p in inter["coupling"] if component is None or component in p["components"]]
        hidden = [p for p in pairs if p["has_dependency"] is False]
        out += ["## Interactions", "", f"### Files that change together ({len(pairs)} pairs, "
                f"{len(hidden)} with no dependency between them)", "",
                f"Over the last {w['coupling_days']} days. Pairs with no dependency come first.", ""]
        rows = [
            [f"`{p['a']}`", f"`{p['b']}`", p["shared"], f"{p['degree']}%",
             {True: "yes", False: "**no**", None: "n/a"}[p["has_dependency"]],
             "same crate" if p["same_component"] else "across crates", p["suggestion"]]
            for p in pairs[:top]
        ]
        out += [_table(["File", "File", "Shared commits", "Coupling", "Dependency", "Scope", "Suggestion"], rows), ""]
        cycles = [c for c in inter["cycles"] if keep(c)]
        out += [f"### Module cycles ({len(cycles)})", ""]
        if cycles:
            out += [_table(["Crate", "Files in the cycle", "Members"],
                           [[c["component"], len(c["files"]), ", ".join(f"`{p}`" for p in c["files"][:8])
                             + (" ..." if len(c["files"]) > 8 else "")] for c in cycles[:top]]), ""]
        mods = [m for m in inter["modules"] if keep(m)][:top]
        out += ["### Modules that import the most siblings", "",
                _table(["Crate", "Module", "Fan-out", "Fan-in"],
                       [[m["component"], f"`{m['module']}`", m["fan_out"], m["fan_in"]] for m in mods]), ""]
        spread = sorted(report["functionalities"], key=lambda f: -len(f["components"]))[:5]
        out += ["### Functionalities spread across the most crates", "",
                _table(["Functionality", "Crates"], [[f["name"], len(f["components"])] for f in spread]), ""]

    if view == "all" and report.get("invariants"):
        held = {ENFORCED: "yes", BROKEN: "**pointer broken**", PROSE: "no: prose only"}
        rows = [[i["name"], i["enforced_by"], held[i["status"]],
                 f"`{i['file']}`: `{i['symbol']}`" if i["file"] else "", i["problem"] or i["statement"]]
                for i in sorted(report["invariants"], key=lambda i: (i["status"] == ENFORCED, i["name"]))]
        out += ["## Invariants", "", report["notes"]["invariants"], "",
                _table(["Invariant", "Enforced by", "Found", "Where", "Note"], rows), ""]

    if view == "all":
        d = report["distributions"]
        rows = []
        for key, label in (("function_lines", "Function code lines"), ("nesting", "Nesting depth"),
                           ("params", "Parameters"), ("file_lines", "File code lines")):
            v = d[key]
            over = ", ".join(f">{k}: {n}" for k, n in v["over"].items())
            rows.append([label, v["count"], v["p50"], v["p90"], v["p95"], v["p99"], v["max"], over])
        out += ["## Calibration", "",
                "The distributions the thresholds should be chosen from.", "",
                _table(["Measure", "Count", "p50", "p90", "p95", "p99", "Max", "How many exceed"], rows), ""]
        s = report["change_sizes"]
        rows = [[label, s[key]["p50"], s[key]["p75"], s[key]["p90"], s[key]["p95"], s[key]["max"]]
                for key, label in (("prod_files", "Production files"), ("crates", "Crates"),
                                   ("prod_lines", "Production lines changed"),
                                   ("functionalities", "Functionalities"))]
        out += [f"Size of the last {s['commits']} commits that touched production code:", "",
                _table(["Per commit", "p50", "p75", "p90", "p95", "Max"], rows), ""]
    return "\n".join(out)


def file_brief(config: Config, crates: list[Crate], root: Path, path: str) -> tuple[list[str], bool]:
    """What the history says about one file, in a few lines, for whoever is
    about to edit it: how often it changed and was then fixed, what changes
    with it, and what it must keep. Returns the lines, and whether any of
    them is worth interrupting an editor for."""
    hist = config.history
    days = hist.get("coupling_days", 180)
    fix_subject = re.compile(hist.get("fix_pattern", FIX_PATTERN), re.I)
    commits = [c for c in history(since_days=days, root=root) if path in c.files]
    fixes = [c for c in commits if fix_subject.search(c.subject)]
    partners: Counter[str] = Counter()
    for c in commits:
        if len(c.files) <= hist.get("max_changeset_files", 30):
            partners.update(p for p in c.files if p != path and p.endswith(".rs"))
    often = [(p, n) for p, n in partners.most_common(3)
             if n >= 3 and 100 * n >= hist.get("min_coupling_percent", 30) * len(commits)]
    protected = [e["name"] for e in config.change.get("protected", [])
                 if any(glob_regex(g).match(path) for g in e.get("paths", []))]
    debt = []
    for spec, entries in read_debt_lists(config, root):
        for _, entry in entries:
            if entry and entry[0] == path:
                debt.append(f"{spec.get('id') or spec.get('marks') or spec.get('const')}"
                            + (f" `{entry[1]}`" if len(entry) > 1 else ""))
    holds = [i for i in invariants(config, root) if i["file"] == path and i["status"] == ENFORCED]
    crate = crate_of(path, crates)
    example = example_for(exemplars(config, root), crate.kind if crate and crate.kind else None, None)

    head = f"{path}: {config.functionality_of(path) or 'no functionality mapped'}"
    if protected:
        head += f"; protected component: {', '.join(protected)} (state why you change it)"
    out = [head]
    if commits:
        out.append(f"  Changed in {len(commits)} commit(s) over the last {days} days; {len(fixes)} of them were fixes.")
        out += [f"    {c.sha[:8]} {c.subject}" for c in fixes[:3]]
    else:
        out.append(f"  Not changed in the last {days} days.")
    if often:
        out.append("  Usually changes with: " + ", ".join(f"{p} ({n} of {len(commits)})" for p, n in often))
    if debt:
        out.append("  Known debt here: " + "; ".join(debt[:4]) + (f" and {len(debt) - 4} more" if len(debt) > 4 else ""))
    for i in holds[:3]:
        out.append(f"  `{i['symbol']}` here enforces \"{i['name']}\": keep it.")
    if example and example != path:
        out.append(f"  Code to follow for this kind of crate: {example}")
    return out, bool(fixes or often or protected or debt or holds)


def write_viewer(report: dict, change: dict | None, out: Path, lints: dict | None = None,
                 runs: dict | None = None) -> None:
    """Write the viewer page with the data inside it, so it opens from disk."""
    page = VIEWER.read_text(encoding="utf-8")
    payload = json.dumps({"health": report, "change": change, "lints": lints, "runs": runs}).replace("</", "<\\/")
    marker = "<!--EMBEDDED-DATA-->"
    if marker not in page:
        raise ToolError(f"{VIEWER} has no {marker} marker")
    out.write_text(
        page.replace(marker, f'<script id="embedded-data" type="application/json">{payload}</script>'),
        encoding="utf-8",
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Report the state of the code, worst first, with suggestions.")
    parser.add_argument("--view", choices=["all", "components", "files", "functionalities", "interactions"], default="all")
    parser.add_argument("--component", help="only this crate")
    parser.add_argument("--top", type=int, default=20, help="rows per table (default 20)")
    parser.add_argument("--format", choices=["markdown", "json"], default="markdown", help="what to print")
    parser.add_argument("--open", action="store_true", help="open the interactive viewer with this report loaded")
    parser.add_argument("--file", metavar="PATH",
                        help="print what the history says about one file, for whoever is about to edit it, and stop")
    parser.add_argument("--if-notable", action="store_true",
                        help="with --file: print nothing unless the file was fixed before, is protected, "
                        "carries known debt or enforces an invariant")
    parser.add_argument("--change", type=Path, help="a change-check JSON file to load into the viewer as well")
    parser.add_argument("--repo", type=Path, default=None,
                        help="the checkout to measure (default: the one holding this script), "
                        "such as a worktree of another branch")
    parser.add_argument("--config", type=Path, default=None,
                        help="the configuration to use (default: code-health.toml at the root, in .config/ or beside this tool, "
                        "in the measured repository; built-in defaults when it has none)")
    parser.add_argument("--out", type=Path, default=None,
                        help=f"where to write the report (default {OUT_DIR.as_posix()} in the measured repository)")
    args = parser.parse_args(argv)
    try:
        root = repo_root(args.repo) if args.repo else default_root()
        config = load_config(path=find_config(root, args.config))
        out_dir = (args.out or root / OUT_DIR).resolve()
        crates = load_crates(config, root)
        if args.component and args.component not in {c.name for c in crates}:
            raise ToolError(f"no crate named {args.component}")
        if args.file:
            asked = Path(args.file)
            try:
                rel = (asked if asked.is_absolute() else Path.cwd() / asked).resolve().relative_to(root.resolve()).as_posix()
            except ValueError:
                rel = args.file.replace("\\", "/")
            lines, notable = file_brief(config, crates, root, rel)
            if notable or not args.if_notable:
                print("\n".join(lines))
            return 0
        report = build(config, crates, root)
        out_dir.mkdir(parents=True, exist_ok=True)
        (out_dir / "report.json").write_text(json.dumps(report, indent=1), encoding="utf-8")
        markdown = render_markdown(report, args.view, args.top, args.component)
        (out_dir / "report.md").write_text(markdown, encoding="utf-8")
        if args.open:
            change = json.loads(args.change.read_text(encoding="utf-8")) if args.change else None
            # The last lint ratchet run, if there was one: it compiles, so it is not run here.
            lints_file = out_dir / "lints.json"
            lints = json.loads(lints_file.read_text(encoding="utf-8")) if lints_file.is_file() else None
            # What was launched from the change check (agents, probes), if anything was.
            runs_file = root / RUNS_FILE
            runs = read_log(root) if runs_file.is_file() else None  # an unreadable log shows as empty
            write_viewer(report, change, out_dir / "viewer.html", lints, runs)
            webbrowser.open((out_dir / "viewer.html").as_uri())
    except ToolError as e:
        print(f"code-health: {e}", file=sys.stderr)
        return 3
    if args.format == "json":
        sys.stdout.write(json.dumps(report, indent=1))
    else:
        t = report["totals"]
        hidden = sum(1 for p in report["interactions"]["coupling"] if p["has_dependency"] is False)
        print(f"{t['components']} crates, {t['prod_files']} production files, {t['prod_lines']:,} code lines, "
              f"{t['functions']:,} functions")
        print(f"{t['findings']} findings ({t['known_debt']} known debt): "
              + ", ".join(f"{k} {n}" for k, n in Counter(f["rule"] for f in report["findings"]).most_common()))
        print(f"{len(report['interactions']['coupling'])} file pairs change together, {hidden} with no dependency; "
              f"{len(report['interactions']['cycles'])} module cycles")
        print(f"Report: {out_dir / 'report.md'}")
        print(f"Data:   {out_dir / 'report.json'}")
    return 0
