"""FastAPI application for Castellan M0."""

from __future__ import annotations

import asyncio
import os
import re
import sqlite3
from contextlib import asynccontextmanager
from pathlib import Path
from urllib.parse import urlparse

from fastapi import FastAPI, HTTPException, Query
from fastapi.responses import FileResponse
from pydantic import BaseModel, Field

from . import __version__
from .store import Store
from .sync import sync_all, sync_site

TOKEN_ENV_RE = re.compile(r"^[A-Z_][A-Z0-9_]*$")
WEB_DIR = Path(__file__).resolve().parents[2] / "web"


class SiteCreate(BaseModel):
    name: str = Field(min_length=1, max_length=80)
    url: str = Field(min_length=1, max_length=300)
    token_env: str = Field(min_length=1, max_length=80)


def _validate_site(payload: SiteCreate) -> tuple[str, str, str]:
    name = payload.name.strip()
    url = payload.url.strip().rstrip("/")
    parsed = urlparse(url)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise HTTPException(status_code=422, detail="url must be http(s)://host[:port]")
    if not TOKEN_ENV_RE.match(payload.token_env):
        raise HTTPException(status_code=422, detail="token_env must be an environment variable name (A-Z, 0-9, _)")
    return name, url, payload.token_env


def create_app(db_path: str | None = None, enable_loop: bool | None = None) -> FastAPI:
    store = Store(db_path or os.environ.get("CASTELLAN_DB", "castellan.db"))
    loop_enabled = (
        enable_loop if enable_loop is not None else os.environ.get("CASTELLAN_NO_LOOP") != "1"
    )
    interval = max(10, int(os.environ.get("CASTELLAN_SYNC_SECONDS", "60")))

    @asynccontextmanager
    async def lifespan(app: FastAPI):
        task: asyncio.Task | None = None
        if loop_enabled:
            async def _loop() -> None:
                while True:
                    try:
                        await sync_all(store)
                    except asyncio.CancelledError:
                        raise
                    except Exception:  # noqa: BLE001 - keep the loop alive; per-site errors are stored
                        pass
                    await asyncio.sleep(interval)

            task = asyncio.create_task(_loop())
        yield
        if task is not None:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)

    app = FastAPI(title="Castellan", version=__version__, lifespan=lifespan)
    app.state.store = store

    @app.get("/healthz")
    async def healthz() -> dict:
        return {"ok": True, "version": __version__}

    @app.get("/")
    async def index() -> FileResponse:
        index_file = WEB_DIR / "index.html"
        if not index_file.is_file():
            raise HTTPException(status_code=404, detail="web/index.html missing")
        return FileResponse(index_file)

    @app.get("/api/v1/sites")
    async def list_sites() -> list[dict]:
        return store.list_sites()

    @app.post("/api/v1/sites", status_code=201)
    async def create_site(payload: SiteCreate) -> dict:
        name, url, token_env = _validate_site(payload)
        try:
            site = store.add_site(name, url, token_env)
        except sqlite3.IntegrityError as exc:
            raise HTTPException(status_code=409, detail="site name already exists") from exc
        return await sync_site(store, site["id"])

    @app.get("/api/v1/sites/{site_id}")
    async def get_site(site_id: str) -> dict:
        site = store.get_site(site_id)
        if site is None:
            raise HTTPException(status_code=404, detail="site not found")
        return site

    @app.post("/api/v1/sites/{site_id}/sync")
    async def trigger_sync(site_id: str) -> dict:
        if store.get_site(site_id) is None:
            raise HTTPException(status_code=404, detail="site not found")
        return await sync_site(store, site_id)

    @app.get("/api/v1/sites/{site_id}/entities")
    async def site_entities(
        site_id: str,
        domain: str | None = None,
        q: str | None = None,
        area_id: str | None = None,
        limit: int = Query(100, ge=1, le=500),
        offset: int = Query(0, ge=0),
    ) -> dict:
        if store.get_site(site_id) is None:
            raise HTTPException(status_code=404, detail="site not found")
        total, items = store.list_entities(site_id, domain=domain, q=q, area_id=area_id,
                                           limit=limit, offset=offset)
        return {"total": total, "limit": limit, "offset": offset, "entities": items}

    @app.get("/api/v1/sites/{site_id}/areas")
    async def site_areas(site_id: str) -> dict:
        if store.get_site(site_id) is None:
            raise HTTPException(status_code=404, detail="site not found")
        return {"areas": store.list_areas(site_id), "floors": store.list_floors(site_id)}

    @app.delete("/api/v1/sites/{site_id}", status_code=204)
    async def delete_site(site_id: str) -> None:
        if not store.delete_site(site_id):
            raise HTTPException(status_code=404, detail="site not found")

    return app


app = create_app()
