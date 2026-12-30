#! /usr/bin/env python3
"""Real-browser test for self-filling lists and their per-viewer filtering.

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_dashboard_lists_browser.py

Source-available, All Rights Reserved (see LICENSE).
"""

from __future__ import annotations

import json
import sqlite3

from playwright.sync_api import expect, sync_playwright

import test_dashboard_isolation_browser as iso
from test_dashboard_isolation_browser import (
    ADMIN_PASSWORD,
    ADMIN_USER,
    VIEWER_PASSWORD,
    VIEWER_USER,
    Stack,
    login_page,
    open_dashboard,
)

HTML = """
<div data-castellan-widget="list" data-castellan-label="Lights on"
     data-castellan-list="domain=light state=on"></div>
<div data-castellan-widget="list" data-castellan-list="domain=light state=nope"></div>
"""

original_factory = iso.mock_ha_factory


def states_mock(requests, lock, token):
    inner = original_factory(requests, lock, token)

    def handler(method, path, headers):
        if method == "GET" and path == "/api/states":
            rows = [
                {"entity_id": "light.hallway", "state": "on", "attributes": {}},
                {"entity_id": "light.secret", "state": "on", "attributes": {}},
            ]
            return 200, "application/json", json.dumps(rows).encode()
        return inner(method, path, headers)

    return handler


def test_lists_show_only_what_the_viewer_may_see(tmp_path, monkeypatch):
    monkeypatch.setattr(iso, "mock_ha_factory", states_mock)
    stack = Stack(tmp_path)
    try:
        iso.seed_site_and_live_entity(stack.db_path, stack.ha.port)
        client = stack.admin_client()
        dashboard_id, _, viewer_id = iso.create_shared_dashboard(client, HTML)
        client.close()
        db = sqlite3.connect(stack.db_path, timeout=10)
        # A second light whose bucket the viewer has no role on.
        db.execute(
            "INSERT INTO devices (site_id, device_id, name, bucket_id, absent, carries_camera) VALUES (?, 'other', 'Other', ?, 0, 0)",
            (iso.SITE_ID, iso.BUCKET_ID),
        )
        db.execute(
            "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state, device_id) "
            "VALUES (?, 'light.secret', 'light', 'Secret Lamp', 'on', 'other')",
            (iso.SITE_ID,),
        )
        db.execute(
            "INSERT INTO buckets (id, name, is_system, created_at, updated_at) VALUES ('mine', 'Mine', 0, 'x', 'x')"
        )
        db.execute("UPDATE devices SET bucket_id = 'mine' WHERE device_id = ?", (iso.DEVICE_ID,))
        db.execute(
            "INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES ('mine', ?, 'viewer')",
            (viewer_id,),
        )
        db.commit()
        db.close()

        with sync_playwright() as pw:
            browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
            for user, password, expected in [
                (ADMIN_USER, ADMIN_PASSWORD, ["Hallway Light on", "Secret Lamp on"]),
                (VIEWER_USER, VIEWER_PASSWORD, ["Hallway Light on"]),
            ]:
                page = browser.new_page()
                login_page(page, stack.base_url, user, password)
                frame = open_dashboard(page)
                first, second = [
                    frame.locator('[data-castellan-widget="list"]').nth(i) for i in (0, 1)
                ]
                expect(first.locator("li")).to_have_count(len(expected))
                assert [" ".join(t.split()) for t in first.locator("li").all_inner_texts()] == expected
                expect(second).to_contain_text("None")
                page.close()
            browser.close()
    finally:
        stack.close()
