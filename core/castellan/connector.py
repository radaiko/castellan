"""Agentless read-only Home Assistant connector (REST + WebSocket registries)."""

from __future__ import annotations

import json
from urllib.parse import urlparse

import httpx
import websockets

WS_TIMEOUT = 30
HTTP_TIMEOUT = 30
MAX_WS_MESSAGE = 50 * 1024 * 1024


def _ws_url(url: str) -> str:
    parsed = urlparse(url)
    scheme = "wss" if parsed.scheme == "https" else "ws"
    base = f"{scheme}://{parsed.netloc}{parsed.path.rstrip('/')}"
    return base + "/api/websocket"


async def _registry_calls(url: str, token: str) -> dict[str, list]:
    """Run read-only registry WS commands and return results keyed by command type."""
    wanted = [
        "config/entity_registry/list",
        "config/device_registry/list",
        "config/area_registry/list",
        "config/floor_registry/list",
    ]
    results: dict[str, list] = {}
    async with websockets.connect(_ws_url(url), open_timeout=WS_TIMEOUT, max_size=MAX_WS_MESSAGE) as ws:
        first = json.loads(await ws.recv())
        if first.get("type") != "auth_required":
            raise RuntimeError(f"unexpected HA websocket handshake: {first.get('type')}")
        await ws.send(json.dumps({"type": "auth", "access_token": token}))
        auth = json.loads(await ws.recv())
        if auth.get("type") != "auth_ok":
            raise RuntimeError("HA websocket authentication failed")
        expected = {}
        for idx, cmd in enumerate(wanted, start=1):
            await ws.send(json.dumps({"id": idx, "type": cmd}))
            expected[idx] = cmd
        while expected:
            msg = json.loads(await ws.recv())
            msg_id = msg.get("id")
            if msg_id not in expected:
                continue  # event / unrelated frame
            cmd = expected.pop(msg_id)
            if not msg.get("success"):
                err = msg.get("error", {})
                raise RuntimeError(f"HA denied {cmd}: {err.get('code', 'error')}")
            results[cmd] = msg.get("result") or []
    return results


async def fetch_inventory(url: str, token: str) -> dict:
    """Read-only inventory of one HA instance.

    Returns version, location, areas/floors and a state cache. No tokens,
    no entity attributes. Never calls HA services.
    """
    base = url.rstrip("/")
    headers = {"Authorization": f"Bearer {token}"}
    async with httpx.AsyncClient(base_url=base, headers=headers, timeout=HTTP_TIMEOUT) as client:
        cfg_resp = await client.get("/api/config")
        cfg_resp.raise_for_status()
        config = cfg_resp.json()
        states_resp = await client.get("/api/states")
        states_resp.raise_for_status()
        states = states_resp.json()

    reg = await _registry_calls(base, token)
    floors_raw = reg.get("config/floor_registry/list", [])
    areas_raw = reg.get("config/area_registry/list", [])
    devices_raw = reg.get("config/device_registry/list", [])
    entities_raw = reg.get("config/entity_registry/list", [])

    floors = {f["floor_id"]: f for f in floors_raw if "floor_id" in f}
    areas = {a["area_id"]: a for a in areas_raw if "area_id" in a}
    devices = {d["id"]: d for d in devices_raw if "id" in d}
    entity_reg = {e["entity_id"]: e for e in entities_raw if "entity_id" in e}

    def area_of_entity(entity_id: str, reg_entry: dict | None) -> str | None:
        if reg_entry and reg_entry.get("area_id"):
            return reg_entry["area_id"]
        device_id = reg_entry.get("device_id") if reg_entry else None
        device = devices.get(device_id) if device_id else None
        return device.get("area_id") if device else None

    entities = []
    for state in states:
        entity_id = state.get("entity_id")
        if not entity_id:
            continue
        attributes = state.get("attributes") or {}
        entry = entity_reg.get(entity_id)
        area_id = area_of_entity(entity_id, entry)
        area = areas.get(area_id) if area_id else None
        floor_id = area.get("floor_id") if area else None
        floor = floors.get(floor_id) if floor_id else None
        entities.append({
            "entity_id": entity_id,
            "domain": entity_id.split(".", 1)[0],
            "friendly_name": attributes.get("friendly_name") or (entry or {}).get("name") or entity_id,
            "state": state.get("state"),
            "area_id": area_id,
            "area_name": area.get("name") if area else None,
            "floor_id": floor_id,
            "floor_name": floor.get("name") if floor else None,
            "last_updated": state.get("last_updated"),
        })

    area_list = [
        {
            "area_id": a["area_id"],
            "name": a.get("name"),
            "floor_id": a.get("floor_id"),
            "floor_name": (floors.get(a.get("floor_id")) or {}).get("name"),
        }
        for a in areas.values()
    ]
    floor_list = [{"floor_id": f["floor_id"], "name": f.get("name")} for f in floors.values()]

    return {
        "ha_version": config.get("version"),
        "location_name": config.get("location_name"),
        "entities": entities,
        "areas": area_list,
        "floors": floor_list,
    }
