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

The home may run more than one Home Assistant instance. Users see one
Castellan, not separate instances.

## Users

- **Administrator** (the owner): connects instances, assigns devices, manages
  users, designs dashboards.
- **Family member**: sees and controls what their family and the shared areas
  allow.
- **Guest**: limited access, to be defined.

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

Every permission rule is enforced by the server, fails closed and has a test
that shows the denied case. The audit log (R5) is append-only and also records
denied attempts with the reason.

## Permission model

Keep buckets: every device is in exactly one bucket (`Unassigned` until moved),
and a user or group is `viewer` or `interacter` of a bucket. The highest role
wins. For non-admins, no role means no access. Administrators see and control
without bucket roles. Roles are not inherited from parent buckets. A group per household plus buckets for private and shared areas covers the
purpose above.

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

## Not in version 1

Mirroring between instances, fleet management (updates, backups, health),
Lovelace import, custom cards, native desktop or mobile apps, a Home Assistant
add-on or proxy, OIDC, multi-tenant hosting. These are postponed, not promised.

## Roadmap

1. UI design for the family member and the administrator screens (R1, R3, R4,
   R7), agreed with the owner before it is built.
2. One server-side permission check used by every read and action. Split the web
   UI into modules as the new screens are built.
3. R1 and R6.
4. R3 and R4.
5. R5 and R2.
6. Deploy for daily use by one family, then the others.

Castellan is in development and only the owner uses it, for verification (owner
decision). Data and interfaces may still change without migration paths where
that makes the result simpler.

## Constraints

- Rust (axum + sqlx, SQLite) in `core-rs/`; agentless read-only sync.
- Site tokens entered in the UI are stored encrypted in the database, with the
  key outside it; `token_env` references are legacy support. `AGENTS.md` still
  says tokens are never stored in the database; see open question 7.
- State changes only through the allowlisted action path (`AGENTS.md`).
- Source-available, All Rights Reserved (`LICENSE`); not open source.

## Open questions

1. Does only the owner administer, or does each family manage its own devices and
   guests?
2. Which devices must family members control beyond switches, lights, fans,
   input booleans and thermostats (for example blinds, locks, garage, scenes)?
   Each one extends the action allowlist.
3. Do cameras belong in version 1?
4. What may a guest do, and for how long?
5. Phones only, or also shared wall tablets?
6. Is access from outside the home needed?
7. Confirm encrypted token storage as the rule, so `AGENTS.md` can be updated.
