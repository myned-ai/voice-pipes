"""The lint ratchet: counting cargo's messages and comparing with a baseline."""

import json
import tempfile
import unittest
from pathlib import Path

from codehealth.lints import compare, count, lint_rules, main, shrunk
from codehealth.repo import load_config

CONFIG = """
[lint_ratchet]
baseline = "lint-baseline.json"

[[lint_ratchet.lint]]
name = "clippy::indexing_slicing"

[[lint_ratchet.lint]]
name = "clippy::print_stdout"
exclude = ["cli"]

[[lint_ratchet.lint]]
name = "clippy::missing_errors_doc"
only = ["sdk"]
"""


def message(root: Path, crate: str, lint: str, file: str, line: int, column: int = 1) -> str:
    return json.dumps({
        "reason": "compiler-message",
        "manifest_path": str(root / crate / "Cargo.toml"),
        "message": {"code": {"code": lint},
                    "spans": [{"is_primary": True, "file_name": file, "line_start": line, "column_start": column}]},
    })


class Ratchet(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.root = Path(self.dir.name).resolve()
        self.rules = lint_rules(load_config(CONFIG))

    def counts(self, *messages: str) -> dict:
        return count("\n".join(messages), self.root, self.rules)[0]

    def test_a_hit_is_counted_once_per_place_and_under_its_crate(self):
        hit = message(self.root, "engine", "clippy::indexing_slicing", "engine/src/a.rs", 3)
        other = message(self.root, "sdk", "clippy::indexing_slicing", "sdk/src/b.rs", 9)
        counts = self.counts(hit, hit, other, "not json", '{"reason": "build-finished"}')
        self.assertEqual(counts["clippy::indexing_slicing"], {"engine": 1, "sdk": 1})

    def test_a_lint_that_is_not_listed_is_not_counted(self):
        counts = self.counts(message(self.root, "engine", "clippy::needless_return", "engine/src/a.rs", 1))
        self.assertEqual(sum(sum(c.values()) for c in counts.values()), 0)

    def test_a_lint_counts_only_in_the_crates_it_applies_to(self):
        counts = self.counts(
            message(self.root, "cli", "clippy::print_stdout", "cli/src/main.rs", 1),
            message(self.root, "engine", "clippy::print_stdout", "engine/src/a.rs", 1),
            message(self.root, "engine", "clippy::missing_errors_doc", "engine/src/a.rs", 2),
            message(self.root, "sdk", "clippy::missing_errors_doc", "sdk/src/b.rs", 2),
        )
        self.assertEqual(counts["clippy::print_stdout"], {"engine": 1})
        self.assertEqual(counts["clippy::missing_errors_doc"], {"sdk": 1})

    def test_a_count_above_the_baseline_rose_and_one_below_fell(self):
        rose, fell = compare({"l": {"a": 2, "b": 5, "gone": 1}}, {"l": {"a": 3, "b": 4, "new": 1}})
        self.assertEqual([(r["crate"], r["baseline"], r["now"]) for r in rose], [("a", 2, 3), ("new", 0, 1)])
        self.assertEqual([(f["crate"], f["now"]) for f in fell], [("b", 4), ("gone", 0)])

    def test_an_update_only_shrinks_unless_a_rise_is_accepted(self):
        baseline, counts = {"l": {"a": 2, "b": 5}}, {"l": {"a": 3, "b": 4}, "fresh": {"a": 7}}
        self.assertEqual(shrunk(baseline, counts, False), {"l": {"a": 2, "b": 4}, "fresh": {"a": 7}})
        self.assertEqual(shrunk(baseline, counts, True)["l"], {"a": 3, "b": 4})

    def run_main(self, *messages: str, extra=()) -> int:
        (self.root / "code-health.toml").write_text(CONFIG, encoding="utf-8")
        feed = self.root / "cargo.json"
        feed.write_text("\n".join(messages), encoding="utf-8")
        import contextlib
        import io
        with contextlib.redirect_stdout(io.StringIO()):
            return main(["--repo", str(self.root), "--from-json", str(feed), "--mode", "enforce", *extra])

    def test_the_first_run_writes_the_baseline_and_a_new_hit_then_fails(self):
        import subprocess
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        one = message(self.root, "engine", "clippy::indexing_slicing", "engine/src/a.rs", 3)
        two = message(self.root, "engine", "clippy::indexing_slicing", "engine/src/a.rs", 8)
        self.assertEqual(self.run_main(one), 0)
        baseline = json.loads((self.root / "lint-baseline.json").read_text(encoding="utf-8"))
        self.assertEqual(baseline["counts"]["clippy::indexing_slicing"], {"engine": 1})
        self.assertEqual(self.run_main(one), 0)
        self.assertEqual(self.run_main(one, two), 1)
        # An update does not raise the baseline, so the rise is still reported.
        self.assertEqual(self.run_main(one, two, extra=["--update"]), 1)
        self.assertEqual(self.run_main(one, two, extra=["--update", "--accept-rise"]), 0)


if __name__ == "__main__":
    unittest.main()
