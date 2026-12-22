# Castellan

**One front door to many Home Assistants.**

> **SOURCE-AVAILABLE FOR REVIEW ONLY — ALL RIGHTS RESERVED — NOT OPEN SOURCE.**
> No licence is granted to use, copy, modify, fork, distribute or create
> derivative works. See [LICENSE](LICENSE).

Castellan is a planned source-available federation and control plane in front of
multiple unmodified Home Assistant instances: user/group permissions,
permission-aware entity mirroring, custom dashboards/widgets, and fleet
management (updates, backups, health).

- Planning document: [PLAN.md](PLAN.md)
- Licence: [LICENSE](LICENSE) (All Rights Reserved, review-only notice)

## Current state — M0 vertical slice

Implemented so far:

- **Core** (`core/castellan`): FastAPI app with a SQLite store, site registry,
  inventory sync loop and a minimal read-only web page.
- **Connector** (agentless, read-only): queries one Home Assistant over its
  REST + WebSocket API (`/api/config`, `/api/states`, entity/device/area/floor
  registries) and stores version, counts and an entity cache.
- **Secrets rule**: the Core never stores a token. A site references an
  environment variable name (`token_env`), and the token is read only from the
  process environment when syncing.

Not implemented yet (see `PLAN.md`): user/group RBAC, mirroring, dashboards,
fleet updates, Mode B proxy, mobile shells.

## Quick start (dev)

```bash
python3 -m venv .venv && . .venv/bin/activate
pip install -e '.[dev]'
export HA_HOME_TOKEN=...        # read from your environment; never written to disk
export HA_HOUSE_TOKEN=...
uvicorn castellan.app:app --app-dir core --host 127.0.0.1 --port 8080
```

Then:

```bash
curl -s -X POST localhost:8080/api/v1/sites -H 'content-type: application/json' \
  -d '{"name":"Home","url":"http://10.0.0.11:8123","token_env":"HA_HOME_TOKEN"}'
curl -s -X POST localhost:8080/api/v1/sites -H 'content-type: application/json' \
  -d '{"name":"House","url":"http://10.0.0.12:8123","token_env":"HA_HOUSE_TOKEN"}'
curl -s localhost:8080/api/v1/sites
curl -s -X POST localhost:8080/api/v1/sites/<site-id>/sync
```

Open `http://127.0.0.1:8080/` for the minimal site overview.

CLI alternative (same SQLite store):

```bash
python -m castellan.cli add-site --name Home --url http://10.0.0.11:8123 --token-env HA_HOME_TOKEN
python -m castellan.cli sync
python -m castellan.cli sites
```

## API (M0)

| Method | Path | Purpose |
|---|---|---|
| GET | `/healthz` | liveness + version |
| GET | `/` | minimal site overview page |
| GET | `/api/v1/sites` | list sites with sync status |
| POST | `/api/v1/sites` | add site `{name,url,token_env}` and sync it |
| GET | `/api/v1/sites/{id}` | site + status |
| POST | `/api/v1/sites/{id}/sync` | re-sync one site |
| GET | `/api/v1/sites/{id}/entities` | cached entities (`domain`, `q`, `area_id`, `limit`, `offset`) |
| GET | `/api/v1/sites/{id}/areas` | cached areas + floors |
| DELETE | `/api/v1/sites/{id}` | remove site and cache |

## Layout

```
core/castellan/   Python package: app.py, store.py, connector.py, sync.py, cli.py
core/tests/       pytest suite (store + API with a fake connector)
web/              minimal static page
PLAN.md           product/architecture plan
```

Copyright (c) 2026 Aiko Radlingmayr. All rights reserved.
