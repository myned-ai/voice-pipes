"""Invariants and exemplars: each entry is checked against the tree, so it cannot go stale unseen."""

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from codehealth.ledger import BROKEN, ENFORCED, PROSE, example_for, exemplars, invariants  # noqa: E402
from codehealth.repo import ToolError, load_config  # noqa: E402

CONFIG = """
[[invariant]]
name = "No unsafe"
statement = "Every crate forbids unsafe code."
enforced_by = "test"
file = "rules.rs"
symbol = "every_crate_forbids_unsafe"

[[invariant]]
name = "Audio is 16 kHz"
enforced_by = "type"
file = "audio.rs"
symbol = "Pcm16k"

[[invariant]]
name = "Clients are shared"
enforced_by = "lint"
file = "clippy.toml"
symbol = "reqwest::Client::new"

[[invariant]]
name = "Metrics are checked by hand"
enforced_by = "prose"

[[exemplar]]
kind = "stt"
path = "plugins/stt/good"
note = "Drives the real provider in its conformance test."

[[exemplar]]
kind = "*"
rule = "TEST-NEW-001"
path = "rules.rs"

[[exemplar]]
kind = "tts"
path = "plugins/tts/gone"
"""


class Ledger(unittest.TestCase):
    def setUp(self):
        self._dir = tempfile.TemporaryDirectory()
        self.addCleanup(self._dir.cleanup)
        self.root = Path(self._dir.name)
        (self.root / "rules.rs").write_text("#[test]\nfn every_crate_forbids_unsafe() {}\n", encoding="utf-8")
        (self.root / "audio.rs").write_text("pub struct Pcm16kFrame;\n", encoding="utf-8")
        (self.root / "clippy.toml").write_text('disallowed-methods = [{ path = "reqwest::Client::new" }]\n', encoding="utf-8")
        (self.root / "plugins/stt/good").mkdir(parents=True)
        self.config = load_config(CONFIG)

    def test_each_invariant_says_whether_what_enforces_it_is_there(self):
        found = {i["name"]: i for i in invariants(self.config, self.root)}
        self.assertEqual((found["No unsafe"]["status"], found["No unsafe"]["line"]), (ENFORCED, 2))
        self.assertEqual(found["Clients are shared"]["status"], ENFORCED)
        self.assertEqual(found["Metrics are checked by hand"]["status"], PROSE)
        # `Pcm16kFrame` is another type: a name is matched whole.
        self.assertEqual(found["Audio is 16 kHz"]["status"], BROKEN)
        self.assertIn("`Pcm16k` is not in audio.rs", found["Audio is 16 kHz"]["problem"])

    def test_a_missing_file_breaks_the_pointer(self):
        (self.root / "rules.rs").unlink()
        found = {i["name"]: i for i in invariants(self.config, self.root)}
        self.assertEqual(found["No unsafe"]["status"], BROKEN)

    def test_an_unknown_enforcer_is_an_error(self):
        with self.assertRaises(ToolError):
            invariants(load_config('[[invariant]]\nname = "x"\nenforced_by = "hope"\n'), self.root)

    def test_the_most_specific_exemplar_that_exists_is_the_one_shown(self):
        found = exemplars(self.config, self.root)
        self.assertEqual([e["exists"] for e in found], [True, True, False])
        self.assertEqual(example_for(found, "stt", "LEN-FN"), "plugins/stt/good")
        self.assertEqual(example_for(found, "stt", "TEST-NEW-001"), "rules.rs")
        self.assertIsNone(example_for(found, "tts", "LEN-FN"))  # its exemplar is gone
        self.assertIsNone(example_for(found, None, "LEN-FN"))


if __name__ == "__main__":
    unittest.main()
