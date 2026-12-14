"""The admin cookie is a signed session, login is rate limited, multi-tenant
mode fails closed on its secret and its sign-in method, and the fleet-wide
benchmark routes are the operator's alone.
"""
from __future__ import annotations

import os
import unittest
from unittest import mock

from fastapi.testclient import TestClient

from app.test_auth import TOKEN, _fresh_app


class SignedAdminCookieTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.main = _fresh_app({"ADMIN_UI_TOKEN": TOKEN, "ADMIN_UI_AUTH_REQUIRED": "true"})
        cls.client = TestClient(cls.main.app)

    def setUp(self):
        from app.core import auth as auth_mod

        auth_mod.LOGIN_LIMITER.reset()
        self.auth = auth_mod
        self.env = mock.patch.dict(os.environ, {"ADMIN_DEBUG": "1"})
        self.env.start()

    def tearDown(self):
        self.env.stop()

    def _with_cookie(self, value: str) -> int:
        return self.client.get(
            "/api/v1/debug_paths", headers={"Cookie": f"{self.auth.COOKIE_NAME}={value}"}
        ).status_code

    def test_the_raw_token_in_the_cookie_is_not_a_credential(self):
        self.assertEqual(self._with_cookie(TOKEN), 401)

    def test_a_signed_cookie_opens_the_gate_and_a_tampered_one_does_not(self):
        good = self.auth.sign_admin_cookie()
        self.assertEqual(self._with_cookie(good), 200)
        subject, exp, sig = good.split(".")
        self.assertEqual(self._with_cookie(f"{subject}.{int(exp) + 60}.{sig}"), 401)
        self.assertEqual(self._with_cookie(f"{subject}.{exp}.{'0' * len(sig)}"), 401)
        self.assertEqual(self._with_cookie(f"xx.{exp}.{sig}"), 401)

    def test_an_expired_cookie_is_refused(self):
        self.assertEqual(self._with_cookie(self.auth.sign_admin_cookie(ttl_s=-5)), 401)

    def test_a_cookie_signed_under_another_token_is_refused(self):
        _fresh_app({"ADMIN_UI_TOKEN": "another-token-9876543210", "ADMIN_UI_AUTH_REQUIRED": "true"})
        from app.core import auth as other_auth

        foreign_cookie = other_auth.sign_admin_cookie()
        # Back to the deployment under test.
        type(self).main = _fresh_app({"ADMIN_UI_TOKEN": TOKEN, "ADMIN_UI_AUTH_REQUIRED": "true"})
        type(self).client = TestClient(self.main.app)
        from app.core import auth as auth_mod

        self.auth = auth_mod
        self.assertEqual(self._with_cookie(foreign_cookie), 401)
        self.assertEqual(self._with_cookie(self.auth.sign_admin_cookie()), 200)

    def test_check_reports_a_cookie_session_as_authenticated(self):
        resp = self.client.get(
            "/api/v1/auth/check",
            headers={"Cookie": f"{self.auth.COOKIE_NAME}={self.auth.sign_admin_cookie()}"},
        )
        self.assertTrue(resp.json()["data"]["authenticated"])
        resp = self.client.get("/api/v1/auth/check", headers={"Cookie": f"{self.auth.COOKIE_NAME}={TOKEN}"})
        self.assertFalse(resp.json()["data"]["authenticated"])


class AdminCookieRenewalTests(unittest.TestCase):
    """The console keeps the token for its tab and sends it in the header;
    ``<audio>`` can only send the cookie. Without renewal the page stays
    signed in while every recording on it answers 401."""

    AUDIO = "/api/v1/sessions/no-such-session/audio/001_mic_raw.wav"
    BEARER = {"Authorization": f"Bearer {TOKEN}"}

    def setUp(self):
        self.main = _fresh_app({"ADMIN_UI_TOKEN": TOKEN, "ADMIN_UI_AUTH_REQUIRED": "true"})
        from app.core import auth as auth_mod

        self.auth = auth_mod
        self.client = TestClient(self.main.app)
        env = mock.patch.dict(os.environ, {"ADMIN_DEBUG": "1"})
        env.start()
        self.addCleanup(env.stop)

    def _renewed(self, headers: dict, path: str = "/api/v1/debug_paths") -> bool:
        client = TestClient(self.main.app)
        return self.auth.COOKIE_NAME in client.get(path, headers=headers).cookies

    def _cookie(self, value: str) -> dict:
        return {"Cookie": f"{self.auth.COOKIE_NAME}={value}"}

    def test_audio_plays_again_after_one_header_request(self):
        for stale in (TOKEN, self.auth.sign_admin_cookie(ttl_s=-5)):
            client = TestClient(self.main.app)
            client.cookies.set(self.auth.COOKIE_NAME, stale, domain="testserver.local", path="/")
            self.assertEqual(client.get(self.AUDIO).status_code, 401)
            self.assertEqual(client.get("/api/v1/debug_paths", headers=self.BEARER).status_code, 200)
            # Past the gate: the session does not exist, so not a 401.
            self.assertEqual(client.get(self.AUDIO).status_code, 404)

    def test_the_login_check_renews_too(self):
        self.assertTrue(self._renewed(self.BEARER, "/api/v1/auth/check"))

    def test_only_the_second_half_of_the_lifetime_renews(self):
        ttl = self.auth.ADMIN_SESSION_TTL_SECONDS
        fresh = self._cookie(self.auth.sign_admin_cookie())
        ageing = self._cookie(self.auth.sign_admin_cookie(ttl_s=ttl // 2 - 60))
        self.assertFalse(self._renewed({**self.BEARER, **fresh}))
        self.assertTrue(self._renewed({**self.BEARER, **ageing}))

    def test_a_cookie_cannot_extend_itself_and_a_wrong_token_gets_none(self):
        ageing = self._cookie(self.auth.sign_admin_cookie(ttl_s=60))
        self.assertFalse(self._renewed(ageing))
        wrong = {"Authorization": "Bearer wrong"}
        self.assertFalse(self._renewed(wrong))
        self.assertFalse(self._renewed(wrong, "/api/v1/auth/check"))

    def test_logout_is_not_undone_by_renewal(self):
        resp = self.client.post("/api/v1/auth/logout", headers=self.BEARER)
        ours = [v for v in resp.headers.get_list("set-cookie") if v.startswith(f"{self.auth.COOKIE_NAME}=")]
        self.assertEqual(len(ours), 1)
        self.assertIn("Max-Age=0", ours[0])

    def test_the_renewed_cookie_has_the_login_attributes(self):
        resp = self.client.get(
            "/api/v1/debug_paths", headers={**self.BEARER, "X-Forwarded-Proto": "https"}
        )
        cookie = resp.headers["set-cookie"].lower()
        for attribute in ("httponly", "samesite=lax", "secure", "path=/"):
            self.assertIn(attribute, cookie)
        self.assertNotIn(TOKEN.lower(), cookie)


class LoginRateLimitTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.main = _fresh_app({"ADMIN_UI_TOKEN": TOKEN, "ADMIN_UI_AUTH_REQUIRED": "true"})
        cls.client = TestClient(cls.main.app)

    def setUp(self):
        from app.core import auth as auth_mod

        self.auth = auth_mod
        auth_mod.LOGIN_LIMITER.reset()

    def test_repeated_failures_lock_the_address_out_even_for_the_right_token(self):
        for _ in range(self.auth.LOGIN_FAILURE_LIMIT):
            self.assertEqual(self.client.post("/api/v1/auth/login", json={"token": "nope"}).status_code, 401)
        locked = self.client.post("/api/v1/auth/login", json={"token": TOKEN})
        self.assertEqual(locked.status_code, 429)
        self.assertEqual(locked.json()["error"]["code"], "RATE_LIMITED")
        self.assertIn("retry-after", {k.lower() for k in locked.headers})

    def test_the_window_passing_lets_the_address_in_again(self):
        key = "testclient"
        for _ in range(self.auth.LOGIN_FAILURE_LIMIT):
            self.auth.LOGIN_LIMITER.record(key, now=1000.0)
        self.assertTrue(self.auth.LOGIN_LIMITER.blocked(key, now=1000.0 + self.auth.LOGIN_FAILURE_WINDOW_S - 1))
        self.assertFalse(self.auth.LOGIN_LIMITER.blocked(key, now=1000.0 + self.auth.LOGIN_FAILURE_WINDOW_S))

    def test_a_success_clears_the_count(self):
        for _ in range(self.auth.LOGIN_FAILURE_LIMIT - 1):
            self.client.post("/api/v1/auth/login", json={"token": "nope"})
        self.assertEqual(self.client.post("/api/v1/auth/login", json={"token": TOKEN}).status_code, 200)
        for _ in range(self.auth.LOGIN_FAILURE_LIMIT - 1):
            self.assertEqual(self.client.post("/api/v1/auth/login", json={"token": "nope"}).status_code, 401)

    def test_a_client_cannot_dodge_the_limit_by_forging_its_forwarded_address(self):
        for i in range(self.auth.LOGIN_FAILURE_LIMIT):
            self.client.post(
                "/api/v1/auth/login", json={"token": "nope"}, headers={"X-Forwarded-For": f"203.0.113.{i}"}
            )
        resp = self.client.post(
            "/api/v1/auth/login", json={"token": "nope"}, headers={"X-Forwarded-For": "203.0.113.200"}
        )
        self.assertEqual(resp.status_code, 429)

    def test_behind_a_trusted_proxy_only_the_entry_it_appended_counts(self):
        with mock.patch.object(self.auth, "TRUSTED_PROXY_HOPS", 1):
            for i in range(self.auth.LOGIN_FAILURE_LIMIT):
                self.client.post(
                    "/api/v1/auth/login",
                    json={"token": "nope"},
                    headers={"X-Forwarded-For": f"10.0.0.{i}, 203.0.113.7"},
                )
            resp = self.client.post(
                "/api/v1/auth/login", json={"token": TOKEN}, headers={"X-Forwarded-For": "10.0.0.99, 203.0.113.7"}
            )
            self.assertEqual(resp.status_code, 429)

    def test_addresses_are_counted_apart(self):
        hops = mock.patch.object(self.auth, "TRUSTED_PROXY_HOPS", 1)
        hops.start()
        self.addCleanup(hops.stop)
        for _ in range(self.auth.LOGIN_FAILURE_LIMIT):
            self.client.post(
                "/api/v1/auth/login", json={"token": "nope"}, headers={"X-Forwarded-For": "203.0.113.7"}
            )
        self.assertEqual(
            self.client.post(
                "/api/v1/auth/login", json={"token": TOKEN}, headers={"X-Forwarded-For": "203.0.113.7"}
            ).status_code,
            429,
        )
        self.assertEqual(
            self.client.post(
                "/api/v1/auth/login", json={"token": TOKEN}, headers={"X-Forwarded-For": "203.0.113.8"}
            ).status_code,
            200,
        )


_MT_ENV = {
    "ADMIN_MULTI_TENANT": "true",
    "ADMIN_SESSION_SECRET": "test-secret-0123456789abcdef0123456789abcdef",
    "ADMIN_ALLOW_GUEST": "true",
    "ADMIN_UI_TOKEN": TOKEN,
    "ADMIN_UI_AUTH_REQUIRED": "false",
}


class MultiTenantOperatorRoutesTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.main = _fresh_app(_MT_ENV)

    @classmethod
    def tearDownClass(cls):
        _fresh_app({"ADMIN_MULTI_TENANT": "false", "ADMIN_UI_AUTH_REQUIRED": "false"})

    def setUp(self):
        from app.core import auth as auth_mod

        self.auth = auth_mod
        auth_mod.GUEST_LIMITER.reset()

    def _guest(self) -> TestClient:
        client = TestClient(self.main.app)
        client.cookies.set(self.auth.TENANT_COOKIE_NAME, self.auth.sign_tenant_cookie("hf-alice"))
        return client

    def test_a_guest_cannot_see_or_touch_experiments_and_suites(self):
        client = self._guest()
        for method, path in (
            ("get", "/api/v1/benchmark/experiments"),
            ("post", "/api/v1/benchmark/experiments"),
            ("get", "/api/v1/benchmark/experiments/exp-1"),
            ("delete", "/api/v1/benchmark/experiments/exp-1"),
            ("post", "/api/v1/benchmark/experiments/exp-1/run"),
            ("get", "/api/v1/benchmark/experiments/exp-1/results"),
            ("get", "/api/v1/benchmark/suites"),
            ("post", "/api/v1/benchmark/suites"),
            ("delete", "/api/v1/benchmark/suites/s-1"),
        ):
            kwargs = {"json": {}} if method in ("post", "put") else {}
            resp = getattr(client, method)(path, **kwargs)
            self.assertEqual(resp.status_code, 403, f"{method.upper()} {path} -> {resp.status_code}")

    def test_the_operator_reaches_the_benchmark_routes(self):
        client = TestClient(self.main.app)
        resp = client.get("/api/v1/benchmark/experiments", headers={"Authorization": f"Bearer {TOKEN}"})
        # No orchestrator behind the test: anything but a refusal is the proxy at work.
        self.assertNotIn(resp.status_code, (401, 403))
        cookie = self.auth.sign_admin_cookie()
        resp = client.get("/api/v1/benchmark/suites", headers={"Cookie": f"{self.auth.COOKIE_NAME}={cookie}"})
        self.assertNotIn(resp.status_code, (401, 403))

    def test_guest_minting_is_rate_limited_per_address(self):
        client = TestClient(self.main.app)
        for _ in range(self.auth.GUEST_MINT_LIMIT):
            resp = client.post("/api/v1/auth/guest", headers={"X-Forwarded-For": "198.51.100.4"})
            self.assertEqual(resp.status_code, 200)
            client.cookies.clear()
        resp = client.post("/api/v1/auth/guest", headers={"X-Forwarded-For": "198.51.100.4"})
        self.assertEqual(resp.status_code, 429)
        # A browser that already holds a tenant cookie only refreshes it.
        held = self._guest()
        self.assertEqual(held.post("/api/v1/auth/guest", headers={"X-Forwarded-For": "198.51.100.4"}).status_code, 200)


class MultiTenantStartupTests(unittest.TestCase):
    def tearDown(self):
        _fresh_app({"ADMIN_MULTI_TENANT": "false", "ADMIN_UI_AUTH_REQUIRED": "false"})

    def _start(self, env: dict[str, str]):
        with mock.patch.dict(os.environ, clear=False):
            for k in ("ADMIN_SESSION_SECRET", "ADMIN_ALLOW_GUEST", "OAUTH_CLIENT_ID", "OAUTH_CLIENT_SECRET"):
                os.environ.pop(k, None)
            return _fresh_app(env)

    def test_multi_tenant_without_a_session_secret_refuses_to_start(self):
        with self.assertRaises(RuntimeError) as ctx:
            self._start({"ADMIN_MULTI_TENANT": "true", "ADMIN_ALLOW_GUEST": "true", "ADMIN_UI_AUTH_REQUIRED": "false"})
        self.assertIn("ADMIN_SESSION_SECRET", str(ctx.exception))

    def test_guests_are_off_unless_asked_for_and_then_nobody_can_sign_in(self):
        with self.assertRaises(RuntimeError) as ctx:
            self._start(
                {
                    "ADMIN_MULTI_TENANT": "true",
                    "ADMIN_SESSION_SECRET": "test-secret-0123456789abcdef0123456789abcdef",
                    "ADMIN_UI_AUTH_REQUIRED": "false",
                }
            )
        self.assertIn("ADMIN_ALLOW_GUEST", str(ctx.exception))

    def test_oauth_alone_is_a_way_in(self):
        main = self._start(
            {
                "ADMIN_MULTI_TENANT": "true",
                "ADMIN_SESSION_SECRET": "test-secret-0123456789abcdef0123456789abcdef",
                "OAUTH_CLIENT_ID": "cid",
                "OAUTH_CLIENT_SECRET": "csecret",
                "ADMIN_UI_AUTH_REQUIRED": "false",
            }
        )
        from app.core import auth as auth_mod

        self.assertFalse(auth_mod.ADMIN_ALLOW_GUEST)
        self.assertEqual(TestClient(main.app).post("/api/v1/auth/guest").status_code, 403)


if __name__ == "__main__":
    unittest.main()
