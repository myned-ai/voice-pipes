"""What a repository says must hold, and what actually holds it.

Two hand-written lists from the configuration, each entry checked against
the tree so that it cannot quietly go stale:

- `[[invariant]]`: a rule of the project and what enforces it: a type, a
  lint, a test, or only prose. The compiler and the tests are the feedback
  an author cannot skip, so the list shows which rules still depend on
  somebody reading a document.
- `[[exemplar]]`: the code to copy for one kind of crate or one rule.
"""

from __future__ import annotations

import re
from pathlib import Path

from .repo import Config, ToolError

ENFORCERS = ("type", "lint", "test", "check", "prose")
ENFORCED, BROKEN, PROSE = "enforced", "broken", "prose"


def _has_symbol(text: str, symbol: str) -> bool:
    return bool(re.search(r"(?<![\w])" + re.escape(symbol) + r"(?![\w])", text))


def _read(root: Path, path: str) -> str | None:
    try:
        return (root / path).read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return None


def invariants(config: Config, root: Path) -> list[dict]:
    """Each `[[invariant]]` with whether what it points at is still there.

    `enforced_by` is one of type, lint, test, check or prose. All but prose
    name a `file` and a `symbol` (a type, a lint or configuration key, a test
    function) that must be found in it.
    """
    out = []
    for spec in config.raw.get("invariant", []):
        name = spec.get("name")
        by = spec.get("enforced_by", "prose")
        if not name:
            raise ToolError("an [[invariant]] entry has no `name`")
        if by not in ENFORCERS:
            raise ToolError(f"invariant \"{name}\": enforced_by is \"{by}\"; it must be one of {', '.join(ENFORCERS)}")
        entry = {"name": name, "statement": spec.get("statement", ""), "enforced_by": by,
                 "file": spec.get("file"), "symbol": spec.get("symbol"), "status": PROSE, "problem": None}
        if by != "prose":
            if not entry["file"] or not entry["symbol"]:
                entry["status"], entry["problem"] = BROKEN, "It names no `file` and `symbol` to check."
            else:
                text = _read(root, entry["file"])
                if text is None:
                    entry["status"], entry["problem"] = BROKEN, f"{entry['file']} does not exist."
                elif not _has_symbol(text, entry["symbol"]):
                    entry["status"], entry["problem"] = BROKEN, f"`{entry['symbol']}` is not in {entry['file']}."
                else:
                    entry["status"] = ENFORCED
                    entry["line"] = next((n for n, line in enumerate(text.split("\n"), 1)
                                          if _has_symbol(line, entry["symbol"])), 1)
        out.append(entry)
    return out


def exemplars(config: Config, root: Path) -> list[dict]:
    """Each `[[exemplar]]` with whether its path still exists.

    `kind` is a crate kind (`stt`), or `*` for any crate; `rule` narrows it
    to the findings of one rule.
    """
    out = []
    for spec in config.raw.get("exemplar", []):
        if not spec.get("path"):
            raise ToolError("an [[exemplar]] entry has no `path`")
        out.append({"kind": spec.get("kind", "*"), "rule": spec.get("rule"), "path": spec["path"],
                    "note": spec.get("note", ""), "exists": (root / spec["path"]).exists()})
    return out


def example_for(found: list[dict], kind: str | None, rule: str | None) -> str | None:
    """The exemplar to show beside a finding: the most specific one that exists."""
    best, best_score = None, -1
    for e in found:
        if not e["exists"]:
            continue
        if e["rule"] and e["rule"] != rule:
            continue
        if e["kind"] != "*" and e["kind"] != kind:
            continue
        score = 2 * bool(e["rule"]) + (e["kind"] != "*")
        if score > best_score:
            best, best_score = e["path"], score
    return best
