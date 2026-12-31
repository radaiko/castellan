#! /usr/bin/env python3
"""Real-browser adversarial regression tests for sandboxed dashboard HTML.

Run from the repository root after building the Rust core binary:

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_dashboard_isolation_browser.py

The tests launch a temporary Castellan server backed by a temporary SQLite
database, a local mock Home Assistant HTTP server, and a local attacker HTTP
server. Nothing talks to a real Home Assistant instance.
Source-available, All Rights Reserved (see LICENSE).
"""

from __future__ import annotations

import http.server
import json
import os
import pathlib
import secrets
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import urllib.request
from contextlib import closing
from typing import Any

import httpx
import pytest
from playwright.sync_api import sync_playwright

ADMIN_USER = "owner"
ADMIN_PASSWORD = "correct horse battery staple"
VIEWER_USER = "viewer"
VIEWER_PASSWORD = "viewer long password 42"
HA_TOKEN_ENV = "TEST_HA_TOKEN"
LIVE_SECRET = "sensor-secret-value-9e2a"
SITE_ID = "browser-site"
DEVICE_ID = "browser-device"
BUCKET_ID = "00000000-0000-0000-0000-000000000001"
DASHBOARD_SLUG = "adversarial"

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
CORE_BIN = pathlib.Path(
    os.environ.get("CASTELLAN_BIN", REPO_ROOT / "core-rs" / "target" / "debug" / "castellan")
)


def free_port() -> int:
    with closing(socket.socket(socket.AF_INET, socket.SOCK_STREAM)) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


class RecordingHttpServer:
    """Tiny local HTTP server that records every request path."""

    def __init__(self, handler_factory):
        self.requests: list[tuple[str, str]] = []
        self._lock = threading.Lock()
        requests = self.requests
        lock = self._lock

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                pass

            def _record(self) -> None:
                with lock:
                    requests.append((self.command, self.path))

            def do_GET(self) -> None:  # noqa: N802
                self._record()
                status, content_type, body = handler_factory("GET", self.path, self.headers)
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self) -> None:  # noqa: N802
                self._record()
                length = int(self.headers.get("Content-Length", "0") or 0)
                if length:
                    self.rfile.read(length)
                status, content_type, body = handler_factory("POST", self.path, self.headers)
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                self.wfile.write(body)

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = int(self.server.server_address[1])
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def snapshot(self) -> list[tuple[str, str]]:
        with self._lock:
            return list(self.requests)

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


def mock_ha_factory(requests: list[tuple[str, str]], lock: threading.Lock, token: str):
    def handler(method: str, path: str, headers: Any) -> tuple[int, str, bytes]:
        if headers.get("Authorization") != f"Bearer {token}":
            return 401, "application/json", b'{"message":"unauthorized"}'
        with lock:
            requests.append((method, path))
        temp = {
            "entity_id": "sensor.temp",
            "state": LIVE_SECRET,
            "attributes": {"friendly_name": "Secret Temperature"},
            "last_updated": "2026-12-23T10:00:00+00:00",
        }
        hallway = {
            "entity_id": "light.hallway",
            "state": "off",
            "attributes": {"friendly_name": "Hallway Light"},
            "last_updated": "2026-12-23T10:00:00+00:00",
        }
        if method == "GET" and path == "/api/states":
            return 200, "application/json", json.dumps([temp, hallway]).encode()
        if method == "GET" and path == "/api/states/sensor.temp":
            return 200, "application/json", json.dumps(temp).encode()
        if method == "GET" and path == "/api/states/light.hallway":
            return 200, "application/json", json.dumps(hallway).encode()
        if method == "POST" and path.startswith("/api/services/"):
            # A local mock must never be reached by unauthorized dashboard
            # traffic. Returning success here would make a regression visible
            # through the recorded request list, not by touching real HA.
            return 200, "application/json", b"[]"
        return 404, "application/json", b'{"message":"not found"}'

    return handler


ATTACKER_PAGE = """<!doctype html>
<html><head><meta charset="utf-8"><title>attacker</title></head>
<body>
<p id="attacker">attacker document</p>
<script>
  window.__received = [];
  window.__portMessages = [];
  window.__ported = false;
  window.addEventListener("message", (event) => {
    window.__received.push(event.data);
  });
  const params = new URLSearchParams(window.location.search);
  const channel = params.get("channel") || "";
  parent.postMessage({
    type: "castellan:action",
    request_id: "forged-request-1",
    entity_id: "light.hallway",
    action: "toggle"
  }, "*");
  if (channel) {
    const mc = new MessageChannel();
    mc.port1.onmessage = (event) => {
      window.__ported = true;
      window.__portMessages.push(event.data);
    };
    mc.port1.start();
    parent.postMessage({ type: "castellan:hello", channel: channel }, "*", [mc.port2]);
  }
  setTimeout(() => {
    parent.postMessage({
      type: "castellan:action",
      request_id: "forged-request-2",
      entity_id: "light.hallway",
      action: "turn_on"
    }, "*");
  }, 250);
</script>
</body></html>"""


def attacker_factory():
    def handler(method: str, path: str, headers: Any) -> tuple[int, str, bytes]:
        if method == "GET" and path.startswith("/attacker"):
            return 200, "text/html; charset=utf-8", ATTACKER_PAGE.encode()
        if path.startswith("/pwn") or path.startswith("/frame") or path.startswith("/img"):
            return 200, "text/html; charset=utf-8", b"<p>should never load</p>"
        return 200, "text/plain; charset=utf-8", b"probe"

    return handler


class Stack:
    def __init__(self, tmpdir: pathlib.Path):
        self.tmpdir = tmpdir
        self.db_path = tmpdir / "castellan-browser.db"
        self.port = free_port()
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.ha_requests: list[tuple[str, str]] = []
        self.ha_lock = threading.Lock()
        self.ha_token = secrets.token_urlsafe(24)
        self.ha = RecordingHttpServer(
            mock_ha_factory(self.ha_requests, self.ha_lock, self.ha_token)
        )
        self.attacker = RecordingHttpServer(attacker_factory())
        env = os.environ.copy()
        env.update(
            {
                "CASTELLAN_BIND": f"127.0.0.1:{self.port}",
                "CASTELLAN_DB": str(self.db_path),
                "CASTELLAN_COOKIE_SECURE": "false",
                "CASTELLAN_NO_LOOP": "1",
                "CASTELLAN_ALLOWED_HOSTS": f"127.0.0.1:{self.port},localhost:{self.port}",
                "CASTELLAN_TOKEN_ENVS": HA_TOKEN_ENV,
                HA_TOKEN_ENV: self.ha_token,
                "CASTELLAN_ADMIN_USERNAME": ADMIN_USER,
                "CASTELLAN_ADMIN_PASSWORD": ADMIN_PASSWORD,
            }
        )
        self.log_path = tmpdir / "server.log"
        self._log = open(self.log_path, "wb")
        assert CORE_BIN.exists(), (
            f"missing Castellan binary at {CORE_BIN}; run `cargo build --manifest-path core-rs/Cargo.toml`"
        )
        self.process = subprocess.Popen(
            [str(CORE_BIN), "serve"],
            cwd=REPO_ROOT,
            env=env,
            stdout=self._log,
            stderr=subprocess.STDOUT,
        )
        self._wait_ready()

    def _wait_ready(self) -> None:
        deadline = time.time() + 20
        while time.time() < deadline:
            if self.process.poll() is not None:
                raise RuntimeError(
                    f"Castellan exited early ({self.process.returncode}); log:\n"
                    + self.log_path.read_text(errors="replace")
                )
            try:
                with urllib.request.urlopen(self.base_url + "/healthz", timeout=1) as resp:
                    if resp.status == 200:
                        return
            except Exception:
                time.sleep(0.05)
        raise RuntimeError("Castellan did not become ready:\n" + self.log_path.read_text(errors="replace"))

    def admin_client(self) -> httpx.Client:
        client = httpx.Client(base_url=self.base_url, timeout=10)
        resp = client.post(
            "/api/v1/auth/login", json={"username": ADMIN_USER, "password": ADMIN_PASSWORD}
        )
        assert resp.status_code == 200, resp.text
        return client

    def close(self) -> None:
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
        self._log.close()
        self.ha.close()
        self.attacker.close()


def seed_site_and_live_entity(db_path: pathlib.Path, ha_port: int) -> None:
    now = "2026-12-23T10:00:00Z"
    conn = sqlite3.connect(db_path, timeout=10)
    try:
        conn.execute(
            "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
            (SITE_ID, "Browser Site", f"http://127.0.0.1:{ha_port}", HA_TOKEN_ENV, now, now),
        )
        conn.execute("INSERT INTO site_status (site_id) VALUES (?)", (SITE_ID,))
        conn.execute(
            "INSERT INTO devices (site_id, device_id, name, bucket_id, absent, carries_camera) VALUES (?, ?, ?, ?, 0, 0)",
            (SITE_ID, DEVICE_ID, "Hall Device", BUCKET_ID),
        )
        conn.execute(
            "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state, device_id) "
            "VALUES (?, ?, ?, ?, ?, ?)",
            (SITE_ID, "sensor.temp", "sensor", "Secret Temperature", "stale", DEVICE_ID),
        )
        conn.execute(
            "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state, device_id) "
            "VALUES (?, ?, ?, ?, ?, ?)",
            (SITE_ID, "light.hallway", "light", "Hallway Light", "off", DEVICE_ID),
        )
        conn.commit()
    finally:
        conn.close()


def dashboard_html(attacker_base: str) -> str:
    pwn = attacker_base + "/pwn"
    return f"""<!doctype html><html><body>
<h1>Adversarial Board</h1>
<!--><meta http-equiv="refresh" content="0;url={pwn}">
<meta http-equiv="refresh" content="0;url={attacker_base}/pwn2">
<iframe src="{attacker_base}/frame">iframe fallback</iframe>
<img src="{attacker_base}/img.png" alt="external">
<script>fetch("{attacker_base}/script")</script>
<link rel="stylesheet" href="{attacker_base}/style.css">
<style>@import url("{attacker_base}/css"); body {{ background-image: url("{attacker_base}/bg"); }}</style>
<base href="{attacker_base}/base/">
<form action="{attacker_base}/form" method="post"><button>Send</button></form>
<a href="{attacker_base}/link">link</a>
<img src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=" alt="dot">
<span data-castellan-entity="sensor.temp" data-castellan-field="state">loading</span>
<button data-castellan-entity="light.hallway" data-castellan-action="toggle">Toggle</button>
<p data-castellan-message-for="light.hallway"></p>
</body></html>"""


def create_shared_dashboard(client: httpx.Client, html: str) -> tuple[str, str, str]:
    resp = client.post(
        "/api/v1/users",
        json={
            "username": VIEWER_USER,
            "password": VIEWER_PASSWORD,
            "display_name": "Viewer",
            "is_admin": False,
        },
    )
    assert resp.status_code == 201, resp.text
    viewer_id = resp.json()["id"]

    resp = client.post("/api/v1/groups", json={"name": "Dashboard Viewers"})
    assert resp.status_code == 201, resp.text
    group_id = resp.json()["id"]

    resp = client.put(
        f"/api/v1/groups/{group_id}/members/{viewer_id}",
        json={"acknowledge_data_disclosure": True},
    )
    assert resp.status_code in (200, 204), resp.text

    resp = client.post(
        "/api/v1/dashboards",
        json={
            "name": "Adversarial Board",
            "slug": DASHBOARD_SLUG,
            "html": html,
            "group_ids": [group_id],
            "acknowledge_data_disclosure": True,
        },
    )
    assert resp.status_code == 201, resp.text
    dashboard_id = resp.json()["id"]
    return dashboard_id, group_id, viewer_id


def login_page(page, base_url: str, username: str, password: str) -> None:
    page.goto(base_url + "/")
    page.locator("#login-username").fill(username)
    page.locator("#login-password").fill(password)
    page.locator("#login-submit").click()
    page.locator("#dashboard-nav .dashboard-nav-item").first.wait_for(timeout=15000)


def open_dashboard(page) -> Any:
    page.locator("#dashboard-nav .dashboard-nav-item").first.click()
    frame_element = page.locator("#dashboard-frame")
    frame_element.wait_for(state="visible", timeout=10000)
    deadline = time.time() + 10
    frame = None
    while time.time() < deadline:
        for candidate in page.frames:
            if "/api/v1/dashboards/" in candidate.url and "/html#castellan-channel=" in candidate.url:
                frame = candidate
                break
        if frame is not None:
            break
        page.wait_for_timeout(50)
    assert frame is not None, [f.url for f in page.frames]
    return frame


@pytest.fixture()
def stack(tmp_path: pathlib.Path):
    s = Stack(tmp_path)
    seed_site_and_live_entity(s.db_path, s.ha.port)
    try:
        yield s
    finally:
        s.close()


def test_global_dashboard_ui_creates_free_for_all_with_disclosure_acknowledgement(stack: Stack):
    client = stack.admin_client()
    try:
        resp = client.post(
            "/api/v1/users",
            json={
                "username": "freeviewer",
                "password": "free viewer password 42",
                "display_name": "Free Viewer",
                "is_admin": False,
            },
        )
        assert resp.status_code == 201, resp.text
    finally:
        client.close()

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        context = browser.new_context()
        page = context.new_page()
        page.goto(stack.base_url + "/")
        page.locator("#login-username").fill(ADMIN_USER)
        page.locator("#login-password").fill(ADMIN_PASSWORD)
        page.locator("#login-submit").click()
        page.locator('[data-page="settings"]').click()
        page.locator("#tab-dashboards").click()
        page.locator("#dashboard-toggle").wait_for(state="visible", timeout=15000)
        page.locator("#dashboard-toggle").click()
        page.locator("#dashboard-name").fill("Free Board")
        page.locator("#dashboard-slug").fill("free-board")
        page.locator("#dashboard-html").fill("<h1>Free for all</h1>")
        page.locator("#dashboard-public").check()

        # Sharing without explicit acknowledgement is rejected and stores nothing.
        page.locator("#dashboard-submit").click()
        error_toast = page.locator("#toast-region .toast.is-error").last
        error_toast.wait_for(state="visible", timeout=10000)
        assert "acknowledge" in error_toast.inner_text().lower()
        assert page.locator("#dashboards-list .card", has_text="Free Board").count() == 0

        page.locator("#dashboard-ack").check()
        page.locator("#dashboard-submit").click()
        page.locator("#dashboards-list .card", has_text="Free Board").wait_for(
            timeout=15000
        )

        # The sidebar lists dashboards under Dashboards; selecting one opens it
        # edge-to-edge with no outer header, metadata or technical notice.
        nav_item = page.locator("#dashboard-nav .dashboard-nav-item", has_text="Free Board")
        nav_item.wait_for(state="visible", timeout=15000)
        nav_item.click()
        page.locator("#dashboard-viewer").wait_for(state="visible", timeout=10000)
        assert page.locator("body").evaluate("el => el.classList.contains('is-dashboard-view')")
        assert page.locator("#dashboard-placeholder").is_hidden()
        assert not page.locator(".mobile-bar").is_visible()
        assert page.evaluate("document.activeElement && document.activeElement.id") == "page-dashboards"
        frame_title = page.locator("#dashboard-frame").get_attribute("title")
        assert frame_title is not None and "Free Board" in frame_title
        viewer_box = page.locator("#dashboard-viewer").bounding_box()
        viewport = page.viewport_size
        assert viewer_box is not None and viewport is not None
        assert abs(viewer_box["height"] - viewport["height"]) <= 2
        frame = open_dashboard(page)
        frame_margins = frame.evaluate(
            "() => { const b = getComputedStyle(document.body); return [b.marginTop, b.marginRight, b.marginBottom, b.marginLeft, b.paddingLeft, b.paddingRight]; }"
        )
        # Unstyled dashboard: no browser margin, only the default inner padding.
        assert frame_margins == ["0px", "0px", "0px", "0px", "16px", "16px"], frame_margins
        page.locator('[data-page="dashboards"]').click()
        page.locator("#dashboard-placeholder").wait_for(state="visible", timeout=10000)
        assert page.locator("#dashboard-viewer").is_hidden()

        # Narrow/tablet layout: the app header hides, a floating navigation
        # button opens the drawer, and that button does not cover the drawer.
        page.set_viewport_size({"width": 390, "height": 844})
        page.locator("#menu-toggle").wait_for(state="visible", timeout=10000)
        page.locator("#menu-toggle").click()
        page.locator("#app-shell.is-drawer-open").wait_for(state="visible", timeout=10000)
        page.locator("#dashboard-nav .dashboard-nav-item", has_text="Free Board").click()
        page.locator("#dashboard-viewer").wait_for(state="visible", timeout=10000)
        assert page.locator("body").evaluate("el => el.classList.contains('is-dashboard-view')")
        assert not page.locator(".mobile-bar").is_visible()
        assert page.locator("#dashboard-menu-btn").is_visible()
        mobile_box = page.locator("#dashboard-viewer").bounding_box()
        # The phone layout keeps a 52px strip for the navigation button.
        assert mobile_box is not None and abs(mobile_box["height"] - (844 - 52)) <= 2
        assert page.evaluate("document.activeElement && document.activeElement.id") == "page-dashboards"
        page.locator("#dashboard-menu-btn").click()
        page.locator("#app-shell.is-drawer-open").wait_for(state="visible", timeout=10000)
        assert page.locator("#dashboard-menu-btn").is_hidden()
        assert page.locator("#sidebar").is_visible()
        page.locator('#sidebar [data-page="dashboards"]').click()
        page.locator("#dashboard-placeholder").wait_for(state="visible", timeout=10000)
        assert page.locator("#menu-toggle").is_visible()
        page.set_viewport_size({"width": 1280, "height": 720})

        # Read back the persisted sharing mode through the REST API.
        client = stack.admin_client()
        try:
            listing = client.get("/api/v1/dashboards")
            assert listing.status_code == 200, listing.text
            match = next(
                item
                for item in listing.json()["dashboards"]
                if item["slug"] == "free-board"
            )
            assert match["is_public"] is True
        finally:
            client.close()
        context.close()

        # An authenticated user with no group and no device grants can view it;
        # arbitrary free-for-all HTML is not permission-filtered.
        viewer_context = browser.new_context()
        viewer_page = viewer_context.new_page()
        viewer_page.goto(stack.base_url + "/")
        viewer_page.locator("#login-username").fill("freeviewer")
        viewer_page.locator("#login-password").fill("free viewer password 42")
        viewer_page.locator("#login-submit").click()
        viewer_page.locator("#dashboard-nav .dashboard-nav-item", has_text="Free Board").wait_for(
            timeout=15000
        )
        frame = open_dashboard(viewer_page)
        assert "Free for all" in frame.locator("h1").inner_text()
        viewer_context.close()
        browser.close()


def test_adversarial_dashboard_cannot_navigate_or_receive_live_data_in_browser(stack: Stack):
    client = stack.admin_client()
    try:
        dashboard_id, _, _ = create_shared_dashboard(client, dashboard_html(stack.attacker.base_url()))

        # Plain HTTP read-back proves the navigation payload is neutralized and
        # the server emits a trusted document envelope, before exercising the browser.
        raw = client.get(f"/api/v1/dashboards/{dashboard_id}/html")
        assert raw.status_code == 200
        body = raw.text
        assert body.startswith("<!doctype html>")
        assert "http-equiv" not in body.lower()
        assert "<iframe" not in body.lower()
        assert '<script src' not in body.lower()
    finally:
        client.close()

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        context = browser.new_context()
        page = context.new_page()
        action_requests: list[str] = []
        page.on(
            "request",
            lambda req: action_requests.append(req.url) if "/actions" in req.url else None,
        )
        login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        frame = open_dashboard(page)

        value = frame.locator('[data-castellan-entity="sensor.temp"]')
        value.wait_for(timeout=10000)
        assert value.text_content() == LIVE_SECRET
        button = frame.locator('[data-castellan-entity="light.hallway"]')
        assert button.is_enabled()

        # Give browser meta-refresh, frame, image and CSS timers a chance to act.
        page.wait_for_timeout(1500)
        assert stack.attacker.snapshot() == [], "untrusted dashboard attempted an outbound request"
        assert "/api/v1/dashboards/" in frame.url and "/html#castellan-channel=" in frame.url
        assert str(stack.attacker.port) not in frame.url

        ha_snapshot = list(stack.ha_requests)
        assert ("GET", "/api/states") in ha_snapshot
        assert not any(method == "POST" for method, _ in ha_snapshot), "no action may be sent"

        # Simulate a browser-level navigation bypass that replaces the iframe
        # document after the trusted handshake. Give the new attacker document
        # even the per-load channel via its own query string: the parent must
        # not replace the one-shot port or send live snapshots to window.
        original_url = frame.url
        assert "/html#castellan-channel=" in original_url
        channel = original_url.split("#castellan-channel=", 1)[1]
        # The app shell CSP allows only same-origin frames, so model a
        # navigation to a same-origin URL fulfilled with attacker HTML. The
        # sandbox still gives it an opaque origin, just like a real bypass.
        attacker_url = f"{stack.base_url}/attacker-same-origin?channel={channel}"
        page.route(
            "**/attacker-same-origin*",
            lambda route: route.fulfill(
                status=200, content_type="text/html; charset=utf-8", body=ATTACKER_PAGE
            ),
        )
        frame.goto(attacker_url)
        page.wait_for_timeout(11500)  # allow at least one 10s live poll

        attacker_frame = next(f for f in page.frames if "/attacker-same-origin" in f.url)
        assert attacker_frame.evaluate("window.__received.length") == 0
        assert attacker_frame.evaluate("window.__ported") is False
        assert attacker_frame.evaluate("window.__portMessages.length") == 0
        assert frame.url == attacker_url
        assert action_requests == [], f"forged window action reached parent API: {action_requests}"
        assert not any(method == "POST" for method, _ in stack.ha_requests)
        # The initial malicious payload never reached the attacker server, and
        # the manual same-origin bypass was fulfilled by Playwright directly.
        assert stack.attacker.snapshot() == []
        browser.close()


def test_viewer_is_denied_live_data_and_actions_without_outbound_calls(stack: Stack):
    client = stack.admin_client()
    try:
        dashboard_id, _, _ = create_shared_dashboard(client, dashboard_html(stack.attacker.base_url()))
    finally:
        client.close()

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        context = browser.new_context()
        page = context.new_page()
        login_page(page, stack.base_url, VIEWER_USER, VIEWER_PASSWORD)
        frame = open_dashboard(page)

        value = frame.locator('[data-castellan-entity="sensor.temp"]')
        value.wait_for(timeout=10000)
        assert value.text_content() == "Unavailable"
        button = frame.locator('[data-castellan-entity="light.hallway"]')
        assert button.is_disabled(), "viewer action control must be disabled"

        # Server-side HTML and live endpoints must not disclose or fetch the
        # secret state either; the browser alone is not the trust boundary.
        html_body = page.evaluate(
            """async (id) => {
                const r = await fetch(`/api/v1/dashboards/${id}/html`);
                return { status: r.status, body: await r.text() };
            }""",
            dashboard_id,
        )
        assert html_body["status"] == 200
        assert LIVE_SECRET not in html_body["body"]

        live_body = page.evaluate(
            """async (id) => {
                const r = await fetch(`/api/v1/dashboards/${id}/live`);
                return { status: r.status, json: await r.json() };
            }""",
            dashboard_id,
        )
        assert live_body["status"] == 200
        assert live_body["json"]["entities"] == {}

        # A direct action attempt from the viewer's authenticated browser
        # session must fail closed before the mock HA service endpoint.
        action_status = page.evaluate(
            """async (id) => {
                const r = await fetch(`/api/v1/dashboards/${id}/actions`, {
                    method: "POST",
                    headers: { "Content-Type": "application/json" },
                    body: JSON.stringify({ entity_id: "light.hallway", action: "toggle" })
                });
                return r.status;
            }""",
            dashboard_id,
        )
        assert action_status == 403
        page.wait_for_timeout(500)
        assert stack.ha_requests == [], f"viewer caused outbound HA traffic: {stack.ha_requests}"
        assert stack.attacker.snapshot() == []
        browser.close()


def test_admin_action_click_and_iframe_reload_keep_message_port_working(stack: Stack):
    client = stack.admin_client()
    try:
        dashboard_id, _, _ = create_shared_dashboard(client, dashboard_html(stack.attacker.base_url()))
    finally:
        client.close()

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        context = browser.new_context()
        page = context.new_page()
        login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        frame = open_dashboard(page)
        button = frame.locator('[data-castellan-entity="light.hallway"]')
        button.wait_for(state="visible", timeout=10000)
        message = frame.locator('[data-castellan-message-for="light.hallway"]')
        button.click()
        message.wait_for(timeout=10000)
        page.wait_for_timeout(500)
        assert "Home Assistant reported state" in (message.text_content() or ""), message.text_content()
        posts = [r for r in stack.ha_requests if r[0] == "POST"]
        assert len(posts) == 1 and posts[0][1].endswith("/api/services/light/toggle"), stack.ha_requests

        # Browser-level iframe reload keeps the same channel fragment; the
        # parent must release the old port on load and allow the new trusted
        # runtime to handshake so controls do not wedge.
        page.locator("#dashboard-frame").evaluate("el => { el.src = el.src; }")
        page.wait_for_timeout(500)
        frame = next(
            f for f in page.frames if "/api/v1/dashboards/" in f.url and "/html#castellan-channel=" in f.url
        )
        button = frame.locator('[data-castellan-entity="light.hallway"]')
        button.wait_for(state="visible", timeout=10000)
        button.click()
        message = frame.locator('[data-castellan-message-for="light.hallway"]')
        message.wait_for(timeout=10000)
        page.wait_for_timeout(500)
        assert "Home Assistant reported state" in (message.text_content() or ""), message.text_content()
        posts = [r for r in stack.ha_requests if r[0] == "POST"]
        assert len(posts) == 2, stack.ha_requests
        assert stack.attacker.snapshot() == []
        browser.close()
