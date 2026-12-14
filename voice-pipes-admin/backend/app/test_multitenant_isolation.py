"""Tests for multi-tenant HF Space auth, per-user analytics/session isolation,
and automatic TTL/disk-cap capture cleanup.
"""
from __future__ import annotations

import json
import os
import tempfile
import time
import unittest
from datetime import UTC, datetime
from pathlib import Path
from unittest import mock

from fastapi.testclient import TestClient

from app.analytics.compute import _analytics_cache
from app.core import cleanup, config
from app.test_auth import _fresh_app


def _write_session(
    root: Path,
    tenant: str,
    sid: str,
    pipeline_name: str,
    *,
    age_seconds: float = 0.0,
    extra_bytes: int = 0,
) -> Path:
    sdir = root / tenant / sid
    sdir.mkdir(parents=True, exist_ok=True)
    now_iso = datetime.now(UTC).isoformat().replace("+00:00", "Z")
    meta = {
        "id": sid,
        "session_id": sid,
        "tenant_id": tenant,
        "pipeline_name": pipeline_name,
        "start_time": now_iso,
        "started_at": now_iso,
        "stt_provider": "moonshine",
        "tts_provider": "piper",
    }
    meta_path = sdir / "metadata.json"
    meta_path.write_text(json.dumps(meta), encoding="utf-8")
    ev_path = sdir / "events.jsonl"
    ev_path.write_text("", encoding="utf-8")
    if extra_bytes > 0:
        (sdir / "001_mic_raw.wav").write_bytes(b"\x00" * extra_bytes)
    if age_seconds > 0:
        old_ts = time.time() - age_seconds
        for f in sdir.iterdir():
            os.utime(f, (old_ts, old_ts))
        os.utime(sdir, (old_ts, old_ts))
    return sdir


class MultiTenantIsolationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.env = {
            "ADMIN_MULTI_TENANT": "true",
            "ADMIN_SESSION_SECRET": "test-secret-0123456789abcdef0123456789abcdef",
            "ADMIN_ALLOW_GUEST": "true",
            "ADMIN_UI_AUTH_REQUIRED": "false",
        }
        cls.main = _fresh_app(cls.env)

    @classmethod
    def tearDownClass(cls):
        # Restore default single-tenant module state for other test modules
        _fresh_app({"ADMIN_MULTI_TENANT": "false", "ADMIN_UI_AUTH_REQUIRED": "false"})

    def setUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.captures_dir = Path(self.temp_dir.name)
        self.patcher = mock.patch.object(config, "CAPTURES_DIR", self.captures_dir)
        self.patcher.start()
        _analytics_cache.clear()

        self.alpha_dir = _write_session(self.captures_dir, "hf-alice", "sess-a1", "alice-pipe")
        self.beta_dir = _write_session(self.captures_dir, "hf-bob", "sess-b1", "bob-pipe")

    def tearDown(self):
        self.patcher.stop()
        self.temp_dir.cleanup()
        _analytics_cache.clear()

    def _client_for(self, tenant_id: str) -> TestClient:
        from app.core import auth as auth_mod

        client = TestClient(self.main.app)
        client.cookies.set(auth_mod.TENANT_COOKIE_NAME, auth_mod.sign_tenant_cookie(tenant_id))
        return client

    def test_unauthenticated_request_is_rejected(self):
        client = TestClient(self.main.app)
        self.assertEqual(client.get("/api/v1/sessions").status_code, 401)
        self.assertEqual(client.get("/api/v1/analytics").status_code, 401)

        check = client.get("/api/v1/auth/check")
        self.assertEqual(check.status_code, 200)
        data = check.json()["data"]
        self.assertTrue(data["auth_required"])
        self.assertFalse(data["authenticated"])
        self.assertTrue(data["allow_guest"])

    def test_guest_session_mints_isolated_cookie(self):
        client = TestClient(self.main.app)
        resp = client.post("/api/v1/auth/guest")
        self.assertEqual(resp.status_code, 200)
        tid = resp.json()["data"]["tenant_id"]
        self.assertTrue(tid.startswith("u-"))

        check = client.get("/api/v1/auth/check")
        self.assertTrue(check.json()["data"]["authenticated"])
        self.assertEqual(check.json()["data"]["tenant_id"], tid)

    def test_tampered_or_expired_cookie_rejected(self):
        from app.core import auth as auth_mod

        client = TestClient(self.main.app)
        client.cookies.set(auth_mod.TENANT_COOKIE_NAME, "hf-alice.9999999999.deadbeef")
        self.assertEqual(client.get("/api/v1/analytics").status_code, 401)

        expired = auth_mod.sign_tenant_cookie("hf-alice", ttl_s=-10)
        client.cookies.set(auth_mod.TENANT_COOKIE_NAME, expired)
        self.assertEqual(client.get("/api/v1/analytics").status_code, 401)

    def test_analytics_and_pipelines_strictly_isolated_per_user(self):
        alice = self._client_for("hf-alice")
        bob = self._client_for("hf-bob")

        # Alice only sees alice-pipe, even if she tries to spoof x-tenant-id or ?tenant_id=hf-bob
        resp_a = alice.get(
            "/api/v1/analytics?days=7&tenant_id=hf-bob",
            headers={"x-tenant-id": "hf-bob"},
        )
        self.assertEqual(resp_a.status_code, 200)
        data_a = resp_a.json()["data"]
        self.assertEqual(data_a["available_pipelines"], ["alice-pipe"])
        self.assertEqual(data_a["kpi"]["total_sessions"], 1)

        # Bob only sees bob-pipe
        resp_b = bob.get("/api/v1/analytics?days=7")
        self.assertEqual(resp_b.status_code, 200)
        data_b = resp_b.json()["data"]
        self.assertEqual(data_b["available_pipelines"], ["bob-pipe"])
        self.assertEqual(data_b["kpi"]["total_sessions"], 1)

    def test_session_detail_cannot_be_spoofed_across_tenants(self):
        alice = self._client_for("hf-alice")

        # Alice can read her own session
        ok = alice.get("/api/v1/sessions/sess-a1")
        self.assertEqual(ok.status_code, 200)

        # Alice cannot read Bob's session even by spoofing header/query
        denied = alice.get(
            "/api/v1/sessions/sess-b1?tenant_id=hf-bob",
            headers={"x-tenant-id": "hf-bob"},
        )
        self.assertEqual(denied.status_code, 404)

    def test_clear_analytics_only_deletes_calling_tenants_captures(self):
        alice = self._client_for("hf-alice")
        resp = alice.post("/api/v1/analytics/clear", json={"delete_captures": True})
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()["data"]["deleted_captures"], 1)

        self.assertFalse(self.alpha_dir.exists())
        self.assertTrue(self.beta_dir.exists())


class CaptureJanitorTests(unittest.TestCase):
    def setUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.captures_dir = Path(self.temp_dir.name)
        self.patcher = mock.patch.object(config, "CAPTURES_DIR", self.captures_dir)
        self.patcher.start()

    def tearDown(self):
        self.patcher.stop()
        self.temp_dir.cleanup()

    def test_ttl_sweep_deletes_expired_and_prunes_empty_tenant(self):
        old_dir = _write_session(self.captures_dir, "hf-old", "sess-old", "p", age_seconds=3600)
        fresh_dir = _write_session(self.captures_dir, "hf-fresh", "sess-fresh", "p", age_seconds=60)

        res = cleanup.sweep_captures_once(ttl_minutes=30, max_mb=0)
        self.assertEqual(res["ttl_deleted"], 1)
        self.assertFalse(old_dir.exists())
        self.assertFalse((self.captures_dir / "hf-old").exists())
        self.assertTrue(fresh_dir.exists())

    def test_disk_cap_evicts_oldest_sessions_first(self):
        oldest = _write_session(
            self.captures_dir, "hf-a", "sess-1", "p", age_seconds=600, extra_bytes=700_000
        )
        newest = _write_session(
            self.captures_dir, "hf-b", "sess-2", "p", age_seconds=10, extra_bytes=700_000
        )

        # Total is ~1.4 MB; cap at 1.0 MB -> evicts oldest only
        res = cleanup.sweep_captures_once(ttl_minutes=0, max_mb=1.0)
        self.assertEqual(res["cap_deleted"], 1)
        self.assertFalse(oldest.exists())
        self.assertTrue(newest.exists())


class FeatureFlagsTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.main = _fresh_app({"ADMIN_MULTI_TENANT": "false", "ADMIN_UI_AUTH_REQUIRED": "false"})
        cls.client = TestClient(cls.main.app)

    def test_features_enabled_by_default(self):
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("ADMIN_FEATURE_BENCHMARKS", None)
            os.environ.pop("ADMIN_FEATURE_TEST_SUITES", None)
            resp = self.client.get("/api/v1/features")
            self.assertEqual(resp.status_code, 200)
            self.assertEqual(
                resp.json()["data"],
                {"benchmarks": True, "test_suites": True, "default_playground": False},
            )

    def test_disabling_benchmarks_and_suites_blocks_routes(self):
        with mock.patch.dict(
            os.environ,
            {"ADMIN_FEATURE_BENCHMARKS": "false", "ADMIN_FEATURE_TEST_SUITES": "false"},
            clear=False,
        ):
            resp = self.client.get("/api/v1/features")
            self.assertEqual(resp.status_code, 200)
            self.assertEqual(
                resp.json()["data"],
                {"benchmarks": False, "test_suites": False, "default_playground": False},
            )

            self.assertEqual(self.client.get("/api/v1/benchmark/configs").status_code, 404)
            self.assertEqual(self.client.get("/api/v1/benchmark/experiments").status_code, 404)
            self.assertEqual(self.client.get("/api/v1/benchmark/suites").status_code, 404)

    def test_default_playground_enabled_in_multitenant_mode(self):
        with mock.patch.dict(os.environ, {"ADMIN_MULTI_TENANT": "true"}, clear=False):
            resp = self.client.get("/api/v1/features")
            self.assertEqual(resp.status_code, 200)
            self.assertTrue(resp.json()["data"]["default_playground"])


class AuditRegressionTests(unittest.TestCase):
    def setUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.captures_dir = Path(self.temp_dir.name) / "captures"
        self.captures_dir.mkdir(parents=True, exist_ok=True)
        self.main = _fresh_app(
            {
                "ADMIN_MULTI_TENANT": "true",
                "ADMIN_SESSION_SECRET": "test-secret-0123456789abcdef0123456789abcdef",
                "ADMIN_ALLOW_GUEST": "true",
            }
        )
        self.patcher = mock.patch.object(config, "CAPTURES_DIR", self.captures_dir)
        self.patcher.start()
        _analytics_cache.clear()

    def tearDown(self):
        _analytics_cache.clear()
        self.patcher.stop()
        self.temp_dir.cleanup()

    def _client_for(self, tenant_id: str) -> TestClient:
        import sys

        live_auth = sys.modules["app.core.auth"]
        client = TestClient(self.main.app)
        client.cookies.set(live_auth.TENANT_COOKIE_NAME, live_auth.sign_tenant_cookie(tenant_id))
        return client

    def test_operator_mutations_blocked_in_multitenant_mode(self):
        alice = self._client_for("hf-alice")
        self.assertEqual(
            alice.patch("/api/v1/workers/w1/params", json={"system_prompt": "pwn"}).status_code,
            403,
        )
        self.assertEqual(
            alice.post("/api/v1/workers/w1/probe/llm", json={"text": "hi"}).status_code,
            403,
        )
        self.assertEqual(alice.post("/api/v1/pricing/reload").status_code, 403)

    def test_turn_endpoints_enforce_tenant_isolation(self):
        alice = self._client_for("hf-alice")

        class _FakeResp:
            def __init__(self, status_code: int, body: dict):
                self.status_code = status_code
                self._body = body
                self.text = ""

            def json(self):
                return self._body

            def raise_for_status(self):
                if self.status_code >= 400:
                    raise RuntimeError(f"HTTP {self.status_code}")

        class _FakeClient:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return False

            async def get(self, url: str, **kwargs):
                if url.endswith("/api/v1/sessions/sess-bob"):
                    return _FakeResp(200, {"data": {"session_id": "sess-bob", "tenant_id": "hf-bob"}})
                if url.endswith("/api/v1/sessions") and kwargs.get("params", {}).get("tenant_id") == "hf-alice":
                    return _FakeResp(200, {"data": {"items": [{"session_id": "sess-alice"}]}})
                if url.endswith("/api/v1/turns"):
                    return _FakeResp(
                        200,
                        {
                            "data": {
                                "items": [
                                    {"turn_id": "t1", "session_id": "sess-alice"},
                                    {"turn_id": "t2", "session_id": "sess-bob"},
                                ],
                                "total": 2,
                            }
                        },
                    )
                if url.endswith("/api/v1/turns/t2"):
                    return _FakeResp(200, {"data": {"turn_id": "t2", "session_id": "sess-bob"}})
                return _FakeResp(404, {})

        with mock.patch("app.routers.sessions.orch_client", return_value=_FakeClient()):
            self.assertEqual(alice.get("/api/v1/sessions/sess-bob/turns").status_code, 404)
            self.assertEqual(alice.get("/api/v1/turns/t2").status_code, 404)
            turns_resp = alice.get("/api/v1/turns")
            self.assertEqual(turns_resp.status_code, 200)
            items = turns_resp.json()["data"]["items"]
            self.assertEqual([t["turn_id"] for t in items], ["t1"])

    def test_cleanup_sweeps_partial_empty_session_dirs(self):
        partial = self.captures_dir / "hf-ghost" / "sess-crashed"
        partial.mkdir(parents=True, exist_ok=True)
        old_ts = time.time() - 3600
        os.utime(partial, (old_ts, old_ts))

        res = cleanup.sweep_captures_once(ttl_minutes=30, max_mb=0)
        self.assertEqual(res["ttl_deleted"], 1)
        self.assertFalse(partial.exists())

    def test_cancel_queue_parser_requires_exact_type(self):
        from app.routers.playground import _is_cancel_queue_message

        self.assertTrue(_is_cancel_queue_message('{"type": "cancel_queue"}'))
        self.assertFalse(_is_cancel_queue_message('{"type": "transcript", "text": "\\"cancel_queue\\""}'))
        self.assertFalse(_is_cancel_queue_message("not-json"))

    def test_hf_oauth_popup_flow_uses_minimal_openid_scope_and_auto_closes(self):
        from urllib.parse import parse_qs, urlparse

        from app.core import auth as auth_mod

        self.assertEqual(auth_mod.OAUTH_SCOPES, "openid")
        client = TestClient(self.main.app)

        class _FakeResp:
            def __init__(self, payload: dict):
                self._payload = payload

            def raise_for_status(self):
                return None

            def json(self):
                return self._payload

        class _FakeOAuthClient:
            def __init__(self, *args, **kwargs):
                pass

            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return False

            async def post(self, url: str, **kwargs):
                return _FakeResp({"access_token": "tok-123"})

            async def get(self, url: str, **kwargs):
                # Minimal openid response: only opaque `sub`, no username/email/profile
                return _FakeResp({"sub": "987654321"})

        with (
            mock.patch.object(auth_mod, "OAUTH_CLIENT_ID", "cid-test"),
            mock.patch.object(auth_mod, "OAUTH_CLIENT_SECRET", "csec-test"),
            mock.patch("app.routers.auth.httpx.AsyncClient", _FakeOAuthClient),
        ):
            login_resp = client.get("/api/v1/auth/hf/login?popup=1", follow_redirects=False)
            self.assertEqual(login_resp.status_code, 302)
            parsed = urlparse(login_resp.headers["location"])
            qs = parse_qs(parsed.query)
            self.assertEqual(qs["scope"], ["openid"])
            state = qs["state"][0]

            cb_resp = client.get(
                f"/api/v1/auth/hf/callback?code=abc&state={state}",
                follow_redirects=False,
            )
            self.assertEqual(cb_resp.status_code, 200)
            self.assertIn("window.close()", cb_resp.text)

            check = client.get("/api/v1/auth/check").json()["data"]
            self.assertTrue(check["authenticated"])
            self.assertEqual(check["tenant_id"], "hf-987654321")

    def test_usage_endpoint_requires_operator_and_aggregates_sessions(self):
        import sys

        live_auth = sys.modules["app.core.auth"]

        alice = self._client_for("hf-alice")
        self.assertEqual(alice.get("/api/v1/usage").status_code, 403)

        class _FakeResp:
            def raise_for_status(self):
                return None

            def json(self):
                return {
                    "data": {
                        "items": [
                            {
                                "id": "s1",
                                "tenant_id": "hf-alice",
                                "started_at": "2026-11-22T17:00:00Z",
                                "ended_at": "2026-11-22T17:01:30Z",
                                "turn_count": 4,
                                "status": "completed",
                            },
                            {
                                "id": "s2",
                                "tenant_id": "hf-bob",
                                "started_at": "2026-11-22T18:00:00Z",
                                "ended_at": "2026-11-22T18:00:30Z",
                                "turn_count": 2,
                                "status": "completed",
                            },
                        ]
                    }
                }

        class _FakeOrch:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return False

            async def get(self, url: str, **kwargs):
                return _FakeResp()

        with (
            mock.patch.object(live_auth, "ADMIN_UI_TOKEN", "op-secret-token"),
            mock.patch("app.routers.sessions.orch_client", return_value=_FakeOrch()),
        ):
            op = TestClient(self.main.app)
            resp = op.get("/api/v1/usage", headers={"Authorization": "Bearer op-secret-token"})
            self.assertEqual(resp.status_code, 200)
            data = resp.json()["data"]
            self.assertEqual(data["unique_users"], 2)
            self.assertEqual(data["total_sessions"], 2)
            self.assertEqual(data["total_duration_s"], 120.0)
            self.assertEqual(data["total_duration_minutes"], 2.0)
            self.assertEqual(data["total_turns"], 6)
            self.assertEqual(len(data["per_day"]), 1)
            self.assertEqual(data["per_day"][0]["unique_users"], 2)

    def test_hf_oauth_handoff_exchange_sets_partitioned_cookie_and_rejects_session_tokens(self):
        from app.core import auth as live_auth

        with (
            mock.patch.object(live_auth, "OAUTH_CLIENT_ID", "client-123"),
            mock.patch.object(live_auth, "OAUTH_CLIENT_SECRET", "secret-456"),
        ):
            handoff = live_auth.sign_oauth_handoff("hf-alice")
            # Domain-separated: a handoff code cannot verify as a session cookie, and vice versa.
            self.assertIsNone(live_auth.verify_tenant_cookie(handoff))
            self.assertIsNone(live_auth.verify_oauth_handoff(live_auth.sign_tenant_cookie("hf-alice")))

            client = TestClient(self.main.app)
            bad = client.post("/api/v1/auth/hf/exchange", json={"code": "bogus"})
            self.assertEqual(bad.status_code, 401)

            resp = client.post(
                "/api/v1/auth/hf/exchange",
                json={"code": handoff},
                headers={"X-Forwarded-Proto": "https"},
            )
            self.assertEqual(resp.status_code, 200)
            self.assertEqual(resp.json()["data"]["tenant_id"], "hf-alice")
            set_cookie = resp.headers.get("set-cookie", "")
            self.assertIn("SameSite=none", set_cookie)
            self.assertIn("Secure", set_cookie)
            self.assertIn("Partitioned", set_cookie)

    def test_hf_oauth_popup_poll_authenticates_isolated_iframe_client(self):
        from urllib.parse import parse_qs, urlparse

        from app.core import auth as live_auth

        handoff_id = "abcdef0123456789abcdef0123456789"

        class _FakeHfResp:
            def __init__(self, payload: dict):
                self._payload = payload

            def raise_for_status(self):
                return None

            def json(self):
                return self._payload

        class _FakeHfClient:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return False

            async def post(self, url: str, **kwargs):
                return _FakeHfResp({"access_token": "hf-tok"})

            async def get(self, url: str, **kwargs):
                return _FakeHfResp({"preferred_username": "bob"})

        with (
            mock.patch.object(live_auth, "OAUTH_CLIENT_ID", "client-123"),
            mock.patch.object(live_auth, "OAUTH_CLIENT_SECRET", "secret-456"),
            mock.patch("app.routers.auth.httpx.AsyncClient", return_value=_FakeHfClient()),
        ):
            iframe = TestClient(self.main.app, base_url="https://testserver")
            popup = TestClient(self.main.app, base_url="https://testserver")

            # Before login, iframe is unauthenticated and poll is pending.
            self.assertFalse(iframe.get("/api/v1/auth/check").json()["data"]["authenticated"])
            self.assertEqual(
                iframe.get(f"/api/v1/auth/hf/poll?handoff={handoff_id}").json()["data"]["status"],
                "pending",
            )

            # Popup runs login -> callback in its own isolated cookie jar.
            login_resp = popup.get(
                f"/api/v1/auth/hf/login?popup=1&handoff={handoff_id}",
                follow_redirects=False,
            )
            self.assertEqual(login_resp.status_code, 302)
            state = parse_qs(urlparse(login_resp.headers["location"]).query)["state"][0]
            cb_resp = popup.get(f"/api/v1/auth/hf/callback?code=oauth-code&state={state}")
            self.assertEqual(cb_resp.status_code, 200)

            # Iframe (never saw popup cookies or window.opener) polls and gets its own cookie.
            poll_resp = iframe.get(f"/api/v1/auth/hf/poll?handoff={handoff_id}")
            self.assertEqual(poll_resp.status_code, 200)
            self.assertEqual(poll_resp.json()["data"]["status"], "complete")
            self.assertEqual(poll_resp.json()["data"]["tenant_id"], "hf-bob")
            token = poll_resp.json()["data"]["token"]
            self.assertTrue(token)

            check_after = iframe.get("/api/v1/auth/check").json()["data"]
            self.assertTrue(check_after["authenticated"])
            self.assertEqual(check_after["tenant_id"], "hf-bob")

            # Cookie-less client (e.g. mobile Safari blocking iframe cookies)
            # can authenticate with the signed token via Bearer header.
            cookieless = TestClient(self.main.app, base_url="https://testserver")
            bearer_check = cookieless.get(
                "/api/v1/auth/check",
                headers={"Authorization": f"Bearer {token}"},
            ).json()["data"]
            self.assertTrue(bearer_check["authenticated"])
            self.assertEqual(bearer_check["tenant_id"], "hf-bob")

            # Single-use: a second poll returns pending.
            self.assertEqual(
                iframe.get(f"/api/v1/auth/hf/poll?handoff={handoff_id}").json()["data"]["status"],
                "pending",
            )


if __name__ == "__main__":
    unittest.main()
