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


def set_document_hidden(page, hidden: bool) -> None:
    page.evaluate(
        """(hidden) => {
          Object.defineProperty(document, 'hidden', {
            configurable: true,
            get: () => hidden
          });
          document.dispatchEvent(new Event('visibilitychange'));
        }""",
        hidden,
    )


def switch_context_account(context, base_url: str, username: str, password: str) -> None:
    resp = context.request.post(
        base_url + "/api/v1/auth/login",
        data=json.dumps({"username": username, "password": password}),
        headers={"Content-Type": "application/json"},
    )
    assert resp.status == 200, resp.text()


def select_camera_users(stack: Stack, user_ids: list[str], outdoor: bool = False) -> None:
    client = stack.admin_client()
    try:
        resp = client.put(
            f"/api/v1/sites/{SITE_ID}/cameras/{ENTITY_ID}",
            json={"outdoor": outdoor, "selected_user_ids": user_ids},
        )
        assert resp.status_code == 200, resp.text
    finally:
        client.close()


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

        # A read-back mismatch must show the server's actual state, not mark
        # the card saved, and must not automatically replay the selection.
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
        error.wait_for(state="visible", timeout=10000)
        assert "not confirmed" in error.inner_text().lower()
        assert "Indoor; Nobody can see it yet" in error.inner_text()
        assert card.locator(".camera-save-status").inner_text() == "Not saved"
        assert adult_chip.get_attribute("aria-pressed") == "false"
        assert summary.inner_text() == "Nobody can see it yet"
        assert state == {"puts": 1, "reads": 1}, state

        # The admin must choose accounts and explicitly Save again.
        adult_chip.click()
        assert summary.inner_text() == "1 can see it"
        card.locator("button.camera-save-btn").click()
        page.locator(
            "#cameras-settings-list .camera-save-status",
            has_text="Saved. Server shows: Indoor; 1 can see it.",
        ).wait_for(timeout=10000)
        assert state == {"puts": 2, "reads": 2}, state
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


def test_hidden_camera_page_removes_names_and_refetches_permitted(camera_stack: Stack):
    stack = camera_stack
    adult_id = create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")
    select_camera_users(stack, [adult_id])
    page_errors: list[str] = []

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        context = browser.new_context()
        page = context.new_page()
        page.on("pageerror", lambda err: page_errors.append(str(err)))
        login_app(page, stack.base_url, ADULT_USER, ADULT_PASSWORD)
        page.locator("#nav-cameras").wait_for(state="visible", timeout=15000)
        page.locator("#nav-cameras").click()
        page.wait_for_selector("#page-cameras:not([hidden])", timeout=5000)
        page.locator("#cameras-grid img.camera-still").wait_for(state="visible", timeout=10000)
        assert CAMERA_NAME in page.locator("#cameras-grid").inner_text()

        set_document_hidden(page, True)
        assert page.locator("#cameras-grid .camera-tile").count() == 0
        assert page.locator("#cameras-grid img").count() == 0
        assert CAMERA_NAME not in page.locator("#cameras-grid").inner_text()
        assert page.locator("#nav-cameras").is_hidden()

        permitted = {"calls": 0}

        def empty_permitted(route):
            permitted["calls"] += 1
            route.fulfill(
                status=200,
                content_type="application/json",
                body=json.dumps({"total": 0, "cameras": []}),
            )

        page.route("**/api/v1/cameras/permitted", empty_permitted)
        set_document_hidden(page, False)
        page.wait_for_selector("#page-dashboards:not([hidden])", timeout=10000)
        page.wait_for_timeout(300)
        assert permitted["calls"] >= 1
        assert page.locator("#cameras-grid .camera-tile").count() == 0
        assert CAMERA_NAME not in page.locator("body").inner_text()
        assert page.locator("#nav-cameras").is_hidden()
        page.unroute("**/api/v1/cameras/permitted")
        context.close()
        browser.close()

    assert not page_errors, f"unexpected page errors: {page_errors}"


def test_visibility_and_pageshow_clear_camera_content_on_account_switch(camera_stack: Stack):
    stack = camera_stack
    adult_id = create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")
    create_user(stack, CHILD_USER, CHILD_PASSWORD, CHILD_NAME, "child")
    select_camera_users(stack, [adult_id])
    page_errors: list[str] = []

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])

        admin_context = browser.new_context()
        admin_page = admin_context.new_page()
        admin_page.on("pageerror", lambda err: page_errors.append(str(err)))
        login_app(admin_page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        admin_page.locator('.side-nav-item[data-page="settings"]').click()
        admin_page.locator("#tab-cameras").click()
        card = admin_page.locator(
            "#cameras-settings-list .camera-settings-card", has_text=CAMERA_NAME
        )
        card.wait_for(timeout=10000)
        assert CAMERA_NAME in admin_page.locator("#cameras-settings-list").inner_text()

        # Restoring the tab as the same admin must keep only the selected
        # Camera settings section visible after session revalidation.
        set_document_hidden(admin_page, True)
        set_document_hidden(admin_page, False)
        admin_page.locator(
            "#cameras-settings-list .camera-settings-card", has_text=CAMERA_NAME
        ).wait_for(timeout=10000)
        assert admin_page.locator("#section-cameras").is_visible()
        for section_id in (
            "section-sites",
            "section-dashboards",
            "section-buckets",
            "section-users",
            "section-tokens",
            "section-account",
        ):
            assert admin_page.locator("#" + section_id).is_hidden(), section_id

        switch_context_account(admin_context, stack.base_url, CHILD_USER, CHILD_PASSWORD)
        set_document_hidden(admin_page, True)
        set_document_hidden(admin_page, False)
        admin_page.wait_for_function(
            """() => {
              const settings = document.querySelector('#cameras-settings-list');
              const tab = document.querySelector('#tab-cameras');
              return !!(settings && settings.children.length === 0 && tab && tab.hidden);
            }""",
            timeout=10000,
        )
        admin_page.wait_for_timeout(300)
        assert CAMERA_NAME not in admin_page.locator("body").inner_text()
        assert admin_page.locator("#nav-cameras").is_hidden()
        assert "Cameras" not in admin_page.locator("#sidebar").inner_text()

        adult_context = browser.new_context()
        adult_page = adult_context.new_page()
        adult_page.on("pageerror", lambda err: page_errors.append(str(err)))
        login_app(adult_page, stack.base_url, ADULT_USER, ADULT_PASSWORD)
        adult_page.locator("#nav-cameras").wait_for(state="visible", timeout=15000)
        adult_page.locator("#nav-cameras").click()
        adult_page.wait_for_selector("#page-cameras:not([hidden])", timeout=5000)
        adult_page.locator("#cameras-grid img.camera-still").wait_for(state="visible", timeout=10000)
        assert CAMERA_NAME in adult_page.locator("#cameras-grid").inner_text()

        switch_context_account(adult_context, stack.base_url, CHILD_USER, CHILD_PASSWORD)
        adult_page.evaluate(
            "() => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }))"
        )
        adult_page.wait_for_function(
            """() => {
              const nav = document.querySelector('#nav-cameras');
              const grid = document.querySelector('#cameras-grid');
              return !!(nav && nav.hidden && grid && grid.children.length === 0);
            }""",
            timeout=10000,
        )
        adult_page.wait_for_timeout(300)
        assert CAMERA_NAME not in adult_page.locator("body").inner_text()
        assert adult_page.locator("#cameras-grid img").count() == 0
        assert "Cameras" not in adult_page.locator("#sidebar").inner_text()

        adult_context.close()
        admin_context.close()
        browser.close()

    assert not page_errors, f"unexpected page errors: {page_errors}"


def test_inactive_selected_accounts_are_shown_preserved_and_rejections_reported(
    camera_stack: Stack,
):
    stack = camera_stack
    adult_id = create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")
    inactive_id = create_user(
        stack, "formerviewer", "former viewer password 42", "Former Viewer", "adult"
    )
    client = stack.admin_client()
    try:
        resp = client.patch(f"/api/v1/users/{inactive_id}", json={"is_active": False})
        assert resp.status_code == 200, resp.text
    finally:
        client.close()
    select_camera_users(stack, [adult_id, inactive_id])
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
        inactive_chip = card.locator(".chip-toggle", has_text="Former Viewer")
        inactive_chip.wait_for(state="visible", timeout=5000)
        assert "inactive" in inactive_chip.inner_text().lower()
        assert inactive_chip.get_attribute("aria-pressed") == "true"
        assert inactive_chip.is_enabled()
        assert card.locator(".camera-summary").inner_text() == "1 can see it"

        bodies: list[dict] = []

        def capture_put(route):
            if route.request.method == "PUT":
                bodies.append(json.loads(route.request.post_data or "{}"))
            route.continue_()

        page.route("**/api/v1/sites/*/cameras/*", capture_put)
        card.locator("button.camera-save-btn").click()
        page.locator(
            "#cameras-settings-list .camera-save-status",
            has_text="Saved. Server shows: Indoor; 1 can see it (1 inactive selected).",
        ).wait_for(timeout=10000)
        assert bodies and sorted(bodies[-1]["selected_user_ids"]) == sorted(
            [adult_id, inactive_id]
        ), bodies
        page.unroute("**/api/v1/sites/*/cameras/*")

        client = stack.admin_client()
        try:
            cameras = client.get("/api/v1/cameras").json()["cameras"]
            saved = next(cam for cam in cameras if cam["entity_id"] == ENTITY_ID)
            assert sorted(saved["selected_user_ids"]) == sorted([adult_id, inactive_id])
        finally:
            client.close()

        # An inactive child stored on an outdoor camera is preserved on an
        # indoor save attempt; the server rejects it and the UI reports that
        # rejection with the server's actual state instead of hiding it.
        inactive_child_id = create_user(
            stack, "inactivekid", "inactive child password 42", "Inactive Kid", "child"
        )
        client = stack.admin_client()
        try:
            resp = client.patch(f"/api/v1/users/{inactive_child_id}", json={"is_active": False})
            assert resp.status_code == 200, resp.text
        finally:
            client.close()
        select_camera_users(stack, [inactive_child_id], outdoor=True)

        page.reload()
        page.locator("#app-shell:not([hidden])").wait_for(timeout=10000)
        page.locator('.side-nav-item[data-page="settings"]').click()
        page.locator("#tab-cameras").click()
        card = page.locator("#cameras-settings-list .camera-settings-card", has_text=CAMERA_NAME)
        card.wait_for(timeout=10000)
        inactive_child_chip = card.locator(".chip-toggle", has_text="Inactive Kid")
        inactive_child_chip.wait_for(state="visible", timeout=5000)
        assert "inactive" in inactive_child_chip.inner_text().lower()
        assert card.locator(".camera-mode-btn", has_text="Outdoor").get_attribute(
            "aria-pressed"
        ) == "true"
        card.locator(".camera-mode-btn", has_text="Indoor").click()
        assert inactive_child_chip.get_attribute("aria-pressed") == "true"
        card.locator("button.camera-save-btn").click()
        error = card.locator(".camera-save-error")
        error.wait_for(state="visible", timeout=10000)
        assert "child and guest users cannot be selected for an indoor camera" in error.inner_text()
        assert card.locator(".camera-save-status").inner_text() == "Not saved"
        assert card.locator(".camera-mode-btn", has_text="Outdoor").get_attribute(
            "aria-pressed"
        ) == "true"
        assert inactive_child_chip.get_attribute("aria-pressed") == "true"
        assert card.locator(".camera-summary").inner_text() == "Nobody can see it yet"

        client = stack.admin_client()
        try:
            cameras = client.get("/api/v1/cameras").json()["cameras"]
            saved = next(cam for cam in cameras if cam["entity_id"] == ENTITY_ID)
            assert saved["outdoor"] is True
            assert saved["selected_user_ids"] == [inactive_child_id]
        finally:
            client.close()

        inactive_child_chip.click()
        card.locator(".camera-mode-btn", has_text="Indoor").click()
        card.locator("button.camera-save-btn").click()
        page.locator(
            "#cameras-settings-list .camera-save-status",
            has_text="Saved. Server shows: Indoor; Nobody can see it yet.",
        ).wait_for(timeout=10000)
        browser.close()

    assert not page_errors, f"unexpected page errors: {page_errors}"


def test_persistent_snapshot_404_backs_off_across_tile_recreation(camera_stack: Stack):
    stack = camera_stack
    adult_id = create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")
    select_camera_users(stack, [adult_id])
    page_errors: list[str] = []
    snapshot_requests: list[str] = []

    def not_found(route):
        if route.request.method == "GET":
            snapshot_requests.append(route.request.url)
            route.fulfill(
                status=404,
                content_type="application/json",
                body=json.dumps({"error": "not_found", "message": "camera not found"}),
            )
        else:
            route.continue_()

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        page.on("pageerror", lambda err: page_errors.append(str(err)))
        login_app(page, stack.base_url, ADULT_USER, ADULT_PASSWORD)
        page.locator("#nav-cameras").wait_for(state="visible", timeout=15000)
        page.route("**/api/v1/sites/*/cameras/*/snapshot", not_found)
        page.locator("#nav-cameras").click()
        page.wait_for_selector("#page-cameras:not([hidden])", timeout=5000)
        tile = page.locator("#cameras-grid .camera-tile", has_text=CAMERA_NAME)
        tile.wait_for(timeout=10000)
        page.locator("#cameras-grid .camera-tile-status", has_text="Picture unavailable").wait_for(
            timeout=5000
        )
        assert page.locator("#cameras-grid img[src]").count() == 0
        page.wait_for_timeout(1800)
        assert len(snapshot_requests) == 1, snapshot_requests

        # Logout clears the per-camera backoff; signing in again retries once.
        page.locator("#logout-btn").click()
        page.wait_for_selector("#login-view:not([hidden])", timeout=10000)
        page.locator("#login-username").fill(ADULT_USER)
        page.locator("#login-password").fill(ADULT_PASSWORD)
        page.locator("#login-submit").click()
        page.locator("#app-shell:not([hidden])").wait_for(timeout=10000)
        page.locator("#nav-cameras").wait_for(state="visible", timeout=15000)
        page.locator("#nav-cameras").click()
        page.locator("#cameras-grid .camera-tile-status", has_text="Picture unavailable").wait_for(
            timeout=10000
        )
        assert len(snapshot_requests) == 2, snapshot_requests
        page.wait_for_timeout(1200)
        assert len(snapshot_requests) == 2, snapshot_requests
        browser.close()

    assert not page_errors, f"unexpected page errors: {page_errors}"


def test_failed_save_verification_never_restores_previous_saved_message(camera_stack: Stack):
    stack = camera_stack
    create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")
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
        status = card.locator(".camera-save-status")

        adult_chip.click()
        card.locator("button.camera-save-btn").click()
        status.filter(has_text="Saved. Server shows: Indoor; 1 can see it.").wait_for(timeout=10000)

        fail_reads = {"fail": True}

        def failing_cameras(route):
            if route.request.method == "GET" and fail_reads["fail"]:
                route.fulfill(
                    status=500,
                    content_type="application/json",
                    body=json.dumps({"error": "internal", "message": "read-back unavailable"}),
                )
            else:
                route.continue_()

        page.route("**/api/v1/cameras", failing_cameras)
        adult_chip.click()
        assert card.locator(".camera-summary").inner_text() == "Nobody can see it yet"
        card.locator("button.camera-save-btn").click()
        error = card.locator(".camera-save-error")
        error.wait_for(state="visible", timeout=10000)
        assert "Could not verify saved camera settings" in error.inner_text()
        assert status.inner_text() == "Not verified"

        # Toggling back to the old server state without saving must not bring
        # back the previous "Saved" confirmation while server state is unknown.
        adult_chip.click()
        page.wait_for_timeout(150)
        assert "Saved" not in status.inner_text()
        assert status.inner_text() == "Not verified"

        fail_reads["fail"] = False
        card.locator("button.camera-save-btn").click()
        status.filter(has_text="Saved. Server shows: Indoor; 1 can see it.").wait_for(timeout=10000)
        assert card.locator(".camera-save-error").is_hidden()
        page.unroute("**/api/v1/cameras")
        browser.close()

    assert not page_errors, f"unexpected page errors: {page_errors}"


def test_403_camera_errors_clear_content_and_revalidate_session(camera_stack: Stack):
    stack = camera_stack
    create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")
    page_errors: list[str] = []

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        page.on("pageerror", lambda err: page_errors.append(str(err)))
        auth_me_calls: list[str] = []
        page.on("request", lambda req: auth_me_calls.append(req.url) if req.url.endswith("/api/v1/auth/me") else None)
        login_app(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)

        def open_camera_settings():
            page.locator('.side-nav-item[data-page="settings"]').click()
            page.locator("#tab-cameras").click()
            card = page.locator("#cameras-settings-list .camera-settings-card", has_text=CAMERA_NAME)
            card.wait_for(timeout=10000)
            return card

        def wait_for_auth_recheck(before_count: int):
            deadline = time.time() + 5
            while time.time() < deadline:
                if len(auth_me_calls) > before_count:
                    return
                page.wait_for_timeout(50)
            raise AssertionError("session was not revalidated after camera 403")

        card = open_camera_settings()

        # 403 on save verification clears the cards and revalidates the session.
        def forbidden_cameras(route):
            if route.request.method == "GET":
                route.fulfill(
                    status=403,
                    content_type="application/json",
                    body=json.dumps({"error": "forbidden", "message": "admin required"}),
                )
            else:
                route.continue_()

        page.route("**/api/v1/cameras", forbidden_cameras)
        before = len(auth_me_calls)
        card.locator("button.camera-save-btn").click()
        page.wait_for_function(
            "() => document.querySelector('#cameras-settings-list').children.length === 0",
            timeout=10000,
        )
        wait_for_auth_recheck(before)
        assert CAMERA_NAME not in page.locator("body").inner_text()
        page.unroute("**/api/v1/cameras")

        # 403 on the save request itself clears content and revalidates too.
        page.reload()
        page.locator("#app-shell:not([hidden])").wait_for(timeout=10000)
        card = open_camera_settings()

        def forbidden_put(route):
            if route.request.method == "PUT":
                route.fulfill(
                    status=403,
                    content_type="application/json",
                    body=json.dumps({"error": "forbidden", "message": "admin required"}),
                )
            else:
                route.continue_()

        page.route("**/api/v1/sites/*/cameras/*", forbidden_put)
        before = len(auth_me_calls)
        card.locator("button.camera-save-btn").click()
        page.wait_for_function(
            "() => document.querySelector('#cameras-settings-list').children.length === 0",
            timeout=10000,
        )
        wait_for_auth_recheck(before)
        assert CAMERA_NAME not in page.locator("body").inner_text()
        page.unroute("**/api/v1/sites/*/cameras/*")

        # 403 on the permitted refresh after a save clears all camera content.
        page.reload()
        page.locator("#app-shell:not([hidden])").wait_for(timeout=10000)
        card = open_camera_settings()

        def forbidden_permitted(route):
            route.fulfill(
                status=403,
                content_type="application/json",
                body=json.dumps({"error": "forbidden", "message": "admin required"}),
            )

        page.route("**/api/v1/cameras/permitted", forbidden_permitted)
        before = len(auth_me_calls)
        card.locator("button.camera-save-btn").click()
        page.wait_for_function(
            "() => document.querySelector('#cameras-settings-list').children.length === 0",
            timeout=10000,
        )
        wait_for_auth_recheck(before)
        assert CAMERA_NAME not in page.locator("body").inner_text()
        page.unroute("**/api/v1/cameras/permitted")
        browser.close()

    assert not page_errors, f"unexpected page errors: {page_errors}"


def test_delayed_save_cannot_land_behind_a_newer_one(camera_stack: Stack):
    stack = camera_stack
    adult_id = create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")

    def selected_on_server():
        client = stack.admin_client()
        try:
            return client.get("/api/v1/cameras").json()["cameras"][0]["selected_user_ids"]
        finally:
            client.close()

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        login_app(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        page.locator('.side-nav-item[data-page="settings"]').click()
        page.locator("#tab-cameras").click()
        card = page.locator("#cameras-settings-list .camera-settings-card", has_text=CAMERA_NAME)
        card.wait_for(timeout=10000)
        chip = card.locator(".chip-toggle", has_text=ADULT_NAME)
        save = card.locator("button.camera-save-btn")

        held = []
        page.route("**/api/v1/sites/*/cameras/*", lambda route: held.append(route))
        chip.click()
        save.click()
        expect(save).to_be_disabled()

        # A recreated card must not allow a second write to overtake the first.
        page.locator("#tab-users").click()
        page.locator("#tab-cameras").click()
        expect(card.locator(".camera-save-status")).to_contain_text("earlier save", timeout=10000)
        expect(save).to_be_disabled()

        held[0].continue_()
        expect(chip).to_have_attribute("aria-pressed", "true", timeout=10000)
        expect(save).to_be_enabled()
        assert selected_on_server() == [adult_id]

        page.unroute("**/api/v1/sites/*/cameras/*")
        chip.click()
        save.click()
        expect(card.locator(".camera-save-status")).to_contain_text("Nobody can see it yet", timeout=10000)
        assert selected_on_server() == []
        browser.close()


def test_opening_a_dashboard_stops_camera_pictures(camera_stack: Stack):
    stack = camera_stack
    client = stack.admin_client()
    try:
        admin_id = client.get("/api/v1/auth/me").json()["id"]
        resp = client.put(
            f"/api/v1/sites/{SITE_ID}/cameras/{ENTITY_ID}",
            json={"outdoor": False, "selected_user_ids": [admin_id]},
        )
        assert resp.status_code == 200, resp.text
        resp = client.post("/api/v1/dashboards", json={"name": "Plain", "html": "<p>hi</p>"})
        assert resp.status_code == 201, resp.text
    finally:
        client.close()

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        login_app(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        page.locator("#nav-cameras").click()
        page.locator("#cameras-grid img.camera-still:visible").wait_for(timeout=10000)
        page.locator(".dashboard-nav-item", has_text="Plain").click()
        expect(page.locator("#cameras-grid img")).to_have_count(0)
        page.wait_for_timeout(500)
        before = camera_proxy_hits(stack)
        page.wait_for_timeout(4500)
        assert camera_proxy_hits(stack) == before
        browser.close()


def test_delayed_kind_save_cannot_land_behind_a_newer_one(camera_stack: Stack):
    stack = camera_stack
    create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        login_app(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        page.locator('.side-nav-item[data-page="settings"]').click()
        page.locator("#tab-users").click()
        card = page.locator("#users-list .card", has_text=ADULT_NAME)
        select = card.locator('select[id^="user-kind-"]')
        save = card.locator(".user-kind-field ~ .actions button").first

        held = []

        def hold_patch(route):
            if route.request.method == "PATCH":
                held.append(route)
            else:
                route.continue_()

        page.route("**/api/v1/users/*", hold_patch)
        select.select_option("adult")
        select.select_option("child")
        save.click()

        # A redrawn list must not allow a second save to overtake the first.
        page.locator("#tab-cameras").click()
        page.locator("#tab-users").click()
        expect(select).to_be_disabled(timeout=10000)
        expect(save).to_be_disabled()

        held[0].continue_()
        expect(card).to_contain_text("Kind: Child", timeout=10000)
        expect(select).to_be_enabled()
        browser.close()


def test_stored_child_selection_is_announced_before_a_save_removes_it(camera_stack: Stack):
    stack = camera_stack
    user_id = create_user(stack, ADULT_USER, ADULT_PASSWORD, ADULT_NAME, "adult")
    client = stack.admin_client()
    try:
        resp = client.put(
            f"/api/v1/sites/{SITE_ID}/cameras/{ENTITY_ID}",
            json={"outdoor": False, "selected_user_ids": [user_id]},
        )
        assert resp.status_code == 200, resp.text
        resp = client.patch(f"/api/v1/users/{user_id}", json={"kind": "child"})
        assert resp.status_code == 200, resp.text
    finally:
        client.close()

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        login_app(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        page.locator('.side-nav-item[data-page="settings"]').click()
        page.locator("#tab-cameras").click()
        card = page.locator("#cameras-settings-list .camera-settings-card", has_text=CAMERA_NAME)
        notice = card.locator(".camera-stale-notice")
        expect(notice).to_contain_text(ADULT_NAME, timeout=10000)
        save = card.locator("button.camera-save-btn")
        expect(save).to_have_text("Remove and save")
        save.click()
        expect(card.locator(".camera-save-status")).to_contain_text("Saved", timeout=10000)
        expect(notice).to_be_hidden()
        expect(save).to_have_text("Save")
        browser.close()


def test_same_named_accounts_and_cameras_can_be_told_apart(camera_stack: Stack):
    stack = camera_stack
    create_user(stack, "alex.one", ADULT_PASSWORD, "Alex", "adult")
    create_user(stack, "alex.two", ADULT_PASSWORD, "Alex", "adult")
    conn = sqlite3.connect(stack.db_path, timeout=10)
    try:
        conn.execute(
            "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state, device_id) "
            "VALUES (?, 'camera.second', 'camera', ?, 'idle', ?)",
            (SITE_ID, CAMERA_NAME, DEVICE_ID),
        )
        conn.execute(
            "INSERT INTO cameras (site_id, entity_id, device_id, outdoor) "
            "VALUES (?, 'camera.second', ?, 0)",
            (SITE_ID, DEVICE_ID),
        )
        conn.commit()
    finally:
        conn.close()

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        login_app(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        page.locator('.side-nav-item[data-page="settings"]').click()
        page.locator("#tab-cameras").click()
        cards = page.locator("#cameras-settings-list .camera-settings-card")
        expect(cards).to_have_count(2, timeout=10000)
        for entity_id in (ENTITY_ID, "camera.second"):
            expect(cards.filter(has_text=f"ID: {entity_id}")).to_have_count(1)
        for username in ("alex.one", "alex.two"):
            expect(cards.first.locator(".chip-toggle", has_text=f"(@{username})")).to_have_count(1)
        browser.close()
