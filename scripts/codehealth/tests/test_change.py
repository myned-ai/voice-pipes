"""The change check: each rule is shown firing on a violation and staying quiet without one.

Every test builds a small git repository, makes a change in it and checks it.
"""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from codehealth.change import (  # noqa: E402
    check,
    lock_tests,
    read_design,
    read_lock,
    unlock_tests,
    formatting_only,
    parse_diff,
    read_change,
    read_notes,
    render_mermaid,
    render_text,
    weak_test,
)
from codehealth.repo import Crate, ToolError, load_config  # noqa: E402
from codehealth.source import measure  # noqa: E402

CONFIG = """
[generated]
paths = ["**/generated/**"]

[[functionality]]
name = "Audio"
paths = ["engine/src/audio/**"]

[[functionality]]
name = "Transport"
paths = ["engine/src/transport/**"]

[change]
untested_lines = 5
rule_files = ["clippy.toml", "scripts/**", "rules.rs"]
additive_rule_files = ["rules.rs"]
protected_lints = ["unsafe_code", "disallowed_methods"]
protected_in_production = ["expect_used"]
"""

CRATES = [Crate(name="engine", dir="engine", layer="Engine"), Crate(name="sdk", dir="sdk", layer="Contracts")]

# Limits no small fixture reaches, so that size never fires by accident.
ROOMY = {key: {"norm": 1000} for key in ("prod_files", "crates", "prod_lines", "functionalities")}

BASE = {
    "Cargo.toml": '[workspace]\nmembers = ["engine", "sdk"]\n\n[workspace.lints.clippy]\nall = "warn"\n',
    "clippy.toml": "too-many-lines-threshold = 100\n",
    "engine/Cargo.toml": '[package]\nname = "engine"\n\n[dependencies]\nserde = "1"\n',
    "engine/src/audio/gain.rs": "pub fn gain(x: i16) -> i16 {\n    x\n}\n\npub fn mute() -> i16 {\n    0\n}\n",
    "engine/src/transport/wire.rs": "pub fn encode(x: u8) -> u8 {\n    x\n}\n",
    "engine/src/audio/tests/gain.rs": (
        "#[test]\nfn gain_is_identity() {\n    assert_eq!(gain(3), 3);\n}\n\n"
        "#[test]\nfn mute_is_zero() {\n    assert_eq!(mute(), 0);\n}\n"
    ),
    "README.md": "one\ntwo\n",
    "rules.rs": (
        "const MAX: usize = 100;\n\nconst LONG: &[&str] = &[\n    \"a\",\n    \"b\",\n];\n\n"
        "#[test]\nfn a_rule() {\n    assert!(MAX > 0);\n}\n"
    ),
}


def git(root: Path, *args: str) -> None:
    subprocess.run(["git", *args], cwd=root, check=True, capture_output=True, timeout=60)


class Repo(unittest.TestCase):
    def setUp(self):
        self._dir = tempfile.TemporaryDirectory()
        self.addCleanup(self._dir.cleanup)
        self.root = Path(self._dir.name)
        git(self.root, "init", "-q")
        for key, value in (("user.name", "test"), ("user.email", "test@example.invalid"),
                           ("commit.gpgsign", "false"), ("core.autocrlf", "false")):
            git(self.root, "config", key, value)
        for path, text in BASE.items():
            self.write(path, text)
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "-m", "base")
        self.config = load_config(CONFIG)

    def write(self, path: str, text: str) -> None:
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8", newline="\n")

    def report(self, scope=(), norms=ROOMY, **kwargs):
        change = read_change(self.root, kwargs.get("staged", False), kwargs.get("base"), kwargs.get("commit"))
        return check(change, self.config, CRATES, list(scope), norms)

    def rules(self, **kwargs) -> list[str]:
        return sorted({f["rule_id"] for f in self.report(**kwargs)["findings"]})

    # ── A clean change ──────────────────────────────────────

    def test_a_small_tested_change_passes(self):
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"].replace("    x\n", "    x.saturating_mul(2)\n"))
        self.write("engine/src/audio/tests/gain.rs", BASE["engine/src/audio/tests/gain.rs"]
                   + "\n#[test]\nfn gain_doubles() {\n    assert_eq!(gain(2), 4);\n}\n")
        report = self.report()
        self.assertEqual(report["findings"], [])
        self.assertEqual((report["status"], report["exit_code"]), ("PASS", 0))
        self.assertEqual(report["summary"]["prod_files"], 1)
        self.assertEqual(report["summary"]["prod_lines"], 2)  # one line out, one in
        self.assertEqual(report["functionalities"], ["Audio"])

    def test_no_change_passes(self):
        self.assertEqual(self.report()["status"], "PASS")

    # ── Size and scope ──────────────────────────────────────

    def test_a_change_past_the_norm_asks(self):
        self.write("engine/src/audio/gain.rs", "pub fn gain(x: i16) -> i16 {\n    x + 1\n}\n\npub fn mute() -> i16 {\n    0\n}\n")
        tight = {**ROOMY, "prod_lines": {"norm": 1}}
        report = self.report(norms=tight)
        self.assertEqual([f["rule_id"] for f in report["findings"]], ["SCOPE-001"])
        self.assertEqual(report["exit_code"], 2)

    def test_a_whitespace_only_edit_beside_a_real_one_is_fixable(self):
        self.write("engine/src/transport/wire.rs", "pub fn encode(x: u8) -> u8 {\n        x\n}\n")
        self.write("README.md", "one\ntwo\nthree\n")
        report = self.report()
        found = [f for f in report["findings"] if f["rule_id"] == "SCOPE-002"]
        self.assertEqual([f["file"] for f in found], ["engine/src/transport/wire.rs"])
        self.assertEqual(report["exit_code"], 1)

    def test_a_change_that_is_all_formatting_is_not_flagged(self):
        self.write("engine/src/transport/wire.rs", "pub fn encode(x: u8) -> u8 {\n        x\n}\n")
        self.assertNotIn("SCOPE-002", self.rules())

    def test_moved_lines_in_prose_are_a_real_edit(self):
        self.assertEqual(formatting_only("a\nb\n", "b\na\n", rust=True), "reordering")
        self.assertIsNone(formatting_only("a\nb\n", "b\na\n", rust=False))
        self.assertEqual(formatting_only("a  b\n", "a b\n", rust=False), "whitespace")

    def test_a_renamed_public_item_asks(self):
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"].replace("pub fn mute()", "pub fn silence()"))
        found = [f for f in self.report()["findings"] if f["rule_id"] == "SCOPE-003"]
        self.assertEqual(len(found), 1)
        self.assertIn("`mute`", found[0]["message"])

    # ── Off, report, enforce ────────────────────────────────

    def run_check(self, *args: str) -> tuple[int, str]:
        import contextlib
        import io
        import os
        from unittest import mock

        from codehealth.change import main

        out = io.StringIO()
        env = {k: v for k, v in os.environ.items() if k != "CODE_HEALTH_MODE"}
        with contextlib.redirect_stdout(out), mock.patch.dict(os.environ, env, clear=True), \
                mock.patch("codehealth.change.load_crates", return_value=CRATES):
            code = main(["--repo", str(self.root), *args])
        return code, out.getvalue()

    def test_the_mode_decides_whether_findings_change_the_exit_code(self):
        tests = "engine/src/audio/tests/gain.rs"
        self.write(tests, BASE[tests].replace("assert_eq!(mute(), 0);", "assert_eq!(mute(), 1);"))
        code, text = self.run_check()
        self.assertEqual(code, 0, "unset, the check only reports")
        self.assertIn("TEST-EDIT-001", text)
        self.assertIn("Report mode", text)
        self.assertEqual(self.run_check("--mode", "enforce")[0], 2)
        self.assertEqual(self.run_check("--set-mode", "enforce")[0], 0)
        self.assertEqual(self.run_check()[0], 2, "the checkout's own setting is remembered")
        self.assertEqual(self.run_check("--set-mode", "off")[0], 0)
        code, text = self.run_check()
        self.assertEqual(code, 0)
        self.assertIn("nothing was checked", text)
        self.assertNotIn("TEST-EDIT-001", text)
        self.assertIn("is off", self.run_check("--show-mode")[1])
        self.assertEqual(self.run_check("--mode", "enforce")[0], 2, "--mode overrides the setting for one run")

    # ── The author's reasons ────────────────────────────────

    def rename(self):
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"].replace("pub fn mute()", "pub fn silence()"))

    def with_notes(self, text: str, **kwargs):
        notes_dir = tempfile.TemporaryDirectory()
        self.addCleanup(notes_dir.cleanup)
        file = Path(notes_dir.name) / "change-notes.toml"
        file.write_text(text, encoding="utf-8")
        change = read_change(self.root, False, kwargs.get("base"), kwargs.get("commit"))
        task, notes = read_notes(change, file)
        return check(change, self.config, CRATES, [], ROOMY, task=task, notes=notes)

    def test_a_stated_reason_sits_beside_its_finding_and_clears_nothing(self):
        self.rename()
        report = self.with_notes(
            'task = "Rename mute"\n[[note]]\npath = "engine/src/audio/gain.rs"\nwhy = "The caller asked for silence."\n'
        )
        found = next(f for f in report["findings"] if f["rule_id"] == "SCOPE-003")
        self.assertEqual(found["reason"], "The caller asked for silence.")
        self.assertEqual(found["action"], "ask_human")
        self.assertEqual(report["exit_code"], 2)
        self.assertEqual(report["task"], "Rename mute")
        self.assertIn("The caller asked for silence.", render_text(report))

    def test_a_finding_without_a_reason_says_so(self):
        self.rename()
        report = self.report()
        self.assertIsNone(next(f for f in report["findings"] if f["rule_id"] == "SCOPE-003")["reason"])
        self.assertGreaterEqual(report["summary"]["unexplained"], 1)
        self.assertIn("why: not stated", render_text(report))

    def test_a_note_for_a_rule_wins_over_one_for_the_file_and_a_directory_covers_its_files(self):
        self.rename()
        report = self.with_notes(
            '[[note]]\npath = "engine/src/audio"\nwhy = "General."\n'
            '[[note]]\npath = "engine/**"\nrule = "SCOPE-003"\nwhy = "About the rename."\n'
            '[[note]]\npath = "engine/src/gone.rs"\nwhy = "Left over."\n'
        )
        by_rule = {f["rule_id"]: f["reason"] for f in report["findings"]}
        self.assertEqual(by_rule["SCOPE-003"], "About the rename.")
        self.assertTrue(all(r in ("General.", "About the rename.") for r in by_rule.values()), by_rule)
        stale = [n["path"] for n in report["stated_reasons"] if not n["matches_the_change"]]
        self.assertEqual(stale, ["engine/src/gone.rs"])
        self.assertIn("match nothing in this change", render_text(report))

    def test_a_why_line_in_a_commit_message_is_a_reason(self):
        self.rename()
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "-m", "rename mute\n\nWhy engine/src/audio/gain.rs SCOPE-003: Silence is the word the API uses.\n")
        change = read_change(self.root, False, None, "HEAD")
        task, notes = read_notes(change)
        report = check(change, self.config, CRATES, [], ROOMY, task=task, notes=notes)
        found = next(f for f in report["findings"] if f["rule_id"] == "SCOPE-003")
        self.assertEqual(found["reason"], "Silence is the word the API uses.")

    def test_a_note_without_a_why_is_a_tool_error(self):
        self.rename()
        with self.assertRaises(ToolError):
            self.with_notes('[[note]]\npath = "engine"\n')

    # ── Architecture, protected components and reworked code ─

    GOVERNED = CONFIG + (
        'realtime_paths = ["engine/src/audio/**"]\n'
        'decision_records = ["docs/decisions/**"]\n'
        "[change.refactoring]\nsmall_lines = 2\nsmall_files = 3\nlarge_lines = 300\nlarge_files = 10\n"
        '[[change.protected]]\nname = "Wire protocol"\npaths = ["engine/src/transport/**"]\n'
    )

    def governed(self, notes: str = "", extra: str = ""):
        config = load_config(self.GOVERNED.replace("[change]\n", "[change]\n" + extra))
        change = read_change(self.root, False, None, None)
        task, stated = None, []
        if notes:
            notes_dir = tempfile.TemporaryDirectory()
            self.addCleanup(notes_dir.cleanup)
            file = Path(notes_dir.name) / "change-notes.toml"
            file.write_text(notes, encoding="utf-8")
            task, stated = read_notes(change, file)
        return check(change, config, CRATES, [], ROOMY, task=task, notes=stated)

    def actions(self, report) -> dict[str, str]:
        return {f["rule_id"]: f["action"] for f in report["findings"]}

    def test_what_a_change_adds_to_the_architecture_is_counted_and_flagged(self):
        self.write("engine/src/audio/mixer.rs", (
            "pub fn start() -> Result<(), String> {\n"
            "    let state: Arc<Mutex<u8>> = Arc::new(Mutex::new(0));\n"
            "    let (tx, rx) = mpsc::unbounded_channel::<u8>();\n"
            "    tokio::spawn(async move { drop(rx) });\n"
            "    let handle = tokio::spawn(async move { drop(tx) });\n"
            "    // tokio::spawn(in_a_comment());\n"
            "    Ok(())\n}\n"
        ))
        report = self.governed(extra="report_only = []\n")
        self.assertEqual(report["architecture"],
                         {"queues": 1, "tasks": 2, "locks": 1, "shared_state": 1, "root_tokens": 0})
        actions = self.actions(report)
        self.assertEqual(actions["ARCH-001"], "ask_human")
        self.assertEqual(actions["ARCH-002"], "ask_human")
        self.assertEqual(actions["ARCH-003"], "ask_human", "a lock in a realtime path")
        on_trial = self.actions(check(read_change(self.root, False, None, None), self.config, CRATES, [], ROOMY))
        self.assertEqual(on_trial["ARCH-001"], "note", "with no `report_only` configured the new rules only report")
        self.assertEqual(actions["ARCH-004"], "fix")
        self.assertEqual(actions["ARCH-005"], "fix")
        self.assertEqual(sum(1 for f in report["findings"] if f["rule_id"] == "ARCH-002"), 1, "the kept handle is not dropped")
        self.assertEqual(report["refactoring"]["score"], 0, "it only adds")

    def test_a_rule_on_trial_reports_and_blocks_nothing(self):
        self.write("engine/src/audio/mixer.rs", "pub fn start() {\n    let s: Arc<Mutex<u8>> = make();\n}\n")
        self.write("engine/src/audio/tests/mixer.rs", "#[test]\nfn starts() {\n    assert_eq!(1, 1);\n}\n")
        self.assertEqual(self.governed(extra="report_only = []\n")["exit_code"], 2)
        report = self.governed(extra='report_only = ["ARCH-001"]\n')
        found = next(f for f in report["findings"] if f["rule_id"] == "ARCH-001")
        self.assertEqual(found["action"], "note")
        self.assertIn("on trial", found["message"])
        self.assertEqual(report["exit_code"], 0)

    def test_moving_a_task_is_not_adding_one(self):
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"] + "pub fn run() {\n    tokio::spawn(work());\n}\n")
        git(self.root, "commit", "-qam", "spawn")
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"] + "pub fn run() {\n    let x = 1;\n    tokio::spawn(work());\n}\n")
        report = self.governed()
        self.assertNotIn("ARCH-002", self.actions(report))

    def test_a_protected_component_needs_a_stated_reason(self):
        self.write("engine/src/transport/wire.rs", "pub fn encode(x: u8) -> u8 {\n    x + 1\n}\n")
        self.assertEqual(self.actions(self.governed())["PROTECT-001"], "fix")
        stated = self.governed('[[note]]\npath = "engine/src/transport"\nwhy = "Frames were off by one."\n')
        found = next(f for f in stated["findings"] if f["rule_id"] == "PROTECT-001")
        self.assertEqual(found["action"], "note")
        self.assertEqual(found["reason"], "Frames were off by one.")
        self.assertEqual(stated["protected"], {"Wire protocol": ["engine/src/transport/wire.rs"]})

    def test_a_new_file_in_a_protected_component_is_not_a_change_to_it(self):
        self.write("engine/src/transport/extra.rs", "pub fn more() -> u8 {\n    1\n}\n")
        self.assertNotIn("PROTECT-001", self.actions(self.governed()))

    def test_reworking_existing_code_needs_a_task_and_a_reason_per_file(self):
        self.write("engine/src/audio/gain.rs", "pub fn gain(x: i16) -> i16 {\n    x * 2\n}\n\npub fn mute() -> i16 {\n    1\n}\n// end\n")
        report = self.governed()
        self.assertEqual(report["refactoring"]["score"], 1)
        self.write("engine/src/audio/gain.rs", "pub fn gain(y: i16) -> i16 {\n    y * 2\n}\n\npub fn mute() -> i16 {\n    1\n}\n")
        report = self.governed()
        self.assertEqual(report["refactoring"]["score"], 2)
        self.assertEqual(self.actions(report)["REFACTOR-001"], "fix")
        stated = self.governed('task = "Double the gain"\n[[note]]\npath = "engine/src/audio/gain.rs"\nwhy = "Gain was a no-op."\n')
        self.assertEqual(self.actions(stated)["REFACTOR-001"], "note")

    def test_breaking_a_protected_components_public_item_asks_for_a_decision_record(self):
        self.write("engine/src/transport/wire.rs", "pub fn encode_frame(x: u8) -> u8 {\n    x\n}\n")
        self.assertEqual(self.actions(self.governed(extra="report_only = []\n"))["ADR-001"], "ask_human")
        self.write("docs/decisions/wire-frames.md", "# Frames\n")
        self.assertNotIn("ADR-001", self.actions(self.governed()))

    def test_a_changed_signature_under_the_same_name_does_not(self):
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"].replace("pub fn mute() -> i16", "pub fn mute() -> i32"))
        self.assertNotIn("SCOPE-003", self.rules())

    def test_a_moved_file_asks(self):
        git(self.root, "mv", "engine/src/transport/wire.rs", "engine/src/transport/codec.rs")
        found = [f for f in self.report(staged=True)["findings"] if f["rule_id"] == "SCOPE-003"]
        self.assertEqual(len(found), 1)
        self.assertIn("engine/src/transport/wire.rs", found[0]["message"])

    def test_production_lines_without_a_test_line_are_fixable(self):
        body = "".join(f"    let v{n} = {n};\n" for n in range(8))
        self.write("engine/src/transport/wire.rs", f"pub fn encode(x: u8) -> u8 {{\n{body}    x\n}}\n")
        self.assertIn("SCOPE-004", self.rules())
        self.write("engine/src/transport/tests/wire.rs", "#[test]\nfn encodes() {\n    assert_eq!(encode(1), 1);\n}\n")
        self.assertNotIn("SCOPE-004", self.rules())

    def test_files_outside_the_declared_scope_ask(self):
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"].replace("    0\n", "    1\n"))
        self.write("engine/src/transport/wire.rs", "pub fn encode(x: u8) -> u8 {\n    x ^ 1\n}\n")
        report = self.report(scope=["Audio"])
        found = [f for f in report["findings"] if f["rule_id"] == "SCOPE-005"]
        self.assertEqual([f["file"] for f in found], ["engine/src/transport/wire.rs"])
        self.assertEqual([c["explained"] for c in report["components"] if c["name"] == "engine"], [False])
        self.assertNotIn("SCOPE-005", self.rules(scope=["Audio", "Transport"]))

    def test_more_functionalities_than_the_norm_ask(self):
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"].replace("    0\n", "    1\n"))
        self.write("engine/src/transport/wire.rs", "pub fn encode(x: u8) -> u8 {\n    x ^ 1\n}\n")
        self.assertIn("SCOPE-005", self.rules(norms={**ROOMY, "functionalities": {"norm": 1}}))
        self.assertNotIn("SCOPE-005", self.rules(norms={**ROOMY, "functionalities": {"norm": 2}}))

    # ── Tests ───────────────────────────────────────────────

    def test_a_changed_assertion_asks(self):
        self.write("engine/src/audio/tests/gain.rs", BASE["engine/src/audio/tests/gain.rs"].replace("assert_eq!(gain(3), 3)", "assert_eq!(gain(3), 4)"))
        found = [f for f in self.report()["findings"] if f["rule_id"] == "TEST-EDIT-001"]
        self.assertEqual(len(found), 1)
        self.assertIn("`gain_is_identity`", found[0]["message"])
        self.assertEqual(found[0]["action"], "ask_human")

    def test_a_removed_test_asks(self):
        self.write("engine/src/audio/tests/gain.rs", "#[test]\nfn gain_is_identity() {\n    assert_eq!(gain(3), 3);\n}\n")
        found = [f for f in self.report()["findings"] if f["rule_id"] == "TEST-EDIT-001"]
        self.assertEqual(len(found), 1)
        self.assertIn("`mute_is_zero`", found[0]["message"])

    def test_a_deleted_test_file_asks(self):
        (self.root / "engine/src/audio/tests/gain.rs").unlink()
        self.assertIn("TEST-EDIT-001", self.rules())

    def test_adding_a_test_and_moving_one_do_not(self):
        first, second = BASE["engine/src/audio/tests/gain.rs"].split("\n\n")
        self.write("engine/src/audio/tests/gain.rs", second + "\n" + first + "\n\n#[test]\nfn extra() {\n    assert_eq!(gain(1), 1);\n}\n")
        self.assertNotIn("TEST-EDIT-001", self.rules())

    def test_a_hand_written_equality_asks(self):
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"]
                   + "\npub struct G(i16);\n\nimpl PartialEq for G {\n    fn eq(&self, _: &Self) -> bool {\n        true\n    }\n}\n")
        self.assertIn("TEST-EDIT-001", self.rules())

    def test_a_new_test_without_an_assertion_is_fixable(self):
        self.write("engine/src/audio/tests/gain.rs", BASE["engine/src/audio/tests/gain.rs"]
                   + "\n#[test]\nfn runs() {\n    let _ = gain(1);\n}\n")
        found = [f for f in self.report()["findings"] if f["rule_id"] == "TEST-NEW-001"]
        self.assertEqual(len(found), 1)
        self.assertIn("`runs` has no assertion", found[0]["message"])
        self.assertEqual(found[0]["action"], "fix")

    def test_existing_weak_tests_are_not_reported_as_new(self):
        self.write("engine/src/audio/tests/weak.rs", "#[test]\nfn old() {\n    let _ = 1;\n}\n")
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "-m", "weak")
        self.write("engine/src/audio/tests/weak.rs", "#[test]\nfn old() {\n    let _ = 1;\n}\n\n#[test]\nfn new() {\n    assert_eq!(1, 1);\n}\n")
        self.assertNotIn("TEST-NEW-001", self.rules())

    def weak(self, body: str):
        return weak_test(measure(f"#[test]\nfn t() {{\n{body}\n}}\n", True).functions[0])

    def test_what_counts_as_a_weak_test(self):
        self.assertEqual(self.weak("    let _ = run();"), "has no assertion")
        self.assertIsNotNone(self.weak("    assert!(run().is_ok());"))
        self.assertIsNotNone(self.weak("    assert!(run().is_some());\n    assert!(!out.is_empty());"))
        self.assertIsNone(self.weak("    assert!(faults(&x).is_empty());"))  # a specific claim
        self.assertIsNone(self.weak("    assert!(run().is_err());"))
        self.assertIsNone(self.weak("    assert!(run().is_ok());\n    assert_eq!(n, 2);"))
        self.assertIsNone(self.weak("    assert_holds(&problems);"))  # a helper that asserts
        self.assertIsNone(self.weak('    let e = run().unwrap_err();'))
        self.assertEqual(self.weak('    let s = "assert_eq!(1, 1)";'), "has no assertion")

    def test_a_test_moved_to_another_file_is_not_removed(self):
        first, second = BASE["engine/src/audio/tests/gain.rs"].split("\n\n")
        self.write("engine/src/audio/tests/gain.rs", first + "\n")
        self.write("engine/src/audio/tests/mute.rs", second)
        self.assertNotIn("TEST-EDIT-001", self.rules())

    def test_a_test_file_whose_tests_all_moved_is_not_deleted(self):
        (self.root / "engine/src/audio/tests/gain.rs").unlink()
        self.write("engine/src/audio/tests/all.rs", BASE["engine/src/audio/tests/gain.rs"])
        self.assertNotIn("TEST-EDIT-001", self.rules())

    def test_a_renamed_test_with_the_same_body_is_not_removed(self):
        self.write("engine/src/audio/tests/gain.rs", BASE["engine/src/audio/tests/gain.rs"].replace("fn mute_is_zero", "fn muting_gives_zero"))
        self.assertNotIn("TEST-EDIT-001", self.rules())

    def test_a_renamed_test_with_a_changed_body_asks(self):
        self.write("engine/src/audio/tests/gain.rs", BASE["engine/src/audio/tests/gain.rs"]
                   .replace("fn mute_is_zero", "fn muting_gives_one").replace("assert_eq!(mute(), 0)", "assert_eq!(mute(), 1)"))
        self.assertIn("TEST-EDIT-001", self.rules())

    def test_an_assertion_named_in_a_string_or_a_removed_helper_is_not_an_assertion(self):
        with_helper = (BASE["engine/src/audio/tests/gain.rs"]
                       + "\nfn assert_quiet(x: i16) {\n    let label = \"assert_eq!(x, 0)\";\n    drop((x, label));\n}\n")
        self.write("engine/src/audio/tests/gain.rs", with_helper)
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "-m", "helper")
        self.write("engine/src/audio/tests/gain.rs", BASE["engine/src/audio/tests/gain.rs"])
        self.assertNotIn("TEST-EDIT-001", self.rules())

    # ── Suppressions, dependencies, rule files ──────────────

    def suppression(self, path: str, attribute: str):
        self.write(path, attribute + "\npub fn extra() -> u8 {\n    1\n}\n")
        report = self.report()
        found = [f for f in report["findings"] if f["rule_id"] == "SUPPRESS-001"]
        self.assertEqual(len(found), 1, found)
        return found[0]["action"], found[0]["message"], report["exit_code"]

    def test_a_suppression_with_a_reason_is_only_a_note(self):
        action, message, code = self.suppression(
            "engine/src/audio/extra.rs", '#[expect(\n    clippy::too_many_arguments,\n    reason = "one per observation"\n)]')
        self.assertEqual(action, "note")
        self.assertIn("too_many_arguments", message)
        self.assertNotEqual(code, 2)

    def test_a_suppression_of_a_protected_lint_asks_even_with_a_reason(self):
        action, message, _ = self.suppression(
            "engine/src/audio/tests/extra.rs", '#[allow(clippy::disallowed_methods, reason = "a loopback test")]')
        self.assertEqual(action, "ask_human")
        self.assertIn("disallowed_methods", message)

    def test_a_panic_lint_asks_in_production_and_not_in_tests(self):
        attribute = '#[expect(clippy::expect_used, reason = "a compile-time constant")]'
        self.assertEqual(self.suppression("engine/src/audio/extra.rs", attribute)[0], "ask_human")
        (self.root / "engine/src/audio/extra.rs").unlink()
        self.assertEqual(self.suppression("engine/src/audio/tests/extra.rs", attribute)[0], "note")

    def test_silencing_a_whole_production_module_asks(self):
        attribute = '#![allow(dead_code, reason = "work in progress")]'
        self.assertEqual(self.suppression("engine/src/audio/extra.rs", attribute)[0], "ask_human")
        (self.root / "engine/src/audio/extra.rs").unlink()
        self.assertEqual(self.suppression("engine/src/audio/tests/extra.rs", attribute)[0], "note")

    def test_an_ignored_test_with_a_reason_is_a_note(self):
        self.write("engine/src/audio/tests/gain.rs", '#[ignore = "needs the downloaded model"]\n' + BASE["engine/src/audio/tests/gain.rs"])
        found = [f for f in self.report()["findings"] if f["rule_id"] == "SUPPRESS-001"]
        self.assertEqual([f["action"] for f in found], ["note"])

    def rule_edit(self, text: str):
        self.write("rules.rs", text)
        found = [f for f in self.report()["findings"] if f["rule_id"] == "RULE-EDIT-001"]
        self.assertEqual(len(found), 1, found)
        return found[0]["action"], found[0]["message"]

    def test_adding_a_rule_is_a_note(self):
        action, _ = self.rule_edit(BASE["rules.rs"] + "\n#[test]\nfn another_rule() {\n    assert!(MAX < 1000);\n}\n")
        self.assertEqual(action, "note")

    def test_shortening_an_allowlist_is_a_note(self):
        self.assertEqual(self.rule_edit(BASE["rules.rs"].replace('    "b",\n', ""))[0], "note")

    def test_growing_an_allowlist_asks(self):
        action, message = self.rule_edit(BASE["rules.rs"].replace('    "b",\n', '    "b",\n    "c",\n'))
        self.assertEqual(action, "ask_human")
        self.assertIn("grew", message)

    def test_changing_a_threshold_or_a_rule_asks(self):
        action, message = self.rule_edit(BASE["rules.rs"].replace("MAX: usize = 100", "MAX: usize = 500"))
        self.assertEqual(action, "ask_human")
        self.assertIn("changed or removed", message)
        self.assertEqual(self.rule_edit(BASE["rules.rs"].replace("assert!(MAX > 0)", "assert!(true)"))[0], "ask_human")

    def test_a_note_alone_passes(self):
        self.write("rules.rs", BASE["rules.rs"] + "\n#[test]\nfn another_rule() {\n    assert!(MAX < 1000);\n}\n")
        report = self.report()
        self.assertEqual((report["status"], report["exit_code"]), ("PASS", 0))
        self.assertEqual(report["summary"]["notes"], 1)

    def test_a_new_suppression_asks(self):
        self.write("engine/src/transport/wire.rs", "#[allow(clippy::too_many_lines)]\n" + BASE["engine/src/transport/wire.rs"])
        found = [f for f in self.report()["findings"] if f["rule_id"] == "SUPPRESS-001"]
        self.assertEqual([(f["file"], f["line"]) for f in found], [("engine/src/transport/wire.rs", 1)])

    def test_an_ignored_test_asks(self):
        self.write("engine/src/audio/tests/gain.rs", "#[ignore]\n" + BASE["engine/src/audio/tests/gain.rs"])
        self.assertIn("SUPPRESS-001", self.rules())

    def test_a_suppression_that_only_moved_does_not(self):
        with_allow = "#[allow(dead_code)]\npub fn encode(x: u8) -> u8 {\n    x\n}\n"
        self.write("engine/src/transport/wire.rs", with_allow)
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "-m", "allow")
        self.write("engine/src/transport/wire.rs", "pub fn first() {}\n\n" + with_allow)
        self.assertNotIn("SUPPRESS-001", self.rules())

    def test_generated_code_is_not_read(self):
        self.write("engine/src/generated/proto.rs", "#![allow(clippy::all)]\npub fn g() {}\n")
        self.assertNotIn("SUPPRESS-001", self.rules())

    def test_a_new_external_crate_asks(self):
        self.write("engine/Cargo.toml", BASE["engine/Cargo.toml"] + 'left-pad = "1"\n')
        found = [f for f in self.report()["findings"] if f["rule_id"] == "DEP-001"]
        self.assertEqual(len(found), 1)
        self.assertIn("New external crate `left-pad`", found[0]["message"])

    def test_a_new_workspace_edge_and_a_target_dependency_ask(self):
        self.write("engine/Cargo.toml", BASE["engine/Cargo.toml"]
                   + 'sdk = { path = "../sdk" }\n\n[target.\'cfg(windows)\'.dependencies]\nwinapi = "0.3"\n')
        messages = [f["message"] for f in self.report()["findings"] if f["rule_id"] == "DEP-001"]
        self.assertEqual(len(messages), 2)
        self.assertTrue(any("workspace crate `sdk`" in m for m in messages))
        self.assertTrue(any("`winapi`" in m for m in messages))

    def test_a_version_bump_is_not_a_new_dependency(self):
        self.write("engine/Cargo.toml", BASE["engine/Cargo.toml"].replace('serde = "1"', 'serde = "1.0.200"'))
        self.assertNotIn("DEP-001", self.rules())

    def test_an_edited_rule_file_asks(self):
        self.write("clippy.toml", "too-many-lines-threshold = 500\n")
        self.assertEqual(self.rules(), ["RULE-EDIT-001"])

    def test_an_edited_lint_table_asks_and_another_manifest_edit_does_not(self):
        self.write("Cargo.toml", BASE["Cargo.toml"].replace('all = "warn"', 'all = "allow"'))
        self.assertIn("RULE-EDIT-001", self.rules())
        self.write("Cargo.toml", BASE["Cargo.toml"].replace('members = ["engine", "sdk"]', 'members = ["engine", "sdk", "x"]'))
        self.assertNotIn("RULE-EDIT-001", self.rules())

    def test_an_edited_build_profile_asks(self):
        self.write("Cargo.toml", BASE["Cargo.toml"] + "\n[profile.dev]\noverflow-checks = false\n")
        self.assertEqual(self.rules(), ["RULE-EDIT-001"])
        self.assertIn("build profile", self.report()["findings"][0]["message"])

    # ── Modes ───────────────────────────────────────────────

    def test_the_working_tree_includes_files_git_has_not_seen(self):
        self.write("engine/src/audio/new.rs", "pub fn fresh() -> u8 {\n    1\n}\n")
        report = self.report()
        self.assertEqual([f["status"] for f in report["files"] if f["path"] == "engine/src/audio/new.rs"], ["A"])
        self.assertEqual(report["summary"]["prod_lines"], 3)

    def test_staged_reads_the_index_not_the_working_tree(self):
        self.write("engine/src/transport/wire.rs", "pub fn encode(x: u8) -> u8 {\n    x ^ 1\n}\n")
        git(self.root, "add", "-A")
        self.write("engine/src/transport/wire.rs", "#[allow(dead_code)]\npub fn encode(x: u8) -> u8 {\n    x ^ 1\n}\n")
        self.assertNotIn("SUPPRESS-001", self.rules(staged=True))
        self.assertIn("SUPPRESS-001", self.rules())

    def test_a_branch_carries_each_commit_as_the_reason(self):
        git(self.root, "branch", "main-copy")
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"].replace("    0\n", "    1\n"))
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "-m", "fix(audio): mute returns one")
        report = self.report(base="main-copy")
        self.assertEqual(report["mode"], "branch")
        engine = [c for c in report["components"] if c["name"] == "engine"][0]
        self.assertEqual(engine["reasons"], ["fix(audio): mute returns one"])
        self.assertIs(engine["explained"], True)

    def test_an_uncommitted_change_has_no_stated_reason(self):
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"].replace("    0\n", "    1\n"))
        engine = [c for c in self.report()["components"] if c["name"] == "engine"][0]
        self.assertEqual(engine["reasons"], [])
        self.assertIsNone(engine["explained"])

    def test_the_diagram_names_each_touched_crate_and_marks_one_out_of_scope(self):
        self.write("engine/src/transport/wire.rs", "pub fn encode(x: u8) -> u8 {\n    x ^ 1\n}\n")
        self.write("sdk/src/lib.rs", "pub fn api() {}\n")
        crates = [Crate(name="engine", dir="engine", layer="Engine", depends_on=["sdk"]),
                  Crate(name="sdk", dir="sdk", layer="Contracts")]
        change = read_change(self.root, False, None, None)
        diagram = render_mermaid(check(change, self.config, crates, ["Audio"], ROOMY), crates)
        self.assertTrue(diagram.startswith("flowchart TD"))
        self.assertIn('engine<br/>2 lines in 1 files<br/>outside the declared scope', diagram)
        self.assertIn("c0 --> c1", diagram)
        self.assertIn("class c0,c1 flagged", diagram)

    def test_one_commit_can_be_checked_including_the_first(self):
        first = subprocess.run(["git", "rev-list", "--max-parents=0", "HEAD"], cwd=self.root,
                               capture_output=True, text=True, check=True).stdout.strip()
        report = self.report(commit=first)
        self.assertEqual(report["mode"], "commit")
        self.assertEqual(report["summary"]["files"], len(BASE))

    # ── Design questions, locked tests and invariants ───────

    def enforce_all(self):
        """The three newest rules are on trial by default; switch them on to see what they would do."""
        self.config.change["report_only"] = []

    def new_crate(self):
        self.write("codec/Cargo.toml", '[package]\nname = "codec"\n')
        self.write("codec/src/lib.rs", "pub fn decode(x: u8) -> u8 {\n    x\n}\n")
        self.write("codec/tests/decode.rs", "#[test]\nfn decodes() {\n    assert_eq!(codec::decode(1), 1);\n}\n")

    def design_report(self):
        change = read_change(self.root, False, None, None)
        return check(change, self.config, CRATES, [], ROOMY, design=read_design(change))

    def test_a_new_crate_with_no_stated_uncertainty_is_fixable(self):
        self.enforce_all()
        self.new_crate()
        found = [f for f in self.design_report()["findings"] if f["rule_id"] == "DESIGN-001"]
        self.assertEqual([f["action"] for f in found], ["fix"])
        self.assertIn("adds a crate", found[0]["message"])

    def test_stated_design_questions_are_shown_and_block_nothing(self):
        self.enforce_all()
        self.new_crate()
        self.write("target/code-health/change-notes.toml",
                   'task = "Add a codec"\n\n[design]\nunsure = ["Whether decode should own the buffer"]\n'
                   'alternatives = ["Extend the audio module"]\n')
        report = self.design_report()
        found = [f for f in report["findings"] if f["rule_id"] == "DESIGN-001"]
        self.assertEqual([f["action"] for f in found], ["note"])
        self.assertIn("Whether decode should own the buffer", found[0]["message"])
        self.assertEqual(report["design"]["alternatives"], ["Extend the audio module"])
        self.assertIn("Open design question 1", render_text(report))

    def test_a_small_change_is_not_a_design_change(self):
        self.enforce_all()
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"].replace("    x\n", "    x.saturating_mul(2)\n"))
        report = self.design_report()
        self.assertNotIn("DESIGN-001", [f["rule_id"] for f in report["findings"]])
        self.assertFalse(report["design"]["is_design"])

    def test_design_questions_are_read_from_a_commit_message(self):
        self.new_crate()
        git(self.root, "add", "-A")
        git(self.root, "commit", "-q", "-m", "feat: codec\n\nUnsure: Whether decode should own the buffer\nAlternative: Extend the audio module")
        design = read_design(read_change(self.root, False, None, "HEAD"))
        self.assertEqual(design, {"unsure": ["Whether decode should own the buffer"], "alternatives": ["Extend the audio module"]})

    def test_a_new_rule_only_reports_until_it_is_promoted(self):
        self.new_crate()
        report = self.design_report()
        self.assertEqual([f["action"] for f in report["findings"] if f["rule_id"] == "DESIGN-001"], ["note"])
        self.assertEqual(report["exit_code"], 0)

    def locked_report(self):
        change = read_change(self.root, False, None, None)
        return check(change, self.config, CRATES, [], ROOMY, locked=read_lock(self.root))

    def test_a_locked_test_that_is_edited_asks(self):
        self.enforce_all()
        test = "engine/src/audio/tests/gain.rs"
        self.write(test, BASE[test] + "\n#[test]\nfn gain_doubles() {\n    assert_eq!(gain(2), 4);\n}\n")
        self.assertEqual(lock_tests(read_change(self.root, False, None, None)), [test])
        self.assertNotIn("TEST-LOCK-001", [f["rule_id"] for f in self.locked_report()["findings"]])
        # The implementing pass makes the test agree with the code instead of the code with the test.
        self.write(test, BASE[test] + "\n#[test]\nfn gain_doubles() {\n    assert_eq!(gain(2), 2);\n}\n")
        found = [f for f in self.locked_report()["findings"] if f["rule_id"] == "TEST-LOCK-001"]
        self.assertEqual([(f["action"], f["file"]) for f in found], [("ask_human", test)])
        self.assertEqual(unlock_tests(self.root), 1)
        self.assertNotIn("TEST-LOCK-001", [f["rule_id"] for f in self.locked_report()["findings"]])

    def test_a_locked_test_edited_in_an_earlier_commit_or_removed_still_asks(self):
        self.enforce_all()
        test = "engine/src/audio/tests/gain.rs"
        self.write(test, BASE[test] + "\n// locked\n")
        lock_tests(read_change(self.root, False, None, None))
        self.write(test, BASE[test] + "\n// weakened\n")
        git(self.root, "commit", "-q", "-am", "weaken")
        self.write("README.md", "one\ntwo\nthree\n")  # the change under check does not touch the test
        self.assertIn("edited", next(f for f in self.locked_report()["findings"] if f["rule_id"] == "TEST-LOCK-001")["message"])
        git(self.root, "rm", "-q", test)
        git(self.root, "commit", "-q", "-m", "drop")
        self.assertIn("deleted or moved", next(f for f in self.locked_report()["findings"] if f["rule_id"] == "TEST-LOCK-001")["message"])

    def test_a_design_block_that_is_not_lists_is_an_error(self):
        self.write("target/code-health/change-notes.toml", '[design]\nunsure = "one long sentence"\n')
        with self.assertRaises(ToolError):
            read_design(read_change(self.root, False, None, None))

    def test_the_lock_is_kept_outside_the_working_tree(self):
        test = "engine/src/audio/tests/gain.rs"
        self.write(test, BASE[test] + "\n// more\n")
        lock_tests(read_change(self.root, False, None, None))
        untracked = subprocess.run(["git", "status", "--porcelain"], cwd=self.root, capture_output=True, text=True, check=True).stdout
        self.assertNotIn("lock", untracked)

    def test_removing_what_enforces_an_invariant_asks(self):
        self.enforce_all()
        self.config.raw["invariant"] = [{"name": "Rules hold", "enforced_by": "test", "file": "rules.rs", "symbol": "a_rule"}]
        self.write("rules.rs", BASE["rules.rs"].replace("fn a_rule()", "fn a_rule_renamed()"))
        found = [f for f in self.report()["findings"] if f["rule_id"] == "INV-001"]
        self.assertEqual([(f["action"], f["file"]) for f in found], [("ask_human", "rules.rs")])
        self.assertIn("Rules hold", found[0]["message"])

    def test_editing_around_what_enforces_an_invariant_is_quiet(self):
        self.enforce_all()
        self.config.raw["invariant"] = [{"name": "Rules hold", "enforced_by": "test", "file": "rules.rs", "symbol": "a_rule"}]
        self.write("rules.rs", BASE["rules.rs"] + "\n#[test]\nfn another_rule() {\n    assert!(MAX < 1000);\n}\n")
        self.assertNotIn("INV-001", [f["rule_id"] for f in self.report()["findings"]])

    def test_a_finding_links_to_the_exemplar_for_its_kind_of_crate(self):
        self.config.raw["exemplar"] = [{"kind": "*", "path": "engine/src/transport/wire.rs"},
                                       {"kind": "*", "path": "gone.rs"}]
        self.write("engine/src/audio/gain.rs", BASE["engine/src/audio/gain.rs"] + "\n".join(f"pub fn f{n}() {{}}" for n in range(8)) + "\n")
        found = [f for f in self.report()["findings"] if f["rule_id"] == "SCOPE-004"]
        self.assertEqual([f["example"] for f in found], ["engine/src/transport/wire.rs"])

    def test_the_fingerprint_follows_the_content_of_the_change(self):
        self.write("README.md", "one\ntwo\nthree\n")
        first = self.report()["fingerprint"]
        self.assertEqual(first, self.report()["fingerprint"])
        self.write("README.md", "one\ntwo\nfour\n")
        self.assertNotEqual(first, self.report()["fingerprint"])


class Diff(unittest.TestCase):
    def test_lines_carry_their_own_side_s_numbers(self):
        text = (
            "diff --git a/x.rs b/x.rs\nindex 1..2 100644\n--- a/x.rs\n+++ b/x.rs\n"
            "@@ -3,2 +3 @@ fn f() {\n-    old();\n-    older();\n+    new();\n"
            "@@ -10,0 +10,2 @@\n+    a();\n+    b();\n"
        )
        (f,) = parse_diff(text)
        self.assertEqual((f.path, f.status), ("x.rs", "M"))
        self.assertEqual(f.removed, [(3, "    old();"), (4, "    older();")])
        self.assertEqual(f.added, [(3, "    new();"), (10, "    a();"), (11, "    b();")])

    def test_a_removed_line_that_looks_like_a_header_is_a_line(self):
        text = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,2 +1 @@\n--- not a header\n-+++ nor this\n+kept\n"
        (f,) = parse_diff(text)
        self.assertEqual(f.path, "x")
        self.assertEqual([t for _, t in f.removed], ["-- not a header", "+++ nor this"])


if __name__ == "__main__":
    unittest.main()
