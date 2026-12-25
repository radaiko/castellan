#! /usr/bin/env python3
"""Real-browser tests for history charts.

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_dashboard_history_browser.py

Source-available, All Rights Reserved (see LICENSE).
"""

from __future__ import annotations

import datetime
import json

from playwright.sync_api import expect, sync_playwright

import test_dashboard_isolation_browser as iso
from test_dashboard_isolation_browser import (
    ADMIN_PASSWORD,
    ADMIN_USER,
    Stack,
    login_page,
    open_dashboard,
    stack,  # noqa: F401  (pytest fixture)
)

HTML = """
<div data-castellan-widget="history" data-castellan-entity="sensor.temp"></div>
<div data-castellan-widget="history" data-castellan-entity="light.hallway"></div>
<div class="tile" data-castellan-widget="tile" data-castellan-entity="sensor.temp"></div>
"""


def history_mock(requests, lock, token):
    inner = original_factory(requests, lock, token)

    def handler(method, path, headers):
        if method == "GET" and path.startswith("/api/history/period/"):
            now = datetime.datetime.now(datetime.timezone.utc)
            states = ["off", "on", "off"] if "light.hallway" in path else ["20", "24", "22"]
            rows = [
                {"state": s, "last_changed": (now - datetime.timedelta(hours=h)).isoformat()}
                for s, h in zip(states, (20, 10, 2))
            ]
            return 200, "application/json", json.dumps([rows]).encode()
        return inner(method, path, headers)

    return handler


original_factory = iso.mock_ha_factory


def test_history_charts(tmp_path, monkeypatch):
    monkeypatch.setattr(iso, "mock_ha_factory", history_mock)
    stack = Stack(tmp_path)
    try:
        iso.seed_site_and_live_entity(stack.db_path, stack.ha.port)
        client = stack.admin_client()
        resp = client.post("/api/v1/dashboards", json={"name": "History", "html": HTML})
        assert resp.status_code == 201, resp.text
        client.close()
        with sync_playwright() as pw:
            browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
            page = browser.new_page()
            login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
            frame = open_dashboard(page)
            line, timeline = [
                frame.locator('[data-castellan-widget="history"]').nth(i) for i in (0, 1)
            ]
            expect(line.locator("svg polyline")).to_have_count(1)
            expect(line.locator(".castellan-range")).to_contain_text("20")
            expect(line.locator(".castellan-range")).to_contain_text("24")
            expect(timeline.locator("svg rect")).to_have_count(3)

            tile = frame.locator(".tile")
            expect(tile.locator("svg")).to_have_count(0)
            tile.get_by_role("button", name="History").click()
            expect(tile.locator("svg polyline")).to_have_count(1)
            with page.expect_request("**/history?*range=7d*"):
                tile.get_by_role("button", name="7 d").click()
            tile.get_by_role("button", name="History").click()
            expect(tile.locator("svg")).to_be_hidden()
            browser.close()
    finally:
        stack.close()
