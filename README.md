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

## Rust core (`core-rs/`) — identity slice

The new core is a Rust service (axum + sqlx/SQLite). This first slice owns
local accounts, login sessions and group management; the Python M0 core above is
still present and untouched.

- **Login**: username + password (Argon2id), server-side sessions stored as
  SHA-256 hashes, `castellan_session` cookie (`HttpOnly; SameSite=Strict;
  Secure` by default — set `CASTELLAN_COOKIE_SECURE=false` for local plain HTTP).
- **Users** (`/api/v1/users`): create, list/search, get, patch (display name,
  admin flag, active flag), delete, admin password reset. Guards: no
  self-delete, no self-deactivate, the last active admin cannot be removed or
  demoted.
- **Groups** (`/api/v1/groups`): CRUD plus `PUT/DELETE /{id}/members/{user_id}`;
  deleting a user or group cascades membership.
- **Auth routes**: `POST /api/v1/auth/login`, `POST /api/v1/auth/logout`,
  `GET /api/v1/auth/me`, `POST /api/v1/auth/password` (self change, revokes
  other sessions). Everything except login/logout/healthz needs a session; all
  `/users` and `/groups` routes need the admin flag (403 otherwise).
- **First admin**: set `CASTELLAN_ADMIN_USERNAME` + `CASTELLAN_ADMIN_PASSWORD`
  (used only while the users table is empty), or run
  `castellan create-admin --username NAME` which reads the password from the
  terminal/stdin. Passwords are never accepted on the command line or logged.
- **Config env**: `CASTELLAN_BIND` (default `0.0.0.0:8080`), `CASTELLAN_DB`
  (default `castellan.db`), `CASTELLAN_SESSION_TTL_HOURS` (168),
  `CASTELLAN_COOKIE_SECURE` (true), `RUST_LOG`.
- **Not in this slice yet**: roles with allow/deny grants (RBAC policy engine),
  TOTP/passkeys, OIDC, audit log, Postgres, web UI.
- **Security hardening (post-review)**: per-username login throttle (10 failures
  / 15 min → HTTP 429 + `Retry-After`; unknown usernames tracked identically,
  success clears the counter), same throttle on self password change, input
  length caps, security headers on every response (`Cache-Control: no-store`,
  `nosniff`, `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY`), last-active-
  admin guards evaluated atomically inside the UPDATE/DELETE statement, bootstrap
  password redacted from `Debug` output, generic internal DB errors (details only
  logged server-side), bundled SQLite via `libsqlite3-sys` 0.39 (past
  CVE-2026-119375), `cargo audit` clean, and a read-only-rootfs /
  capability-dropped container profile in `compose.yaml`.

```bash
cd core-rs
cargo test          # unit + HTTP integration tests (temp SQLite)
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

Container (podman or Docker; build context is the repo root):

```bash
podman build -t castellan-core:dev -f Dockerfile .
podman run -d --name castellan -p 8080:8080 \
  -e CASTELLAN_ADMIN_USERNAME=owner -e CASTELLAN_COOKIE_SECURE=false \
  --env-file ./castellan.env -v castellan-data:/data castellan-core:dev
```

Or `docker compose up -d --build` with `CASTELLAN_ADMIN_USERNAME` /
`CASTELLAN_ADMIN_PASSWORD` exported in your shell (see `compose.yaml`). The
`castellan healthcheck` subcommand backs the container health check. SQLite
lives in the `/data` volume. (Podman's default OCI image format ignores
`HEALTHCHECK`; pass `--format docker` to `podman build` if you want it.)

## API (M0, Python core)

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
