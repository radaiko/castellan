---
status: draft
updated: 2026-12-30
summary: Castellan requirements and roadmap — safe, limited control of a shared home
---

# Castellan

**One front door to many Home Assistants.**

This document says what Castellan must do. It replaces the plan of 2026-12-22
(still in git history). "Owner decision" marks what the owner has settled;
everything else is a proposal until confirmed.

## Purpose (owner decision)

Several households share one home. Not everyone may see everything or control
everything. Castellan gives each person safe, limited access to the home's
devices.

The reason for doing this at all: **indoor cameras must be hidden from children
and guests** (owner decision).

The home may run more than one Home Assistant instance. Users see one
Castellan, not separate instances.

## Users

- **Administrator** (the owner, and only the owner for now — owner decision):
  connects instances, assigns devices, manages users, designs dashboards.
- **Parent / adult**: sees and controls what their family and the shared areas
  allow.
- **Child**: never indoor cameras (owner decision). Proposed: otherwise what
  the family's buckets allow.
- **Guest**: limited access, never indoor cameras (owner decision); the rest is
  to be defined.

A user who exists only in Castellan has no Home Assistant permission (owner
decision).

## The main job (owner decision)

Give family members and guests safe, limited control. Where this conflicts with
another feature, this wins. The main problem today is UI/UX.

## Requirements for version 1

| # | Requirement | Done when | Today |
|---|---|---|---|
| R1 | **Generated home screen** (owner decision) | A user with permissions and no hand-made dashboard can find and use every permitted device after signing in, grouped by area, on a phone. Devices from both instances appear together and same names can be told apart. | Missing |
| R2 | **Designed dashboards** (owner decision) | The administrator can offer dashboards in addition to R1. A user never sees values or controls of a device they may not see. | Exists as hand-written HTML; static text is not filtered |
| R3 | **Fast assignment** | All devices of an area, or a selection, can be assigned to a bucket in one action. New, unassigned devices are easy to find. | One device at a time |
| R4 | **Access preview** | The administrator can see, for any user, what that user sees and may control. | Missing |
| R5 | **Audit log** | Every control action and permission change records who, what, when and the result; the administrator can read it. | Missing |
| R6 | **Current state** | A change made at a wall switch shows on an open screen within 2 seconds. | Polled |
| R7 | **Plain UI** | No URLs, token variable names or raw timestamps on everyday screens. A family member needs no instructions to switch a light. | Not met |
| R8 | **Blinds** (owner decision) | A permitted user can open, close, stop and position window coverings. Proposed: garage doors, gates and doors stay without control. | Missing |
| R9 | **Phone and wall tablet** (owner decision) | R1 works on a phone and on a permanently mounted tablet, which stays signed in and shows only what its place allows. | Phone layout only partly; no tablet mode |
| R10 | **Cameras** | The administrator selects which accounts see camera pictures, shown as regularly refreshed stills (owner decision; proposed: selected per camera). For any other account except the administrator managing the list, no page, shared dashboard, API or tool returns a picture, stream or name. Tests show this for a child and a guest, including after a sync, rediscovery, account selection and revocation. | Server side built (selection, still pictures, hidden names); no UI, and fixed dashboard text is not filtered |
| R11 | **Energy overview** (owner decision) | Solar, power usage and similar values are on the home screen for every account. Proposed: the administrator chooses which values these are; every signed-in account, including the wall tablet, sees them without a bucket role, including grid and battery, view only. | Sensor values readable through API, MCP and hand-written dashboards; no overview |
| R12 | **Own section names** (owner decision) | The home screen groups devices under names the administrator chooses during setup, such as family names. No fixed names like "our flat". | Bucket names exist; no home screen |
| R13 | **Apartments** (owner decision) | The building's apartments can be shown one at a time or all together, limited to what the account may see. | No home screen |
| R14 | **Gas and water** (owner decision) | Gas and water values can be put on a dashboard with the dashboard generator. | Only by writing dashboard HTML |
| R15 | **Flow diagrams** (owner decision) | Live diagrams show where energy and heat are flowing. Proposed: the administrator defines the boxes and connections and attaches a sensor to each, so the same tool covers water and gas. Missing data is shown as unknown, never estimated: heat per apartment is not measured, the hot water source (gas boiler or heating rod) is known, and only some thermostats report (owner information). The heat diagram itself shows all data of every thermostat that reports (owner decision), limited to what the account may see. | Missing |

Every permission rule is enforced by the server, fails closed and has a test
that shows the denied case. The audit log (R5) is append-only and also records
denied attempts with the reason.

## Permission model

Keep buckets: every device is in exactly one bucket (`Unassigned` until moved),
and a user or group is `viewer` or `interacter` of a bucket. The highest role
wins. For non-admins, no role means no access, except to the energy values of R11 and cameras, which have their own rules. Administrators see and control
without bucket roles. Roles are not inherited from parent buckets. A group per household plus buckets for private and shared areas covers the
purpose above.

A wall tablet signs in with its own login and its own bucket roles (owner
decision), so no person's rights are left open on a wall.

Cameras are the exception to buckets: see below.

Not planned for version 1: deny rules, schedules, custom roles, per-entity
grants. Add one only when a real case cannot be expressed with buckets.

## Security precondition

Castellan's limits hold only if restricted users cannot reach Home Assistant
directly. Proposed: they have no Home Assistant account, any login that needs no
password (for example trusted networks) is off for their devices, and where
possible the network blocks their devices from Home Assistant. These limits
protect privacy within a household setting; they are not hard isolation between
tenants, which needs separate Home Assistant instances and networks. Home Assistant remains the execution engine and keeps working without
Castellan.

## Cameras

Castellan fetches pictures from Home Assistant and passes them on only after the
same server-side permission check as any other read, on every request. The
browser never gets the Home Assistant address or token. Castellan stores no
pictures and records nothing. This relay serves camera pictures only; it is not
the general Home Assistant proxy listed below.

The administrator selects the accounts that see cameras (owner decision).
Proposed rules so a camera is never shown by accident:

- Selection is per camera.
- Each camera is indoor unless the administrator marks it outdoor. An account
  marked as child or guest can never see an indoor camera, even if selected
  (owner decision).
- Everything else on a camera's device (names, sensors, switches) is hidden from
  accounts that are not selected for one of its cameras.

- Bucket roles and groups never give access to a camera.
- A new camera has no accounts selected. A camera that returns or is found
  again keeps none until the administrator selects them again.
- The administrator sees camera names to manage the lists, but sees a picture
  only when selected. The access preview (R4) lists which cameras an account
  may see and never shows pictures.
- R10 is not complete while dashboard HTML, including its fixed text and binding
  IDs, can show a camera's name to someone without access, even though the rest
  of R2 comes later.

## Not in version 1

Mirroring between instances, fleet management (updates, backups, health),
Lovelace import, custom cards, native desktop or mobile apps, a Home Assistant
add-on or proxy, OIDC, multi-tenant hosting, control of locks and scenes (owner
decision: later), administration by each household. These are postponed, not
promised.

## Roadmap

1. UI design for the family member and the administrator screens (R1, R3, R4,
   R7), agreed with the owner before it is built.
2. One server-side permission check used by every read and action. Split the web
   UI into modules as the new screens are built.
3. R10, then R1, R6, R8, R9, R11, R12 and R13. R14 and R15 come with R2. The energy and heat diagrams are rough drafts (owner decision): rework them from the real installation before building, including the much richer data of the Victron system for power.
4. R3 and R4.
5. R5 and R2.
6. Deploy for daily use by one family, then the others.

Castellan is in development and only the owner uses it, for verification (owner
decision). Data and interfaces may still change without migration paths where
that makes the result simpler.

## Constraints

- Rust (axum + sqlx, SQLite) in `core-rs/`; agentless read-only sync.
- Site tokens entered in the UI are stored encrypted in the database, with the
  key outside it (owner decision); `token_env` references are legacy support.
- State changes only through the allowlisted action path (`AGENTS.md`).
- Source-available, All Rights Reserved (`LICENSE`); not open source.

## Open questions

1. What may a guest do, and for how long?
2. Is access from outside the home needed?
3. How far should the dashboard generator go beyond flow diagrams and
   hand-written HTML?
