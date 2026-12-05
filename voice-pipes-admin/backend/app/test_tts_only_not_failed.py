"""Regression test: TTS-only benchmark sessions have 0 conversational turns
by design and must not be classified as `failed_sessions` (`no_turns`).
"""

import tempfile
import unittest
from pathlib import Path

from app.analytics.compute import _compute_session_rollup


class TestTtsOnlyNotFailed(unittest.TestCase):
    def test_tts_only_session_with_zero_turns_is_not_failed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            sdir = Path(tmp) / "sess-tts-only"
            sdir.mkdir()
            (sdir / "tts-only").mkdir()
            (sdir / "events.jsonl").write_text("", encoding="utf-8")
            meta = {
                "id": "sess-tts-only",
                "pipeline_name": "bench-pocket-base",
                "start_time": "2026-12-05T00:36:23+00:00",
                "tags": ["benchmark", "tts_only"],
                "tts_provider": "pocket-http",
            }

            res = _compute_session_rollup(sdir, meta, lite=True)
            self.assertIsNone(res["failed_session"])


if __name__ == "__main__":
    unittest.main()
