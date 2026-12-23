#! /usr/bin/env python3
"""Real-browser regression tests for editing and deleting a HA connection.

Run from the repository root after building the Rust core binary:

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_site_edit_delete_browser.py
Source-available, All Rights Reserved (see LICENSE).
"""

from __future__ import annotations

import os
import pathlib
import socket
import subprocess
import time
import urllib.request
from contextlib import closing

import httpx
from playwright.sync_api import sync_playwright

ADMIN_USER = "owner"
ADMIN_PASSWORD = "browser long password 42"
REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
CORE_BIN = pathlib.Path(
    os.environ.get("CASTELLAN_BIN", REPO_ROOT / "core-rs" / "target" / "debug" / "castellan")
)


def free_port() -> int:
    with closing(socket.socket(socket.AF_INET, socket.SOCK_STREAM)) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def test_edit_and_delete_site_connection(tmp_path: pathlib.Path):
    assert CORE_BIN.exists(), f"missing binary at {CORE_BIN}"
    port = free_port()
    base_url = f"http://127.0.0.1:{port}"
    db_path = tmp_path / "browser.db"
    log_path = tmp_path / "server.log"
    env = os.environ.copy()
    for key in (
        "CASTELLAN_ADMIN_USERNAME",
        "CASTELLAN_ADMIN_PASSWORD",
        "CASTELLAN_ADMIN_PASSWORD_FILE",
        "CASTELLAN_SECRET_KEY",
        "CASTELLAN_SECRET_KEY_FILE",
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
    log_file = open(log_path, "wb")
    proc = subprocess.Popen(
        [str(CORE_BIN), "serve"],
        cwd=REPO_ROOT,
        env=env,
        stdout=log_file,
        stderr=subprocess.STDOUT,
    )
    secret = "browser-site-token-4a7d9c"
    page_errors: list[str] = []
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
            page.on("pageerror", lambda err: page_errors.append(str(err)))
            page.goto(base_url)
            page.wait_for_selector("#setup-view:not([hidden])", timeout=5000)
            page.fill("#setup-username", ADMIN_USER)
            page.fill("#setup-password", ADMIN_PASSWORD)
            page.fill("#setup-confirm", ADMIN_PASSWORD)
            page.click("#setup-submit")
            page.wait_for_selector("#app-shell:not([hidden])", timeout=10000)

            page.click('.side-nav-item[data-page="settings"]')
            page.wait_for_selector("#section-sites:not([hidden])", timeout=5000)
            page.click("#site-toggle")
            page.wait_for_selector("#site-form-body:not([hidden])", timeout=5000)
            page.fill("#site-name", "Home")
            page.fill("#site-url", "http://127.0.0.1:9")
            page.fill("#site-token", secret)
            page.click("#site-submit")
            card = page.locator("#sites-list li", has_text="Home")
            card.wait_for(timeout=10000)

            # Edit the connection name and URL; the stored token stays intact.
            edit_button = card.locator("button", has_text="Edit connection")
            edit_button.wait_for(timeout=5000)
            edit_button.click()
            name_input = card.locator('input[id^="site-edit-name-"]')
            url_input = card.locator('input[id^="site-edit-url-"]')
            name_input.wait_for(timeout=5000)
            assert name_input.input_value() == "Home"
            assert url_input.input_value() == "http://127.0.0.1:9"
            name_input.fill("Home Renamed")
            url_input.fill("http://127.0.0.1:8")
            card.locator("button", has_text="Save connection").click()
            page.locator(".toast", has_text="Connection updated and verified").wait_for(timeout=5000)
            renamed = page.locator("#sites-list li", has_text="Home Renamed")
            renamed.wait_for(timeout=5000)
            text = renamed.inner_text()
            assert "URL: http://127.0.0.1:8" in text, text
            assert "Token: stored encrypted" in text, text
            assert secret not in page.content()

            # Delete with the hold-to-confirm control and verify it is gone.
            delete_button = renamed.locator("button", has_text="Hold to delete")
            delete_button.wait_for(timeout=5000)
            box = delete_button.bounding_box()
            assert box is not None
            page.mouse.move(box["x"] + box["width"] / 2, box["y"] + box["height"] / 2)
            page.mouse.down()
            page.wait_for_timeout(900)
            page.mouse.up()
            page.locator(".toast", has_text="Connection deleted").wait_for(timeout=5000)
            page.wait_for_function(
                "() => !document.querySelector('#sites-list').innerText.includes('Home Renamed')",
                timeout=5000,
            )
            assert not page_errors, f"unexpected page errors: {page_errors}"
            browser.close()

        # Read-back via API: the connection no longer exists.
        with httpx.Client(base_url=base_url, timeout=10) as client:
            login = client.post(
                "/api/v1/auth/login",
                json={"username": ADMIN_USER, "password": ADMIN_PASSWORD},
            )
            assert login.status_code == 200, login.text
            sites = client.get("/api/v1/sites")
            assert sites.status_code == 200, sites.text
            assert sites.json()["sites"] == [], sites.text
            for path in tmp_path.iterdir():
                if path.is_file():
                    assert secret.encode() not in path.read_bytes(), f"plaintext token in {path.name}"
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
        log_file.close()
