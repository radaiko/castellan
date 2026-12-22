"""Sync orchestration: token comes from the environment, never from the DB."""

from __future__ import annotations

import os

from .connector import fetch_inventory
from .store import Store


def _safe_error(exc: BaseException) -> str:
    text = f"{type(exc).__name__}: {exc}"
    return text[:300]


async def sync_site(store: Store, site_id: str) -> dict:
    site = store.get_site(site_id)
    if site is None:
        raise KeyError(site_id)
    token_env = site["token_env"]
    token = os.environ.get(token_env)
    if not token:
        store.set_status(site_id, False, error=f"environment variable {token_env} is not set")
        return store.get_site(site_id)
    try:
        inv = await fetch_inventory(site["url"], token)
    except Exception as exc:  # noqa: BLE001 - surfaced in status
        store.set_status(site_id, False, error=_safe_error(exc))
        return store.get_site(site_id)
    store.replace_inventory(site_id, inv)
    return store.get_site(site_id)


async def sync_all(store: Store) -> list[dict]:
    results = []
    for site in store.list_sites():
        results.append(await sync_site(store, site["id"]))
    return results
