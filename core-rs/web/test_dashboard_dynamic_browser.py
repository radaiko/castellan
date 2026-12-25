#! /usr/bin/env python3
"""Real-browser tests for conditional, clickable and tabbed dashboard content.

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_dashboard_dynamic_browser.py

Source-available, All Rights Reserved (see LICENSE).
"""

from __future__ import annotations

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
<style>div { display: block }</style>
<div class="hot" data-castellan-show-when="sensor.temp > 26">hot</div>
<div class="cold" data-castellan-show-when="sensor.temp <= 26">cold</div>
<div class="dark" data-castellan-show-when="light.hallway = off">light is off</div>
<div class="unknown" data-castellan-show-when="sensor.missing != on">never</div>
<div class="broken" data-castellan-show-when="nonsense">never</div>
<button data-castellan-toggle-section="more">More</button>
<div class="more" data-castellan-section="more">details</div>
<div data-castellan-tabs>
  <section data-castellan-tab="One">first</section>
  <section data-castellan-tab="<i>Two</i>">second</section>
</div>
<section data-castellan-widget="card" data-castellan-label="Room" data-castellan-collapsible>
  <p>inside</p>
</section>
"""


def test_dynamic_dashboard(stack: Stack, monkeypatch):
    monkeypatch.setattr(iso, "LIVE_SECRET", "27.5")
    client = stack.admin_client()
    try:
        resp = client.post("/api/v1/dashboards", json={"name": "Dynamic", "html": HTML})
        assert resp.status_code == 201, resp.text
    finally:
        client.close()
    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        frame = open_dashboard(page)

        # sensor.temp is referenced only by conditions and must still be fetched.
        expect(frame.locator(".hot")).to_be_visible()
        expect(frame.locator(".cold")).to_be_hidden()
        expect(frame.locator(".dark")).to_be_visible()
        expect(frame.locator(".unknown")).to_be_hidden()
        expect(frame.locator(".broken")).to_be_hidden()

        more = frame.get_by_role("button", name="More")
        expect(frame.locator(".more")).to_be_hidden()
        expect(more).to_have_attribute("aria-expanded", "false")
        more.click()
        expect(frame.locator(".more")).to_be_visible()
        expect(more).to_have_attribute("aria-expanded", "true")

        expect(frame.get_by_text("first")).to_be_visible()
        expect(frame.get_by_text("second")).to_be_hidden()
        frame.get_by_role("tab", name="<i>Two</i>").click()
        expect(frame.get_by_text("second")).to_be_visible()
        expect(frame.get_by_text("first")).to_be_hidden()

        room = frame.get_by_role("button", name="Room")
        expect(frame.get_by_text("inside")).to_be_hidden()
        room.click()
        expect(frame.get_by_text("inside")).to_be_visible()
        browser.close()
