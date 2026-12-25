#! /usr/bin/env python3
"""Real-browser tests for dashboard widgets, warnings and freshness.

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_dashboard_widgets_browser.py

Source-available, All Rights Reserved (see LICENSE).
"""

from __future__ import annotations

import contextlib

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
<section data-castellan-widget="card" data-castellan-label="Hallway">
  <div data-castellan-widget="tile" data-castellan-entity="sensor.temp"
       data-castellan-label="<b>Temp</b>" data-castellan-decimals="1"
       data-castellan-warn-above="26"></div>
  <div data-castellan-widget="gauge" data-castellan-entity="sensor.temp"
       data-castellan-min="0" data-castellan-max="40"></div>
  <div data-castellan-widget="toggle" data-castellan-entity="light.hallway"
       data-castellan-warn-state="off"></div>
  <div data-castellan-widget="tile" data-castellan-entity="sensor.missing"></div>
</section>
<p><span data-castellan-entity="sensor.temp" data-castellan-warn-below="30">-</span></p>
"""


@contextlib.contextmanager
def dashboard(stack: Stack, **viewport):
    client = stack.admin_client()
    try:
        resp = client.post("/api/v1/dashboards", json={"name": "Widgets", "html": HTML})
        assert resp.status_code == 201, resp.text
    finally:
        client.close()
    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        frame = open_dashboard(page)
        if viewport:
            page.set_viewport_size(viewport["size"])
        yield page, frame
        browser.close()


def test_widgets_render_values_and_warnings(stack: Stack, monkeypatch):
    monkeypatch.setattr(iso, "LIVE_SECRET", "27.44")
    with dashboard(stack, size={"width": 390, "height": 844}) as (_, frame):
        tile, gauge, toggle, missing = [
            frame.locator('[data-castellan-widget="card"] > [data-castellan-widget]').nth(i) for i in range(4)
        ]
        expect(frame.locator(".castellan-title")).to_have_text("Hallway")
        # Labels are text, never markup.
        expect(tile.locator(".castellan-label")).to_have_text("<b>Temp</b>")
        expect(tile.locator(".castellan-value")).to_have_text("27.4")
        expect(tile).to_have_attribute("data-castellan-alert", "true")
        assert gauge.locator(".castellan-fill").evaluate("e => e.style.width") == "68.6%"
        expect(toggle.locator("button")).to_have_text("Off")
        expect(toggle.locator("button")).to_be_enabled()
        expect(toggle).to_have_attribute("data-castellan-alert", "true")
        expect(missing.locator(".castellan-value")).to_have_text("Unavailable")
        expect(missing).to_have_attribute("data-castellan-status", "unavailable")
        # A plain bound element keeps working and takes the same conditions.
        plain = frame.locator("p > span")
        expect(plain).to_have_text("27.44")
        expect(plain).to_have_attribute("data-castellan-alert", "true")
        assert frame.evaluate("document.documentElement.scrollWidth <= innerWidth")


def test_offline_site_and_lost_server_are_marked(stack: Stack, monkeypatch):
    monkeypatch.setattr(iso, "LIVE_SECRET", "21")
    with dashboard(stack) as (page, frame):
        tile = frame.locator('[data-castellan-widget="tile"]').first
        expect(tile.locator(".castellan-value")).to_have_text("21.0")
        assert tile.get_attribute("data-castellan-status") is None
        assert tile.get_attribute("data-castellan-alert") is None

        page.route("**/live", lambda route: route.abort())
        expect(tile).to_have_attribute("data-castellan-status", "disconnected", timeout=30000)
        expect(tile.locator(".castellan-note")).to_contain_text("No connection")
        page.unroute("**/live")
        expect(tile).not_to_have_attribute("data-castellan-status", "disconnected", timeout=30000)

        stack.ha.close()
        expect(tile).to_have_attribute("data-castellan-status", "offline", timeout=30000)
        expect(tile.locator(".castellan-note")).to_contain_text("Offline")
