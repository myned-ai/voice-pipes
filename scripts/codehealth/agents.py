"""Coding agents the change check can call, when a person asks it to.

Two uses, both launched only by an explicit flag:

- A review. The agent that wrote a change is a poor judge of it, so a
  second agent with a fresh context is handed the task, the diff and the
  check's findings, and none of the author's reasoning.
- A follow-up. A design is good when the next change is cheap. A fresh
  agent attempts a scripted next change in a throwaway checkout, and the
  tool counts what it had to touch.

Which agents exist is configuration: one `[[agent]]` per command-line
agent. The prompt holds the diff, which is text nobody vetted, so it is
never put on a command line: it goes to the agent on standard input, or
in a file whose path replaces `{prompt_file}`.
"""

from __future__ import annotations

import json
import re
import tempfile
from pathlib import Path

from .repo import Config, Crate, ToolError, git, load_crates
from .runs import DONE, launch, new_entry, record, save_output, worktree

DIFF_LIMIT = 200_000  # characters of diff handed to a reviewer
DEFAULT_TIMEOUT = 900
VERDICTS = ("approve", "concerns", "reject")


def agents_of(config: Config) -> dict[str, dict]:
    """The configured agents by name, in the order written; the first is the default."""
    out: dict[str, dict] = {}
    for spec in config.raw.get("agent", []):
        name = spec.get("name")
        if not name:
            raise ToolError("an [[agent]] entry has no `name`")
        for key in ("review", "edit"):
            argv = spec.get(key)
            if argv is not None and (not isinstance(argv, list) or not argv or not all(isinstance(a, str) for a in argv)):
                raise ToolError(f"agent \"{name}\": `{key}` must be a list of strings (a command and its arguments)")
        if spec.get("prompt", "stdin") not in ("stdin", "file"):
            raise ToolError(f"agent \"{name}\": `prompt` must be \"stdin\" or \"file\"")
        out[name] = spec
    return out


def pick(config: Config, names: str | None, use: str) -> list[tuple[str, dict]]:
    """The agents named in a comma-separated list, or the default one, that can do `use`."""
    known = agents_of(config)
    if not known:
        raise ToolError("no [[agent]] is configured; add one to the configuration (see scripts/codehealth/README.md)")
    wanted = [n.strip() for n in (names or "").split(",") if n.strip()] or [next(iter(known))]
    out = []
    for name in wanted:
        if name not in known:
            raise ToolError(f"no agent named \"{name}\"; configured: {', '.join(known)}")
        if not known[name].get(use):
            raise ToolError(f"agent \"{name}\" has no `{use}` command")
        out.append((name, known[name]))
    return out


def call(spec: dict, use: str, prompt: str, cwd: Path) -> dict:
    """Hand `prompt` to the agent and wait for it, up to its timeout."""
    argv = list(spec[use])
    timeout = int(spec.get("timeout", DEFAULT_TIMEOUT))
    find = spec.get("find")
    if spec.get("prompt", "stdin") == "stdin":
        return launch(argv, cwd, timeout, stdin_text=prompt, find=find)
    with tempfile.TemporaryDirectory(prefix="code-health-") as folder:
        file = Path(folder) / "prompt.md"
        file.write_text(prompt, encoding="utf-8")
        return launch([a.replace("{prompt_file}", str(file)) for a in argv], cwd, timeout, find=find)


# ── Review ──────────────────────────────────────────────────


def diff_text(change) -> tuple[str, bool]:
    """The change as a unified diff, and whether it was cut to fit."""
    if change.head is not None:
        text = git("diff", "-M", "--no-color", change.base, change.head, cwd=change.root)
    elif change.mode == "staged":
        text = git("diff", "-M", "--no-color", "--cached", cwd=change.root)
    else:
        text = git("diff", "-M", "--no-color", "HEAD", cwd=change.root)
        tracked = set(re.findall(r"^diff --git a/.*? b/(.*)$", text, re.M))
        for f in change.files:  # files git has never been told about
            if f.status == "A" and f.path not in tracked and f.added:
                text += (f"diff --git a/{f.path} b/{f.path}\nnew file\n--- /dev/null\n+++ b/{f.path}\n"
                         + "".join(f"+{line}\n" for _, line in f.added))
    return text[:DIFF_LIMIT], len(text) > DIFF_LIMIT


def review_prompt(report: dict, diff: str, cut: bool) -> str:
    """What a reviewer is told: the task, the findings and the diff, and how to answer."""
    findings = [f for f in report["findings"] if f["action"] != "note"]
    lines = [
        "You are reviewing a code change you did not write. You have not seen the author's reasoning,",
        "and you should not look for it: judge the change by what it does.",
        "",
        "Task the author was given: " + (report.get("task") or "(not stated)"),
        "",
        "Look for, in this order:",
        "1. Behaviour the task did not ask for: edits outside its scope, renamed or removed public items.",
        "2. Bugs: wrong logic, unhandled errors, a lock or a blocking call on an async path.",
        "3. Tests that would pass even if the change were wrong, and behaviour with no test.",
        "4. Existing code that was rewritten when a smaller change would do.",
        "",
        "You may read files of the repository to check a claim. Change nothing.",
        "",
        "A mechanical check already reported these; do not repeat them, but say so if one is mistaken:",
    ]
    lines += [f"- {f['rule_id']} {f['file'] or '(whole change)'}: {f['message']}" for f in findings] or ["- (nothing)"]
    lines += [
        "",
        "End your answer with one JSON object in a ```json block, and nothing after it:",
        '{"verdict": "approve" | "concerns" | "reject",',
        ' "summary": "one or two sentences",',
        ' "findings": [{"file": "path", "line": 12, "severity": "high" | "medium" | "low", "message": "what is wrong and why"}]}',
        "",
        "The diff" + (" (cut: it was longer than this tool hands over, so say what you could not see)" if cut else "") + ":",
        "",
        diff,
    ]
    return "\n".join(lines)


def parse_verdict(text: str) -> dict | None:
    """The reviewer's closing JSON object, or None when it wrote none that can be read."""
    candidates = re.findall(r"```(?:json)?\s*(\{.*?\})\s*```", text, re.S)
    start = text.rfind('{"verdict"')
    if start >= 0:
        candidates.append(text[start:])
    for raw in reversed(candidates):
        try:
            doc, _ = json.JSONDecoder().raw_decode(raw.strip())
        except json.JSONDecodeError:
            continue
        if not isinstance(doc, dict) or doc.get("verdict") not in VERDICTS:
            continue
        findings = []
        for f in doc.get("findings") or []:
            if isinstance(f, dict) and f.get("message"):
                line = f.get("line")
                findings.append({"file": str(f["file"]).replace("\\", "/") if f.get("file") else None,
                                 "line": line if isinstance(line, int) else None,
                                 "severity": f.get("severity") if f.get("severity") in ("high", "medium", "low") else "medium",
                                 "message": str(f["message"])})
        return {"verdict": doc["verdict"], "summary": str(doc.get("summary") or ""), "findings": findings}
    return None


def review(root: Path, config: Config, change, report: dict, names: str | None) -> list[dict]:
    """Ask each named agent to review the change; one log entry per agent."""
    diff, cut = diff_text(change)
    prompt = review_prompt(report, diff, cut)
    out = []
    for name, spec in pick(config, names, "review"):
        entry = new_entry("review", name, root)
        entry.update({"agent": name, "command": spec["review"][0], "fingerprint": report["fingerprint"],
                      "change_mode": report["mode"], "diff_cut": cut})
        done = call(spec, "review", prompt, root)
        entry.update({"status": done["status"], "exit_code": done["exit_code"], "seconds": done["seconds"]})
        save_output(root, entry, done["stdout"] or done["stderr"])
        verdict = parse_verdict(done["stdout"]) if done["status"] == DONE else None
        if verdict:
            entry.update(verdict)
        elif done["status"] == DONE:
            entry["problem"] = "The agent finished without the closing JSON verdict; read its output."
        else:
            entry["problem"] = (done["stderr"].strip() or done["stdout"].strip())[-400:] or None
        record(root, entry)
        out.append(entry)
    return out


# ── Follow-up ───────────────────────────────────────────────


def followups_of(config: Config) -> dict[str, dict]:
    out = {}
    for spec in config.raw.get("followup", []):
        if not spec.get("name") or not spec.get("task"):
            raise ToolError("a [[followup]] entry needs a `name` and a `task`")
        out[spec["name"]] = spec
    return out


def followup(root: Path, config: Config, crates: list[Crate], scenario: dict, agent: str | None) -> dict:
    """Let an agent attempt `scenario` on a throwaway checkout of HEAD and
    measure what it touched. The checkout is removed; nothing reaches this tree."""
    from .change import check, read_change  # the check imports this module on demand

    name, spec = pick(config, agent, "edit")[0]
    entry = new_entry("followup", scenario["name"], root)
    entry.update({"agent": name, "command": spec["edit"][0], "task": scenario["task"]})
    prompt = "\n".join([
        "Make this change in the repository you are in:",
        "",
        scenario["task"],
        "",
        "Make the smallest change that does it properly, with a test. Do not commit, and do not",
        "edit rule files, lint configuration or CI. Stop when the change is written.",
    ])
    with worktree(root, "HEAD") as checkout:
        done = call(spec, "edit", prompt, checkout)
        entry.update({"status": done["status"], "exit_code": done["exit_code"], "seconds": done["seconds"]})
        save_output(root, entry, done["stdout"] or done["stderr"])
        if done["status"] != DONE:
            entry["problem"] = (done["stderr"].strip() or done["stdout"].strip())[-400:] or None
        else:
            # The crates as they are after the agent's edit: one it created counts too.
            try:
                after = load_crates(config, checkout)
            except ToolError:
                after = crates  # it left a manifest cargo cannot read; the check command will say so
            report = check(read_change(checkout, False, None, None), config, after, [])
            s = report["summary"]
            entry["touched"] = {
                "files": s["files"], "prod_files": s["prod_files"], "crates": s["crates"],
                "new_crates": sorted({c.name for c in after} - {c.name for c in crates}),
                "prod_lines": s["prod_lines"], "test_lines": s["test_lines"],
                "functionalities": report["functionalities"],
                "protected": sorted(report["protected"]),
                "refactoring_score": report["refactoring"]["score"],
                "paths": [f["path"] for f in report["files"]][:60],
            }
            entry["check_status"] = report["status"]
            if not s["files"]:
                entry["problem"] = "The agent finished and changed nothing."
            if scenario.get("check"):
                built = launch(list(scenario["check"]), checkout, int(scenario.get("check_timeout", 900)))
                entry["builds"] = built["status"] == DONE
                if not entry["builds"]:
                    entry["build_output"] = (built["stderr"] or built["stdout"])[-1500:]
    record(root, entry)
    return entry


def render(entry: dict) -> str:
    """One run as a few lines of text."""
    took = f" in {entry['seconds']}s" if entry.get("seconds") is not None else ""
    head = f"  {entry['type']} by {entry.get('agent', entry['name'])}: {entry['status'].replace('_', ' ')}{took}"
    out = [head]
    if entry["type"] == "review" and entry.get("verdict"):
        out[0] += f", verdict {entry['verdict']}"
        if entry.get("summary"):
            out.append(f"      {entry['summary']}")
        for f in entry.get("findings", []):
            where = (f["file"] or "(whole change)") + (f":{f['line']}" if f["line"] else "")
            out.append(f"      [{f['severity']}] {where}: {f['message']}")
    if entry["type"] == "followup" and entry.get("touched"):
        t = entry["touched"]
        out.append(f"      \"{entry['name']}\" took {t['prod_files']} production files in {t['crates']} crates, "
                   f"{t['prod_lines']} production lines, {t['test_lines']} test lines"
                   + (f"; protected: {', '.join(t['protected'])}" if t["protected"] else "")
                   + ({True: "; it builds", False: "; it does not build", None: ""}[entry.get("builds")]) + ".")
    if entry.get("problem"):
        out.append(f"      {entry['problem']}")
    if entry.get("output_file"):
        out.append(f"      output: {entry['output_file']}")
    return "\n".join(out)
