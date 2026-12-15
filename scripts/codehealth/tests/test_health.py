"""The health report's view of history and of the ledger, on a small repository."""

import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from codehealth.health import build, file_brief, main  # noqa: E402
from codehealth.repo import Crate, load_config  # noqa: E402

CONFIG = """
[[functionality]]
name = "Audio"
paths = ["engine/src/**"]

[[change.protected]]
name = "Gain stage"
paths = ["engine/src/gain.rs"]

[[invariant]]
name = "Gain never overflows"
enforced_by = "test"
file = "engine/tests/gain.rs"
symbol = "gain_saturates"

[[invariant]]
name = "Stale"
enforced_by = "type"
file = "engine/src/gain.rs"
symbol = "NoSuchType"

[[exemplar]]
kind = "*"
path = "engine/src/mute.rs"

[[exemplar]]
kind = "*"
rule = "LEN-FN"
path = "engine/src/gone.rs"
"""
CRATES = [Crate(name="engine", dir="engine")]


def git(root: Path, *args: str, when: int | None = None) -> None:
    env = {**os.environ, "GIT_COMMITTER_DATE": f"{when} +0000", "GIT_AUTHOR_DATE": f"{when} +0000"} if when else None
    subprocess.run(["git", *args], cwd=root, check=True, capture_output=True, timeout=60, env=env)


class History(unittest.TestCase):
    def setUp(self):
        self._dir = tempfile.TemporaryDirectory()
        self.addCleanup(self._dir.cleanup)
        self.root = Path(self._dir.name)
        # Each commit an hour after the last: the report tells a file's first
        # commit from a later one by its time, and a test commits within a second.
        self.clock = int(time.time()) - 10 * 3600
        git(self.root, "init", "-q")
        for key, value in (("user.name", "test"), ("user.email", "test@example.invalid"),
                           ("commit.gpgsign", "false"), ("core.autocrlf", "false")):
            git(self.root, "config", key, value)
        self.commit("feat: gain", {"engine/src/gain.rs": "pub fn gain(x: i16) -> i16 {\n    x\n}\n",
                                   "engine/src/mute.rs": "pub fn mute() -> i16 {\n    0\n}\n",
                                   "engine/src/idle.rs": "pub fn idle() {}\n",
                                   "engine/tests/gain.rs": "#[test]\nfn gain_saturates() {\n    assert_eq!(1, 1);\n}\n"})
        for n, subject in enumerate(["feat: double", "fix(gain): overflow", "Fix: sign", "refactor: tidy"]):
            self.commit(subject, {"engine/src/gain.rs": f"pub fn gain(x: i16) -> i16 {{\n    x + {n}\n}}\n",
                                  "engine/src/mute.rs": f"pub fn mute() -> i16 {{\n    {n}\n}}\n"})
        self.config = load_config(CONFIG)

    def commit(self, subject: str, files: dict[str, str]) -> None:
        for path, text in files.items():
            target = self.root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text, encoding="utf-8", newline="\n")
        git(self.root, "add", "-A")
        self.clock += 3600
        git(self.root, "commit", "-q", "-m", subject, when=self.clock)

    def test_the_report_counts_the_fix_commits_of_each_file(self):
        files = {f["path"]: f for f in build(self.config, CRATES, self.root)["files"]}
        gain = files["engine/src/gain.rs"]
        self.assertEqual((gain["commits"], gain["fix_commits"]), (4, 2))
        self.assertEqual([x["subject"] for x in gain["fixes"]], ["Fix: sign", "fix(gain): overflow"])
        self.assertEqual(files["engine/src/idle.rs"]["fix_commits"], 0)

    def test_what_counts_as_a_fix_is_configuration(self):
        self.config.history["fix_pattern"] = "^refactor"
        files = {f["path"]: f for f in build(self.config, CRATES, self.root)["files"]}
        self.assertEqual(files["engine/src/gain.rs"]["fix_commits"], 1)

    def test_a_stale_invariant_and_a_missing_exemplar_are_findings(self):
        report = build(self.config, CRATES, self.root)
        self.assertEqual({i["name"]: i["status"] for i in report["invariants"]},
                         {"Gain never overflows": "enforced", "Stale": "broken"})
        by_rule = {f["rule_id"]: f for f in report["findings"]}
        self.assertEqual(by_rule["INV-PTR"]["file"], "engine/src/gain.rs")
        self.assertIn("NoSuchType", by_rule["INV-PTR"]["detail"])
        self.assertEqual(by_rule["EX-PTR"]["file"], "engine/src/gone.rs")
        # A finding links to the exemplar that exists, not to the one that is gone.
        self.assertEqual(by_rule["INV-PTR"]["example"], "engine/src/mute.rs")

    def test_the_brief_of_a_file_says_what_its_history_holds(self):
        lines, notable = file_brief(self.config, CRATES, self.root, "engine/src/gain.rs")
        text = "\n".join(lines)
        self.assertTrue(notable)
        self.assertIn("Audio; protected component: Gain stage", lines[0])
        self.assertIn("Changed in 5 commit(s)", text)
        self.assertIn("2 of them were fixes", text)
        self.assertIn("Fix: sign", text)
        self.assertIn("Usually changes with: engine/src/mute.rs (4 of 5)", text)  # one commit left mute.rs as it was
        self.assertIn("Code to follow for this kind of crate: engine/src/mute.rs", text)

    def test_the_brief_says_what_a_file_enforces(self):
        lines, notable = file_brief(self.config, CRATES, self.root, "engine/tests/gain.rs")
        self.assertTrue(notable)
        self.assertIn('`gain_saturates` here enforces "Gain never overflows": keep it.', "\n".join(lines))

    def test_a_quiet_file_is_not_notable(self):
        lines, notable = file_brief(self.config, CRATES, self.root, "engine/src/idle.rs")
        self.assertFalse(notable)
        self.assertNotIn("fixes.", "\n".join(lines[2:]))


if __name__ == "__main__":
    unittest.main()
