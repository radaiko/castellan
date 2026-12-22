"""SQLite store for Castellan M0 (sites, status, entity cache)."""

from __future__ import annotations

import sqlite3
import uuid
from datetime import datetime, timezone
from pathlib import Path

SCHEMA = """
CREATE TABLE IF NOT EXISTS sites (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    url TEXT NOT NULL,
    token_env TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS site_status (
    site_id TEXT PRIMARY KEY REFERENCES sites(id) ON DELETE CASCADE,
    ok INTEGER NOT NULL DEFAULT 0,
    ha_version TEXT,
    location_name TEXT,
    entity_count INTEGER NOT NULL DEFAULT 0,
    area_count INTEGER NOT NULL DEFAULT 0,
    floor_count INTEGER NOT NULL DEFAULT 0,
    last_seen_at TEXT,
    error TEXT
);
CREATE TABLE IF NOT EXISTS floors (
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    floor_id TEXT NOT NULL,
    name TEXT,
    PRIMARY KEY (site_id, floor_id)
);
CREATE TABLE IF NOT EXISTS areas (
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    area_id TEXT NOT NULL,
    name TEXT,
    floor_id TEXT,
    floor_name TEXT,
    PRIMARY KEY (site_id, area_id)
);
CREATE TABLE IF NOT EXISTS entities (
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    entity_id TEXT NOT NULL,
    domain TEXT NOT NULL,
    friendly_name TEXT,
    state TEXT,
    area_id TEXT,
    area_name TEXT,
    floor_id TEXT,
    floor_name TEXT,
    last_updated TEXT,
    PRIMARY KEY (site_id, entity_id)
);
CREATE INDEX IF NOT EXISTS idx_entities_site_domain ON entities(site_id, domain);
"""


def utcnow() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


class Store:
    def __init__(self, path: str | Path):
        self.path = str(path)
        Path(self.path).parent.mkdir(parents=True, exist_ok=True)
        with self._conn() as conn:
            conn.executescript(SCHEMA)

    def _conn(self) -> sqlite3.Connection:
        conn = sqlite3.connect(self.path, timeout=10)
        conn.row_factory = sqlite3.Row
        conn.execute("PRAGMA foreign_keys = ON")
        return conn

    # sites -----------------------------------------------------------------
    def add_site(self, name: str, url: str, token_env: str) -> dict:
        site_id = "s_" + uuid.uuid4().hex[:12]
        with self._conn() as conn:
            conn.execute(
                "INSERT INTO sites (id, name, url, token_env, created_at) VALUES (?,?,?,?,?)",
                (site_id, name, url, token_env, utcnow()),
            )
            conn.execute("INSERT INTO site_status (site_id) VALUES (?)", (site_id,))
        return self.get_site(site_id)

    def _site_row(self, conn: sqlite3.Connection, site_id: str) -> dict | None:
        row = conn.execute(
            "SELECT s.*, st.ok, st.ha_version, st.location_name, st.entity_count,"
            " st.area_count, st.floor_count, st.last_seen_at, st.error"
            " FROM sites s LEFT JOIN site_status st ON st.site_id = s.id WHERE s.id = ?",
            (site_id,),
        ).fetchone()
        return dict(row) if row else None

    def get_site(self, site_id: str) -> dict | None:
        with self._conn() as conn:
            return self._site_row(conn, site_id)

    def list_sites(self) -> list[dict]:
        with self._conn() as conn:
            rows = conn.execute(
                "SELECT s.*, st.ok, st.ha_version, st.location_name, st.entity_count,"
                " st.area_count, st.floor_count, st.last_seen_at, st.error"
                " FROM sites s LEFT JOIN site_status st ON st.site_id = s.id ORDER BY s.created_at, s.name"
            ).fetchall()
            return [dict(r) for r in rows]

    def set_status(self, site_id: str, ok: bool, **fields) -> None:
        allowed = {
            "ha_version", "location_name", "entity_count", "area_count",
            "floor_count", "last_seen_at", "error",
        }
        updates = {k: v for k, v in fields.items() if k in allowed}
        with self._conn() as conn:
            if ok:
                conn.execute(
                    "UPDATE site_status SET ok = 1, error = NULL, last_seen_at = ? WHERE site_id = ?",
                    (updates.pop("last_seen_at", utcnow()), site_id),
                )
            else:
                updates["ok"] = 0
            for key, value in updates.items():
                conn.execute(f"UPDATE site_status SET {key} = ? WHERE site_id = ?", (value, site_id))

    # inventory -------------------------------------------------------------
    def replace_inventory(self, site_id: str, inv: dict) -> None:
        with self._conn() as conn:
            conn.execute("DELETE FROM entities WHERE site_id = ?", (site_id,))
            conn.execute("DELETE FROM areas WHERE site_id = ?", (site_id,))
            conn.execute("DELETE FROM floors WHERE site_id = ?", (site_id,))
            conn.executemany(
                "INSERT INTO floors (site_id, floor_id, name) VALUES (?,?,?)",
                [(site_id, f["floor_id"], f.get("name")) for f in inv.get("floors", [])],
            )
            conn.executemany(
                "INSERT INTO areas (site_id, area_id, name, floor_id, floor_name) VALUES (?,?,?,?,?)",
                [(site_id, a["area_id"], a.get("name"), a.get("floor_id"), a.get("floor_name"))
                 for a in inv.get("areas", [])],
            )
            conn.executemany(
                "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state,"
                " area_id, area_name, floor_id, floor_name, last_updated)"
                " VALUES (?,?,?,?,?,?,?,?,?,?)",
                [(site_id, e["entity_id"], e["domain"], e.get("friendly_name"), e.get("state"),
                  e.get("area_id"), e.get("area_name"), e.get("floor_id"), e.get("floor_name"),
                  e.get("last_updated")) for e in inv.get("entities", [])],
            )
            conn.execute(
                "UPDATE site_status SET ok = 1, error = NULL, ha_version = ?, location_name = ?,"
                " entity_count = ?, area_count = ?, floor_count = ?, last_seen_at = ?"
                " WHERE site_id = ?",
                (inv.get("ha_version"), inv.get("location_name"), len(inv.get("entities", [])),
                 len(inv.get("areas", [])), len(inv.get("floors", [])), utcnow(), site_id),
            )

    def list_entities(self, site_id: str, domain: str | None = None, q: str | None = None,
                      area_id: str | None = None, limit: int = 100, offset: int = 0) -> tuple[int, list[dict]]:
        where = ["site_id = ?"]
        params: list = [site_id]
        if domain:
            where.append("domain = ?")
            params.append(domain)
        if area_id:
            where.append("area_id = ?")
            params.append(area_id)
        if q:
            where.append("(lower(entity_id) LIKE ? OR lower(coalesce(friendly_name,'')) LIKE ?)")
            needle = f"%{q.lower()}%"
            params.extend([needle, needle])
        clause = " AND ".join(where)
        with self._conn() as conn:
            total = conn.execute(f"SELECT COUNT(*) FROM entities WHERE {clause}", params).fetchone()[0]
            rows = conn.execute(
                f"SELECT entity_id, domain, friendly_name, state, area_id, area_name, floor_id, floor_name, last_updated"
                f" FROM entities WHERE {clause} ORDER BY entity_id LIMIT ? OFFSET ?",
                [*params, limit, offset],
            ).fetchall()
            return total, [dict(r) for r in rows]

    def list_areas(self, site_id: str) -> list[dict]:
        with self._conn() as conn:
            rows = conn.execute(
                "SELECT area_id, name, floor_id, floor_name FROM areas WHERE site_id = ? ORDER BY area_id",
                (site_id,),
            ).fetchall()
            return [dict(r) for r in rows]

    def list_floors(self, site_id: str) -> list[dict]:
        with self._conn() as conn:
            rows = conn.execute(
                "SELECT floor_id, name FROM floors WHERE site_id = ? ORDER BY floor_id",
                (site_id,),
            ).fetchall()
            return [dict(r) for r in rows]

    def delete_site(self, site_id: str) -> bool:
        with self._conn() as conn:
            cur = conn.execute("DELETE FROM sites WHERE id = ?", (site_id,))
            return cur.rowcount > 0
