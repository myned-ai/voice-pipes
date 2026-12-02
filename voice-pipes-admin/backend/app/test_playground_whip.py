"""Tests for the Playground WebRTC WHIP proxy and capabilities endpoint."""
from __future__ import annotations

import os
import unittest
from unittest import mock

import httpx
from fastapi.testclient import TestClient

from app.test_auth import TOKEN, _fresh_app

AUTH_HEADERS = {"Authorization": f"Bearer {TOKEN}"}


class PlaygroundWhipTests(unittest.TestCase):
    def test_capabilities_reflects_webrtc_gateway_url(self) -> None:
        main = _fresh_app({"ADMIN_UI_TOKEN": TOKEN, "ADMIN_UI_AUTH_REQUIRED": "true", "WEBRTC_GATEWAY_URL": ""})
        client = TestClient(main.app)
        r = client.get("/api/v1/playground/capabilities", headers=AUTH_HEADERS)
        self.assertEqual(r.status_code, 200)
        self.assertEqual(r.json()["data"], {"webrtc_enabled": False})

        main2 = _fresh_app({
            "ADMIN_UI_TOKEN": TOKEN,
            "ADMIN_UI_AUTH_REQUIRED": "true",
        })
        client2 = TestClient(main2.app)
        with mock.patch.dict(os.environ, {"WEBRTC_GATEWAY_URL": "http://127.0.0.1:8815/"}):
            r2 = client2.get("/api/v1/playground/capabilities", headers=AUTH_HEADERS)
        self.assertEqual(r2.status_code, 200)
        self.assertEqual(r2.json()["data"], {"webrtc_enabled": True})

    def test_whip_disabled_returns_503(self) -> None:
        main = _fresh_app({"ADMIN_UI_TOKEN": TOKEN, "ADMIN_UI_AUTH_REQUIRED": "true", "WEBRTC_GATEWAY_URL": ""})
        client = TestClient(main.app)
        r = client.post(
            "/api/v1/playground/whip?worker_id=w1",
            headers={**AUTH_HEADERS, "Content-Type": "application/sdp"},
            content=b"v=0\r\n",
        )
        self.assertEqual(r.status_code, 503)

    def test_whip_offer_proxies_sdp_and_rewrites_location(self) -> None:
        main = _fresh_app({
            "ADMIN_UI_TOKEN": TOKEN,
            "ADMIN_UI_AUTH_REQUIRED": "true",
            "WEBRTC_GATEWAY_URL": "http://webrtc-gw:8815",
            "VP_CLIENT_TOKEN": "secret-client-tok",
        })
        from app.routers import playground

        captured: dict[str, object] = {}

        async def fake_lookup(worker_id: str) -> dict:
            self.assertEqual(worker_id, "worker-1")
            return {"worker_id": "worker-1", "transport_address": "10.0.0.5:8800", "pipeline_name": "demo"}

        async def fake_mint(*args, **kwargs):
            return None

        class FakeAsyncClient:
            def __init__(self, **kwargs):
                pass

            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return False

            async def post(self, url: str, content: bytes = b"", headers: dict | None = None):
                captured["post_url"] = url
                captured["post_body"] = content
                captured["post_headers"] = headers or {}
                return httpx.Response(
                    201,
                    content=b"v=0\r\ns=answer\r\n",
                    headers={
                        "Content-Type": "application/sdp",
                        "Location": "/whip/session/sess-123",
                        "Link": '<stun:stun.l.google.com:19302>; rel="ice-server"',
                        "ETag": '"sess-123"',
                    },
                )

            async def options(self, url: str):
                captured["options_url"] = url
                return httpx.Response(
                    204,
                    headers={"Link": '<stun:stun.l.google.com:19302>; rel="ice-server"'},
                )

            async def delete(self, url: str, headers: dict | None = None):
                captured["delete_url"] = url
                captured["delete_headers"] = headers or {}
                return httpx.Response(200)

        with (
            mock.patch.dict(os.environ, {
                "WEBRTC_GATEWAY_URL": "http://webrtc-gw:8815",
                "VP_CLIENT_TOKEN": "secret-client-tok",
            }),
            mock.patch.object(playground._config, "CLIENT_TOKEN", "secret-client-tok"),
            mock.patch.object(playground, "_lookup_worker", fake_lookup),
            mock.patch.object(playground, "_mint_ephemeral_token", fake_mint),
            mock.patch.object(playground.httpx, "AsyncClient", FakeAsyncClient),
        ):
            client = TestClient(main.app)
            r = client.post(
                "/api/v1/playground/whip?worker_id=worker-1",
                headers={**AUTH_HEADERS, "Content-Type": "application/sdp"},
                content=b"v=0\r\ns=offer\r\n",
            )
            self.assertEqual(r.status_code, 201)
            self.assertEqual(r.content, b"v=0\r\ns=answer\r\n")
            self.assertEqual(r.headers["location"], "/api/v1/playground/whip/sess-123")
            self.assertIn("ice-server", r.headers["link"])
            self.assertEqual(
                captured["post_url"],
                "http://webrtc-gw:8815/whip?upstream=ws%3A%2F%2F10.0.0.5%3A8800%2Fws",
            )
            self.assertEqual(captured["post_headers"]["Authorization"], "Bearer secret-client-tok")

            opt = client.options("/api/v1/playground/whip", headers=AUTH_HEADERS)
            self.assertEqual(opt.status_code, 204)
            self.assertIn("ice-server", opt.headers["link"])
            self.assertEqual(captured["options_url"], "http://webrtc-gw:8815/whip")

            d = client.delete("/api/v1/playground/whip/sess-123", headers=AUTH_HEADERS)
            self.assertEqual(d.status_code, 200)
            self.assertEqual(captured["delete_url"], "http://webrtc-gw:8815/whip/session/sess-123")
            self.assertEqual(captured["delete_headers"]["Authorization"], "Bearer secret-client-tok")
