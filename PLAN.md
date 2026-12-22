---
status: draft
updated: 2026-12-22
summary: Project plan — Castellan, source-available multi-home Home Assistant platform
---

# Castellan

**One front door to many Home Assistants.**

Source-available (review-only, All Rights Reserved) federation and control plane in front of N unmodified Home Assistant instances: real user/group permissions, permission-aware entity mirroring, custom dashboards with reusable HA widgets, and fleet management (updates, backups, health).

## Name

**Castellan** — the keeper of a castle/estate, holder of the household keys and permissions. Short, pronounceable, distinct.

Checked 2026-12-22 (GitHub repository-name search, not trademark/domain):
- `castellan` — top result is `openstack/castellan`, a generic key-manager library (33★); no smart-home or IoT product under this name.
- Rejected/avoided: **Portico** (small OpenSSH host UI + 511 repos), **Homeport** (several projects incl. `homeport/dyff` 1.9k★), **Lintel** (`dukebw/lintel` frame decoder 261★), **Atrium** (multiple 400–1700★ projects), **Hearth/Hive** etc. also clash.
- Second-choice fallbacks if Castellan is unusable: Portico, Lintel, Penates (Penates already used by an openHAB user project; Portico/Lintel have small existing projects). Domain and trademark still to check before public announcement.

## Problem

Home Assistant is single-household and single-instance:
- Users are admin / non-admin only; a non-admin reaches every entity in the API (cameras included — verified in HA 2026.12.2 core: `camera_proxy`, `camera/stream`, `camera/webrtc/offer`, media sources and `image_proxy` do not consult entity permissions). Dashboard visibility is cosmetic.
- Multiple homes/instances = N logins, N dashboards, N update/backup processes; the Companion app only switches between separate servers; Nabu Casa/HAR Link is one subscription per instance.
- No native entity federation or permission-aware mirroring between instances.
- Self-hosted RBAC add-ons exist (Tessera, ha-rbac) but are single-instance and have documented coverage gaps.

## Product goals

1. **One identity and permission model across homes**: users and groups, scoped by fleet → home → floor → area → device → entity/label, with view/control/edit/admin levels, allow + deny (deny wins), time schedules, per-user global deny.
2. **Keep HA as the local execution engine**: no new device drivers, no automation runtime fork; homes keep working offline without Castellan.
3. **Permission-aware mirroring**: mirror entities between HA instances (one → many, many → one), read-only by default, optional gated write-back.
4. **Custom dashboards**: schema-driven dashboards and widgets, responsive PWA, reuse the HA widget model where safe.
5. **Fleet management**: one place to see and update HA core/Supervisor/add-ons/integrations, backups, health, drift, alerts.
6. **Clients**: PWA first; desktop (Tauri) and mobile (Capacitor) shells around the same web core.

## Non-goals (v1)

- Not a replacement for Home Assistant, Zigbee2MQTT, Node-RED, Frigate, etc.
- No camera recording/NVR storage; camera widgets proxy streams with permission checks only.
- Not a claim of hard multi-tenant isolation by itself — separate HA + network stays the real security boundary; Castellan documents the household-privacy model honestly.
- No history/statistics migration between instances in v1 (live state mirroring only).

## Architecture

```
 clients (PWA / Tauri / Capacitor)
            │  HTTPS / WSS  (REST + WS, API-first)
      ┌─────▼──────┐
      │   Core     │  identity · policy engine · entity cache · mirrors
      │ (Postgres) │  dashboards · fleet registry · audit · sync queue
      └─────┬──────┘
            │ outbound WSS (mTLS, per-instance token)
   ┌────────┴─────────┐
   │ Connector (per   │  HA WebSocket + REST; optional custom integration /
   │ HA instance)     │  add-on for event push, request filtering, Supervisor ops
   └────────┬─────────┘
        Home Assistant (unmodified)
```

### Core
- API-first server: REST + WebSocket; single binary/container; Postgres (SQLite option for single-home); event bus; background sync workers.
- Stores: fleet registry (sites, connectors, versions, health), users/groups/roles/policies, entity/area/device cache mirrored from HA registries, dashboards (JSON + revisions), audit log, mirror rules, update/backup jobs.
- Auth: local accounts (passkeys/TOTP) + OIDC/SAML/SCIM (Authentik/Keycloak).
- Policy engine: decision service for every request; server-side filtering of responses; audit every action and denial.
- Optional: MCP server with scoped tokens; webhooks; automation API.

### Connector (per HA instance)
- **Mode A — agentless (MVP)**: outbound WebSocket to Core using HA WS/REST API with a dedicated long-lived token. Pull registries, subscribe to state changes, send service calls, read config/health.
- **Mode B — HA add-on / source-side proxy (later)**: a small HA add-on (or custom integration plus a local HTTP/WS reverse proxy, the mechanism ha-rbac proves) places HA behind the proxy so restricted users cannot reach HA directly; also gives native Supervisor API access for updates/backups/add-ons, richer events, offline buffering. Outbound only, no inbound ports. A plain custom integration cannot intercept HA core's own HTTP/WS routes — it needs the proxy component; state that honestly.
- Secrets: connector token stored in Core encrypted; never logged; rotatable; scope minimal. TLS/mTLS; signed requests; configurable egress.

## Permission model

- **Objects**: Fleet / Site (one HA instance = one home) / Floor / Area / Device / Entity / Label / Connection (mirror) / Dashboard / Add-on / Backup / User.
- **Roles & groups**: built-in Owner, Admin, Operator, Resident, Guest, Read-only; custom roles; users can hold several roles. **Precedence rule (decided): effective permission = allowed by at least one role AND not denied by any applicable deny rule (deny-overrides-allow across the union); a per-user global deny always wins; inside a role deny beats allow.**
- **Permission keys**: view, control, edit, admin (map to HA read/control/edit and Castellan ops).
- **Selectors**: area, floor, device, entity, domain, label, per-site; wildcard + exceptions; effective policy shown per user.
- **Enforcement rule**: restricted users must only reach data through the filtered path. UI-level hiding is prohibited as the only control. **A network precondition, not a feature: HA itself must not be reachable by restricted users (firewall/VLAN, owner-only login, or Mode B proxy). In Mode A (agentless, HA exposed on the LAN) any user can call HA directly with their own token and bypass Castellan entirely.**
- **Connector-side checks** (contract-tested against real HA API surface):
  - state filtering in WS subscriptions and REST;
  - entity service calls (read/control) with target expansion;
  - `camera_proxy`, `camera_proxy_stream`, `camera/stream`, `camera/webrtc/offer`, `image_proxy`, media sources (incl. integration-keyed ones like Reolink `CAM|<entry>|<channel>` and `/api/reolink/*` views);
  - templates (`render_template`), logbook/history, Assist/conversation, Companion mobile webhooks, event subscriptions;
  - unknown route/command → deny (fail closed).
- **Schedules** (e.g. cleaner weekdays 9–17) and temporary guest grants.
- **Threat model doc**: household privacy ≠ tenant isolation. Hard isolation = own HA + own network/VLAN + no shared credentials; Castellan supports that as separate sites.

## Mirroring / federation

A **Mirror** is a policy object: source site + selectors → target site(s) + transform + direction + staleness policy.

- Selectors: entity, domain, label, area, floor, device, glob.
- Transforms: rename, prefix, unit conversion, value map, icon/device class override.
- Direction: read-only (default) or write-back.
  - Write-back: explicit per-entity service allowlist, rate limits, loop prevention (origin/echo marker), single authoritative source per entity, confirmation + audit.
- Target exposure:
  - **Preferred**: `castellan_connector` custom integration on the target HA creates real entities (unique IDs, restore state, services) so local HA automations can consume them;
  - **Compat**: MQTT discovery (works with any HA, no custom integration).
- Fan-out: one source → many targets, per-target filters/consent.
- Staleness: on disconnect → `unavailable` (default) or last value with stale flag; configurable per mirror.
- No history/statistics sync in v1; origin marker on entity attributes/state; conflict = source wins; mirrored entities excluded from being re-mirrored (loop guard).
- Entity ID stability: target entity IDs created deterministically from mirror key; rename/regressions detected and reported.

## Dashboards & widgets

- Dashboard schema (JSON, versioned, validated) with views/sections, responsive columns, kiosk/wall mode, per-user default, share links, role-scoped visibility (server-enforced).
- Widgets v1: tile, light, climate, cover, camera (permission-gated), chart/history, gauge, map, markdown, entity list, media, button/script, status/health.
- **HA compatibility layer**:
  - Adopt HA's Lovelace config shape where possible; import existing HA dashboards with a converter (cards → widgets, unsupported cards flagged).
  - Render HA custom cards through a `hass` shim (states, services, callWS) backed by Core's filtered API, inside a sandboxed iframe with CSP; only admin-approved card bundles; custom cards documented as best-effort.
  - Anything rendered for restricted users gets only filtered data — the card never sees hidden entities.
- Clients:
  - PWA: installable, offline shell, Web Push/UnifiedPush notifications, deep links.
  - Desktop: Tauri (Win/macOS/Linux) wrapping the PWA, tray, native notifications, auto-update.
  - Mobile: Capacitor (iOS/Android) shell, push, biometrics, widget/deep-link; rely on PWA where stores not needed.

## Fleet management

- Inventory per site: HA core/Supervisor/OS, add-ons, HACS/custom integrations, integration versions, device/entity counts, unavailable ratio, backups + last restore test, CPU/RAM/disk, cert expiry, last boot.
- Actions (all opt-in, approval-gated, audited):
  - backup now; pre-update snapshot enforced;
  - update HA Core / Supervisor / OS / add-ons / HACS with staged rollout (canary site → fleet), maintenance windows, health check after update, auto-rollback trigger from backup on failed health;
  - restart services/add-ons, clear cache, run HA `check_config`;
  - dry-run mode showing the plan and rollback.
- Alerts: site offline, update available, update failed, config drift, entity ID changes/regressions, backup age, cert expiry.
- Limits: Supervisor-level updates need HAOS/Supervised; Container/Core sites only get health/inventory plus manual update instructions. Document per install type.
- Secrets never leave the site except as action tokens; update logs signed/audited.

## Data model sketch

`fleets`, `sites`, `connectors`, `users`, `groups`, `roles`, `grants` (subject, object selector, permissions, deny, schedule), `entity_cache`, `mirrors`, `mirror_rules`, `dashboards`, `dashboard_revisions`, `audit_events`, `fleet_instances`, `updates`, `backups`, `alerts`, `api_tokens`.
All IDs are UUIDs; HA identifiers (entity_id, device_id, area_id, config_entry_id) are namespaced per site. Policy stored as JSON; denied decisions logged with reason.

## Tech stack (proposal)

- **Backend**: Python 3.13 + FastAPI + asyncio + SQLAlchemy/Alembic; reuse HA's WebSocket protocol knowledge and Python ecosystem; Postgres default, SQLite single-site. Docker; later HAOS add-on.
- **Frontend**: TypeScript + Lit Web Components (same family as HA frontend, Apache-2.0-compatible reuse) or Preact; Vite; PWA.
- **Shells**: Tauri (desktop), Capacitor (mobile).
- **Monorepo**: `/core`, `/connector`, `/web`, `/apps`, `/docs`; CI matrix against HA 2026.x Docker images; contract tests for every HA route/WS command used; negative permission tests incl. camera/media/Reolink paths; no test counted as passed without read-back.
- **Licence (decided)**: **All Rights Reserved — review-only notice** (`LICENSE`). No licence is granted to use, copy, fork, modify, distribute or create derivative works; viewing/review only. This is **not open source** — never label or tag the project open source. Hosting decided: **public GitHub repo** with `LICENSE` and an All-Rights-Reserved banner in `README.md`.
  - GitHub caveat: GitHub's Terms of Service let users view and **fork** a public repo through the platform regardless of the licence; platform forks cannot be prevented. Treat such forks as platform copies — the notice still prohibits any use beyond viewing/forking on GitHub. Do not chase platform forks; act on actual use/redistribution elsewhere.
  - External contributions: only merge patches from people who accept a CONTRIBUTING/CLA with copyright assignment for their own code — the short `LICENSE` notice has no assignment clause yet, so add one before accepting any external patch. Keep third-party (e.g. Apache-2.0 HA frontend) code in clearly separated files with original headers/NOTICE.
  - Legal review before public enforcement; copyright is automatic, patents/trademarks not.

## Milestones

- **M0 (2–3 weeks)**: repo + connector protocol; connect two live HAs read-only; inventory; local auth; basic users/groups; single home-list page. DoD: both instances shown, state updates live.
- **M1**: policy engine + scoped grants (site/floor/area/device/entity) + connector-side filtering with negative test suite (camera paths, media source, templates, history, Assist); PWA shell; audit log.
- **M2**: mirroring v1 (read-only) — HA→HA via `castellan_connector` custom integration + MQTT compat; transforms; staleness; loop guard.
- **M3**: dashboards + widget set; Lovelace import; per-user default dashboards; kiosk; camera widget; custom-card sandbox.
- **M4**: fleet management — inventory, backups, update orchestration with canary/rollback; OIDC/SCIM; desktop + mobile shells; write-back mirrors.
- **M5**: hardening, connector add-on packaging, multi-site docs, security review, 1.0.

## Compatibility, security & failure model

- **Versioning**: connector protocol versioned; Core supports the last N HA releases (target: current + previous 3 minor); API versioned (`/api/v1`), dashboards/schemas versioned; CI runs the connector against each supported HA Docker image; breaking HA WS changes handled per version, fail closed.
- **Security defaults**: self-hosted only, no telemetry by default; secrets encrypted at rest (connector tokens, service credentials); least-privilege HA tokens (Mode A only needs the scopes actually used); audit log append-only with actor/IP/reason; no media or camera frames stored by Core; restricted-user sessions carry scoped tokens, not HA admin tokens.
- **Failure modes**: HA offline → home keeps running locally, mirror shows `unavailable`, Core marks site offline, alerts; Core offline → homes unaffected, connectors buffer events locally (bounded) and reconcile on reconnect; connector crash → Core throttles and retries; policy/derivation failure → deny (fail closed).
- **Scale/performance**: state caches are per-site snapshots; event ingestion is batched/debounced; WS fan-out per user is filtered once per policy version; large integrations (hundreds of entities) must not trigger per-entity RPC; 3.5k-entity homes are the benchmark size (ha-home has 3,479 entities).
- **Data/privacy**: presence, cameras, locks and alarm entities are sensitive by default (deny unless granted); mirror rules inherit the source-side sensitivity; no cross-site search/aggregation without explicit permission; deletion of a site removes its cache and mirror rules.

## Open decisions

1. ~~Licence~~ — decided: all-rights-reserved review-only notice, public GitHub repo (not open source).
2. ~~Backend language: Python/FastAPI vs Go single-binary~~ — decided: Rust (axum + sqlx; SQLite for single-site, Postgres later) in `core-rs/`. The Python M0 core remains for now and is to be ported/retired.
3. ~~Connector first: agentless only, or start directly with HA custom integration + add-on?~~ — decided: Mode A agentless read-only first (M0/M1, no changes to Home Assistant; restricted users must not be able to reach HA directly — documented precondition). Mode B add-on/proxy comes with RBAC enforcement in M1+/M2. Site tokens stay `token_env` (env-var name only, read at sync) until a UI-managed encrypted-token store is deliberately designed.
4. Is Core single-fleet self-hosted only, or multi-tenant SaaS capable from day one?
5. How much HA custom-card compatibility is worth the sandbox/security work?
6. Push infrastructure: self-hosted UnifiedPush/ntfy vs APNs/FCM relay.
7. Name/domain/trademark final check.
8. Should fleet updates include HA Container/Core (no Supervisor), or document as manual?
9. Force read-only API tokens in home sites except for explicit fleet-op scopes?

## Risks / hard problems

- HA core permission gaps vary by release; classifier must be derived from live HA runtime where possible and fail closed; CI matrix per HA version.
- HA custom cards assume an internal `hass` object; ABI drift and hostile card JS.
- Mirroring creates duplicate entities and feedback loops; strict single-source + origin markers.
- Remote updates are high blast radius; backups, canary, approval, rollback health checks mandatory.
- Cameras/presence/biometrics are sensitive; default deny, explicit allowlists, audit.
- Network reality: many homes are behind CGNAT — outbound connector required (no inbound port).
- Mobile app store overhead; PWA on iOS has push/background limits.
- Naming/trademark/domain availability.
