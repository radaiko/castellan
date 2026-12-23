# Castellan user guide

Castellan is a self-hosted control plane and front door for one or more
unmodified Home Assistant instances. This guide covers installation, first
login, managing Home Assistant sites, users and groups, device visibility,
static dashboards, API tokens and the MCP endpoint.

> **Status:** the dashboard HTML is static, admin-authored content. There is no
> live data channel and no built-in AI model. Dashboard scripts are disabled by
> the server CSP. Treat dashboard HTML as potentially sensitive: it can contain
> copied privileged Home Assistant data.

## Requirements

- A Linux host with Docker Compose v2.24+ or Podman Compose (or the Rust
  toolchain for local development).
- One or more reachable Home Assistant instances and long-lived HA access
  tokens. Castellan reads HA state and registries; it does **not** call services
  that change state.
- For production: a TLS-terminating reverse proxy in front of Castellan on a
  private network. The Compose service binds to `127.0.0.1:8080` only.

## 1. Configure and start

Create a git-ignored environment file for runtime settings and HA token
**variables**. The file must be readable only by the service user:

```bash
mkdir -p -m 700 secrets
cat > secrets/castellan.env <<'EOF'
CASTELLAN_ALLOWED_HOSTS=castellan.example
CASTELLAN_TOKEN_ENVS=HA_HOME_TOKEN,HA_HOUSE_TOKEN
HA_HOME_TOKEN=paste-home-assistant-token-here
HA_HOUSE_TOKEN=paste-second-home-assistant-token-here
EOF
chmod 600 secrets/castellan.env
```

Notes:

- `CASTELLAN_ALLOWED_HOSTS` must match the hostname users type in the browser.
  Your reverse proxy must preserve the original `Host` header.
- `CASTELLAN_TOKEN_ENVS` is the allowlist of HA token environment-variable
  names that may be referenced by sites. Castellan never stores or displays the
  token value itself.
- For plain-HTTP localhost testing only, add
  `CASTELLAN_COOKIE_SECURE=false` and allowlist `localhost,127.0.0.1`.

Start the service:

```bash
docker compose up -d --build    # or: podman compose up -d --build
docker compose ps
```

Create the first administrator interactively (the password is read from the
terminal, never from a command line or file):

```bash
docker compose exec castellan /usr/local/bin/castellan create-admin --username owner
```

Passwords must be 10-256 characters. Open Castellan through your proxy (for
example `https://castellan.example`) and sign in.

### Local Rust run (without Compose)

```bash
cd core-rs
cargo build --release --locked
export CASTELLAN_DB="$PWD/castellan.db"
export CASTELLAN_BIND=127.0.0.1:8080
export CASTELLAN_ALLOWED_HOSTS=localhost,127.0.0.1
export CASTELLAN_COOKIE_SECURE=false       # plain HTTP localhost only
export CASTELLAN_TOKEN_ENVS=HA_HOME_TOKEN
export HA_HOME_TOKEN=...                    # read from your environment
./target/release/castellan create-admin --username owner
./target/release/castellan serve
```

Open `http://localhost:8080/`. Do not point `CASTELLAN_DB` at a legacy Python
database; Rust deployments need their own database path.

## 2. Navigate

The UI has two primary pages in a collapsible left sidebar:

- **Dashboards** — view, create, edit, share and delete dashboards.
- **Settings** — Sites & Devices, Users & Groups, API Tokens and Account.

On desktop, use the chevron in the sidebar header to collapse it to an icon
rail. On narrow screens, open the sidebar with the hamburger button; close it
with the backdrop, Escape or the close button. The interface follows the
system light/dark preference.

![Dashboards page with the expanded sidebar](screenshots/dashboards.png)

## 3. Connect a Home Assistant site

1. Open **Settings → Sites & Devices**.
2. Choose **Add site**.
3. Enter a display name, the Home Assistant URL (for example
   `http://10.0.0.11:8123`) and the **environment-variable name** from
   `CASTELLAN_TOKEN_ENVS` — never paste the token into the form.
4. Save. Castellan immediately starts a read-only sync and shows the HA
   version, entity/device/area/floor counts and available inspection data.

### Token handling

The site form stores only the environment-variable name (`HA_HOME_TOKEN`) and
reads its value from the process environment at sync time. Tokens are not
stored in the database, logs, errors or browser responses.

![Settings page with the collapsed sidebar](screenshots/settings.png)

If a site fails to sync, verify the HA URL is reachable from the Castellan
host, the token is valid and the variable name is in `CASTELLAN_TOKEN_ENVS`.
Existing inventory remains available if a later sync fails.

## 4. Users, groups and device visibility

Access is group-based. Admin users manage everything; regular users see only
what their groups allow.

1. **Settings → Users & Groups** is admin-only.
2. Create a group (for example `viewers`).
3. Create a user, set a password (10-256 characters), and optionally mark the
   user as an administrator. Inactive users cannot sign in.
4. Add the user to the group. If a group is already shared with dashboards, a
   disclosure acknowledgement is required before expanding membership because
   that can expose dashboard data.
5. In **Sites & Devices**, select a site, choose **View devices**, then assign
   individual devices to the appropriate groups.

Regular users see only granted devices and their related site/area metadata;
admin endpoints remain hidden and server-enforced. Removing a group member or
changing roles takes effect immediately for existing sessions.

## 5. Dashboards

Dashboards are static HTML documents authored by administrators and optionally
shared with groups.

- Open **Dashboards → New dashboard**.
- Choose the site and enter a name, an optional slug and HTML.
- If you change HTML or sharing on a dashboard that is already shared, confirm
  the data-disclosure warning: dashboard HTML can contain copied privileged
  data and is not live Home Assistant data.
- Choose **View** to render the dashboard in a same-origin sandbox. Scripts,
  network access, form submissions and framing are blocked.
- **Edit** sends only changed fields and includes the loaded revision. If
  someone else changed the dashboard first, Castellan shows a conflict and
  offers **Reload latest** so you can merge your changes deliberately.
- Deleting a dashboard, user or group, revoking a token and removing a member
  use press-and-hold confirmation to avoid accidental clicks.

Share dashboards only with groups that should see the information embedded in
the HTML. Dashboard group access is separate from device access.

## 6. API tokens and MCP

API tokens authenticate REST API calls and the MCP endpoint. They are available
under **Settings → API Tokens** (admin-only for creation and revocation).

1. Choose **New token**.
2. Pick the owning user (an admin owner is required for
   `write:dashboards`) and scopes: `read:inventory` for reading site/device
   data, and `write:dashboards` for dashboard write tools.
3. Copy the plaintext token immediately. It is shown exactly once and is never
   stored in the browser or server in plaintext.
4. Configure your MCP client with endpoint `POST /mcp`,
   `Authorization: Bearer <token>` and `Content-Type: application/json`
   (stateless streamable HTTP, JSON-RPC 2.0; supports `initialize`, `ping`,
   `tools/list` and `tools/call`).
5. Revoke the token from the same page when it is no longer needed. Password
   changes, account deactivation and role changes also revoke the affected
   user's tokens.

Use `curl` or the Web UI to verify access. Never commit tokens or place them in
env files for Castellan; site HA tokens are referenced by allowlisted
environment-variable names only.

## 7. Account and security

- **Settings → Account** changes your own password. This revokes your other
  sessions and your API tokens while keeping the current session.
- Sessions are server-side, `HttpOnly` and `SameSite=Strict`; the cookie is
  `Secure` by default (disable only for plain-HTTP localhost testing).
- Use HTTPS in front of Castellan and restrict port 8080 to localhost.
- Home Assistant access is read-only: GET and WebSocket registry reads only.
- Never place HA tokens, API tokens or passwords in screenshots, logs, git or
  chat.

![Mobile navigation drawer](screenshots/mobile-drawer.png)

![Dark mode](screenshots/dark-mode.png)

## Troubleshooting

| Symptom | Check |
| --- | --- |
| `403` or redirect to Host error | Reverse proxy `Host` header and `CASTELLAN_ALLOWED_HOSTS` |
| Site sync fails | HA URL reachable, token valid, token env name allowlisted |
| Admin controls disappear | Your account was demoted/deactivated; sign in again |
| Dashboard update shows conflict | Reload latest, merge changes, save with the new revision |
| User sees no devices | Assign devices to one of the user's groups |
| User cannot see a dashboard | Grant the dashboard to a group the user belongs to |
| Login locked after failures | Wait for the throttle window; the in-process throttle is per username/instance |
| `/healthz` fails | Check `docker compose ps` / SQLite volume and container logs |
