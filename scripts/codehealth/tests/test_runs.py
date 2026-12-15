"""What the change check launches: agents, follow-ups and probes, each with a stand-in command.

Every test builds a small git repository. The "agent" is a Python script, so
the tests prove the plumbing (the prompt reaches it on standard input, its
answer is read, a hang is stopped, a missing command is recorded) and say
nothing about any real agent.
"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from codehealth import agents, probe  # noqa: E402
from codehealth.change import check, read_change  # noqa: E402
from codehealth.repo import Crate, ToolError, load_config  # noqa: E402
from codehealth.runs import DONE, FAILED, NOT_INSTALLED, TIMED_OUT, launch, locate, read_log  # noqa: E402

CRATES = [Crate(name="engine", dir="engine", layer="Engine")]
ROOMY = {key: {"norm": 1000} for key in ("prod_files", "crates", "prod_lines", "functionalities")}

REVIEWER = '''
import sys
prompt = sys.stdin.read()
seen = "gain.rs" in prompt and "Task the author was given: Double the gain" in prompt
print("I read the change.")
print("```json")
print('{"verdict": "concerns", "summary": "saw the diff: %s", "findings": '
      '[{"file": "engine/src/gain.rs", "line": 2, "severity": "high", "message": "overflows at i16::MAX"}]}' % seen)
print("```")
'''
EDITOR = '''
import pathlib, sys
task = sys.stdin.read()
pathlib.Path("engine/src/gain.rs").write_text("pub fn gain(x: i16) -> i16 {\\n    x.saturating_mul(3)\\n}\\n", newline="\\n")
pathlib.Path("engine/src/extra.rs").write_text("pub fn extra() -> u8 {\\n    1\\n}\\n", newline="\\n")
print("done:", task.count("Triple the gain"))
'''
PROBE = "import json; print('warming up'); print(json.dumps({'latency_ms': float(open('value.txt').read()), 'frames': {'sent': 3}, 'gone': None}))"


def git(root: Path, *args: str) -> None:
    subprocess.run(["git", *args], cwd=root, check=True, capture_output=True, timeout=60)


class Launched(unittest.TestCase):
    def setUp(self):
        self._dir = tempfile.TemporaryDirectory()
        self.addCleanup(self._dir.cleanup)
        self.root = Path(self._dir.name) / "repo"
        self.root.mkdir()
        self.tools = Path(self._dir.name) / "tools"
        self.tools.mkdir()
        git(self.root, "init", "-q")
        for key, value in (("user.name", "test"), ("user.email", "test@example.invalid"),
                           ("commit.gpgsign", "false"), ("core.autocrlf", "false")):
            git(self.root, "config", key, value)
        self.write("Cargo.toml", '[workspace]\nmembers = ["engine"]\n')
        self.write("engine/Cargo.toml", '[package]\nname = "engine"\n')
        self.write("engine/src/gain.rs", "pub fn gain(x: i16) -> i16 {\n    x\n}\n")
        self.write("value.txt", "10\n")
        self.write(".gitignore", "target/\n")
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "-m", "base")

    def write(self, path: str, text: str) -> None:
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8", newline="\n")

    def tool(self, name: str, source: str) -> list[str]:
        file = self.tools / name
        file.write_text(source, encoding="utf-8")
        return [sys.executable, str(file)]

    def config(self, text: str):
        return load_config(text)

    def agent_config(self, review=None, edit=None, **extra):
        spec = {"name": "stand-in", **extra}
        if review:
            spec["review"] = review
        if edit:
            spec["edit"] = edit
        config = load_config("")
        config.raw["agent"] = [spec]
        return config

    def changed(self, config, task="Double the gain"):
        self.write("engine/src/gain.rs", "pub fn gain(x: i16) -> i16 {\n    x * 2\n}\n")
        change = read_change(self.root, False, None, None)
        return change, check(change, config, CRATES, [], ROOMY, task=task)

    # ── Launching a command ─────────────────────────────────

    def test_a_command_that_finishes_is_done_and_one_that_exits_badly_failed(self):
        self.assertEqual(launch([sys.executable, "-c", "print('hi')"], self.root, 30)["status"], DONE)
        bad = launch([sys.executable, "-c", "import sys; sys.exit(3)"], self.root, 30)
        self.assertEqual((bad["status"], bad["exit_code"]), (FAILED, 3))

    def test_a_command_that_hangs_is_stopped_at_its_time_limit(self):
        hung = launch([sys.executable, "-c", "import time; time.sleep(60)"], self.root, 2)
        self.assertEqual(hung["status"], TIMED_OUT)
        self.assertLess(hung["seconds"], 30)

    def test_a_command_that_is_not_on_this_machine_is_recorded_as_such(self):
        missing = launch(["no-such-agent-on-any-path"], self.root, 5)
        self.assertEqual(missing["status"], NOT_INSTALLED)

    def test_a_command_off_the_path_is_found_by_its_patterns_newest_first(self):
        import os

        for version, age in (("1.0", 200), ("1.2", 100)):
            folder = self.tools / f"ext-{version}"
            folder.mkdir()
            program = folder / "agent-off-path.exe"
            program.write_bytes(b"")
            stamp = program.stat().st_mtime - age
            os.utime(program, (stamp, stamp))
        pattern = [str(self.tools / "ext-*" / "agent-off-path.exe")]
        self.assertIn("ext-1.2", locate("agent-off-path", pattern))
        self.assertIsNone(locate("agent-off-path", [str(self.tools / "nowhere-*" / "x")]))
        missing = launch(["agent-off-path"], self.root, 5, find=[str(self.tools / "nowhere-*" / "x")])
        self.assertEqual(missing["status"], NOT_INSTALLED)
        self.assertIn("find", missing["stderr"])

    # ── Review ──────────────────────────────────────────────

    def test_a_review_hands_the_agent_the_task_and_the_diff_and_reads_its_verdict(self):
        config = self.agent_config(review=self.tool("reviewer.py", REVIEWER))
        change, report = self.changed(config)
        (entry,) = agents.review(self.root, config, change, report, None)
        self.assertEqual((entry["status"], entry["verdict"]), (DONE, "concerns"))
        self.assertEqual(entry["summary"], "saw the diff: True")
        self.assertEqual(entry["findings"], [{"file": "engine/src/gain.rs", "line": 2, "severity": "high",
                                             "message": "overflows at i16::MAX"}])
        self.assertEqual(entry["fingerprint"], report["fingerprint"])
        (logged,) = read_log(self.root)["runs"]
        self.assertEqual((logged["type"], logged["agent"], logged["status"]), ("review", "stand-in", DONE))
        self.assertTrue((self.root / logged["output_file"]).is_file())

    def test_the_review_prompt_leaves_out_the_authors_reasons(self):
        config = self.agent_config(review=["x"])
        _, report = self.changed(config)
        report["stated_reasons"] = [{"path": "*", "rule": None, "why": "SECRET-REASON", "source": "notes file"}]
        self.assertNotIn("SECRET-REASON", agents.review_prompt(report, "the diff", False))

    def test_a_prompt_given_as_a_file_never_reaches_the_command_line(self):
        config = self.agent_config(review=[sys.executable, "-c",
                                           "import sys; print(open(sys.argv[1]).read().count('gain.rs') > 0, len(sys.argv))",
                                           "{prompt_file}"], prompt="file")
        change, report = self.changed(config)
        (entry,) = agents.review(self.root, config, change, report, None)
        self.assertEqual(entry["output"].split(), ["True", "2"])
        self.assertIn("without the closing JSON verdict", entry["problem"])

    def test_an_agent_that_is_not_installed_is_logged_and_the_check_goes_on(self):
        config = self.agent_config(review=["no-such-agent-on-any-path", "-p"])
        change, report = self.changed(config)
        (entry,) = agents.review(self.root, config, change, report, None)
        self.assertEqual(entry["status"], NOT_INSTALLED)
        self.assertNotIn("verdict", entry)
        self.assertEqual(read_log(self.root)["runs"][0]["status"], NOT_INSTALLED)

    def test_an_agent_that_hangs_is_stopped_and_logged(self):
        config = self.agent_config(review=[sys.executable, "-c", "import time; time.sleep(60)"], timeout=2)
        change, report = self.changed(config)
        (entry,) = agents.review(self.root, config, change, report, None)
        self.assertEqual(entry["status"], TIMED_OUT)

    def test_naming_an_agent_that_is_not_configured_is_an_error(self):
        config = self.agent_config(review=["x"])
        with self.assertRaises(ToolError):
            agents.pick(config, "other", "review")
        with self.assertRaises(ToolError):
            agents.pick(config, None, "edit")  # it has no edit command
        with self.assertRaises(ToolError):
            agents.pick(load_config(""), None, "review")  # none configured

    def test_a_verdict_is_read_only_when_it_is_one(self):
        self.assertIsNone(agents.parse_verdict("looks fine to me"))
        self.assertIsNone(agents.parse_verdict('```json\n{"verdict": "maybe"}\n```'))
        bare = agents.parse_verdict('text {"verdict": "approve", "summary": "ok", "findings": []}')
        self.assertEqual(bare, {"verdict": "approve", "summary": "ok", "findings": []})

    # ── Follow-up ───────────────────────────────────────────

    def test_a_followup_measures_what_the_agent_touched_and_leaves_this_tree_alone(self):
        config = self.agent_config(edit=self.tool("editor.py", EDITOR))
        scenario = {"name": "triple", "task": "Triple the gain",
                    "check": [sys.executable, "-c", "import pathlib, sys; sys.exit(0 if pathlib.Path('engine/src/extra.rs').is_file() else 1)"]}
        entry = agents.followup(self.root, config, CRATES, scenario, None)
        self.assertEqual(entry["status"], DONE)
        self.assertEqual((entry["touched"]["prod_files"], entry["touched"]["crates"]), (2, 1))
        self.assertEqual(sorted(entry["touched"]["paths"]), ["engine/src/extra.rs", "engine/src/gain.rs"])
        self.assertIs(entry["builds"], True)
        self.assertEqual(entry["output"].strip(), "done: 1")
        self.assertFalse((self.root / "engine/src/extra.rs").exists())
        self.assertEqual((self.root / "engine/src/gain.rs").read_text(encoding="utf-8"), "pub fn gain(x: i16) -> i16 {\n    x\n}\n")
        worktrees = subprocess.run(["git", "worktree", "list"], cwd=self.root, capture_output=True, text=True, check=True).stdout
        self.assertEqual(len(worktrees.strip().splitlines()), 1)

    def test_a_followup_counts_a_crate_the_agent_created(self):
        maker = self.tool("maker.py", "import pathlib\n"
                          "pathlib.Path('codec/src').mkdir(parents=True)\n"
                          "pathlib.Path('codec/Cargo.toml').write_text('[package]\\nname = \"codec\"\\nversion = \"0.1.0\"\\nedition = \"2021\"\\n')\n"
                          "pathlib.Path('codec/src/lib.rs').write_text('pub fn decode() -> u8 {\\n    1\\n}\\n')\n"
                          "pathlib.Path('Cargo.toml').write_text('[workspace]\\nmembers = [\"engine\", \"codec\"]\\nresolver = \"2\"\\n')\n")
        self.write("engine/Cargo.toml", '[package]\nname = "engine"\nversion = "0.1.0"\nedition = "2021"\n')
        self.write("engine/src/lib.rs", "pub mod gain;\n")
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "-m", "a real workspace")
        entry = agents.followup(self.root, self.agent_config(edit=maker), CRATES, {"name": "codec", "task": "Add a codec"}, None)
        self.assertEqual(entry["touched"]["new_crates"], ["codec"])
        self.assertEqual(entry["touched"]["crates"], 1)  # the new crate; the workspace manifest belongs to none

    def test_the_diff_handed_to_a_reviewer_includes_files_git_has_never_seen(self):
        self.write("engine/src/fresh.rs", "pub fn fresh() {}\n")
        text, cut = agents.diff_text(read_change(self.root, False, None, None))
        self.assertIn("+++ b/engine/src/fresh.rs\n+pub fn fresh() {}", text)
        self.assertFalse(cut)

    def test_a_probe_of_a_commit_runs_on_that_commit_not_on_the_working_tree(self):
        self.write("value.txt", "12\n")
        git(self.root, "commit", "-q", "-am", "slower")
        self.write("value.txt", "99\n")  # uncommitted, and not part of the commit under review
        change = read_change(self.root, False, None, "HEAD")
        entry = probe.run_probe(self.root, {"name": "latency", "command": [sys.executable, "-c", PROBE]}, change.base, change.head)
        row = next(r for r in entry["metrics"] if r["key"] == "latency_ms")
        self.assertEqual((row["base"]["median"], row["head"]["median"]), (10.0, 12.0))

    def test_a_followup_whose_agent_changes_nothing_says_so(self):
        config = self.agent_config(edit=[sys.executable, "-c", "print('nothing to do')"])
        entry = agents.followup(self.root, config, CRATES, {"name": "noop", "task": "Do it"}, None)
        self.assertEqual(entry["problem"], "The agent finished and changed nothing.")

    # ── Probes ──────────────────────────────────────────────

    def test_a_probe_compares_the_numbers_before_and_after_the_change(self):
        self.write("value.txt", "12\n")
        spec = {"name": "latency", "command": [sys.executable, "-c", PROBE], "exact": ["latency_ms"]}
        entry = probe.run_probe(self.root, spec, "HEAD")
        self.assertEqual(entry["status"], DONE)
        rows = {r["key"]: r for r in entry["metrics"]}
        self.assertEqual((rows["latency_ms"]["base"]["median"], rows["latency_ms"]["head"]["median"]), (10.0, 12.0))
        self.assertEqual((rows["latency_ms"]["verdict"], rows["latency_ms"]["percent"]), ("changed", 20.0))
        self.assertEqual(rows["frames.sent"]["verdict"], "same")
        self.assertNotIn("gone", rows)  # null is not measured, and is not a zero
        self.assertEqual(read_log(self.root)["runs"][0]["type"], "probe")

    def test_one_run_a_side_cannot_tell_a_change_from_noise(self):
        (row,) = probe.compare({"ms": [10.0]}, {"ms": [12.0]}, [])
        self.assertEqual(row["verdict"], "unknown")

    def test_overlapping_runs_are_noise_and_separated_runs_are_a_change(self):
        (noisy,) = probe.compare({"ms": [10.0, 11.0, 13.0]}, {"ms": [12.0, 12.5, 14.0]}, [])
        self.assertEqual(noisy["verdict"], "noise")
        (moved,) = probe.compare({"ms": [10.0, 11.0, 12.0]}, {"ms": [20.0, 21.0, 22.0]}, [])
        self.assertEqual(moved["verdict"], "changed")

    def test_a_number_on_one_side_only_is_missing_or_new_never_zero(self):
        rows = {r["key"]: r for r in probe.compare({"old": [1.0]}, {"fresh": [2.0]}, [])}
        self.assertEqual((rows["old"]["verdict"], rows["old"]["head"], rows["old"]["delta"]), ("missing", None, None))
        self.assertEqual((rows["fresh"]["verdict"], rows["fresh"]["base"]), ("new", None))

    def test_a_probe_that_prints_no_json_fails_with_a_reason(self):
        entry = probe.run_probe(self.root, {"name": "bad", "command": [sys.executable, "-c", "print('hello')"]}, "HEAD")
        self.assertEqual(entry["status"], FAILED)
        self.assertIn("printed no JSON", entry["problem"])

    def test_the_log_is_what_the_viewer_reads(self):
        probe.run_probe(self.root, {"name": "bad", "command": ["no-such-agent-on-any-path"]}, "HEAD")
        doc = json.loads((self.root / "target/code-health/runs.json").read_text(encoding="utf-8"))
        self.assertEqual((doc["schema_version"], doc["kind"], doc["runs"][0]["status"]), (1, "runs", NOT_INSTALLED))


if __name__ == "__main__":
    unittest.main()
