#! /usr/bin/env python3
"""Real-browser regression: clicking a read-only cycle widget must not activate a surrounding label action.
Source-available, All Rights Reserved (see LICENSE).
"""
from __future__ import annotations

from playwright.sync_api import sync_playwright

import test_dashboard_isolation_browser as iso
from test_dashboard_isolation_browser import (
    ADMIN_PASSWORD,
    ADMIN_USER,
    Stack,
    login_page,
    open_dashboard,
)

HTML = """
<label id="wrap">
  <span data-castellan-widget="cycle" data-castellan-entity="sensor.temp"
        data-castellan-cycle-start="13-13" data-castellan-label-current="Now"
        data-castellan-label-previous="Before" data-castellan-label-forecast="Forecast"></span>
  <button type="button" data-castellan-entity="light.hallway" data-castellan-action="turn_on">Turn on</button>
</label>
"""


def test_clicking_cycle_inside_label_does_not_fire_action(tmp_path):
    stack = Stack(tmp_path)
    try:
        iso.seed_site_and_live_entity(stack.db_path, stack.ha.port)
        client = stack.admin_client()
        resp = client.post("/api/v1/dashboards", json={"name": "Cycle click", "html": HTML})
        assert resp.status_code == 201, resp.text
        client.close()
        with sync_playwright() as pw:
            browser = pw.chromium.launch(headless=True, chromium_sandbox=True)
            page = browser.new_page()
            action_requests = []
            page.on("request", lambda req: action_requests.append(req.url) if "/actions" in req.url else None)
            login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
            frame = open_dashboard(page)
            cycle = frame.locator(".castellan-cycle-value").first
            cycle.wait_for(timeout=15000)
            cycle.click()
            page.wait_for_timeout(600)
            assert action_requests == [], action_requests
            assert [p for m, p in stack.ha_requests if m == "POST"] == []
            browser.close()
    finally:
        stack.close()
