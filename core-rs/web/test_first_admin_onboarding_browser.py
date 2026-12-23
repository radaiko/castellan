#! /usr/bin/env python3
"""Real-browser check for first-run administrator onboarding.

Run from the repository root after building the Rust core binary:

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_first_admin_onboarding_browser.py
"""

from __future__ import annotations

import json
import os
import pathlib
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from contextlib import closing

from playwright.sync_api import sync_playwright

ADMIN_USER = "owner"
ADMIN_PASSWORD = "onboarding long password 42"
REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
CORE_BIN = pathlib.Path(
    os.environ.get("CASTELLAN_BIN", REPO_ROOT / "core-rs" / "target" / "debug" / "castellan")
)


def free_port() -> int:
    with closing(socket.socket(socket.AF_INET, socket.SOCK_STREAM)) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def post_json(url: str, body: dict) -> tuple[int, dict | str]:
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=10) as response:
            return response.status, json.loads(response.read())
    except urllib.error.HTTPError as err:
        raw = err.read().decode(errors="replace")
        try:
            return err.code, json.loads(raw)
        except json.JSONDecodeError:
            return err.code, raw


def get_json(url: str) -> tuple[int, dict | str]:
    with urllib.request.urlopen(url, timeout=10) as response:
        return response.status, json.loads(response.read())


def test_first_run_web_onboarding_creates_admin_and_closes(tmp_path: pathlib.Path):
    assert CORE_BIN.exists(), f"missing binary at {CORE_BIN}"
    port = free_port()
    base_url = f"http://127.0.0.1:{port}"
    db_path = tmp_path / "onboarding.db"
    log_path = tmp_path / "server.log"
    env = os.environ.copy()
    for key in (
        "CASTELLAN_ADMIN_USERNAME",
        "CASTELLAN_ADMIN_PASSWORD",
        "CASTELLAN_ADMIN_PASSWORD_FILE",
    ):
        env.pop(key, None)
    env.update(
        {
            "CASTELLAN_BIND": f"127.0.0.1:{port}",
            "CASTELLAN_DB": str(db_path),
            "CASTELLAN_COOKIE_SECURE": "false",
            "CASTELLAN_NO_LOOP": "1",
            "CASTELLAN_ALLOWED_HOSTS": f"127.0.0.1:{port},localhost:{port}",
        }
    )
    proc = subprocess.Popen(
        [str(CORE_BIN), "serve"],
        cwd=REPO_ROOT,
        env=env,
        stdout=open(log_path, "wb"),
        stderr=subprocess.STDOUT,
    )
    try:
        deadline = time.time() + 20
        while time.time() < deadline:
            try:
                with urllib.request.urlopen(base_url + "/healthz", timeout=1) as response:
                    if response.status == 200:
                        break
            except Exception:
                time.sleep(0.05)
        else:
            raise AssertionError("Castellan did not become ready: " + log_path.read_text())

        with sync_playwright() as p:
            browser = p.chromium.launch()
            page = browser.new_page()
            page.goto(base_url)
            page.wait_for_selector("#setup-view:not([hidden])", timeout=5000)
            assert page.locator("#setup-view").is_visible()
            assert not page.locator("#login-view").is_visible()
            assert not page.locator("#app-shell").is_visible()

            page.fill("#setup-username", ADMIN_USER)
            page.fill("#setup-password", ADMIN_PASSWORD)
            page.fill("#setup-confirm", "different long password")
            page.click("#setup-submit")
            page.wait_for_selector("#setup-error:not([hidden])", timeout=5000)
            assert "do not match" in page.locator("#setup-error").inner_text()

            page.fill("#setup-password", ADMIN_PASSWORD)
            page.fill("#setup-confirm", ADMIN_PASSWORD)
            page.click("#setup-submit")
            page.wait_for_selector("#app-shell:not([hidden])", timeout=10000)
            assert not page.locator("#setup-view").is_visible()
            assert ADMIN_USER in page.locator("#user-label").inner_text() or ADMIN_USER in page.locator("#sidebar").inner_text()

            # Reloading with the session stays signed in and never shows setup.
            page.reload()
            page.wait_for_selector("#app-shell:not([hidden])", timeout=5000)
            assert not page.locator("#setup-view").is_visible()

            # After sign-out the login form is shown, not setup.
            page.click("#logout-btn")
            page.wait_for_selector("#login-view:not([hidden])", timeout=5000)
            assert not page.locator("#setup-view").is_visible()

            # Signing in with the new admin works.
            page.fill("#login-username", ADMIN_USER)
            page.fill("#login-password", ADMIN_PASSWORD)
            page.click("#login-submit")
            page.wait_for_selector("#app-shell:not([hidden])", timeout=10000)
            browser.close()

        # The public setup endpoint is permanently closed after bootstrap.
        status, body = post_json(
            base_url + "/api/v1/setup/admin",
            {"username": "second", "password": "another long password"},
        )
        assert status == 409, body
        status, status_body = get_json(base_url + "/api/v1/setup/status")
        assert status == 200 and status_body == {"needs_setup": False}, status_body

        log_text = log_path.read_text(errors="replace")
        assert ADMIN_PASSWORD not in log_text
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
