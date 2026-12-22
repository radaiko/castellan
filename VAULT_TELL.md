---
type: Tell
agent: smarthome
kind: fact
trust: internal
created: 2026-12-22T16:30:00Z
project: "Castellan — multi-home Home Assistant platform"
source: smarthome
---

# Castellan — project idea and plan

**One front door to many Home Assistants.**

Proposed source-available platform (review-only, All Rights Reserved — not open source) that federates multiple unmodified Home Assistant instances behind one identity/permission model, with permission-aware entity mirroring, custom dashboards/widgets and fleet management. Licence decided: **All Rights Reserved — review-only notice, public GitHub repo** (not open source; GitHub ToS still permits platform viewing/forking; no use/copy/modify/distribution without the Copyright Holder's written permission).

## Name
**Castellan** (working title) — keeper of an estate and its keys; fits multi-home admin + permissions. GitHub name search 2026-12-22: no smart-home/IoT conflict (top hit `openstack/castellan`, 33★ key-manager library). Rejected: Portico, Homeport, Lintel, Atrium (all have existing projects). Domain/trademark check still open. Alternates: Portico, Lintel, Penates (used by an openHAB project).

## Why (gap found in current HA 2026.12.2)
- No user-facing RBAC: built-in groups are admin/user/read-only, non-admin reaches all entities via API; camera proxy/stream/WebRTC/media sources ignore entity permissions (verified in core source; Reolink media source keys by config entry, not entity).
- Tessera compiles native HA permissions but cannot block cameras; ha-rbac proxies HTTP+WS but is alpha and misses config-entry-keyed Reolink media/thumbnail/HLS views; sibling camera entities (privacy mode, recording, siren) need device-level deny.
- Multiple homes: no entity mirroring, no unified dashboards, no central fleet ops; Nabu Casa/Link is one subscription per instance.

## Goals
1. Identity + groups + roles across fleets/homes: scope by site → floor → area → device → entity/label; view/control/edit/admin; allow + deny (deny wins); schedules; per-user global deny.
2. HA stays the local automation brain; homes work offline.
3. Mirroring: select entities/areas/labels from one HA to one or many HAs; default read-only, optional gated write-back; transforms; loop prevention; staleness policy.
4. Custom dashboards: JSON schema, responsive, kiosk; reuse HA widget model + Lovelace import via `hass` shim in sandboxed iframe; PWA + Tauri desktop + Capacitor mobile.
5. Fleet management: inventory, backups, staged HA Core/Supervisor/add-on updates with pre-backup + canary + auto-rollback, alerts, drift/entity-ID regression detection.
6. Non-goals: not a new automation/device layer, no NVR, not hard tenant isolation (separate HA+network remains the real boundary), no history migration in v1.

## Architecture
- **Core**: self-hosted API-first server (proposal: Python 3.13 + FastAPI + Postgres, SQLite option); identity (local passkeys/TOTP + OIDC/SAML/SCIM), policy engine, entity cache, sync queue, dashboards, fleet registry, audit log; REST + WS; optional MCP.
- **Connector** per HA: outbound-only WSS (mTLS, per-site token). Mode A agentless via HA WS/REST; Mode B HA custom integration/add-on for source-level request filtering, event push, Supervisor API (updates/backups) and offline buffering.
- **Enforcement**: restricted users only through filtered path; connector-side checks on states, service calls, camera/image proxy, camera WS/WebRTC, media sources incl. integration-keyed (Reolink), render_template, logbook/history, Assist, mobile webhooks; fail closed on unknown routes; contract tests per HA version.
- **Mirroring**: mirror = source + selectors + transform + direction + staleness. Target exposure via `castellan_connector` custom integration creating real entities (preferred) or MQTT discovery; origin marker and single authoritative source prevent loops; unavailable on disconnect (default).
- **Dashboards**: widgets tile/light/climate/cover/camera/chart/gauge/map/markdown/list/media/button; HA Lovelace import; custom cards best-effort sandboxed; server-side filtered data for restricted users.
- **Fleet**: inventory per site (HA core/Supervisor/OS, add-ons, HACS, integrations, backups, health, cert expiry); actions approval-gated and audited; Supervisor ops only on HAOS/Supervised, Container/Core gets inventory + manual path.

## Milestones
- M0: repo, connector protocol, 2 HAs read-only, inventory, local auth, users/groups, home list.
- M1: policy engine + scoped grants + connector-side filtering incl. negative camera/media/template tests; PWA shell; audit.
- M2: read-only mirroring (custom integration + MQTT compat), transforms, staleness, loop guard.
- M3: dashboards/widgets, Lovelace import, kiosk, camera widget, card sandbox.
- M4: fleet updates/backups/alerts with canary+rollback, OIDC, desktop+mobile shells, write-back mirrors.
- M5: hardening, add-on packaging, security review, 1.0.

## Open decisions
Backend language (Python/FastAPI vs Go); connector-first strategy; single-fleet self-hosted vs multi-tenant SaaS; HA custom-card sandbox depth; push relay; name/domain/trademark; Container/Core fleet-update scope. (Licence decided: review-only All Rights Reserved, not open source.)

## Risks
HA permission surface changes monthly → derived catalog + CI matrix + fail-closed; HA custom-card ABI drift; mirror duplicate/loop risk; remote update blast radius → backup + canary + rollback health check; camera/presence privacy; CGNAT → outbound-only connector; PWA iOS limits; mobile app-store overhead.

Full plan file: `~/hermes/smarthome/castellan/PLAN.md` (hermes-ops).
