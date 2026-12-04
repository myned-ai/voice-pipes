"""Tests for the Admin backend benchmark scorer & rescore proxy routes."""

from __future__ import annotations

import os
import unittest
from unittest.mock import AsyncMock, MagicMock, patch

import httpx
from fastapi.testclient import TestClient


class BenchmarkScorersProxyTests(unittest.TestCase):
    def setUp(self) -> None:
        self._env_patch = patch.dict(
            os.environ,
            {
                "ADMIN_UI_AUTH_REQUIRED": "false",
                "FEATURE_BENCHMARKS": "true",
            },
        )
        self._env_patch.start()
        from app.main import app

        self.client = TestClient(app)

    def tearDown(self) -> None:
        self._env_patch.stop()

    def test_list_scorers_proxies_orchestrator(self) -> None:
        fake_resp = MagicMock()
        fake_resp.raise_for_status = MagicMock()
        fake_resp.json.return_value = {
            "data": {"scorers": ["parakeet-tdt", "moonshine"]},
            "error": None,
        }
        fake_client = AsyncMock()
        fake_client.get.return_value = fake_resp
        fake_cm = AsyncMock()
        fake_cm.__aenter__.return_value = fake_client

        with patch("app.routers.benchmark.orch_client", return_value=fake_cm):
            res = self.client.get("/api/v1/benchmark/scorers")

        self.assertEqual(res.status_code, 200)
        self.assertEqual(
            res.json()["data"]["scorers"],
            ["parakeet-tdt", "moonshine"],
        )

    def test_rescore_forwards_judges_payload(self) -> None:
        fake_resp = MagicMock()
        fake_resp.raise_for_status = MagicMock()
        fake_resp.json.return_value = {
            "data": {"experiment_id": "exp-1", "variant_results": []},
            "error": None,
        }
        fake_client = AsyncMock()
        fake_client.post.return_value = fake_resp
        fake_cm = AsyncMock()
        fake_cm.__aenter__.return_value = fake_client

        with patch("app.routers.benchmark.orch_client", return_value=fake_cm):
            res = self.client.post(
                "/api/v1/benchmark/experiments/exp-1/rescore",
                json={"judges": ["parakeet-tdt"]},
            )

        self.assertEqual(res.status_code, 200)
        self.assertEqual(res.json()["data"]["experiment_id"], "exp-1")
        _, kwargs = fake_client.post.call_args
        self.assertEqual(kwargs["json"], {"judges": ["parakeet-tdt"]})

    def test_rescore_propagates_upstream_400(self) -> None:
        req = httpx.Request("POST", "http://127.0.0.1:9090/api/v1/benchmark/experiments/exp-1/rescore")
        upstream = httpx.Response(400, text="no TTS scorers configured", request=req)
        fake_resp = MagicMock()
        fake_resp.raise_for_status.side_effect = httpx.HTTPStatusError(
            "bad request", request=req, response=upstream
        )
        fake_client = AsyncMock()
        fake_client.post.return_value = fake_resp
        fake_cm = AsyncMock()
        fake_cm.__aenter__.return_value = fake_client

        with patch("app.routers.benchmark.orch_client", return_value=fake_cm):
            res = self.client.post("/api/v1/benchmark/experiments/exp-1/rescore", json={})

        self.assertEqual(res.status_code, 400)

    def test_cancel_experiment_proxies_orchestrator(self) -> None:
        fake_resp = MagicMock()
        fake_resp.raise_for_status = MagicMock()
        fake_resp.json.return_value = {
            "data": {"experiment_id": "exp-1", "cancelled": True},
            "error": None,
        }
        fake_client = AsyncMock()
        fake_client.post.return_value = fake_resp
        fake_cm = AsyncMock()
        fake_cm.__aenter__.return_value = fake_client

        with patch("app.routers.benchmark.orch_client", return_value=fake_cm):
            res = self.client.post("/api/v1/benchmark/experiments/exp-1/cancel")

        self.assertEqual(res.status_code, 200)
        self.assertTrue(res.json()["data"]["cancelled"])

    def test_events_sse_is_not_gzipped(self) -> None:
        frame = b'data: {"experiment_id":"exp-1","phase":"completed"}\n\n'

        async def fake_iter():
            yield frame

        fake_upstream = MagicMock()
        fake_upstream.aiter_bytes = fake_iter
        fake_stream_cm = AsyncMock()
        fake_stream_cm.__aenter__.return_value = fake_upstream

        fake_client = MagicMock()
        fake_client.stream.return_value = fake_stream_cm
        fake_cm = AsyncMock()
        fake_cm.__aenter__.return_value = fake_client

        with patch("app.routers.benchmark.orch_client", return_value=fake_cm):
            res = self.client.get(
                "/api/v1/benchmark/experiments/exp-1/events",
                headers={"Accept-Encoding": "gzip, deflate, br"},
            )

        self.assertEqual(res.status_code, 200)
        self.assertTrue(res.headers["content-type"].startswith("text/event-stream"))
        self.assertNotIn("content-encoding", res.headers)
        self.assertEqual(res.content, frame)


if __name__ == "__main__":
    unittest.main()
