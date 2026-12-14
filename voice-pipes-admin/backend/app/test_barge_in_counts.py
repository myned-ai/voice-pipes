"""Barge-in counts in the session metrics.

Pins: an `early_barge` (a reply cancelled before its first audio) is a server
barge-in, counted with `server_vad`.

Run:: python -m unittest app.test_barge_in_counts
"""

import unittest

from .captures.reader import _compute_session_metrics


class BargeInCounts(unittest.TestCase):
    def test_an_early_barge_is_a_server_barge_in(self):
        triggers = ["server_vad", "early_barge", "client_cancel"]
        turns = [
            {
                "utterance_id": i,
                "user_text": "hello",
                "summary": {"interrupted": True, "interrupt_trigger": trigger},
            }
            for i, trigger in enumerate(triggers, 1)
        ]
        metrics = _compute_session_metrics(turns, [])
        self.assertEqual(metrics["serverBargeIns"], 2)
        self.assertEqual(metrics["clientBargeIns"], 1)


if __name__ == "__main__":
    unittest.main()
