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
- Contributing (prior permission and copyright assignment required for outside patches): [CONTRIBUTING.md](CONTRIBUTING.md)
- CI: `.github/workflows/ci.yml` — fmt, clippy, tests, `cargo audit`, container build + hardened smoke test

## Current state

The Rust core (`core-rs/`) is the product and owns identity (users, groups,
sessions) plus the M0 site registry and read-only Home Assistant connector.
The original Python M0 core (`core/castellan/`) is legacy reference code and is
not developed further.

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

## Rust core (`core-rs/`) — identity, sites and read-only connector

The core is a Rust service (axum + sqlx/SQLite). It is the only maintained
implementation; the Python M0 core above is legacy reference code.

- **Login**: username + password (Argon2id), server-side sessions stored as
  SHA-256 hashes, session cookie `HttpOnly; SameSite=Strict; Secure` by default
  (named `__Host-castellan_session` when Secure, `castellan_session` when
  `CASTELLAN_COOKIE_SECURE=false` for local plain HTTP only).
- **Users** (`/api/v1/users`): create, list/search, get, patch (display name,
  admin flag, active flag), delete, admin password reset. Guards: no
  self-delete, no self-deactivate, the last active admin cannot be removed or
  demoted (read-check-write in a `BEGIN IMMEDIATE` transaction, so concurrent
  admins cannot race it or overwrite each other's changes).
- **Groups** (`/api/v1/groups`): CRUD plus `PUT/DELETE /{id}/members/{user_id}`;
  deleting a user or group cascades membership.
- **Auth routes**: `POST /api/v1/auth/login`, `POST /api/v1/auth/logout`,
  `GET /api/v1/auth/me`, `POST /api/v1/auth/password` (self change, revokes
  other sessions). Everything except login/logout/healthz needs a session; all
  `/users` and `/groups` routes need the admin flag (403 otherwise).
- **First admin**: set `CASTELLAN_ADMIN_USERNAME` + `CASTELLAN_ADMIN_PASSWORD`,
  or point `CASTELLAN_ADMIN_PASSWORD_FILE` at a secret file (recommended; the
  password then never appears in the container environment). Used only while the
  users table is empty; the server removes these variables from its own
  environment after reading them and zeroizes/drops the password after
  bootstrap. Alternatively run `castellan create-admin --username NAME` which
  reads the password from the terminal/stdin. Passwords are never accepted on
  the command line or logged.
- **Sites** (admin-only until RBAC exists): `GET/POST /api/v1/sites`,
  `GET/PATCH/DELETE /api/v1/sites/{id}`, `POST /api/v1/sites/{id}/sync`,
  `GET /api/v1/sites/{id}/entities` (`domain`, `q`, `area_id`, `limit`,
  `offset`) and `GET /api/v1/sites/{id}/areas`. Creating a site syncs it
  immediately; sync failures are stored in `status.error` while the last-known
  inventory stays visible.
- **Connector** (agentless, read-only): GET `/api/config` and `/api/states`
  over REST plus WebSocket registry reads (`config/entity_registry/list`,
  `device_registry/list`, `area_registry/list`, `floor_registry/list`).
  Status exposes HA version, location, entity/unavailable/area/floor counts and
  `last_seen_at`; cached entities carry friendly name, state, area and floor.
  It never calls HA services and never writes.
  - **Secrets rule**: the DB stores only `token_env` (an env-var *name*). The
    token is read from the process environment at sync time, wrapped in a
    zeroizing buffer and dropped after the sync; it is never stored, logged or
    returned. `token_env` must also be named in the operator allowlist
    `CASTELLAN_TOKEN_ENVS` (comma-separated, e.g. `HA_HOME_TOKEN,HA_HOUSE_TOKEN`);
    without that allowlist no site token variable can be used, so a site can
    never read unrelated process secrets. Reserved names are always refused:
    `CASTELLAN_*`, `LD_*`, `DYLD_*`, `RUST*`, `CARGO*`, `AWS_*`, `GITHUB_*`,
    `PATH`, `HOME`, `USER`, etc.
  - **Outbound hardening**: redirects are disabled (the bearer token is never
    forwarded to a redirect target), requests and WS reads time out (5s
    connect / 15s overall), response/WS bodies are capped at 16 MiB, base URLs
    must be `http(s)` with no embedded credentials/query/fragment, and error
    messages contain only status codes/paths — never headers or tokens.
  - Background sync runs every `CASTELLAN_SYNC_SECONDS` (10–86400, default 60);
    `CASTELLAN_NO_LOOP=1` disables it. Syncs are serialized per site and capped
    at 4 concurrently (saturated manual syncs return 429; site creation checks
    for a free slot before writing anything, so a rejected create leaves no
    site behind). Inventory
    replacement is a single `BEGIN IMMEDIATE` transaction with batched
    inserts; each site has a revision counter, so an in-flight sync for an old
    configuration is discarded rather than overwriting newer status or
    inventory. Changing a site's URL or `token_env` marks status pending.
- **Config env**: `CASTELLAN_BIND` (default `0.0.0.0:8080`), `CASTELLAN_DB`
  (default `castellan.db`), `CASTELLAN_SESSION_TTL_HOURS` (168, max 720),
  `CASTELLAN_COOKIE_SECURE` (true), `CASTELLAN_SYNC_SECONDS` (60),
  `CASTELLAN_NO_LOOP`, `CASTELLAN_TOKEN_ENVS` (allowlist of site token
  variable names), `RUST_LOG`, plus the allowlisted site token variables.
- **Not in this slice yet**: roles with allow/deny grants (RBAC policy engine),
  audit log, filtered user-facing views, TOTP/passkeys, OIDC, Postgres, web UI.
- **Security hardening (post-review)**:
  - Per-username login throttle (10 failures / 15 min → HTTP 429 +
    `Retry-After`; unknown usernames tracked identically; success resets), same
    throttle on self password change, and a global cap on concurrent Argon2
    operations (extra login hashing returns 429 instead of queueing).
  - Every mutation with a foreign `Origin`/`Sec-Fetch-Site: cross-site` header
    is rejected (defense-in-depth CSRF check on top of `SameSite=Strict` and
    JSON-only bodies).
  - Security headers on every response (`Cache-Control: no-store`, `nosniff`,
    `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY`); `/healthz` pings
    SQLite and discloses no version.
  - Input length caps, sessions capped at 20 per user and expired ones pruned
    on login, usernames/group names case-insensitively unique with DB-level
    CHECK constraints.
  - Password hashes never leave the DB or logs; bootstrap password redacted
    from `Debug`; generic internal DB errors (details only logged server-side).
  - SQLite DB/WAL/SHM files and parent dir created owner-only (0600/0700);
    bundled SQLite via `libsqlite3-sys` 0.39 (past CVE-2026-119375);
    `cargo audit` clean.
  - Read-only-rootfs, `cap_drop: ALL`, `no-new-privileges`, tmpfs `/tmp`,
    `pids_limit`/`mem_limit`/`cpus`, digest-pinned base images, and env/secret
    files excluded from the build context.

**Threat model / deployment notes**: Castellan Core is meant to sit behind a
TLS-terminating reverse proxy on a private network. Publish the port on
localhost only (`compose.yaml` binds `127.0.0.1:8080`), keep the `Secure` cookie
default, and add request-rate limiting (per source IP) at the proxy — the
in-process throttle is per-username and per-instance. The bootstrap secret is
only for first start: after the first admin exists, remove the secret file.
The `/data` volume holds password hashes and session hashes; keep it 0700 and
include it in your backups accordingly. `CASTELLAN_COOKIE_SECURE=false` is for
localhost development only.

```bash
cd core-rs
cargo test          # unit + HTTP integration tests (temp SQLite)
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

Container (podman or Docker; build context is the repo root):

```bash
podman build -t castellan-core:dev -f Dockerfile .
mkdir -p -m 700 secrets && printf '%s\n' "$ADMIN_PASSWORD" > secrets/castellan_admin_password
chmod 644 secrets/castellan_admin_password  # dir is 0700; container uid 10001 must be able to read it
podman run -d --name castellan -p 127.0.0.1:8080:8080 \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp:rw,noexec,nosuid,size=16m \
  -e CASTELLAN_ADMIN_USERNAME=owner \
  -e CASTELLAN_ADMIN_PASSWORD_FILE=/run/secrets/castellan_admin_password \
  -v ./secrets/castellan_admin_password:/run/secrets/castellan_admin_password:ro \
  -v castellan-data:/data castellan-core:dev
```

Or `docker compose up -d --build` / `podman compose up -d --build` with the
secret file in `./secrets/castellan_admin_password` and
`CASTELLAN_ADMIN_USERNAME` exported (see `compose.yaml`). For plain-HTTP
localhost development only you may set `CASTELLAN_COOKIE_SECURE=false`. The
`castellan healthcheck` subcommand backs the container health check and fails
when SQLite is unreachable. SQLite lives in the `/data` volume. (Podman's
default OCI image format ignores `HEALTHCHECK`; pass `--format docker` to
`podman build` if you want it.)

## API (legacy Python M0 reference; the Rust core exposes the same site routes admin-only, plus auth/users/groups)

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
core-rs/          Rust core: auth, users, groups, sites, read-only HA connector, deployment
core/castellan/   legacy Python M0 reference (not developed further)
PLAN.md           product/architecture plan
```

Copyright (c) 2026 Aiko Radlingmayr. All rights reserved.
