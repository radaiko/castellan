# Castellan user guide

Castellan is a self-hosted control plane and front door for one or more
unmodified Home Assistant instances. This guide covers installation, first
login, managing Home Assistant sites, buckets and device visibility, users and
groups, live-bound dashboards, API tokens and the MCP endpoint.

> **Status:** dashboards are global, admin-authored HTML with optional
> server-filtered live bindings and a small allowlist of actions. They can be
> shared with selected groups or made free-for-all for all active authenticated
> users. Dashboard scripts are blocked by the server CSP except for a
> server-injected trusted runtime; the runtime cannot fetch the network. There
> is no built-in AI model. Static HTML copied into a dashboard is **not**
> filtered by device permissions, so treat dashboard HTML, group sharing and
> free-for-all sharing as potentially sensitive. Markup is allowlist-sanitized
> and live values/actions are permission-checked and isolated, but copied
> literal content remains visible to every group member or, for free-for-all
> dashboards, every active signed-in user.

## Requirements

- A Linux host with Docker Compose v2.24+ or Podman Compose (or the Rust
  toolchain for local development).
- One or more reachable Home Assistant instances and long-lived HA access
  tokens. Normal sync reads HA state and registries and does **not** call
  services that change state. Live dashboard actions can call a narrow
  allowlist of HA services (`toggle`, `turn_on`, `turn_off` on `switch`,
  `light`, `fan` or `input_boolean` entities, plus bounded light brightness and
  thermostat target temperature) for admins or users with an
  explicit `interacter` role on the entity's bucket; see section 5.
- For production: a TLS-terminating reverse proxy in front of Castellan on a
  private network. The Compose service binds to `127.0.0.1:8080` only.

## 1. Configure and start

Create a git-ignored environment file for runtime settings. The file must be
readable only by the service user:

```bash
mkdir -p -m 700 secrets
cat > secrets/castellan.env <<'EOF'
CASTELLAN_ALLOWED_HOSTS=castellan.example
EOF
chmod 600 secrets/castellan.env
```

Notes:

- `CASTELLAN_ALLOWED_HOSTS` must match the hostname users type in the browser.
  Your reverse proxy must preserve the original `Host` header.
- Home Assistant tokens are normally entered in the web UI and stored encrypted
  in the database. Do not put HA tokens in the environment file unless you are
  migrating from the legacy `token_env` mechanism (see section 3).
- On first start Castellan generates an encryption key file next to the
  database (`/data/castellan.db.key` in Compose, mode 0600). Back it up together
  with the database; without it stored HA tokens cannot be decrypted and must be
  entered again. You can supply the key instead with
  `CASTELLAN_SECRET_KEY` (64 hex characters) or `CASTELLAN_SECRET_KEY_FILE`.
- For plain-HTTP localhost testing only, add
  `CASTELLAN_COOKIE_SECURE=false` and allowlist `localhost,127.0.0.1`.

Start the service:

```bash
docker compose up -d --build    # or: podman compose up -d --build
docker compose ps
```

Open Castellan through your proxy (for example `https://castellan.example`).
On a fresh database the UI shows the first-run setup form: create the first
administrator there (username plus a 10-256 character password) and you are
signed in. Setup closes permanently once that account exists. For headless
environments the CLI equivalent reads the password from the terminal, never
from a command line or file:

```bash
docker compose exec castellan /usr/local/bin/castellan create-admin --username owner
```

### Local Rust run (without Compose)

```bash
cd core-rs
cargo build --release --locked
export CASTELLAN_DB="$PWD/castellan.db"
export CASTELLAN_BIND=127.0.0.1:8080
export CASTELLAN_ALLOWED_HOSTS=localhost,127.0.0.1
export CASTELLAN_COOKIE_SECURE=false       # plain HTTP localhost only
./target/release/castellan serve
```

Open `http://localhost:8080/` and create the first administrator in the setup
form. `./target/release/castellan create-admin --username owner` remains
available for headless setup. Use a fresh `CASTELLAN_DB` path for each
deployment.

## 2. Navigate

The UI has two primary pages in a collapsible left sidebar:

- **Dashboards** — view, create, edit, share and delete dashboards.
- **Settings** — Sites & Devices, Buckets (admin), Users & Groups, API Tokens
  and Account.

On desktop, use the chevron in the sidebar header to collapse it to an icon
rail. On narrow screens, open the sidebar with the hamburger button; close it
with the backdrop, Escape or the close button. The interface follows the
system light/dark preference.

![Dashboards page with the expanded sidebar](screenshots/dashboards.png)

## 3. Connect a Home Assistant site

1. Open **Settings → Sites & Devices**.
2. Choose **Add site**.
3. Enter a display name, the Home Assistant URL (for example
   `http://10.0.0.11:8123`) and the **Home Assistant long-lived token**.
4. Save. Castellan immediately starts a read-only sync and shows the HA
   version, entity/device/area/floor counts and available inspection data.

Each connection card offers admin actions: **Sync now**, **Edit connection**
(change name or URL; changing the URL clears cached inventory and device bucket
assignments and marks the next sync pending), **Replace token**, and **Hold to
delete** (removes the connection with its cached inventory, status and bucket
assignments).

### Token handling

Tokens entered in the UI are encrypted with AES-256-GCM before being stored in
the database and are bound to their site. The API never returns the token: the
site list only reports `token_stored: true`, and the plaintext input is cleared
after submit. Use **Replace token** on a site to rotate it; the old token is
overwritten and cannot be read back.

The master key lives outside the database in `<db>.key` (mode 0600) unless
`CASTELLAN_SECRET_KEY` or `CASTELLAN_SECRET_KEY_FILE` is configured. Losing the
key means stored tokens cannot be decrypted, so re-enter them in the UI.

Legacy sites that reference an environment variable (`token_env`) still work:
list the variable name in `CASTELLAN_TOKEN_ENVS` and provide the token value in
the process environment. New sites created in the UI use encrypted storage.

![Settings page with the collapsed sidebar](screenshots/settings.png)

If a site fails to sync, verify the HA URL is reachable from the Castellan
host and the token is valid (use **Replace token** to rotate it). Existing
inventory remains available if a later sync fails.

## 4. Users, groups and device visibility

Device visibility is **bucket-based**. Groups can be used for dashboard sharing
and also for bucket permissions: admins can grant a whole group a bucket role,
and every member receives that role. Admin users manage everything and can see
and control all present devices; regular users see only present devices in
buckets where they have an effective role (direct user role or a role granted
to a group they belong to).

1. **Settings → Users & Groups** (admin-only): create a user, set a password
   (10-256 characters), choose an account kind (**Adult**, **Child** or
   **Guest**), and optionally mark the user as an administrator. You can change
   an existing account's kind from the same page; changing kind signs that
   account's API tokens out. Child and guest accounts never see indoor cameras.
   Inactive users cannot sign in. Create groups for dashboard sharing and add
   members as needed. If a group is already shared with dashboards, a disclosure
   acknowledgement is required before expanding membership because that can
   expose dashboard data.
2. **Settings → Buckets** (admin-only): create buckets and optionally nest them
   under a parent (up to 8 levels). The built-in system **Unassigned** bucket
   always exists and cannot be renamed, reparented or deleted.
3. Give users and/or groups an explicit role on the relevant bucket (the
   **Buckets** tab has separate controls for user roles and group roles):
   - **viewer** — can see bucket devices and read live dashboard values;
   - **interacter** — can also control them through allowlisted dashboard
     actions.
   A non-admin user's effective role is the highest of their direct user role
   and any group role for groups they belong to: `interacter` > `viewer` >
   none. There is no deny role, and multiple groups combine by taking the
   highest role. Roles never inherit from parent buckets: a role on a parent
   bucket does not grant access to devices in child buckets. A user with no
   effective role on a device's bucket cannot see it. A role on **Unassigned**
   exposes every present device currently in that bucket, potentially across
   all sites — assign it deliberately. Adding/removing a group member, adding,
   downgrading or removing a group role, or deleting a group takes effect
   immediately on the next request and dashboard action; no re-login is needed.
4. In **Sites & Devices**, select a site, choose **View devices**, then use
   **Change bucket** to move a device to the appropriate bucket. New devices
   start in **Unassigned**; each device belongs to exactly one bucket. Absent
   devices are hidden and cannot be assigned, and a returning absent device is
   reset to **Unassigned** before it becomes visible again, so assign it
   explicitly after it returns. Moving a device changes visibility immediately.
   To find a device in a large inventory, use the search box (device name/ID,
   manufacturer, model, area, floor or entity name) and the Area, Floor and
   Bucket filters; combinations are applied server-side within your visible
   devices, the result count is shown above the list, and **Clear filters**
   restores the full list.
5. If a group is already shared with dashboards, expanding its membership
   requires a dashboard-disclosure acknowledgement because dashboard HTML can
   contain copied data.

Regular users see only devices for which they hold an effective direct-or-group
bucket role and their related site/area metadata; bucket roles, group roles and
membership changes take effect immediately, and admin endpoints remain hidden
and server-enforced. Entities without a device are admin-only.

### Cameras

Camera access is managed per camera from **Settings → Cameras** (admin only).
Each camera card shows its name and site, an indoor/outdoor toggle (indoor by
default) and a toggle chip for each active account (with `child`/`guest`
noted). On an indoor camera, child and guest chips are disabled with a short
reason; switching a camera from outdoor to indoor immediately drops any
child/guest selections. The summary shows **Nobody can see it yet** or **N can
see it**, and **Save** writes the selection through the API and verifies it by
read-back. Static dashboard HTML is still not filtered (copied camera names or
text in a shared dashboard remain visible; see section 5).

A user gets a **Cameras** sidebar entry only when they are permitted to see at
least one camera (admins too: they still need to be selected for a camera). The
page shows one tile per permitted camera with its name and a still refreshed
about every three seconds. Requests stop when you leave the page, hide the tab
or sign out; pictures are removed when access is revoked, and signing out
clears them. On phones the tiles stack in one column; on tablets/wall displays
they use a grid.

The API and server-side live/history/list filtering enforce these rules:

- Every account has a `kind`: `adult` (default), `child` or `guest` (accepted
  and returned by the user create/update/list APIs and editable in
  **Settings → Users & Groups**). A user sees a camera only
  when individually selected for that camera, the account is active, and either
  the camera is marked outdoor or the account is an adult. A `child` or `guest`
  never sees an indoor camera, even if a selection row exists (for example
  after changing their kind); changing `kind` takes effect immediately and
  revokes the account's API tokens like a role change.
- Bucket roles and group roles never grant camera access. For non-admins, a
  device that carries any camera (and all of its entities) is visible only when
  they have the normal bucket role **and** are permitted for at least one of
  its cameras. Camera entities themselves follow only the camera rule, so a
  permitted user sees them without a bucket role.
- New cameras start indoor with nobody selected. When a camera disappears from
  a site's inventory, or its HA `device_id` changes, sync deletes its selections
  and outdoor flag; a site connection change clears all camera settings and
  deleting a site or user cascades. Re-select accounts after a camera returns or
  is reassigned. The device-carries-camera flag is persisted from the HA entity
  registry (migration 0011), so a camera temporarily missing from HA states
  keeps its device hidden from non-admins. On upgrade, existing devices are
  **unverified** and treated as carrying a camera (hidden from non-admins,
  including dashboard actions) until a successful sync refreshes the flag from
  the entity registry; run a sync after upgrading before regular users can see
  devices. Selecting users for a camera whose associated device is absent or
  missing is rejected (422), and a returning device clears stale camera
  selections and outdoor flags.
- Admins see camera names and settings for management, but get no picture or
  permitted-camera list entry unless selected themselves.
- Endpoints (cookie sessions only; API tokens and MCP cannot fetch pictures or
  change access):
  - `GET /api/v1/cameras` (admin): all cameras with site, name, `outdoor` and
    `selected_user_ids`.
  - `PUT /api/v1/sites/{id}/cameras/{entity_id}` (admin): replace
    `{"outdoor": bool, "selected_user_ids": [...]}`. Unknown users and
    `child`/`guest` users on an indoor camera return 422. You can mark a camera
    outdoor to allow selecting a child or guest.
  - `GET /api/v1/cameras/permitted` (any signed-in user): cameras the caller is
    permitted to see, empty if none.
  - `GET /api/v1/sites/{id}/cameras/{entity_id}/snapshot` (cookie session):
    returns a current JPEG or PNG still fetched server-side from Home Assistant
    after checking permission before and after the fetch. Responses are
    `no-store`/`nosniff`; pictures are never stored or logged. Not permitted and
    nonexistent both return 404.

Migration 0010 adds account kinds and camera settings and preserves existing
databases: existing users become `adult`, and existing camera entities get
indoor settings with nobody selected.

### Upgrading an existing database to buckets

When the Rust core opens a pre-bucket database it applies migration 0006. **This
is destructive for existing device access:** every existing device (present and
absent, across all sites) is moved into **Unassigned**, the old group-device
grant table is deleted, and old group grants are **not** converted into bucket
roles. Regular users therefore lose all device access until you assign devices
and grant explicit bucket roles. Existing users, groups/memberships, sites,
inventory and dashboards/sharing are preserved, but group membership no longer
grants device visibility.

Back up the Castellan database (and any `-wal`/`-shm` sidecars while stopped)
before upgrading; the migration is one-way unless you restore that backup. After
starting the upgraded service, create buckets, assign devices from
**Unassigned**, grant `viewer`/`interacter` roles, and verify each user's view.

Migration 0009 adds optional group bucket roles. It creates
`bucket_group_roles` and preserves existing databases, sessions, dashboards,
direct bucket roles and device assignments unchanged. No group bucket grants are
created automatically, so existing visibility is unchanged until an admin
assigns a group role in **Settings → Buckets** (or via the group-role API).
Group deletion and bucket deletion cascade their group-role rows; removing a
user from a group immediately removes that group's bucket grants for them.
Back up the Castellan database (and any `-wal`/`-shm` sidecars while stopped)
before applying this migration; it is one-way unless you restore that backup.

Migration 0008 also makes dashboards global across sites. Existing dashboards
keep their HTML, slug, revision and group grants; they are **not** made
free-for-all automatically (`is_public = 0`). Existing dashboards are no longer
site-owned, but their unqualified live bindings stay pinned to the dashboard's
original site: they resolve only against that site and fail closed if it is
deleted (they never retarget another site or become global); explicit
site-qualified bindings keep working. New global dashboards resolve unqualified
bindings when they match one entity the viewer can see; if the same entity id
exists on multiple visible sites they are omitted until you edit the dashboard
to use a site-qualified binding (`site_id:entity_id`).

Replacing a camera under the same entity name resets its selection at the next
sync, not sooner. Cameras that Home Assistant does not register (no unique ID)
cannot be told apart, so review their selection after replacing one.

## 5. Dashboards

Dashboards are global across all sites and are admin-authored HTML documents,
optionally shared with selected groups or made free-for-all for all active
authenticated users, with optional live bindings to Home Assistant entities on
any site. Live binding values and actions are filtered by the server per viewer,
but **static HTML in the dashboard is not filtered by device permissions**.

- Open **Settings → Dashboards → New dashboard**. The left navigation sidebar
  lists visible dashboards under **Dashboards**; click one to open it
  edge-to-edge in full view (on tablets/phones the app header hides and a
  small floating navigation menu button opens the sidebar). Click **Dashboards**
  to return to the placeholder. Dashboard create/edit/delete settings live in
  the normal Settings page.
- Enter a name, an optional slug, HTML and sharing settings. Free-for-all and
  selected-group sharing are mutually exclusive.
- **Widgets, warnings and dynamic layouts:** see the
  [dashboard guide](../core-rs/docs/dashboard-guide.md). AI assistants get the
  same text from the MCP tool `get_dashboard_guide`.
- **Live bindings (optional):** add `data-castellan-entity="domain.object_id"`
  to an element to display that entity's state. To disambiguate the same entity
  id across sites, use `data-castellan-entity="site_id:domain.object_id"` (use
  the site id shown in site details/API metadata, not the display name).
  Optionally add `data-castellan-field` (`state` is the default; also
  `friendly_name`, `last_updated` or `attributes.<key>`). Add
  `data-castellan-decimals="1"` (0-20 decimals) to a bound element to round
  numeric values to a fixed number of decimal places while non-numeric text
  stays unchanged. Add
  `data-castellan-action="toggle|turn_on|turn_off"` to a control element for
  allowlisted `switch`, `light`, `fan` or `input_boolean` entities, optionally
  site-qualified as `site_id:domain.object_id`. Up to 256 distinct valid
  bindings are allowed per dashboard.
- Unqualified bindings resolve against the viewer's visible sites only. If an
  entity id matches multiple sites the viewer can see, the binding is omitted
  (and an unqualified action is rejected as ambiguous); use a site-qualified
  binding. Site-qualified bindings resolve only if the viewer can see that
  entity on that exact site.
- Sharing: selected groups require `group_ids`; free-for-all sets
  `is_public=true` and exposes the dashboard to every active authenticated
  account, including users who join later. Inactive users cannot sign in and
  cannot view it.
- The server includes live values only for bound entities the current viewer can
  see through a present-device bucket role (admins can see all bound entities;
  entities without a device stay read-only even for admins). Hidden or absent
  entities are omitted, and action controls are enabled only for admins or users
  with an effective direct-or-group `interacter` role on that entity's bucket
  (group roles apply to every member and changes take effect immediately).
- An allowed action is re-checked by the server, sent to Home Assistant on the
  resolved site, and its state is read back and shown. The dashboard frame
  updates live values in place about every 10 seconds while open. These actions
  change Home Assistant state; normal sync remains read-only.
- If you change HTML or sharing on a dashboard that is already shared, confirm
  the data-disclosure warning: dashboard HTML can contain copied privileged
  data, visible to every member of the granted groups or, for a free-for-all
  dashboard, every active signed-in user, regardless of device bucket roles.
  Switching a dashboard to free-for-all, setting group grants, or editing shared
  HTML all require fresh acknowledgement through REST/MCP
  (`acknowledge_data_disclosure=true`).
- Choose a dashboard in the sidebar to render it edge-to-edge in full view
  inside a sandboxed frame (CSP `sandbox allow-scripts` without same-origin).
  Arbitrary dashboard scripts, network access, form submissions and framing are
  blocked; only the server-injected trusted runtime runs, and it cannot fetch
  the network. There is no outer title, metadata, technical notice or border
  around the dashboard; use the sidebar (or the small floating navigation menu
  button on narrow screens) to switch dashboards.
- A dashboard without any `<style>` or `style=` gets inner padding and follows
  the light/dark theme. Once it brings its own styling it is edge-to-edge and
  has to set its own spacing and colors.
- **Edit** and **Delete** live in **Settings → Dashboards**. **Edit** sends only
  changed fields and includes the loaded revision. If someone else changed the
  dashboard first, Castellan shows a conflict and offers **Reload latest** so
  you can merge your changes deliberately.
- Deleting a dashboard, user or group, revoking a token and removing a member
  use press-and-hold confirmation to avoid accidental clicks.

Share dashboards only with groups (or all active users, for free-for-all) that
should see the information embedded in the HTML. Dashboard access is separate
from bucket/device access. Treat dashboard HTML and sharing as sensitive; copied
literal content is not permission-filtered, even though live bindings and actions
are.

## 6. API tokens and MCP

API tokens authenticate REST API calls and the MCP endpoint. They are available
under **Settings → API Tokens** (admin-only for creation and revocation).

1. Choose **New token**.
2. Pick the owning user (an admin owner is required for
   `write:dashboards` and `write:buckets`) and scopes: `read:inventory` for
   reading site/device data (including MCP `list_buckets` for an admin owner),
   `write:dashboards` for dashboard write tools, and `write:buckets` for MCP
   bucket tools (`create_bucket`, `update_bucket`, `set_device_bucket`,
   `set_bucket_user_role`, `remove_bucket_user_role`,
   `set_bucket_group_role`, `remove_bucket_group_role`).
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
env files for Castellan; Home Assistant tokens are entered in the UI and stored
encrypted (see section 3).

## 7. Account and security

- **Settings → Account** changes your own password. This revokes your other
  sessions and your API tokens while keeping the current session.
- Sessions are server-side, `HttpOnly` and `SameSite=Strict`; the cookie is
  `Secure` by default (disable only for plain-HTTP localhost testing).
- Use HTTPS in front of Castellan and restrict port 8080 to localhost.
- Home Assistant sync access is read-only: GET and WebSocket registry reads only.
  The only state-changing path is the allowlisted live-dashboard action endpoint
  (interacter or admin, present device), which calls the HA service and reads
  state back.
- Never place HA tokens, API tokens or passwords in screenshots, logs, git or
  chat.

![Mobile navigation drawer](screenshots/mobile-drawer.png)

![Dark mode](screenshots/dark-mode.png)

## Troubleshooting

| Symptom | Check |
| --- | --- |
| `403` or redirect to Host error | Reverse proxy `Host` header and `CASTELLAN_ALLOWED_HOSTS` |
| Site sync fails | HA URL reachable and token valid (rotate via Replace token) |
| Admin controls disappear | Your account was demoted/deactivated; sign in again |
| Dashboard update shows conflict | Reload latest, merge changes, save with the new revision |
| User sees no devices | Assign the device to a bucket and give the user (or a group they belong to) an effective `viewer`/`interacter` role on that bucket; roles do not inherit; check membership and that the device is present (not absent) |
| User lost devices after upgrade | Migration 0006 moved all devices to Unassigned and deleted old group grants; reassign buckets and roles |
| User cannot see a dashboard | Grant the dashboard to a group the user belongs to, or use free-for-all sharing for all active signed-in users |
| Cameras entry missing or picture is 404 | An admin must select that account for the camera in **Settings → Cameras**; admins also need to be selected. Child/guest accounts cannot see indoor cameras |
| Camera settings show "Save failed" or "Not saved" | Nothing was confirmed by read-back; fix the server error shown (for example an absent camera device) and save again |
| Dashboard free-for-all and groups cannot be combined | Switch to selected groups (clear free-for-all) before adding groups; set `is_public=false` and `group_ids` together |
| Live value missing on global dashboard | The unqualified entity id exists on multiple visible sites or the viewer lacks that site's bucket role; use `site_id:entity_id` and check bucket roles |
| User can see a dashboard but cannot control | Give the user (or a group they belong to) an `interacter` role on the entity's present-device bucket (viewer is read-only); for a site-qualified binding, verify the role (direct or via group) on that exact site's device bucket |
| User sees unexpected live values/controls | Check direct and group bucket roles and roles on Unassigned; a role there exposes every present device in Unassigned |
| Login locked after failures | Wait for the throttle window; the in-process throttle is per username/instance |
| `/healthz` fails | Check `docker compose ps` / SQLite volume and container logs |
