# Castellan

**One front door to many Home Assistants.**

> **SOURCE-AVAILABLE FOR REVIEW ONLY — ALL RIGHTS RESERVED — NOT OPEN SOURCE.**
> No licence is granted to use, copy, modify, fork, distribute or create
> derivative works. See [LICENSE](LICENSE).

Castellan is a source-available front door to a shared home's Home Assistant
instances. The goal is that each person sees and controls only the devices they
are allowed to; static dashboard HTML is not yet filtered by device permissions.

- User guide (installation, first admin, sites, buckets and device visibility, users/groups, dashboards, API tokens and MCP): [docs/USER_GUIDE.md](docs/USER_GUIDE.md)
- Requirements and roadmap: [PLAN.md](PLAN.md)
- Licence: [LICENSE](LICENSE) (All Rights Reserved, review-only notice)
- Contributing (prior permission and copyright assignment required for outside patches): [CONTRIBUTING.md](CONTRIBUTING.md)
- CI: `.github/workflows/ci.yml` — fmt, clippy, tests, `cargo audit`, container build + hardened smoke test

## Current state

The Rust core (`core-rs/`) is the product and owns identity (users, groups,
sessions, bucket-based device visibility with explicit per-bucket roles,
sandboxed dashboards with optional live bindings and allowlisted actions, scoped
API tokens and an MCP endpoint) plus the M0 site registry and Home Assistant
connector (sync is read-only; the only state-changing path is the allowlisted
live-dashboard action endpoint, which re-checks permissions and HA read-back).
It also serves a minimal built-in admin/dashboard web UI from `/` (see
**Built-in web UI** below).

Version 1 requirements and what is postponed are in [PLAN.md](PLAN.md).

## Quick start (dev)

See [docs/USER_GUIDE.md](docs/USER_GUIDE.md) for installation, first admin,
sites, buckets, users/groups, dashboards, API tokens and MCP. From source:

```bash
cd core-rs
cargo build --release --locked
CASTELLAN_ALLOWED_HOSTS=localhost,127.0.0.1 \
CASTELLAN_COOKIE_SECURE=false \
./target/release/castellan serve
```

Open `http://localhost:8080/` and create the first administrator in the setup
form. The same binary runs the HTTP API, the built-in web UI and the MCP
endpoint; `castellan create-admin --username owner` is available for headless
setup. See **Deployment** below for the container image and Compose stack.

## Core (`core-rs/`) — identity, buckets, sites and connector (read-only sync)

The core is a Rust service (axum + sqlx/SQLite).

- **Login**: username + password (Argon2id), server-side sessions stored as
  SHA-256 hashes, session cookie `HttpOnly; SameSite=Strict; Secure` by default
  (named `__Host-castellan_session` when Secure, `castellan_session` when
  `CASTELLAN_COOKIE_SECURE=false` for local plain HTTP only).
- **Users** (`/api/v1/users`): create, list/search, get, patch (display name,
  admin flag, active flag, `kind`: `adult`/`child`/`guest`), delete, admin
  password reset. Guards: no self-delete, no self-deactivate, the last active
  admin cannot be removed or demoted (read-check-write in a `BEGIN IMMEDIATE`
  transaction, so concurrent admins cannot race it or overwrite each other's
  changes). Changing `kind` bumps the security version and revokes API tokens
  immediately, like role changes.
- **Groups** (`/api/v1/groups`): CRUD plus `PUT/DELETE /{id}/members/{user_id}`;
  deleting a user or group cascades membership. Groups are used for dashboard
  sharing; they no longer grant device visibility (see Buckets below). `PUT` on
  a group that currently has any shared dashboard (`dashboard_group_access`
  rows) requires `acknowledge_data_disclosure: true` in the JSON body, because
  adding a member expands access to dashboard HTML that may contain copied
  privileged data; without it the request is rejected (422) and no membership
  is written. Removing members and adding to groups without shared dashboards
  still work with no acknowledgement body.
- **Auth routes**: `POST /api/v1/auth/login`, `POST /api/v1/auth/logout`,
  `GET /api/v1/auth/me`, `POST /api/v1/auth/password` (self change, revokes
  other sessions). Everything except login/logout/healthz and the first-run
  setup routes needs a session; all `/users` and `/groups` routes need the
  admin flag (403 otherwise).
- **First admin (web onboarding)**: on a fresh database, open the UI and create
  the first administrator in the setup form. `GET /api/v1/setup/status` reports
  only `needs_setup`; `POST /api/v1/setup/admin` succeeds only while the users
  table is empty and is serialized so concurrent requests cannot create more
  than one admin. Once a user exists the setup form disappears and the route
  returns `409`. For headless automation, `castellan create-admin --username
  NAME` still reads the password from the terminal/stdin, and one-shot
  `CASTELLAN_ADMIN_USERNAME` + `CASTELLAN_ADMIN_PASSWORD_FILE` bootstrap is
  still supported (variables are scrubbed from the process environment and the
  password zeroized after first start). Passwords are never accepted on the
  command line or logged.
- **Sites** (reads authenticated and filtered; mutations admin-only):
  `GET/POST /api/v1/sites`, `GET/PATCH/DELETE /api/v1/sites/{id}`,
  `POST /api/v1/sites/{id}/sync`, `GET /api/v1/sites/{id}/entities`
  (`domain`, `q`, `area_id`, `limit`, `offset`),
  `GET /api/v1/sites/{id}/areas` (`area_limit`/`area_offset` and
  `floor_limit`/`floor_offset` paginate areas and floors independently; legacy
  `limit`/`offset` remain accepted as shared defaults, and responses carry
  `area_limit`, `area_offset`, `floor_limit`, `floor_offset`,
  `has_more_areas`, `has_more_floors` alongside the legacy `limit`/`offset`,
  which mirror the area page), `GET /api/v1/sites/{id}/devices`,
  `GET/PUT /api/v1/sites/{id}/devices/{device_id}/bucket`. Creating a site
  syncs it immediately; sync failures are stored in `status.error` while the
  last-known inventory stays visible. Creating the site and its status row is
  committed before the sync starts; if a later sync attempt fails (including an
  admin demotion or other authorization race after creation committed), the
  create still returns `201` with a real read-back of the stored site/status
  (`ok: false` when the sync did not commit) instead of misreporting a
  post-commit authorization error. Creating a site does not retroactively
  cancel an outbound read-only sync request already in flight, but all cached
  inventory/status writes are re-authorized and revision-gated in their own
  transaction, so a stale or demoted request cannot commit sync data. Changing
  a site's `url` or `token_env`
  clears the old cached inventory/bucket assignments transactionally, resets
  counts and marks status `configuration changed; sync pending` (the revision
  bump also discards any in-flight sync for the old configuration).
- **Buckets and device visibility**:
  - The connector also reads `config/device_registry/list`; each cached entity
    stores its `device_id` (nullable). Devices are upserted during the same
    revision-gated `BEGIN IMMEDIATE` sync transaction. Every device belongs to
    exactly one row in `buckets` (enforced by a required `bucket_id` plus
    insert/update triggers); new devices start in the built-in system
    `Unassigned` bucket (`00000000-0000-0000-0000-000000000001`), which cannot
    be renamed, reparented or deleted. Buckets form a tree (parent/child,
    max depth 8); roles never inherit from ancestors.
  - Devices that disappear from a successful registry read are retained with
    `absent = 1` and hidden from inventory, visibility and all counts; an empty
    registry marks every device absent (fail closed). Bucket assignments of
    continuously-present devices survive resyncs; an absent device's bucket is
    retained for admin inspection but it is never accessible, and assigning a
    bucket to an absent device is rejected (422). When the device reappears its
    bucket is reset to `Unassigned` before it becomes present, so a reassigned
    HA device ID never silently inherits access; an admin must assign it
    explicitly again. Malformed device/entity identifiers fail the sync and keep
    the old snapshot. Changing a site's connection URL/`token_env` also clears
    all inventory/bucket assignments so overlapping HA device IDs on a
    replacement instance cannot transfer access.
  - Visibility is fail closed. Admins see all present devices, entities and
    areas. A non-admin sees a device only when they hold an **effective** role
    for that device's bucket and the device is present (`absent = 0`). The
    effective role is the highest of their direct
    `bucket_user_roles(bucket_id, user_id, role)` row and any
    `bucket_group_roles(bucket_id, group_id, role)` row for a group they belong
    to via `group_members`: `interacter` (control) > `viewer` (read-only) >
    none; there is no deny role. Roles are explicit per bucket and do not
    inherit from parent buckets. Group roles and memberships are re-evaluated on
    every request and action authorization, so adding/removing a member, adding
    or downgrading a group role, or deleting a group/bucket takes effect
    immediately. The system `Unassigned` bucket behaves like any other bucket for
    role assignment: granting a user or group a role on `Unassigned` exposes every
    present device currently in that bucket (potentially across sites). Entities
    with no `device_id` are admin-only. Sites are listed/readable only when they
    have at least one visible present device (authorisation is part of the same
    SQL read, not a check-then-read); invisible or nonexistent sites return 404.
    Non-admin site list/get responses are reduced to `{id, name, ok}` — no URL,
    `token_env`, error, HA metadata or aggregate counts, and totals never include
    invisible/absent devices. Entity and area reads are filtered to visible
    devices/areas (floors to floors of visible areas).
  - Bucket APIs are admin-only: `GET/POST /api/v1/buckets` (list entries include
    `roles` and `group_roles: [{group_id, name, description, role}]`),
    `PATCH/DELETE /api/v1/buckets/{id}`, `PUT/DELETE
    /api/v1/buckets/{id}/users/{user_id}` with `{"role":"viewer"|"interacter"}`,
    `PUT/DELETE /api/v1/buckets/{id}/groups/{group_id}` with the same body and
    response shape including `bucket_id`/`group_id`/`role`, and
    `GET/PUT /api/v1/sites/{id}/devices/{device_id}/bucket` with
    `{"bucket_id":"<bucket-id>"}`. Group-role writes live-revalidate an active
    admin session inside the same `BEGIN IMMEDIATE` transaction and read the
    stored role back before committing. Assigning an existing present device
    changes visibility immediately. Non-system buckets can only be deleted when
    empty and without children; deleting a user removes their direct roles,
    deleting a group or bucket cascades its group-role rows (group deletion and
    membership deletion immediately revoke access), and deleting a site removes
    its devices. All list endpoints accept `limit` (1–500, default 100) and
    `offset`; counts and rows are read in one transaction for
    snapshot-consistent pages. Group membership by itself grants no device
    access; a group grants access only through an explicit bucket group role.
- **Cameras** (server-side access and built-in UI): migration 0010 adds
  account kinds and per-camera settings (`cameras`, `camera_selected_users`).
  Camera access is per camera and deliberately independent of buckets: a user
  sees a camera only when individually selected for it, the user is active,
  and the camera is outdoor or the user is an adult (`child`/`guest` can never
  see an indoor camera even if selected). Bucket and group roles never grant
  camera access. For non-admins, a device carrying any camera (and all its
  entities) is visible only with the normal bucket role **and** a permitted
  camera on that device; camera entities themselves follow only the camera
  rule. Admins manage cameras in **Settings → Cameras** (indoor/outdoor
  toggle, per-account selection chips; child/guest accounts are disabled on
  indoor cameras) and set account kinds in **Settings → Users & Groups**.
  Admins see camera names/settings for management but get no picture or
  permitted-camera entry unless selected. A **Cameras** sidebar entry appears
  only when the signed-in account has at least one permitted camera; its page
  refreshes stills from the permission-checked snapshot endpoint about every
  three seconds and drops them on revocation or sign-out. Sync removes a disappeared camera's
  row/selections/outdoor flag, resets selections and outdoor when a camera's
  `device_id` changes, and a site URL/token change clears camera settings; site
  and user deletion cascade. Migration 0011 persists whether a device carries a
  camera from the HA entity registry, so a camera temporarily missing from
  `/api/states` keeps its device hidden from non-admins. Existing databases are
  fail-closed: all pre-existing devices start unverified (`carries_camera = 1`,
  hidden from non-admins including actions) until a successful sync refreshes
  the flag from the entity registry, so run a sync after upgrading before
  regular users see devices. Granting camera selections to a camera whose
  associated device is absent or missing is rejected (422); returning devices
  clear stale camera selections and outdoor flags. Camera snapshots are
  cookie-session only (API
  tokens and MCP cannot fetch pictures or change access); static dashboard HTML
  is still not permission-filtered. Endpoints:
  `GET /api/v1/cameras` (admin: all cameras with site, name, `outdoor` and
  `selected_user_ids`),
  `PUT /api/v1/sites/{id}/cameras/{entity_id}` (admin: replace
  `{outdoor, selected_user_ids}`; unknown users and `child`/`guest` users on an
  indoor camera are 422),
  `GET /api/v1/cameras/permitted` (any signed-in user: cameras they may see),
  and `GET /api/v1/sites/{id}/cameras/{entity_id}/snapshot` (cookie session,
  re-checks permission before and after fetching HA
  `/api/camera_proxy/{entity_id}` through the hardened no-redirect client with
  an 8 MiB cap; only `image/jpeg`/`image/png`, `Cache-Control: no-store` and
  `nosniff`; denied and nonexistent are both 404; pictures are never stored or
  logged).
- **Dashboards** (`/api/v1/dashboards`): global across sites; admin-only
  authoring, editing, deletion and sharing. Non-admins see a dashboard when a
  group they belong to is granted it, or when it is free-for-all
  (`is_public=true`, visible to every active authenticated account). **A
  dashboard is an arbitrary, admin-authored HTML document, not a
  permission-filtered view of HA data.** It can contain copied privileged HA
  data (including AI-generated content). Dashboard grants are independent of
  device/bucket grants, and viewing a dashboard returns the whole HTML body
  regardless of which devices the viewer can see. Live bindings add
  server-filtered values and allowlisted actions on top of that document, but
  they do not remove or filter static HTML content. Therefore enabling
  free-for-all, setting group grants, changing the HTML of a dashboard that is
  already shared, or expanding group membership of a group with shared
  dashboards (see Groups above) requires `acknowledge_data_disclosure: true`
  from a trusted admin; nothing is ever auto-shared. Free-for-all and non-empty
  group grants are mutually exclusive (switch to selected groups before adding
  grants). Static dashboard content remains a possible disclosure vector via
  content deliberately shared with a group or all active users. Dashboard
  markup is allowlist-sanitized and live values/actions are permission-checked
  and isolated, but copied literal content in shared HTML is still visible to
  every group member or, for free-for-all dashboards, every active signed-in
  user. Authoring/sharing of dashboards is deliberately restricted to admins.
  - `POST /api/v1/dashboards` body
    `{name, html, slug?, group_ids?, is_public?, acknowledge_data_disclosure?}`:
    name 1–80 chars without control characters, slug `[a-z0-9-]{1,80}` (unique;
    defaults to `dash-<first8uuid>`), HTML 1–1,000,000 bytes; `is_public`
    defaults to `false`. `GET /api/v1/dashboards` lists paginated metadata
    (never the HTML body) filtered by visibility; `GET /api/v1/dashboards/{id}`
    returns metadata (plus `group_ids` for admins); `PATCH` changes
    `name/slug/html/group_ids/is_public` and bumps `revision`. `PATCH` requires
    `expected_revision` (the `revision` the editor loaded) and returns `409`
    with a clear conflict message when the stored revision differs, so
    concurrent edits cannot silently overwrite each other; a missing
    `expected_revision` is rejected (422). To switch a free-for-all dashboard
    to selected groups in one PATCH, send `is_public:false` and `group_ids`
    together; to switch back, send `is_public:true` (groups are cleared). A
    PATCH that adds non-empty groups while the resulting state is still public
    is rejected (422). `PUT /groups` also bumps `revision` (the revision covers
    grants too), requires `acknowledge_data_disclosure` for non-empty grants,
    and rejects non-empty grants on a free-for-all dashboard (clear
    `is_public` first). An existing slug cannot be cleared: an empty `slug` is
    rejected (422), while omitting `slug` leaves it unchanged. `DELETE` removes
    it; `PUT /api/v1/dashboards/{id}/groups` replaces grants with
    `{"group_ids": [...], "acknowledge_data_disclosure"?: bool}`.
  - `GET /api/v1/dashboards/{id}/html` (auth, 404 if not visible) parses the
    stored HTML with a spec-compliant HTML5 sanitizer (`ammonia`), keeping only
    an explicit allowlist of presentation tags/attributes and the
    `data-castellan-*` binding attributes. Scripts, links, meta refreshes,
    forms, frames, objects, base tags, SVG/MathML, comments and event handlers
    are removed; CSP also blocks network fetch and styles' external URLs. The
    sanitized fragment is wrapped in a fresh server-owned document containing
    only the server-injected trusted runtime and per-response nonce. Response
    headers include `Content-Type: text/html; charset=utf-8`,
    `X-Content-Type-Options: nosniff`, `Cache-Control: no-store`,
    `X-Frame-Options: SAMEORIGIN` and CSP:
    `sandbox allow-scripts; default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; img-src data:; font-src data:; media-src data:; connect-src 'none'; base-uri 'none'; form-action 'none'; frame-src 'none'; child-src 'none'; object-src 'none'; worker-src 'none'; manifest-src 'none'; frame-ancestors 'self'`.
    There is deliberately no `allow-same-origin`, so the document has an
    opaque origin. Untrusted literal text in the HTML is shared with every
    member of a granted group or, for free-for-all dashboards, every active
    signed-in user, and is not permission-filtered; live bindings are filtered
    per viewer. Legacy static HTML remains deliberate admin-authored content
    and should not contain privileged copied data.
  - **Live bindings and actions**: the server sanitizes HTML before extracting
    plain quoted `data-castellan-entity` bindings. A binding is
    `domain.object_id` (unqualified) or `site_id:domain.object_id` (explicit
    site; site id restricted to ASCII alphanumerics, `_` and `-`, max 80 chars);
    bindings are deduplicated and capped at 256. Unqualified bindings resolve
    only when the entity id matches exactly one entity the viewer can see across
    visible sites (duplicate ids on multiple visible sites are omitted, never
    guessed); site-qualified bindings resolve only on that exact site and only
    with the viewer's normal entity permission. `GET /api/v1/dashboards/{id}/live`
    (and the `/html` response) includes values only for bound entities the
    current viewer can see through a present-device bucket role (or admin);
    hidden, absent and non-admin orphan entities are omitted. State/attributes
    are bounded and sanitized; failed fetches degrade to cached state. Global
    admission caps live requests at 8 and outbound HA state fetches at 16, with
    429 backpressure, to bound fan-out; live bindings and self-filling lists
    share one `GET /api/states` batch per involved site and refresh; sites
    with permitted live bindings bypass the list cache so every refresh is
    fresh, and binding-only batches keep only the bound entities. The built-in UI polls
    `/live` every 10 seconds only while the viewer is open and document
    visible, updating values in place without reloading the iframe. The runtime and parent establish a
    per-load handshake carrying a one-shot channel value and transfer a
    dedicated `MessagePort`; it ignores replacement handshakes and never sends
    live data to an unauthenticated or navigated document. Unsupported actions
    are rejected.
  - `POST /api/v1/dashboards/{id}/actions` body `{entity_id, action, site_id?}`
    (auth; dashboard must be visible to the caller or 404) is the only
    state-changing HA path. The built-in runtime splits a site-qualified HTML
    binding before calling REST, sending the plain `entity_id` plus optional
    `site_id`. `entity_id` must be a valid entity id whose domain maps to an
    allowlisted entity type (`switch`, `light`, `fan`, `input_boolean`) and
    `action` must be `toggle`, `turn_on` or `turn_off`, or `set_brightness`
    (`light`) / `set_temperature` (`climate`) with a bounded `value` (otherwise 422 before any
    HA call). Without `site_id`, the entity id must be unambiguous among the
    caller's visible sites; an unqualified HTML binding that matches multiple
    sites returns 422 and the author must qualify the HTML binding as
    `site_id:domain.object_id` (sending `site_id` does not override an
    unqualified binding). If the same entity id is bound on multiple sites via
    explicit bindings, omitting `site_id` also returns 422 and the caller must
    specify `site_id`. An invalid `site_id` is rejected 422. The resolved site is included in the
    result. The server re-checks the live principal (session/account/admin/
    bucket role/device presence) in a fresh `BEGIN IMMEDIATE` transaction just
    before the outbound call: a viewer or non-admin without an effective
    `interacter` role (direct user role or a group role through membership) on
    the entity's present-device bucket is rejected with
    403 without calling HA; entities without a present device are not
    controllable even by admins. After the allowlisted HA service call, the
    server reads the entity state back from HA and returns the observed state
    with `read_back: true` and `verified: false` (a read-back proves only what
    HA reported afterward, not causation). If read-back fails it reports an
    internal error after the service call was sent; actions are not atomic with
    a concurrent revocation committed after the pre-call check.
- **Scoped API tokens** (admin-only `/api/v1/api-tokens`): tokens are random
  `cst_` + 64 hex characters; only their SHA-256 hash is stored. The plaintext is
  returned exactly once in the `POST` response and never listed or logged.
  `POST` takes `{user_id, name, scopes}`; allowed scopes are `read:inventory`,
  `write:dashboards` and `write:buckets` (deduplicated, non-empty);
  `write:dashboards` and `write:buckets` require an admin token owner (422
  otherwise). `write:buckets` gates the admin MCP bucket mutation tools;
  `list_buckets` requires `read:inventory` and an admin token owner. `GET` lists paginated metadata only
  (`limit`, `offset`, `total`, `tokens: [{id,user_id,name,scopes,created_at,last_used_at,revoked_at}]`);
  `DELETE /api/v1/api-tokens/{id}` sets `revoked_at` (204; 404 if unknown).
  Tokens are revoked transactionally with self-service password change, admin
  password reset, account deactivation, reactivation and any admin-role
  promotion/demotion, so a token cannot survive those security events. Sessions
  are deleted on self-service password change (keeping the caller's current
  session), admin password reset (keeping the caller's own session only when
  an admin resets their own password), account deactivation and user deletion;
  admin-role promotion/demotion does **not** delete existing session rows or
  log the user out. Privileges still change immediately because every request
  reads the live active user/admin flag from committed state (and admin
  mutations re-check it in their write transaction), so a promoted session can
  use admin routes and a demoted session is fenced off from them without
  needing to log in again. Token creation validates the owner and
  inserts the token inside the same `BEGIN IMMEDIATE` write transaction used by
  account changes (including password reset), so it serializes with demotion/
  deactivation/password-reset: the owner is checked against committed state.
  Inactive owners are rejected at creation (422, nothing inserted). MCP auth
  uses `Authorization: Bearer <token>`; missing/invalid/revoked tokens and
  inactive owners get 401 with `WWW-Authenticate: Bearer realm="castellan"`,
  and `last_used_at` is updated only after the request body has been read and
  authentication succeeds.
- **MCP endpoint** (`POST /mcp`, JSON-RPC 2.0, stateless streamable HTTP):
  supports the advertised `initialize` lifecycle (`protocolVersion`
  `2025-03-26`, `capabilities.tools`, `serverInfo`; unknown requested versions
  negotiate to the advertised supported version), `notifications/initialized`
  (202, no body), `ping`, `tools/list` and `tools/call`, plus JSON-RPC 2.0
  batches per the 2025-03-26 transport (an array returns an array containing
  only responses for requests; notifications and valid client JSON-RPC
  **response** messages are omitted, all-notification/response-only batches
  return 202 with no body; malformed response shapes and other invalid entries
  get `-32600`). Batches are bounded to 32 messages and aggregate serialized
  response output to 1 MiB: an overlong batch is rejected before any item
  runs, a write item is not started once remaining output headroom could not
  carry its response, and hitting the cap stops the remaining batch with a
  `-32603` error while preserving earlier responses. Tool errors, scope
  failures and validation failures return `isError: true`; malformed JSON,
  unknown methods and unknown tools return JSON-RPC errors. Authentication
  runs only after the full request body has been read, so a stalled upload
  cannot hold an authorization that is revoked while it waits; reads are
  authorized at that post-body live check, and privileged dashboard and bucket
  writes re-check the live token, active owner, admin requirement and exact
  required scope inside the same `BEGIN IMMEDIATE` transaction as the mutation
  (REST admin bucket mutations likewise re-check the live admin session in
  their write transaction). Linearization: either
  the write commits before a concurrent revocation/demotion, or the revocation
  wins and the write is rejected; a revocation committed before the post-body
  check rejects the whole request with 401. If a later batch item's live
  authorization fails after earlier items already succeeded, the earlier
  responses are returned together with a `-32001` JSON-RPC error for the failed
  item (so committed writes are not hidden behind a bare 401), and no remaining
  batch items run. Tools reuse the same
  visibility/redaction/validation helpers as REST:
  - `list_sites`, `list_devices` (`site_id`, optional
    `q/area_id/floor_id/bucket_id`), `list_entities` (`site_id`,
    `domain/area_id/q`), `list_areas` (`site_id`, with `area_limit`/
    `area_offset`/`floor_limit`/`floor_offset` independent pagination plus
    legacy `limit`/`offset`) — require `read:inventory`; all accept
    `limit`/`offset` and return paginated totals. Non-admin
    `list_sites` uses the same reduced `{id,name,ok}` representation as REST.
  - `list_dashboards` — `read:inventory`; paginated metadata only, visible
    dashboards.
  - `list_groups` — `write:dashboards` + admin token owner; paginated.
  - `create_dashboard` (`name,html`, optional
    `slug,group_ids,is_public,acknowledge_data_disclosure`) and `update_dashboard` (`id`,
    required `expected_revision`, optional `name,slug,html,group_ids,is_public,acknowledge_data_disclosure`) —
    `write:dashboards` + admin token owner; same validation, optimistic
    concurrency (stale `expected_revision` returns an error instead of
    overwriting) and explicit disclosure acknowledgement as REST. `is_public`
    defaults to false on create; omitting it on update leaves it unchanged.
  - `list_buckets` — `read:inventory` + admin token owner; paginated bucket
    views including direct `roles` and `group_roles`.
  - `create_bucket` (`name`, optional `parent_id`), `update_bucket` (`id`,
    optional `name`, `parent_id` or `clear_parent`) and `set_device_bucket`
    (`site_id`, `device_id`, `bucket_id`) — `write:buckets` + admin token owner;
    share validation, live transactional token/owner/scope revalidation,
    stored-result read-back and REST response shapes. `set_device_bucket`
    returns the stored `bucket_id`/`bucket_name` read back from the database.
    `set_bucket_user_role` (`bucket_id`, `user_id`, `role`) and
    `remove_bucket_user_role` (`bucket_id`, `user_id`), plus
    `set_bucket_group_role` (`bucket_id`, `group_id`, `role`) and
    `remove_bucket_group_role` (`bucket_id`, `group_id`) — `write:buckets` +
    admin token owner; validate `viewer`/`interacter`, revalidate live token
    authorization in the write transaction, and verify the stored result or
    removal by read-back.
    There is no `delete_bucket` MCP tool; bucket deletion stays REST-only.
- **Connector** (agentless; sync is read-only): GET `/api/config` and
  `/api/states` over REST plus WebSocket registry reads (`config/entity_registry/list`,
  `device_registry/list`, `area_registry/list`, `floor_registry/list`).
  Status exposes HA version, location, entity/unavailable/area/floor counts and
  `last_seen_at`; cached entities carry friendly name, state, area and floor.
  Sync never calls HA services and never writes registries; the only
  state-changing path in the connector module is the scoped dashboard action
  `call_service` (§ Dashboards), which is restricted to allowlisted
  toggle/turn_on/turn_off calls and followed by a state read-back.
  - **Secrets rule**: HA tokens entered in the web UI are sealed with
    AES-256-GCM under a master key kept outside the database (`CASTELLAN_SECRET_KEY`
    64 hex chars, `CASTELLAN_SECRET_KEY_FILE`, or an auto-generated 0600
    `<db>.key` file) and bound to the site id as associated data. The DB stores
    only the ciphertext and a `token_stored` flag is reported; plaintext is
    never logged or returned. Legacy sites may still reference an allowlisted
    environment variable (`token_env`, read at sync time into a zeroizing buffer
    and dropped after use). `token_env` must be named in `CASTELLAN_TOKEN_ENVS`
    (comma-separated, e.g. `HA_HOME_TOKEN,HA_HOUSE_TOKEN`); without that
    allowlist no site token variable can be used, so a site can never read
    unrelated process secrets. Reserved names are always refused:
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
    site behind; a committed create whose post-commit sync then loses an
    authorization race still returns 201 with `ok: false` read-back). Inventory
    replacement is a single `BEGIN IMMEDIATE` transaction with batched
    inserts; each site has a revision counter, so an in-flight sync for an old
    configuration is discarded rather than overwriting newer status or
    inventory. Changing a site's URL or token reference/sealed token clears
    inventory/bucket assignments transactionally and marks status pending.
- **Config env**: `CASTELLAN_BIND` (default `0.0.0.0:8080`), `CASTELLAN_DB`
  (default `castellan.db`), `CASTELLAN_SESSION_TTL_HOURS` (168, max 720),
  `CASTELLAN_COOKIE_SECURE` (true), `CASTELLAN_SYNC_SECONDS` (60),
  `CASTELLAN_NO_LOOP`, `CASTELLAN_SECRET_KEY` (64 hex chars for HA token
  encryption; alternative to the 0600 `<db>.key` file),
  `CASTELLAN_SECRET_KEY_FILE`, `CASTELLAN_TOKEN_ENVS` (legacy allowlist of
  site token variable names), `CASTELLAN_ALLOWED_HOSTS` (comma-separated Host
  allowlist, e.g. `castellan.example,localhost`; defaults to loopback names
  plus a concrete bind IP; set your proxy hostname explicitly), `RUST_LOG`,
  plus any legacy allowlisted site token variables.
- **Database & migrations**: the core uses embedded `sqlx` migrations under
  `core-rs/migrations/`. Use a dedicated `CASTELLAN_DB` path per deployment;
  Castellan refuses to open a SQLite database it does not own (see preflight
  below) rather than migrating over an unrelated or older database. Before
  opening an existing non-empty database with
  writable SQLite options (WAL mode/permissions), `db::connect` preflights it by
  copying the main file plus any `-wal`/`-journal` sidecars into a private 0700
  staging directory beside the database file on its writable volume (not the
  system temp directory/`/tmp`), creating the copies 0600 rather than inheriting
  broad source permissions, removing the staging directory on success or
  failure, and inspecting that copy with SQLite (so committed but uncheckpointed
  WAL schema/rows are observed) without opening the original writable, locking
  or checkpointing it. It refuses a non-SQLite file or a
  SQLite database that has schema tables but no Castellan `_sqlx_migrations`
  history, with a clear error leaving the original file bytes, header,
  permissions and sidecars untouched (it never attempts a destructive or
  half-applied migration).
  - **Migration 0006 (buckets) operator risk**: upgrading an existing populated
    Rust database is intentionally destructive for device access. 0006 creates
    `buckets`/`bucket_user_roles`, moves **every** existing device (present and
    absent, across all sites) into the system `Unassigned` bucket, and drops the
    old `device_group_access` table. Old group-based device grants are not
    converted into bucket roles, so non-admin users lose all device access until
    an admin assigns devices/buckets and grants explicit `viewer` or
    `interacter` roles. Existing users, groups/memberships, sites, inventory and
    dashboard sharing are preserved, and old group membership no longer grants
    device visibility. Back up the database (including any WAL/SHM sidecars if
    you stop the service) before upgrading; migration 0006 itself is one-way
    unless you restore that backup.
  - **Migration 0008 (global dashboards)**: removes dashboard site ownership and
    adds `is_public`; existing dashboard HTML, names, slugs, revisions and group
    grants are preserved, and legacy dashboards remain group-scoped
    (`is_public = 0`) rather than becoming visible to all signed-in users.
    Migrated dashboards' unqualified live bindings stay pinned to their original
    site; if that site is later deleted they fail closed instead of retargeting
    another site or becoming global (explicit site-qualified bindings still
    work). A formerly owning site's deletion after upgrade no longer deletes its
    dashboards. Back up the database before upgrading; the schema change is
    one-way unless you restore that backup.
  - **Migration 0009 (bucket group roles)**: adds
    `bucket_group_roles(bucket_id, group_id, role)` (role `viewer|interacter`,
    composite primary key, group index, both foreign keys `ON DELETE CASCADE`).
    Existing databases, sessions, dashboards, bucket user roles and device
    assignments are unaffected; there are no automatic group bucket grants, so
    visibility is unchanged until an admin explicitly assigns a group role.
    Group deletion and bucket deletion cascade their group-role rows; user
    deletion removes direct roles and membership deletion stops group grants.
    Back up the database before upgrading; the schema change is one-way unless
    you restore that backup.
- **Not in this slice yet**: fine-grained allow/deny RBAC policy engine, audit
  log, TOTP/passkeys, OIDC, Postgres. Dashboard HTML still carries arbitrary
  admin-authored content; live bindings/actions exist through the
  nonce-protected trusted runtime, and the built-in UI is a minimal vanilla-JS
  admin shell with no framework or built-in AI model (see Built-in web UI).
- **Security hardening (post-review)**:
  - Per-username login throttle (10 failures / 15 min → HTTP 429 +
    `Retry-After`; unknown usernames tracked identically; success resets), same
    throttle on self password change, and a global cap on concurrent Argon2
    operations (extra login hashing returns 429 instead of queueing).
  - Every request is checked against a Host allowlist and against a foreign
    `Origin`; cross-site state-changing requests also fail on
    `Sec-Fetch-Site: cross-site` (CSRF/DNS-rebinding defense in depth on top of
    `SameSite=Strict` and JSON-only bodies).
  - Security headers on every response (`Cache-Control: no-store`, `nosniff`,
    `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY` except dashboard
    HTML's same-origin `SAMEORIGIN` + `frame-ancestors 'self'`); the built-in
    UI assets additionally send a strict self-only CSP (`default-src 'none';
    script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src
    'self'; frame-src 'self'; base-uri 'none'; form-action 'self';
    frame-ancestors 'none'`) with `X-Frame-Options: DENY`, `nosniff`,
    `Referrer-Policy: no-referrer` and `no-store`; `/healthz`
    reads real schema tables (`users`, `_sqlx_migrations`) from SQLite rather
    than `SELECT 1`, so a closed/detached/empty database fails readiness; it
    performs no write probe (does not prove filesystem writability) and
    discloses no version or row counts.
  - API tokens are revoked atomically on password change/reset, deactivation,
    reactivation and admin-role changes; token creation validates owner/admin
    and inserts in one `BEGIN IMMEDIATE` transaction (inactive owners rejected);
    MCP authenticates after the body is read and re-checks live token/owner/
    scope inside dashboard write transactions; non-admin site responses are
    redacted to `{id,name,ok}`; totals/pages are scoped and paginated with
    snapshot-consistent counts (areas/floors independently paginated); absent
    devices and connection replacements fail
    closed rather than cascading or transferring grants; dashboard sharing and
    membership expansion of groups with shared dashboards require explicit
    admin disclosure acknowledgement; arbitrary dashboard scripts are blocked by
    CSP while the nonce-protected trusted runtime provides permission-filtered
    live bindings and allowlisted actions;
    the JSON body limit (6 × 1,000,000 + 64 KiB) covers JSON-escaped
    maximum-size HTML.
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
in-process throttle is per-username and per-instance.

- **Reverse proxy Host header**: Castellan validates the `Host` header it
  receives against `CASTELLAN_ALLOWED_HOSTS` (it deliberately does not trust
  `X-Forwarded-Host`), and rejects `Origin` values that do not match that Host.
  The proxy must **preserve the client's original Host header** (nginx:
  `proxy_set_header Host $host;`; Caddy and Traefik do this by default) and you
  must list that public hostname (and port if non-default) in
  `CASTELLAN_ALLOWED_HOSTS` (e.g. `castellan.example` or
  `castellan.example:8443`). A proxy that rewrites Host to `127.0.0.1:8080` or
  `localhost` will be rejected unless that name is also allowlisted; do not
  allowlist wildcard/attacker names. HTTP health probes and the container
  `castellan healthcheck` use the first entry in `CASTELLAN_ALLOWED_HOSTS` as
  their Host header, so a proxy-only allowlist still passes health checks; the
  healthcheck connect target maps wildcard IPv4 binds to `127.0.0.1` and
  wildcard IPv6 binds (`[::]`) to `[::1]`.
- **Bootstrap lifecycle**: no bootstrap credential is required by
  `compose.yaml`. Start the stack and open the UI: a fresh database shows the
  first-run setup form, which creates the first administrator and signs it in.
  Setup closes permanently after the first account exists. For headless setup
  you can still run `docker compose exec castellan /usr/local/bin/castellan
  create-admin --username owner` (password read from the terminal, never placed
  in env, command line, files or logs) or use one-shot
  `CASTELLAN_ADMIN_USERNAME` + `CASTELLAN_ADMIN_PASSWORD_FILE` bootstrap (the
  server scrubs the variables from its environment and zeroizes the password
  after first start; remove the secret file once the admin exists).
- **Secrets in Compose**: `compose.yaml` loads optional runtime config from a
  git-ignored `secrets/castellan.env` (`chmod 600`; requires Compose v2.24+ for
  the optional `env_file` form). HA tokens are normally entered in the UI and
  encrypted in the `/data` database; the key file lives beside it
  (`/data/castellan.db.key`, mode 0600) and must be backed up with the database.
  Legacy `CASTELLAN_TOKEN_ENVS` and allowlisted token variables may still be
  supplied through that env file. Never commit this file. For plain-HTTP
  localhost development only, set `CASTELLAN_COOKIE_SECURE=false` and include
  localhost in the allowlist.
- **Storage**: the `/data` volume holds password hashes, session hashes and
  (if used) cached inventory; keep it 0700 and include it in your backups
  accordingly. Use a dedicated `CASTELLAN_DB` path per deployment;
  see Database & migrations above. `castellan healthcheck` backs the container
  health check and fails when SQLite is unreachable or lacks the expected
  schema.

```bash
cd core-rs
cargo test --locked    # unit + HTTP integration tests (temp SQLite)
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
```

Published container images are built and pushed to GitHub Container Registry by
`.github/workflows/release.yml` when a semantic-version tag (`vX.Y.Z`) is pushed
on `main`. Each release publishes `linux/amd64` and `linux/arm64` images plus
provenance/SBOM attestations, with image tags `X.Y.Z`, `X.Y`, `X` and (for stable git tags
without `-`) `latest` under `ghcr.io/radaiko/castellan` (a git tag `v0.0.15`
publishes image tag `0.0.15`). The release job
validates the tag is semver on `main`, builds a native image, runs the hardened
container smoke test, then publishes. Example:

```bash
git tag v0.0.15 && git push origin v0.0.15
docker pull ghcr.io/radaiko/castellan:0.0.15
CASTELLAN_IMAGE=ghcr.io/radaiko/castellan:0.0.15 docker compose up -d
```

Compose (Docker Compose v2.24+ or Podman Compose with the optional `env_file`
form), no credentials in git. The default `image` is the released GHCR tag; for
a local source build override `CASTELLAN_IMAGE=castellan-core:dev` and pass
`--build`:

```bash
mkdir -p -m 700 secrets
cat > secrets/castellan.env <<'EOF'
CASTELLAN_ALLOWED_HOSTS=castellan.example
EOF
chmod 600 secrets/castellan.env
CASTELLAN_IMAGE=castellan-core:dev docker compose up -d --build  # local source build
# or, using the published release image:
docker compose up -d
# open the UI and create the first administrator in the setup form
# readback: health check passes, login works, no secret in logs
docker compose ps
curl -s -H 'Host: castellan.example' http://127.0.0.1:8080/healthz
```

For a manual container run with environment bootstrap (secret file mounted
read-only), the equivalent is:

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

Remove the bootstrap secret file after the first admin exists. For plain-HTTP
localhost development only you may set `CASTELLAN_COOKIE_SECURE=false` and
allowlist `localhost`. The `castellan healthcheck` subcommand backs the
container health check, sends the first `CASTELLAN_ALLOWED_HOSTS` entry as its
Host header, and fails when SQLite is unreachable or lacks the expected schema.
SQLite lives in the `/data` volume. (Podman's default OCI image format ignores
`HEALTHCHECK`; pass `--format docker` to `podman build` if you want it.)

## Built-in web UI (`core-rs/web/`)

The Rust core serves a minimal, framework-free single-page admin/dashboard shell
from three embedded static routes (compiled into the binary with `include_str!`;
the Docker build already copies `core-rs/`, so no extra image step is needed):

| Method | Path | Content |
|---|---|---|
| GET | `/` | `index.html` (`text/html; charset=utf-8`) |
| GET | `/app.css` | `app.css` (`text/css; charset=utf-8`) |
| GET | `/app.js` | `app.js` (`text/javascript; charset=utf-8`) |

The UI is a hash/route-free two-page shell (Dashboards and Settings) with a
collapsible left sidebar; it uses no build scripts, package manager, CDN,
external fonts or images, inline SVG icons only (no `xmlns`/external assets),
inline scripts or inline styles. Every
static asset response carries `Cache-Control: no-store`,
`X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
`X-Frame-Options: DENY` and the strict self-only CSP
`default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'`.
The shell constructs DOM exclusively with `createElement`/`textContent`
(never HTML string injection or `eval`), validates attribute names against an
allowlist, and safely renders API error envelopes. Unauthenticated visitors see
only the login form
(`POST /api/v1/auth/login`); the current user comes from `GET
/api/v1/auth/me`; `POST /api/v1/auth/logout` signs out. A 401 from any
authenticated request returns to the login view; a 403 re-reads
`/api/v1/auth/me` so demoted users immediately lose stale admin controls (and
hidden admin-only settings sections fall back safely to Sites & Devices), while
404 and validation errors are shown as text. Admin-only navigation is hidden
from non-admin users while the server still enforces every authorization check.
Non-admins keep Sites & Devices and Account in Settings; unauthorized or
unknown settings subsections always sanitize/fall back to Sites & Devices.
Each list load (dashboards, sites, devices,
users, groups, tokens, group members) has a request-generation guard so slower
out-of-order responses cannot overwrite newer data or clear a newer
`aria-busy`/skeleton/error state; paginated option loads fail visibly instead
of silently returning a truncated list; and list loaders clamp/reset an
out-of-range offset after deletions.

**Two-page sidebar shell**: primary pages are exactly **Dashboards** and
**Settings** (Sites & Devices, Dashboards (admin), Buckets (admin), Users &
Groups, API Tokens and Account subtabs/tabpanels), with dashboard
create/edit/delete management inside the Settings Dashboards tab and the
visible dashboard list nested in the sidebar under the Dashboards navigation
item. Selecting a sidebar dashboard opens it edge-to-edge with no outer page
header, metadata, security notice or frame border; on narrow screens the app
header hides in favour of a small floating drawer button. The left sidebar
contains the Castellan
brand, the two primary nav items with inline SVG icons, and the user identity,
admin/member badge and Sign out at the bottom; the old top navigation/header
was removed so content gets the vertical space. On desktop the sidebar is
expanded at ~240px and collapses to an icon rail at ~64px via an accessible
toggle (`aria-expanded`/`aria-controls`, dynamic label/title); icon-only items
keep `aria-label`/`title`, the active item uses `aria-current="page"` and a
clear accent state, and the content column expands into the freed width.
Width/transform transitions respect `prefers-reduced-motion`. On narrow screens
(<=900px) the sidebar becomes an off-canvas drawer opened by a hamburger
(`aria-expanded`/`aria-controls`), with a backdrop, close button, Escape and
close-on-navigation, a Tab focus loop, focus restoration to the menu button,
and `inert`/`aria-hidden` while closed so hidden navigation is not focusable
and main content is never obscured. Sidebar collapsed/drawer state lives in
memory only (never `localStorage`/`sessionStorage`). Primary page state and
settings-subsection state are separate; switching pages/tabs preserves loaders,
generation guards, offsets, forms/edit state, hold-confirm, toasts, skeletons
and dark/light CSS variables without dead controls.

**UI polish & accessibility**: create/add forms (dashboards, sites, users,
groups, tokens) are disclosed on demand with `aria-expanded` triggers, in-place
expand animation, first-field focus and Escape-to-close (dashboard edit flows
open the same disclosure). Closing the dashboard form via its toggle or Escape
cancels and resets edit state (clearing the loaded id/revision so reopening is
a fresh create form and cannot PATCH the old dashboard); inline form and login
errors are cleared on form close, page/tab navigation and logout. Forms use
native browser constraint validation (no `novalidate`; `required`, `type=url`,
`pattern`, `minlength`/`maxlength` constraints) with friendly inline error
text rendered from the invalid field, while custom cross-field checks stay in
the submit handlers and busy guards prevent double submits. The Settings
section tablist uses a gliding pill indicator recalculated on resize/tab
switches (vertical on desktop, scrollable strip on narrow screens) and scrolled
into view on narrow strips, with keyboard arrow (including Up/Down)/Home/End
navigation that ignores Alt/Ctrl/Meta/Shift-modified shortcuts,
`role=tabpanel` sections labelled by their headings and focusable
(`tabindex=0`), no noisy `aria-current` on `role=tab`, and a non-animated
active state under `prefers-reduced-motion`. List loads render skeleton rows
with `aria-busy` and crossfade to content. Async action buttons show a
spinner/ellipsis, disable and set `aria-busy` (updating their accessible label)
until settled. Destructive actions (delete dashboard/user/group, revoke token,
remove member) use an accessible press-and-hold confirmation (720 ms progress
fill, explicit pointer capture plus pointermove bounds checks so drag-off and
touch cancellation work, cancelled on release/blur/visibility hidden/pagehide
and by Escape anywhere while holding even if focus moved, skipped if the button
detached, works with Space/Enter and announces state) instead of one-click
confirmation. Assistive-tech synthetic activation that produces only a click
(no pointer/keyboard events) opens an accessible modal confirmation dialog
(focus on Cancel, Escape/outside click cancels, never an accidental delete)
rather than firing the action. Under `prefers-reduced-motion` the hold fill is
hidden instead of snapping to 100%, with the label/announcement and dashed
outline providing the state cue. Action feedback uses a toast stack where each
toast carries its own `role=alert` (persistent errors) or `role=status`
(transient success/info), avoiding nested live-region double announcements;
transient timers pause independently on hover, focus and touch/pointer press,
so leaving one input state while another is active does not auto-dismiss.
Persistent error toasts are dismissible and are not wiped by form submits or
page/tab switches (they clear on logout, login-view/app navigation or pagehide);
closing toasts have >=44px touch targets, the stack respects mobile safe-area
insets/caps its height and reserves bottom space so it does not block form
actions, and toasts never include secrets. Controls use >=44px touch targets,
larger checkbox/label hit areas, focus-visible rings, subtle press and
section/list transitions, and a compact sticky mobile top bar with the
hamburger; all motion is disabled or reduced under `prefers-reduced-motion`.

What the UI supports (all management areas live under **Settings**, split into
Sites & Devices, Dashboards (admin), Buckets (admin), Users & Groups, API
Tokens and Account subtabs):

- **Dashboards** — the sidebar shows visible dashboards under the Dashboards
  nav item; selecting one opens its edge-to-edge full view in a sandboxed
  (opaque-origin) iframe pointing at `GET /api/v1/dashboards/{id}/html` with
  no page heading, metadata, technical notice or frame border (on narrow
  screens the app header hides and a small floating navigation button remains;
  selecting Dashboards again returns to the placeholder).
  The server CSP sandbox allows only the nonce-protected trusted runtime and
  blocks network, form and frame access; the runtime renders server-filtered
  live values for bound entities (`data-castellan-entity` elements, optionally
  site-qualified as `site_id:domain.object_id`, and optional
  `data-castellan-decimals` to round numeric values) and enables allowlisted action
  controls only for admins or an effective direct-or-group `interacter` bucket
  role, posting actions
  to the parent app for the server-checked
  `POST /api/v1/dashboards/{id}/actions` endpoint (with `site_id` when the
  binding is site-qualified). The UI polls live values every 10 seconds while
  viewing and shows the read-back state after an action.
  Static HTML in the dashboard is still arbitrary admin-authored content and is
  not filtered by device permissions. Admins can create/edit/delete global
  dashboards, HTML, and either selected-group grants or free-for-all
  (`is_public`) sharing with all active authenticated users (the two modes are
  mutually exclusive; when free-for-all is checked group selection is disabled
  and group grants are cleared).
  Setting/changing grants, enabling free-for-all, or changing HTML on a shared
  dashboard shows a clear warning that dashboard HTML can embed copied
  privileged data (visible to group members or all active signed-in users) and
  requires an explicit acknowledgement checkbox (`acknowledge_data_disclosure`);
  sharing is never
  automatic. The edit form sends only fields that actually changed (so a
  rename-only edit on a shared dashboard does not trigger the HTML/group
  disclosure acknowledgement) and sends the loaded `revision` as
  `expected_revision`; on a `409` conflict it preserves the form and shows a
  **Reload latest** action to reload the current version on request. The slug
  field notes that an existing slug cannot be cleared. Backend errors are
  displayed.
- **Sites & Devices** — list visible sites (reduced `{id,name,ok}` for
  non-admins), admin create-site form (name, URL, access token, stored
  encrypted), admin sync button, and selecting a site lists its visible devices.
  Admins can move a device to a bucket (`GET/PUT
  /api/v1/sites/{id}/devices/{device_id}/bucket`) and the stored assignment is
  read back after saving. Non-admins get a read-only filtered view based on
  their bucket roles.
- **Buckets** (admin) — create/rename/reparent/delete buckets (tree view,
  depth limit, system `Unassigned` protected), assign explicit `viewer` or
  `interacter` roles to users and to groups per bucket, and remove them (the
  stored roles are read back after save/remove). A user's effective role is the
  highest of their direct and group roles; roles never inherit from parent
  buckets. Group selectors load all groups (paginated via `fetchAll`), and
  non-admins do not see this tab.
- **Users & Groups** (admin) — paginated users list, create user, activate/
  deactivate, promote/demote admin, delete; groups list, create/delete group,
  add/remove members with the required disclosure acknowledgement for groups
  that have shared dashboards (read back after changes). Group membership alone
  grants no device access; groups grant bucket access only through explicit
  bucket group roles.
- **API Tokens** (admin) — list metadata, create a token for a selected user
  with `read:inventory` / `write:dashboards` / `write:buckets` scopes, revoke
  tokens. `write:dashboards` and `write:buckets` require an admin token owner. The
  plaintext token is shown exactly once in a transient, labelled field with a
  Copy button and a clear warning; it is never logged, stored in
  `localStorage`/`sessionStorage`, or kept in JS state, and is cleared on
  navigation, sign-out, reload or dismissal.
- **Account** — self-service password change (`POST /api/v1/auth/password`),
  which revokes other sessions and the user's API tokens.

**Security scope**: the dashboard iframe is admin-authored HTML with an optional
server-filtered live-binding layer, not a permission-filtered view of Home
Assistant as a whole: static content copied into the HTML remains visible to
any group granted the dashboard, regardless of device bucket roles, and no AI
model is built in. Live values are filtered to entities the viewer can see
through present-device bucket roles (or admin), and actions require an
effective direct-or-group `interacter` role or admin and a present device. Dashboard markup is
allowlist-sanitized, the iframe is opaque-origin sandboxed and live transport
uses a one-shot handshake and dedicated MessagePort. The CSP restricts scripts
to the trusted runtime and blocks network/embedding capabilities, not the static
content already present in the HTML. Dashboard authoring/sharing remains
admin-only; treat dashboard HTML and sharing as sensitive.

**MCP setup**: use the UI **Settings → API Tokens** section (or
`POST /api/v1/api-tokens`) to
create a token with `read:inventory` (and `write:dashboards` or `write:buckets`
if the token owner is an admin), copy the plaintext token once, and configure your MCP client to
call `POST /mcp` with `Authorization: Bearer <token>` and
`Content-Type: application/json` (stateless streamable HTTP, JSON-RPC 2.0;
`initialize`, `ping`, `tools/list`, `tools/call`). Revoke the token from the
same tab when no longer needed; never commit tokens or place them in env files
for Castellan (site HA tokens are entered in the UI and stored encrypted;
allowlisted `token_env` names are legacy support).

## API

| Method | Path | Purpose |
|---|---|---|
| GET | `/` | built-in admin UI HTML (self-only CSP, `X-Frame-Options: DENY`) |
| GET | `/app.css` | built-in admin UI stylesheet |
| GET | `/app.js` | built-in admin UI script |
| GET | `/healthz` | readiness: reads SQLite schema tables (no write probe, no version disclosure) |
| GET | `/api/v1/sites` | paginated visible sites (`limit`/`offset`); non-admins get reduced `{id,name,ok}` |
| POST | `/api/v1/sites` | add site `{name,url,token}` (or legacy `token_env`) and sync it (admin) |
| GET | `/api/v1/sites/{id}` | site + status (404 if not visible; admin sees all; non-admins reduced) |
| POST | `/api/v1/sites/{id}/sync` | re-sync one site (admin) |
| GET | `/api/v1/sites/{id}/devices` | paginated visible present devices with area/floor names (admins see bucket_id/bucket_name); optional `q`, `area_id`, `floor_id`, `bucket_id` filters |
| GET | `/api/v1/sites/{id}/devices/{device_id}/bucket` | current device bucket (admin) |
| PUT | `/api/v1/sites/{id}/devices/{device_id}/bucket` | assign device bucket `{bucket_id}` (admin; absent device rejected 422) |
| GET/POST | `/api/v1/buckets` | list buckets with `roles`, `group_roles` and device counts / create bucket (admin) |
| PATCH/DELETE | `/api/v1/buckets/{id}` | rename/reparent / delete empty non-system bucket (admin) |
| PUT/DELETE | `/api/v1/buckets/{id}/users/{user_id}` | set `{role: viewer\|interacter}` / remove direct bucket role (admin) |
| PUT/DELETE | `/api/v1/buckets/{id}/groups/{group_id}` | set `{role: viewer\|interacter}` / remove group bucket role (admin; live admin reauth in transaction, read-back stored role) |
| GET | `/api/v1/sites/{id}/entities` | paginated visible cached entities (`domain`, `q`, `area_id`, `limit`, `offset`) |
| GET | `/api/v1/sites/{id}/areas` | paginated visible areas + floors (independent `area_limit`/`area_offset`, `floor_limit`/`floor_offset`; legacy `limit`/`offset` still accepted) |
| DELETE | `/api/v1/sites/{id}` | remove site and cache (admin; cascades devices/bucket assignments) |
| GET/POST | `/api/v1/dashboards` | paginated visible metadata (group grants or free-for-all `is_public`) / create global dashboard (admin; sharing needs ack) |
| GET/PATCH/DELETE | `/api/v1/dashboards/{id}` | metadata / update+bump revision incl. `is_public` and grants (admin; requires `expected_revision`, 409 on stale) / delete (admin) |
| PUT | `/api/v1/dashboards/{id}/groups` | replace dashboard grants `{group_ids, acknowledge_data_disclosure?}` (admin; cannot combine with free-for-all) |
| GET | `/api/v1/dashboards/{id}/html` | stored HTML plus nonce-protected live runtime with filtered global config (404 if not visible; sandboxed CSP, SAMEORIGIN) |
| POST | `/api/v1/dashboards/{id}/actions` | allowlisted live action `{entity_id, action, site_id?}` re-checked by bucket role, calls HA service on resolved site and reads state back |
| GET/POST | `/api/v1/api-tokens` | paginated token metadata / create token (admin; plaintext once) |
| DELETE | `/api/v1/api-tokens/{id}` | revoke token (admin) |
| POST | `/mcp` | scoped MCP JSON-RPC endpoint (`Authorization: Bearer <token>`) |

### Devices, dashboards and MCP curl workflow

No real tokens are shown here; replace `$SESSION`, `$API_TOKEN`, `$SITE_ID`,
`$DEVICE_ID`, `$USER_ID`, `$BUCKET_ID`, `$GROUP_ID`, `$DASH_ID` with your own
values (session cookie from login; API token only exists in the create
response).

```bash
# Admin login (cookie session) and create a site (syncs inventory).
curl -s -c cookies.txt -X POST localhost:8080/api/v1/auth/login \
  -H 'content-type: application/json' \
  -d '{"username":"owner","password":"'"$ADMIN_PASSWORD"'"}'
curl -s -b cookies.txt -X POST localhost:8080/api/v1/sites \
  -H 'content-type: application/json' \
  -d '{"name":"Home","url":"http://10.0.0.11:8123","token_env":"HA_HOME_TOKEN"}'

# Create a bucket, grant a user viewer role and a group interacter role, move
# one device into it, then read the assignment and inventory back.
curl -s -b cookies.txt -X POST localhost:8080/api/v1/buckets \
  -H 'content-type: application/json' -d '{"name":"Family"}'
curl -s -b cookies.txt -X PUT \
  "localhost:8080/api/v1/buckets/$BUCKET_ID/users/$USER_ID" \
  -H 'content-type: application/json' -d '{"role":"viewer"}'
curl -s -b cookies.txt -X PUT \
  "localhost:8080/api/v1/buckets/$BUCKET_ID/groups/$GROUP_ID" \
  -H 'content-type: application/json' -d '{"role":"interacter"}'
curl -s -b cookies.txt -X PUT \
  "localhost:8080/api/v1/sites/$SITE_ID/devices/$DEVICE_ID/bucket" \
  -H 'content-type: application/json' -d '{"bucket_id":"'"$BUCKET_ID"'"}'
curl -s -b cookies.txt \
  "localhost:8080/api/v1/sites/$SITE_ID/devices/$DEVICE_ID/bucket"
curl -s -b cookies.txt "localhost:8080/api/v1/sites/$SITE_ID/devices"

# Create a global dashboard visible to that group (explicit disclosure ack required);
# fetch metadata and sandboxed HTML.
curl -s -b cookies.txt -X POST localhost:8080/api/v1/dashboards \
  -H 'content-type: application/json' \
  -d '{"name":"Home","slug":"home", \
       "html":"<h1>Home</h1>","group_ids":["'"$GROUP_ID"'"], \
       "acknowledge_data_disclosure":true}'
curl -s -b cookies.txt "localhost:8080/api/v1/dashboards/$DASH_ID"
curl -s -i -b cookies.txt "localhost:8080/api/v1/dashboards/$DASH_ID/html"

# Create an admin MCP token (plaintext shown once) and call /mcp.
curl -s -b cookies.txt -X POST localhost:8080/api/v1/api-tokens \
  -H 'content-type: application/json' \
  -d '{"user_id":"'"$ADMIN_USER_ID"'","name":"ai", \
       "scopes":["read:inventory","write:dashboards","write:buckets"]}'
curl -s -X POST localhost:8080/mcp -H "authorization: Bearer $API_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call", \
       "params":{"name":"list_devices","arguments":{"site_id":"'"$SITE_ID"'"}}}'
curl -s -X POST localhost:8080/mcp -H "authorization: Bearer $API_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"create_dashboard", \
       "arguments":{"site_id":"'"$SITE_ID"'","name":"AI","html":"<h1>AI</h1>", \
       "group_ids":["'"$GROUP_ID"'"],"acknowledge_data_disclosure":true}}}'
curl -s -X POST localhost:8080/mcp -H "authorization: Bearer $API_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_buckets", \
       "arguments":{}}}'
curl -s -X POST localhost:8080/mcp -H "authorization: Bearer $API_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"create_bucket", \
       "arguments":{"name":"AI bucket","parent_id":"'"$BUCKET_ID"'"}}}'
```

## Layout

```
core-rs/          Rust core: auth, users, groups, buckets, sites, HA connector (read-only sync), live dashboards, deployment
core-rs/web/      embedded built-in admin/dashboard UI (vanilla HTML/CSS/JS, no build step)
PLAN.md           product/architecture plan
```

Copyright (c) 2026 Aiko Radlingmayr. All rights reserved.
