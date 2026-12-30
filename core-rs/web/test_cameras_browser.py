#! /usr/bin/env python3
"""Real-browser regression tests for camera access UI and still viewer.

Run from the repository root after building the Rust core binary:

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_cameras_browser.py

Uses a temporary Castellan server, a temporary SQLite database and a local
mock Home Assistant serving /api/camera_proxy/camera.front. Nothing talks to a
real Home Assistant instance. Source-available, All Rights Reserved (see
LICENSE).
"""

from __future__ import annotations

import base64
import json
import sqlite3
import time

import httpx
import pytest
from playwright.sync_api import expect, sync_playwright

import test_dashboard_isolation_browser as iso
from test_dashboard_isolation_browser import (
    ADMIN_PASSWORD,
    ADMIN_USER,
    HA_TOKEN_ENV,
    Stack,
)

SITE_ID = "browser-camera-site"
SITE_NAME = "Camera Site"
DEVICE_ID = "camera-device"
ENTITY_ID = "camera.front"
CAMERA_NAME = "Front Door Camera"
UNASSIGNED_BUCKET_ID = "00000000-0000-0000-0000-000000000001"

ADULT_USER = "adultviewer"
ADULT_NAME = "Adult Viewer"
ADULT_PASSWORD = "adult viewer password 42"
CHILD_USER = "kidviewer"
CHILD_NAME = "Kid Viewer"
CHILD_PASSWORD = "child viewer password 42"

CAMERA_PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
)


def camera_mock_factory(requests, lock, token):
    def handler(method: str, path: str, headers):
        if headers.get("Authorization") != f"Bearer {token}":
            return 401, "application/json", b'{"message":"unauthorized"}'
        with lock:
            requests.append((method, path))
        if method == "GET" and path == f"/api/camera_proxy/{ENTITY_ID}":
            return 200, "image/png", CAMERA_PNG
        return 404, "application/json", b'{"message":"not found"}'

    return handler


def seed_camera(stack: Stack) -> None:
    now = "2026-12-23T10:00:00Z"
    conn = sqlite3.connect(stack.db_path, timeout=10)
    try:
        conn.execute(
            "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) "
            "VALUES (?, ?, ?, ?, ?, ?)",
            (
                SITE_ID,
                SITE_NAME,
                f"http://127.0.0.1:{stack.ha.port}",
                HA_TOKEN_ENV,
                now,
                now,
            ),
        )
        conn.execute("INSERT INTO site_status (site_id) VALUES (?)", (SITE_ID,))
        conn.execute(
            "INSERT INTO devices (site_id, device_id, name, bucket_id, absent, carries_camera) "
            "VALUES (?, ?, ?, ?, 0, 1)",
            (SITE_ID, DEVICE_ID, "Front Camera Device", UNASSIGNED_BUCKET_ID),
        )
        conn.execute(
            "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state, device_id) "
            "VALUES (?, ?, 'camera', ?, 'idle', ?)",
            (SITE_ID, ENTITY_ID, CAMERA_NAME, DEVICE_ID),
        )
        conn.execute(
            "INSERT INTO cameras (site_id, entity_id, device_id, outdoor) VALUES (?, ?, ?, 0)",
            (SITE_ID, ENTITY_ID, DEVICE_ID),
        )
        conn.commit()
    finally:
        conn.close()


@pytest.fixture()
def camera_stack(tmp_path, monkeypatch):
    monkeypatch.setattr(iso, "mock_ha_factory", camera_mock_factory)
    stack = Stack(tmp_path)
    seed_camera(stack)
    try:
        yield stack
    finally:
        stack.close()


def create_user(stack: Stack, username: str, password: str, display_name: str, kind: str) -> str:
    client = stack.admin_client()
    try:
        resp = client.post(
            "/api/v1/users",
            json={
                "username": username,
                "password": password,
                "display_name": display_name,
                "is_admin": False,
                "kind": kind,
            },
        )
        assert resp.status_code == 201, resp.text
        assert resp.json()["kind"] == kind
        return resp.json()["id"]
    finally:
        client.close()


def login_app(page, base_url: str, username: str, password: str) -> None:
    page.goto(base_url + "/")
    page.locator("#login-username").fill(username)
    page.locator("#login-password").fill(password)
    page.locator("#login-submit").click()
    page.locator("#app-shell:not([hidden])").wait_for(timeout=15000)


def camera_proxy_hits(stack: Stack) -> int:
    return sum(
        1 for method, path in stack.ha.snapshot() if path == f"/api/camera_proxy/{ENTITY_ID}"
    )


def test_camera_settings_permissions_pictures_revocation_and_logout(camera_stack: Stack):
    stack = camera_stack
    adult_id = create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")
    page_errors: list[str] = []

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        admin_context = browser.new_context()
        page = admin_context.new_page()
        page.on("pageerror", lambda err: page_errors.append(str(err)))
        login_app(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)

        # Create a child account through the UI and choose its account kind.
        page.locator('.side-nav-item[data-page="settings"]').click()
        page.wait_for_selector("#page-settings:not([hidden])", timeout=10000)
        page.locator("#tab-users").click()
        page.wait_for_selector("#section-users:not([hidden])", timeout=5000)
        page.locator("#user-toggle").click()
        page.locator("#user-form-body:not([hidden])").wait_for(timeout=5000)
        page.locator("#user-username").fill(CHILD_USER)
        page.locator("#user-display-name").fill(CHILD_NAME)
        page.locator("#user-password").fill(CHILD_PASSWORD)
        page.locator("#user-kind").select_option("child")
        page.locator("#user-submit").click()
        page.locator("#users-list .card", has_text=CHILD_NAME).wait_for(timeout=10000)
        assert "tokens" in page.locator("#section-users").inner_text().lower()
        client = stack.admin_client()
        try:
            users = client.get("/api/v1/users?limit=500").json()["users"]
            child_row = next(user for user in users if user["username"] == CHILD_USER)
            assert child_row["kind"] == "child"
        finally:
            client.close()

        # Reload users and change an existing account's kind through the UI.
        page.reload()
        page.locator("#app-shell:not([hidden])").wait_for(timeout=10000)
        page.locator('.side-nav-item[data-page="settings"]').click()
        page.locator("#tab-users").click()
        adult_card = page.locator("#users-list .card", has_text=ADULT_NAME)
        adult_card.wait_for(timeout=10000)
        adult_select = adult_card.locator('select[id^="user-kind-"]')
        assert adult_select.input_value() == "adult"
        adult_select.select_option("guest")
        adult_card.locator("button", has_text="Save kind").click()
        page.locator(".toast", has_text="Account kind updated to Guest").wait_for(timeout=10000)
        adult_card = page.locator("#users-list .card", has_text=ADULT_NAME)
        expect(adult_card).to_contain_text("Kind: Guest", timeout=10000)
        expect(adult_card.locator('select[id^="user-kind-"]')).to_have_value("guest")
        expect(adult_card.locator("button", has_text="Save kind")).to_be_enabled()
        adult_card.locator('select[id^="user-kind-"]').select_option("adult")
        adult_card.locator("button", has_text="Save kind").click()
        page.locator(".toast", has_text="Account kind updated to Adult").wait_for(timeout=10000)
        adult_card = page.locator("#users-list .card", has_text=ADULT_NAME)
        expect(adult_card).to_contain_text("Kind: Adult", timeout=10000)
        expect(adult_card.locator('select[id^="user-kind-"]')).to_have_value("adult")
        expect(adult_card.locator("button", has_text="Save kind")).to_be_enabled()

        # Admin camera settings: indoor default, child chip disabled with reason.
        page.locator("#tab-cameras").click()
        page.wait_for_selector("#section-cameras:not([hidden])", timeout=5000)
        section = page.locator("#section-cameras")
        section.locator("text=Only the accounts you select see a camera.").wait_for(
            state="visible", timeout=5000
        )
        card = section.locator(".camera-settings-card", has_text=CAMERA_NAME)
        card.wait_for(timeout=10000)
        card_text = card.inner_text()
        assert SITE_NAME in card_text
        for forbidden in (ENTITY_ID, SITE_ID, "/api/", "http://", "https://"):
            assert forbidden not in card_text, (forbidden, card_text)

        adult_chip = card.locator(".chip-toggle", has_text=ADULT_NAME)
        child_chip = card.locator(".chip-toggle", has_text=CHILD_NAME)
        summary = card.locator(".camera-summary")
        assert child_chip.is_disabled()
        assert child_chip.get_attribute("aria-pressed") == "false"
        assert child_chip.inner_text().endswith("(child)")
        reason = child_chip.locator("xpath=..").locator(".chip-reason")
        assert reason.is_visible()
        assert "cannot see indoor cameras" in reason.inner_text()
        assert adult_chip.is_enabled()
        assert summary.inner_text() == "Nobody can see it yet"

        adult_chip.click()
        assert summary.inner_text() == "1 can see it"
        outdoor_button = card.locator(".camera-mode-btn", has_text="Outdoor")
        indoor_button = card.locator(".camera-mode-btn", has_text="Indoor")
        outdoor_button.click()
        assert outdoor_button.get_attribute("aria-pressed") == "true"
        assert child_chip.is_enabled()
        assert reason.is_hidden()
        child_chip.click()
        assert summary.inner_text() == "2 can see it"

        # Switching outdoor -> indoor visibly drops the child selection.
        indoor_button.click()
        assert indoor_button.get_attribute("aria-pressed") == "true"
        assert child_chip.is_disabled()
        assert child_chip.get_attribute("aria-pressed") == "false"
        assert reason.is_visible()
        assert summary.inner_text() == "1 can see it"

        card.locator("button.camera-save-btn").click()
        page.locator(
            "#cameras-settings-list .camera-save-status",
            has_text="Saved. Server shows: Indoor; 1 can see it.",
        ).wait_for(timeout=10000)
        page.locator(
            ".toast", has_text="Camera access saved and verified by read-back."
        ).last.wait_for(timeout=5000)

        client = stack.admin_client()
        try:
            cameras = client.get("/api/v1/cameras").json()["cameras"]
            saved = next(
                cam
                for cam in cameras
                if cam["site_id"] == SITE_ID and cam["entity_id"] == ENTITY_ID
            )
            assert saved["outdoor"] is False
            assert saved["selected_user_ids"] == [adult_id]
        finally:
            client.close()

        # Selected adult sees the Cameras entry and a refreshed still.
        adult_context = browser.new_context()
        adult_context.add_init_script(
            """(() => {
              const original = URL.revokeObjectURL.bind(URL);
              window.__castellanRevoked = [];
              URL.revokeObjectURL = function (url) {
                window.__castellanRevoked.push(url);
                return original(url);
              };
            })();"""
        )
        viewer = adult_context.new_page()
        viewer.on("pageerror", lambda err: page_errors.append(str(err)))
        login_app(viewer, stack.base_url, ADULT_USER, ADULT_PASSWORD)
        nav_cameras = viewer.locator("#nav-cameras")
        nav_cameras.wait_for(state="visible", timeout=15000)
        assert "Cameras" in viewer.locator("#sidebar").inner_text()
        nav_cameras.click()
        viewer.wait_for_selector("#page-cameras:not([hidden])", timeout=5000)
        viewer.locator("#cameras-grid .camera-tile-name", has_text=CAMERA_NAME).wait_for(
            timeout=5000
        )
        still = viewer.locator("#cameras-grid img.camera-still")
        still.wait_for(state="visible", timeout=10000)
        still_src = still.get_attribute("src")
        assert still_src and still_src.startswith("blob:")
        viewer.wait_for_function(
            "() => { const img = document.querySelector('#cameras-grid img.camera-still');"
            " return !!(img && img.complete && img.naturalWidth > 0); }",
            timeout=5000,
        )
        viewer.locator("#cameras-grid .camera-tile-status", has_text="Updated").wait_for(
            timeout=5000
        )
        status_text = viewer.locator("#cameras-grid .camera-tile-status").inner_text()
        assert "Updated " in status_text and " s ago" in status_text

        hits_before = camera_proxy_hits(stack)
        viewer.wait_for_timeout(4500)
        hits_after = camera_proxy_hits(stack)
        assert hits_after > hits_before, (hits_before, hits_after)

        # Leaving the page stops snapshot requests.
        viewer.locator('.side-nav-item[data-page="settings"]').click()
        viewer.wait_for_selector("#page-settings:not([hidden])", timeout=5000)
        viewer.wait_for_timeout(750)
        away_before = camera_proxy_hits(stack)
        viewer.wait_for_timeout(4000)
        assert camera_proxy_hits(stack) == away_before

        viewer.locator("#nav-cameras").click()
        viewer.wait_for_selector("#page-cameras:not([hidden])", timeout=5000)
        viewer.locator("#cameras-grid img.camera-still").wait_for(state="visible", timeout=10000)

        # Revocation removes the picture immediately and refreshes the list.
        client = stack.admin_client()
        try:
            resp = client.put(
                f"/api/v1/sites/{SITE_ID}/cameras/{ENTITY_ID}",
                json={"outdoor": False, "selected_user_ids": []},
            )
            assert resp.status_code == 200, resp.text
        finally:
            client.close()
        viewer.locator("#cameras-grid img").wait_for(state="detached", timeout=9000)
        viewer.locator("#nav-cameras").wait_for(state="hidden", timeout=9000)
        assert viewer.locator("#page-cameras img").count() == 0
        assert viewer.locator('img[src^="blob:"]').count() == 0

        # Re-grant, reload, then sign out: no picture may remain in the DOM and
        # the object URL must be revoked.
        client = stack.admin_client()
        try:
            resp = client.put(
                f"/api/v1/sites/{SITE_ID}/cameras/{ENTITY_ID}",
                json={"outdoor": False, "selected_user_ids": [adult_id]},
            )
            assert resp.status_code == 200, resp.text
        finally:
            client.close()
        viewer.reload()
        viewer.locator("#app-shell:not([hidden])").wait_for(timeout=10000)
        viewer.locator("#nav-cameras").wait_for(state="visible", timeout=15000)
        viewer.locator("#nav-cameras").click()
        viewer.wait_for_selector("#page-cameras:not([hidden])", timeout=5000)
        still = viewer.locator("#cameras-grid img.camera-still")
        still.wait_for(state="visible", timeout=10000)
        latest_src = still.get_attribute("src")
        assert latest_src and latest_src.startswith("blob:")
        viewer.locator("#logout-btn").click()
        viewer.wait_for_selector("#login-view:not([hidden])", timeout=10000)
        assert viewer.locator("#cameras-grid img").count() == 0
        assert viewer.locator('img[src^="blob:"]').count() == 0
        assert viewer.locator("#nav-cameras").is_hidden()
        revoked = viewer.evaluate("window.__castellanRevoked || []")
        assert latest_src in revoked, revoked

        # Signing in as a child on the same page shows no Cameras entry and no
        # picture left from the adult session.
        viewer.locator("#login-username").fill(CHILD_USER)
        viewer.locator("#login-password").fill(CHILD_PASSWORD)
        viewer.locator("#login-submit").click()
        viewer.locator("#app-shell:not([hidden])").wait_for(timeout=10000)
        viewer.wait_for_timeout(1000)
        assert viewer.locator("#nav-cameras").is_hidden()
        assert viewer.locator("#cameras-grid img").count() == 0
        assert viewer.locator('img[src^="blob:"]').count() == 0
        assert "Cameras" not in viewer.locator("#sidebar").inner_text()

        adult_context.close()
        admin_context.close()
        browser.close()

    assert not page_errors, f"unexpected page errors: {page_errors}"


def test_failed_and_stale_camera_saves_never_look_saved(camera_stack: Stack):
    stack = camera_stack
    adult_id = create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")
    page_errors: list[str] = []

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        page.on("pageerror", lambda err: page_errors.append(str(err)))
        login_app(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        page.locator('.side-nav-item[data-page="settings"]').click()
        page.locator("#tab-cameras").click()
        card = page.locator("#cameras-settings-list .camera-settings-card", has_text=CAMERA_NAME)
        card.wait_for(timeout=10000)
        adult_chip = card.locator(".chip-toggle", has_text=ADULT_NAME)
        summary = card.locator(".camera-summary")
        adult_chip.click()
        assert summary.inner_text() == "1 can see it"

        # A failed save shows the server error and reverts to the confirmed state.
        def fail_put(route):
            if route.request.method == "PUT":
                route.fulfill(
                    status=422,
                    content_type="application/json",
                    body=json.dumps(
                        {
                            "error": "unprocessable",
                            "message": "camera device is absent or missing",
                        }
                    ),
                )
            else:
                route.continue_()

        page.route("**/api/v1/sites/*/cameras/*", fail_put)
        card.locator("button.camera-save-btn").click()
        error = card.locator(".camera-save-error")
        error.wait_for(state="visible", timeout=10000)
        assert "camera device is absent or missing" in error.inner_text()
        assert card.locator(".camera-save-status").inner_text() == "Not saved"
        assert adult_chip.get_attribute("aria-pressed") == "false"
        assert summary.inner_text() == "Nobody can see it yet"
        page.unroute("**/api/v1/sites/*/cameras/*")

        # Out-of-order responses: the stale first request must never leave the
        # card marked saved. Let the first PUT's read-back see stale state once,
        # then the client reconciles and retries the latest draft.
        adult_chip.click()
        assert summary.inner_text() == "1 can see it"
        state = {"puts": 0, "reads": 0}
        saved_payload = {
            "site_id": SITE_ID,
            "site_name": SITE_NAME,
            "entity_id": ENTITY_ID,
            "name": CAMERA_NAME,
            "device_id": DEVICE_ID,
            "outdoor": False,
            "selected_user_ids": [adult_id],
        }
        stale_payload = dict(saved_payload, selected_user_ids=[])

        def count_put(route):
            if route.request.method == "PUT":
                state["puts"] += 1
            route.continue_()

        def stale_readback(route):
            state["reads"] += 1
            if state["reads"] == 1:
                route.fulfill(
                    status=200,
                    content_type="application/json",
                    body=json.dumps({"total": 1, "cameras": [stale_payload]}),
                )
            else:
                route.fulfill(
                    status=200,
                    content_type="application/json",
                    body=json.dumps({"total": 1, "cameras": [saved_payload]}),
                )

        page.route("**/api/v1/sites/*/cameras/*", count_put)
        page.route("**/api/v1/cameras", stale_readback)
        card.locator("button.camera-save-btn").click()
        page.locator(
            "#cameras-settings-list .camera-save-status",
            has_text="Saved. Server shows: Indoor; 1 can see it.",
        ).wait_for(timeout=10000)
        assert state["puts"] >= 2, state
        assert state["reads"] >= 2, state
        assert card.locator(".camera-save-error").is_hidden()
        page.unroute("**/api/v1/cameras")
        page.unroute("**/api/v1/sites/*/cameras/*")

        client = stack.admin_client()
        try:
            cameras = client.get("/api/v1/cameras").json()["cameras"]
            saved = next(cam for cam in cameras if cam["entity_id"] == ENTITY_ID)
            assert saved["selected_user_ids"] == [adult_id]
        finally:
            client.close()
        browser.close()

    assert not page_errors, f"unexpected page errors: {page_errors}"
