from __future__ import annotations

import pytest
from fastapi.testclient import TestClient

from castellan import app as app_module


FAKE_INVENTORY = {
    "ha_version": "2026.12.2",
    "location_name": "Wohnung",
    "floors": [{"floor_id": "dg", "name": "Dachgeschoss"}],
    "areas": [{"area_id": "wh", "name": "Wohnzimmer", "floor_id": "dg", "floor_name": "Dachgeschoss"}],
    "entities": [
        {"entity_id": "light.wohnzimmer", "domain": "light", "friendly_name": "Wohnzimmer Licht",
         "state": "on", "area_id": "wh", "area_name": "Wohnzimmer", "floor_id": "dg",
         "floor_name": "Dachgeschoss", "last_updated": "2026-12-22T00:00:00+00:00"},
    ],
}


@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.delenv("CASTELLAN_NO_LOOP", raising=False)

    async def fake_fetch(url, token):
        assert token == "test-token"
        return FAKE_INVENTORY

    monkeypatch.setattr("castellan.sync.fetch_inventory", fake_fetch)
    monkeypatch.setenv("HA_TEST_TOKEN", "test-token")
    app = app_module.create_app(db_path=str(tmp_path / "test.db"), enable_loop=False)
    with TestClient(app) as c:
        yield c


def test_health(client):
    r = client.get("/healthz")
    assert r.status_code == 200 and r.json()["ok"] is True


def test_create_site_syncs_and_reads_back(client):
    r = client.post("/api/v1/sites", json={
        "name": "Home", "url": "http://10.0.0.11:8123/", "token_env": "HA_TEST_TOKEN"})
    assert r.status_code == 201, r.text
    site = r.json()
    assert site["ok"] == 1
    assert site["ha_version"] == "2026.12.2"
    assert site["entity_count"] == 1
    assert site["url"] == "http://10.0.0.11:8123"
    assert "token" not in site

    r = client.get("/api/v1/sites")
    assert len(r.json()) == 1

    r = client.get(f"/api/v1/sites/{site['id']}/entities?domain=light")
    body = r.json()
    assert body["total"] == 1 and body["entities"][0]["entity_id"] == "light.wohnzimmer"

    r = client.get(f"/api/v1/sites/{site['id']}/areas")
    assert r.json()["areas"][0]["area_id"] == "wh"
    assert r.json()["floors"][0]["floor_id"] == "dg"

    # Re-sync via explicit endpoint and read the status back.
    r = client.post(f"/api/v1/sites/{site['id']}/sync")
    assert r.status_code == 200 and r.json()["ok"] == 1


def test_validation_and_duplicates(client):
    assert client.post("/api/v1/sites", json={
        "name": "Bad", "url": "ftp://x", "token_env": "HA_TEST_TOKEN"}).status_code == 422
    assert client.post("/api/v1/sites", json={
        "name": "Bad2", "url": "http://x", "token_env": "not a var"}).status_code == 422
    ok = client.post("/api/v1/sites", json={
        "name": "Home", "url": "http://10.0.0.11:8123", "token_env": "HA_TEST_TOKEN"})
    assert ok.status_code == 201
    dup = client.post("/api/v1/sites", json={
        "name": "Home", "url": "http://10.0.0.12:8123", "token_env": "HA_TEST_TOKEN"})
    assert dup.status_code == 409


def test_missing_token_env_reports_error_without_secret(client, monkeypatch):
    monkeypatch.delenv("MISSING_HA_TOKEN", raising=False)
    r = client.post("/api/v1/sites", json={
        "name": "NoToken", "url": "http://10.0.0.11:8123", "token_env": "MISSING_HA_TOKEN"})
    assert r.status_code == 201
    body = r.json()
    assert body["ok"] == 0
    assert "MISSING_HA_TOKEN is not set" in (body["error"] or "")
