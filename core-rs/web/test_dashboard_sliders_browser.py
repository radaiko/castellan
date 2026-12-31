#! /usr/bin/env python3
"""Real-browser test for brightness and thermostat sliders.

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_dashboard_sliders_browser.py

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
    Stack,
    login_page,
    open_dashboard,
)

HTML = """
<div data-castellan-widget="slider" data-castellan-entity="light.hallway"></div>
<div data-castellan-entity="light.hallway" data-castellan-action="turn_off">
<div data-castellan-widget="slider" data-castellan-entity="climate.room"></div>
<div data-castellan-tabs><section data-castellan-tab="Tab">t</section></div>
</div>
"""

original_factory = iso.mock_ha_factory


def climate_mock(requests, lock, token):
    inner = original_factory(requests, lock, token)

    def handler(method, path, headers):
        payload = None
        if method == "GET" and path == "/api/config":
            payload = {"unit_system": {"temperature": "°C"}}
        if method == "GET" and path == "/api/states/climate.room":
            payload = {
                "entity_id": "climate.room",
                "state": "heat",
                "attributes": {"temperature": 21, "min_temp": 7.2, "max_temp": 60},
            }
        if method == "GET" and path == "/api/states":
            payload = [
                {
                    "entity_id": "light.hallway",
                    "state": "off",
                    "attributes": {"friendly_name": "Hallway Light"},
                    "last_updated": "2026-12-23T10:00:00+00:00",
                },
                {
                    "entity_id": "climate.room",
                    "state": "heat",
                    "attributes": {"temperature": 21, "min_temp": 7.2, "max_temp": 60},
                },
            ]
        if payload is None:
            return inner(method, path, headers)
        return 200, "application/json", json.dumps(payload).encode()

    return handler


def test_sliders_send_values(tmp_path, monkeypatch):
    monkeypatch.setattr(iso, "mock_ha_factory", climate_mock)
    stack = Stack(tmp_path)
    try:
        iso.seed_site_and_live_entity(stack.db_path, stack.ha.port)
        db = sqlite3.connect(stack.db_path, timeout=10)
        db.execute(
            "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state, device_id) "
            "VALUES (?, 'climate.room', 'climate', 'Room', 'heat', ?)",
            (iso.SITE_ID, iso.DEVICE_ID),
        )
        db.commit()
        db.close()
        client = stack.admin_client()
        resp = client.post("/api/v1/dashboards", json={"name": "Sliders", "html": HTML})
        assert resp.status_code == 201, resp.text
        client.close()
        with sync_playwright() as pw:
            browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
            page = browser.new_page()
            login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
            frame = open_dashboard(page)
            light, climate = [
                frame.locator('[data-castellan-widget="slider"]').nth(i) for i in (0, 1)
            ]
            # The device allows 7.2..60; the widget stays on valid half steps in 7.5..30.
            expect(climate.locator("input")).to_have_attribute("min", "7.5")
            expect(climate.locator("input")).to_have_attribute("max", "30")
            expect(climate.locator(".castellan-value")).to_contain_text("21")
            for widget, value, action in [
                (light, "60", "set_brightness"),
                (climate, "22.5", "set_temperature"),
            ]:
                with page.expect_response("**/actions") as info:
                    widget.locator("input").fill(value)
                assert info.value.status == 200, info.value.text()
                body = info.value.request.post_data_json
                assert (body["action"], body["value"]) == (action, float(value))
            assert [p for m, p in stack.ha_requests if m == "POST"] == [
                "/api/services/light/turn_on",
                "/api/services/climate/set_temperature",
            ]
            # Using a runtime control never fires an enclosing action.
            posts = len([m for m, _ in stack.ha_requests if m == "POST"])
            frame.get_by_role("tab", name="Tab").click()
            page.wait_for_timeout(1000)
            assert len([m for m, _ in stack.ha_requests if m == "POST"]) == posts

            # A refused change snaps back to the reported value.
            page.route("**/actions", lambda route: route.fulfill(status=500, body="{}"))
            climate.locator("input").fill("25")
            expect(climate.locator("input")).to_have_value("21", timeout=4000)
            browser.close()
    finally:
        stack.close()
