from __future__ import annotations

from castellan.store import Store


def test_store_site_and_inventory(tmp_path):
    store = Store(tmp_path / "test.db")
    site = store.add_site("Home", "http://10.0.0.11:8123", "HA_HOME_TOKEN")
    assert site["id"].startswith("s_")
    assert site["ok"] is None or site["ok"] == 0
    assert len(store.list_sites()) == 1

    inv = {
        "ha_version": "2026.12.2",
        "location_name": "Wohnung",
        "floors": [{"floor_id": "dg", "name": "Dachgeschoss"}],
        "areas": [{"area_id": "wh", "name": "Wohnzimmer", "floor_id": "dg", "floor_name": "Dachgeschoss"}],
        "entities": [
            {"entity_id": "light.wohnzimmer", "domain": "light", "friendly_name": "Wohnzimmer Licht",
             "state": "on", "area_id": "wh", "area_name": "Wohnzimmer", "floor_id": "dg",
             "floor_name": "Dachgeschoss", "last_updated": "2026-12-22T00:00:00+00:00"},
            {"entity_id": "camera.wohnzimmer_standard", "domain": "camera",
             "friendly_name": "Wohnzimmer Kamera", "state": "idle", "area_id": "wh",
             "area_name": "Wohnzimmer", "floor_id": "dg", "floor_name": "Dachgeschoss",
             "last_updated": "2026-12-22T00:00:00+00:00"},
        ],
    }
    store.replace_inventory(site["id"], inv)
    got = store.get_site(site["id"])
    assert got["ok"] == 1
    assert got["ha_version"] == "2026.12.2"
    assert got["entity_count"] == 2
    assert got["area_count"] == 1
    assert got["floor_count"] == 1

    total, rows = store.list_entities(site["id"], domain="camera")
    assert total == 1 and rows[0]["entity_id"] == "camera.wohnzimmer_standard"

    total, rows = store.list_entities(site["id"], q="wohnzimmer")
    assert total == 2

    assert store.delete_site(site["id"]) is True
    assert store.get_site(site["id"]) is None
    assert store.list_areas(site["id"]) == []
