#! /usr/bin/env python3
"""Real-browser regression tests for bucket creation and UI-managed HA tokens.

Run from the repository root after building the Rust core binary:

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_buckets_and_tokens_browser.py

The tests launch a temporary Castellan server backed by a temporary SQLite
database. No external Home Assistant instance is contacted.
Source-available, All Rights Reserved (see LICENSE).
"""

from __future__ import annotations

import json
import os
import pathlib
import socket
import stat
import subprocess
import time
import urllib.error
import urllib.request
from contextlib import closing

from playwright.sync_api import sync_playwright
import httpx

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


def get_json(url: str, cookie: str | None = None) -> tuple[int, dict | str]:
    headers = {"Cookie": cookie} if cookie else {}
    req = urllib.request.Request(url, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=10) as response:
            return response.status, json.loads(response.read())
    except urllib.error.HTTPError as err:
        raw = err.read().decode(errors="replace")
        try:
            return err.code, json.loads(raw)
        except json.JSONDecodeError:
            return err.code, raw


def test_bucket_creation_and_ui_managed_token(tmp_path: pathlib.Path):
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
    token = "browser-ui-token-7c2e9f1a4b"
    replaced_token = "browser-ui-token-replaced-51ad"
    page_errors: list[str] = []
    console_errors: list[str] = []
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
            page.on(
                "console",
                lambda msg: console_errors.append(msg.text) if msg.type == "error" else None,
            )
            page.goto(base_url)
            page.wait_for_selector("#setup-view:not([hidden])", timeout=5000)
            page.fill("#setup-username", ADMIN_USER)
            page.fill("#setup-password", ADMIN_PASSWORD)
            page.fill("#setup-confirm", ADMIN_PASSWORD)
            page.click("#setup-submit")
            page.wait_for_selector("#app-shell:not([hidden])", timeout=10000)

            # --- bucket creation through the UI ---
            page.click('.side-nav-item[data-page="settings"]')
            page.wait_for_selector("#page-settings:not([hidden])", timeout=5000)
            page.click("#tab-buckets")
            page.wait_for_selector("#section-buckets:not([hidden])", timeout=5000)
            page.click("#bucket-toggle")
            page.wait_for_selector("#bucket-form-body:not([hidden])", timeout=5000)
            page.fill("#bucket-name", "Kitchen")
            page.click("#bucket-submit")

            kitchen = page.locator("#buckets-list h3", has_text="Kitchen")
            kitchen.wait_for(timeout=5000)
            assert kitchen.count() == 1, "created bucket must appear exactly once"
            assert page.locator("#bucket-error").is_hidden()
            assert page.locator(".toast", has_text="Bucket created").count() >= 1
            assert not page_errors, f"unexpected page errors: {page_errors}"

            # The bucket survives a reload and can be edited in the UI.
            page.reload()
            page.wait_for_selector("#app-shell:not([hidden])", timeout=5000)
            page.click('.side-nav-item[data-page="settings"]')
            page.click("#tab-buckets")
            page.locator("#buckets-list h3", has_text="Kitchen").wait_for(timeout=5000)
            card = page.locator("#buckets-list li", has_text="Kitchen")
            card.locator("button", has_text="Edit bucket").click()
            name_input = card.locator('input[id^="bucket-edit-name-"]')
            name_input.wait_for(timeout=5000)
            name_input.fill("Kitchen & Pantry")
            card.locator("button", has_text="Save bucket").click()
            page.locator("#buckets-list h3", has_text="Kitchen & Pantry").wait_for(timeout=5000)
            headings = page.locator("#buckets-list h3").all_inner_texts()
            assert "Kitchen & Pantry" in headings
            assert "Kitchen" not in headings, headings

            # --- site creation with a UI-managed HA token ---
            page.click("#tab-sites")
            page.wait_for_selector("#section-sites:not([hidden])", timeout=5000)
            page.click("#site-toggle")
            page.wait_for_selector("#site-form-body:not([hidden])", timeout=5000)
            page.fill("#site-name", "Home")
            # Unreachable local port: creation must still persist and show the
            # sync failure without leaking the token.
            page.fill("#site-url", "http://127.0.0.1:9")
            page.fill("#site-token", token)
            page.click("#site-submit")
            site_card = page.locator("#sites-list li", has_text="Home")
            site_card.wait_for(timeout=10000)
            assert "Token: stored encrypted" in site_card.inner_text()
            assert token not in page.content()
            assert page.locator("#site-token").input_value() == ""

            # Replace the token through the UI and verify read-back.
            site_card.locator("button", has_text="Replace token").click()
            replace_input = site_card.locator('input[id^="site-token-replace-"]')
            replace_input.wait_for(timeout=5000)
            replace_input.fill(replaced_token)
            site_card.locator("button", has_text="Save token").click()
            page.locator(".toast", has_text="Token saved and verified").wait_for(timeout=5000)
            assert token not in page.content()
            assert replaced_token not in page.content()
            assert not page_errors, f"unexpected page errors: {page_errors}"
            # The intentionally unreachable HA URL yields a network error log;
            # Chromium also complains about a pre-existing site-id HTML pattern.
            unexpected_console = [
                text
                for text in console_errors
                if "Failed to load resource" not in text
                and "Pattern attribute value" not in text
            ]
            assert not unexpected_console, f"unexpected console errors: {unexpected_console}"
            browser.close()

        # Verify persisted state through the API and on disk.
        status, setup = get_json(base_url + "/api/v1/setup/status")
        assert status == 200 and setup == {"needs_setup": False}, setup
        with httpx.Client(base_url=base_url, timeout=10) as client:
            login = client.post(
                "/api/v1/auth/login",
                json={"username": ADMIN_USER, "password": ADMIN_PASSWORD},
            )
            assert login.status_code == 200, login.text
            buckets = client.get("/api/v1/buckets")
            assert buckets.status_code == 200, buckets.text
            names = [b["name"] for b in buckets.json()["buckets"]]
            assert "Kitchen & Pantry" in names, names
            sites = client.get("/api/v1/sites")
            assert sites.status_code == 200, sites.text
            site_rows = sites.json()["sites"]
            assert len(site_rows) == 1, site_rows
            assert site_rows[0]["token_stored"] is True
            assert site_rows[0]["token_env"] is None
            for secret in (token, replaced_token):
                assert secret not in sites.text
        log_text = log_path.read_text(errors="replace")
        for secret in (token, replaced_token):
            assert secret not in log_text, "HA token must never be logged"
            for path in tmp_path.iterdir():
                if path.is_file() and path.name != "server.log":
                    assert secret.encode() not in path.read_bytes(), (
                        f"plaintext token found in {path.name}"
                    )
        key_path = pathlib.Path(str(db_path) + ".key")
        assert key_path.exists(), "default key file must be generated beside the database"
        assert stat.S_IMODE(key_path.stat().st_mode) == 0o600
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
        log_file.close()
