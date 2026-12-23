# Castellan home deployment handoff

**Image:** `ghcr.io/radaiko/castellan:0.0.1` (public, `linux/amd64` + `linux/arm64`)
**Repo:** `https://github.com/radaiko/castellan` (source-available, All Rights Reserved)

## 1. Prerequisites

- Docker Engine with Compose v2.24+ (`docker compose version`)
- A reverse proxy terminating HTTPS in front of Castellan (recommended; required for login cookies with the default secure-cookie setting)
- A Home Assistant long-lived token. Create it as an HA admin user because dashboard controls call allowlisted services; normal inventory sync is read-only.
- Network route from the Castellan container to the HA URL(s), e.g. `http://10.0.0.11:8123`.

## 2. Get the files

```bash
git clone https://github.com/radaiko/castellan.git
cd castellan
git checkout v0.0.1
mkdir -p -m 700 secrets
chmod 600 secrets/castellan.env
```

Create `secrets/castellan.env` (never commit it):

```dotenv
CASTELLAN_ALLOWED_HOSTS=castellan.example.com
CASTELLAN_TOKEN_ENVS=HA_HOME_TOKEN
HA_HOME_TOKEN=<long-lived HA token>
# Plain-HTTP localhost testing only — remove for HTTPS:
# CASTELLAN_COOKIE_SECURE=false
```

`CASTELLAN_ALLOWED_HOSTS` must contain the exact hostname clients use; the reverse proxy must preserve the original `Host` header.

## 3. Start and bootstrap

```bash
docker compose up -d
docker compose ps
docker compose exec castellan /usr/local/bin/castellan create-admin --username owner
```

`create-admin` prompts for the password interactively. Do not pass it in env or a file.

Health check (uses the first allowed host):

```bash
curl -s -H 'Host: castellan.example.com' http://127.0.0.1:8080/healthz
```

Expected: `{"ok":true,...}` with no version field.

## 4. Initial configuration

1. Open `https://castellan.example.com` and sign in.
2. **Settings → Sites & Devices**: add the Home Assistant site with URL `http://10.0.0.11:8123` and token reference `HA_HOME_TOKEN`. Confirm sync counts and status read back.
3. **Settings → Users & Groups**: create users/groups as needed.
4. **Settings → Buckets**: create buckets, assign each device to a bucket, and assign roles **manually on each bucket**:
   - `viewer` = see state, no control
   - `interacter` = control allowlisted entities
   - no role = device hidden
   - Roles do not inherit from parent buckets.
5. **Dashboards**: create dashboards, bind entities with `data-castellan-entity="domain.entity"`, and share deliberately with groups. Literal HTML content is visible to all members of a granted group regardless of bucket roles.

## 5. Network and security

- `compose.yaml` publishes only `127.0.0.1:8080`; expose it only through the HTTPS reverse proxy. Do not bind port 8080 publicly.
- Keep the container hardening in `compose.yaml` (`read_only`, dropped capabilities, `no-new-privileges`, limits).
- Data lives in Docker volume `castellan-data` (`/data/castellan.db`). Back it up with permissions preserved; do not expose it publicly.
- Rotate HA tokens in `secrets/castellan.env`, then restart the container.
- `latest` exists, but pin `0.0.1` (digest even better) for reproducible deployments.

## 6. Upgrade / rollback

```bash
docker compose pull
docker compose up -d
```

For an existing database: **migration 0006 is destructive for device access** — it moves all devices to the system `Unassigned` bucket and drops old group-based device grants. Back up `/data/castellan.db` first, then reassign buckets and roles after upgrading. Do not point this release at a legacy Python database; use a fresh Rust DB path.

## 7. Smoke checks after setup

- `docker compose ps` shows healthy.
- Login/logout works through the HTTPS proxy.
- Site sync shows HA version and entity/device counts.
- A non-admin user with no bucket role sees no devices.
- A `viewer` sees live values but action buttons are disabled.
- An `interacter` can toggle an allowlisted `switch`/`light`/`fan`/`input_boolean` and the UI reports the HA read-back state.
- Container logs contain no HA token or admin password.
