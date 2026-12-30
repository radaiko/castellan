#! /usr/bin/env python3
"""Real-browser layout regression tests: phone settings, menu button, dark mode.

Run from the repository root after `cargo build` in core-rs:

    .venv/bin/pytest -q core-rs/web/test_mobile_layout_browser.py

Uses the temporary server stack of the dashboard isolation tests.
Source-available, All Rights Reserved (see LICENSE).
"""

from __future__ import annotations

from playwright.sync_api import sync_playwright

from test_dashboard_isolation_browser import (
    ADMIN_PASSWORD,
    ADMIN_USER,
    Stack,
    login_page,
    open_dashboard,
    stack,  # noqa: F401  (pytest fixture)
)

PHONE = {"width": 390, "height": 844}
TABS = ["sites", "dashboards", "buckets", "users", "cameras", "tokens", "account"]


def create_dashboard(stack: Stack, html: str) -> None:
    client = stack.admin_client()
    try:
        resp = client.post("/api/v1/dashboards", json={"name": "Board", "html": html})
        assert resp.status_code == 201, resp.text
    finally:
        client.close()


def body_style(frame) -> dict:
    frame.wait_for_selector("h1, div")
    return frame.evaluate(
        """() => ({
            padding: getComputedStyle(document.body).paddingLeft,
            margin: getComputedStyle(document.body).marginLeft,
            background: getComputedStyle(document.documentElement).backgroundColor,
            text: getComputedStyle(document.body).color,
        })"""
    )


def test_phone_settings_tabs_never_widen_the_page(stack: Stack):
    create_dashboard(stack, "<h1>Home</h1>")
    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page(viewport=PHONE, reduced_motion="reduce")
        page.goto(stack.base_url + "/")
        page.locator("#login-username").fill(ADMIN_USER)
        page.locator("#login-password").fill(ADMIN_PASSWORD)
        page.locator("#login-submit").click()
        page.locator("#menu-toggle").click()
        page.locator('[data-page="settings"]').click()
        for tab in TABS:
            page.locator(f"#tab-{tab}").click()
            page.wait_for_load_state("networkidle")
            page.wait_for_timeout(200)
            width = page.evaluate("document.documentElement.scrollWidth")
            assert width <= PHONE["width"], (tab, width)
            pill = page.locator("#tab-pill").bounding_box()
            active = page.locator(f"#tab-{tab}").bounding_box()
            assert abs(pill["x"] - active["x"]) <= 2, (tab, pill, active)
            assert abs(pill["y"] - active["y"]) <= 2, (tab, pill, active)
        browser.close()


def test_phone_menu_button_does_not_cover_dashboard(stack: Stack):
    create_dashboard(stack, "<h1>Home</h1>")
    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page()
        login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        open_dashboard(page)
        page.set_viewport_size(PHONE)
        button = page.locator("#dashboard-menu-btn").bounding_box()
        frame = page.locator("#dashboard-frame").bounding_box()
        assert button["y"] + button["height"] <= frame["y"], (button, frame)
        assert abs(frame["y"] + frame["height"] - PHONE["height"]) <= 2, frame
        browser.close()


def test_unstyled_dashboard_gets_padding_and_follows_dark_mode(stack: Stack):
    create_dashboard(stack, "<h1>Home</h1>")
    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        for scheme, background, text in [
            ("light", "rgb(255, 255, 255)", "rgb(28, 28, 27)"),
            ("dark", "rgb(19, 19, 19)", "rgb(232, 232, 230)"),
        ]:
            page = browser.new_page(color_scheme=scheme)
            login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
            style = body_style(open_dashboard(page))
            assert style == {
                "padding": "16px",
                "margin": "0px",
                "background": background,
                "text": text,
            }, (scheme, style)
            page.close()
        browser.close()


def test_styled_dashboard_stays_edge_to_edge(stack: Stack):
    create_dashboard(stack, '<div style="background:#123;color:#fff">Full bleed</div>')
    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        page = browser.new_page(color_scheme="dark")
        login_page(page, stack.base_url, ADMIN_USER, ADMIN_PASSWORD)
        style = body_style(open_dashboard(page))
        assert (style["padding"], style["margin"]) == ("0px", "0px"), style
        browser.close()
