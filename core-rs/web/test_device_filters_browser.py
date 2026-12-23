#! /usr/bin/env python3
"""Real-browser regression tests for device search and filters.

Run from the repository root after building the Rust core binary:

    cargo build --manifest-path core-rs/Cargo.toml
    .venv/bin/pytest -q core-rs/web/test_device_filters_browser.py
Source-available, All Rights Reserved (see LICENSE).
"""

from __future__ import annotations

import json
import os
import pathlib
import re
import socket
import subprocess
import time
import urllib.request
from contextlib import closing
from urllib.parse import parse_qs, urlparse

from playwright.sync_api import sync_playwright

ADMIN_USER = "owner"
ADMIN_PASSWORD = "browser long password 42"
REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
CORE_BIN = pathlib.Path(
    os.environ.get("CASTELLAN_BIN", REPO_ROOT / "core-rs" / "target" / "debug" / "castellan")
)

DEVICES = [
    {
        "device_id": "dev1",
        "name": "Hall Lamp",
        "manufacturer": "Acme",
        "model": "L1",
        "area_id": "hall",
        "area_name": "Hall",
        "floor_id": "ground",
        "floor_name": "Ground floor",
        "bucket_id": "bucket-a",
        "bucket_name": "Group A",
    },
    {
        "device_id": "dev2",
        "name": "Kitchen Sensor",
        "manufacturer": "Beta",
        "model": "S2",
        "area_id": "kitchen",
        "area_name": "Kitchen",
        "floor_id": "ground",
        "floor_name": "Ground floor",
        "bucket_id": "bucket-b",
        "bucket_name": "Group B",
    },
    {
        "device_id": "dev3",
        "name": "Garage Cam",
        "manufacturer": "Gamma",
        "model": "C3",
        "area_id": None,
        "area_name": None,
        "floor_id": None,
        "floor_name": None,
        "bucket_id": "unassigned",
        "bucket_name": "Unassigned",
    },
]
ENTITY_NAMES = {"Hallway Light": "dev1", "Hall Temp": "dev2", "Garage Camera": "dev3"}


def free_port() -> int:
    with closing(socket.socket(socket.AF_INET, socket.SOCK_STREAM)) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def test_device_search_and_filters(tmp_path: pathlib.Path):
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
    page_errors: list[str] = []
    device_queries: list[dict[str, str]] = []

    def wait_for_query(page, predicate):
        for _ in range(40):
            if device_queries and predicate(device_queries[-1]):
                return device_queries[-1]
            page.wait_for_timeout(100)
        raise AssertionError(
            f"last device query did not match; last={device_queries[-1] if device_queries else None}"
        )

    def handle_devices(route):
        url = urlparse(route.request.url)
        query = {key: values[0] for key, values in parse_qs(url.query).items()}
        device_queries.append(query)
        q = query.get("q", "").lower()
        area = query.get("area_id", "")
        floor = query.get("floor_id", "")
        bucket = query.get("bucket_id", "")
        matched = []
        for device in DEVICES:
            if area and device["area_id"] != area:
                continue
            if floor and device["floor_id"] != floor:
                continue
            if bucket and device["bucket_id"] != bucket:
                continue
            if q:
                searchable = " ".join(
                    str(value or "")
                    for value in (
                        device["device_id"],
                        device["name"],
                        device["manufacturer"],
                        device["model"],
                        device["area_name"],
                        device["floor_name"],
                    )
                ).lower()
                entity_match = any(
                    entity.lower().find(q) != -1 and device_id == device["device_id"]
                    for entity, device_id in ENTITY_NAMES.items()
                )
                if q not in searchable and not entity_match:
                    continue
            matched.append(device)
        offset = int(query.get("offset", "0"))
        limit = int(query.get("limit", "100"))
        payload = {
            "site_id": url.path.split("/")[4],
            "total": len(matched),
            "limit": limit,
            "offset": offset,
            "devices": matched[offset : offset + limit],
        }
        route.fulfill(status=200, content_type="application/json", body=json.dumps(payload))

    def handle_areas(route):
        route.fulfill(
            status=200,
            content_type="application/json",
            body=json.dumps(
                {
                    "total_areas": 2,
                    "total_floors": 1,
                    "areas": [
                        {"area_id": "kitchen", "name": "Kitchen", "floor_id": "ground", "floor_name": "Ground floor"},
                        {"area_id": "hall", "name": "Hall", "floor_id": "ground", "floor_name": "Ground floor"},
                    ],
                    "floors": [{"floor_id": "ground", "name": "Ground floor"}],
                }
            ),
        )

    def handle_buckets(route):
        route.fulfill(
            status=200,
            content_type="application/json",
            body=json.dumps(
                {
                    "total": 3,
                    "buckets": [
                        {"id": "bucket-a", "name": "Group A", "depth": 1},
                        {"id": "bucket-b", "name": "Group B", "depth": 1},
                        {"id": "unassigned", "name": "Unassigned", "depth": 1},
                    ],
                }
            ),
        )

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
            page.route(re.compile(r".*/api/v1/sites/[^/]+/devices(\?.*)?$"), handle_devices)
            page.route(re.compile(r".*/api/v1/sites/[^/]+/areas(\?.*)?$"), handle_areas)
            page.route(re.compile(r".*/api/v1/buckets/?$"), handle_buckets)
            page.goto(base_url)
            page.wait_for_selector("#setup-view:not([hidden])", timeout=5000)
            page.fill("#setup-username", ADMIN_USER)
            page.fill("#setup-password", ADMIN_PASSWORD)
            page.fill("#setup-confirm", ADMIN_PASSWORD)
            page.click("#setup-submit")
            page.wait_for_selector("#app-shell:not([hidden])", timeout=10000)

            page.click('.side-nav-item[data-page="settings"]')
            page.wait_for_selector("#section-sites:not([hidden])", timeout=5000)
            page.click("#site-toggle")
            page.wait_for_selector("#site-form-body:not([hidden])", timeout=5000)
            page.fill("#site-name", "Home")
            page.fill("#site-url", "http://127.0.0.1:9")
            page.fill("#site-token", "browser-site-token-4a7d9c")
            page.click("#site-submit")
            card = page.locator("#sites-list li", has_text="Home")
            card.wait_for(timeout=10000)
            card.locator("button", has_text="View devices").click()

            page.wait_for_selector("#device-filter-bar:not([hidden])", timeout=5000)
            page.wait_for_selector('#device-area-filter option[value="hall"]', state="attached", timeout=5000)
            page.wait_for_selector('#device-floor-filter option[value="ground"]', state="attached", timeout=5000)
            page.wait_for_selector('#device-bucket-filter option[value="bucket-a"]', state="attached", timeout=5000)
            page.locator("#device-filter-summary", has_text="Showing 1\u20133 of 3 devices.").wait_for(timeout=5000)
            assert page.locator("#devices-list li.card").count() == 3

            # Search matches entity names and resets pagination offset.
            page.fill("#device-search", "hallway")
            wait_for_query(page, lambda query: query.get("q") == "hallway")
            page.locator("#device-filter-summary", has_text="Showing 1\u20131 of 1 matching devices.").wait_for(timeout=5000)
            assert page.locator("#devices-list li.card").count() == 1
            assert "Hall Lamp" in page.locator("#devices-list").inner_text()
            assert device_queries[-1].get("offset") == "0"
            assert page.locator("#device-clear-filters").is_visible()

            # Clear restores the full result set.
            page.click("#device-clear-filters")
            page.locator("#device-filter-summary", has_text="Showing 1\u20133 of 3 devices.").wait_for(timeout=5000)
            assert page.locator("#device-search").input_value() == ""
            assert not page.locator("#device-clear-filters").is_visible()

            # Area + search combine.
            page.select_option("#device-area-filter", "hall")
            page.locator("#device-filter-summary", has_text="Showing 1\u20131 of 1 matching devices.").wait_for(timeout=5000)
            assert device_queries[-1].get("area_id") == "hall"
            page.fill("#device-search", "acme")
            wait_for_query(page, lambda query: query.get("q") == "acme" and query.get("area_id") == "hall")
            page.locator("#device-filter-summary", has_text="Showing 1\u20131 of 1 matching devices.").wait_for(timeout=5000)
            assert "Hall Lamp" in page.locator("#devices-list").inner_text()

            # Conflicting filters show a useful empty state and keep Clear visible.
            page.select_option("#device-area-filter", "kitchen")
            page.locator("#devices-list", has_text="No devices match these filters.").wait_for(timeout=5000)
            page.locator("#device-filter-summary", has_text="No devices match the current filters.").wait_for(timeout=5000)
            assert page.locator("#devices-list li.card").count() == 0

            page.click("#device-clear-filters")
            page.locator("#device-filter-summary", has_text="Showing 1\u20133 of 3 devices.").wait_for(timeout=5000)

            # Floor and bucket filters combine and send both query parameters.
            page.select_option("#device-floor-filter", "ground")
            page.locator("#device-filter-summary", has_text="Showing 1\u20132 of 2 matching devices.").wait_for(timeout=5000)
            page.select_option("#device-bucket-filter", "bucket-b")
            page.locator("#device-filter-summary", has_text="Showing 1\u20131 of 1 matching devices.").wait_for(timeout=5000)
            assert "Kitchen Sensor" in page.locator("#devices-list").inner_text()
            assert device_queries[-1].get("floor_id") == "ground"
            assert device_queries[-1].get("bucket_id") == "bucket-b"

            # Debounced search updates the displayed list.
            page.fill("#device-search", "garage")
            wait_for_query(
                page,
                lambda query: query.get("q") == "garage"
                and query.get("floor_id") == "ground"
                and query.get("bucket_id") == "bucket-b",
            )
            page.locator("#devices-list", has_text="No devices match these filters.").wait_for(timeout=5000)
            page.click("#device-clear-filters")
            page.locator("#device-filter-summary", has_text="Showing 1\u20133 of 3 devices.").wait_for(timeout=5000)
            assert not page_errors, f"unexpected page errors: {page_errors}"
            browser.close()
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
        log_file.close()
