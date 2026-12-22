# Castellan — agent instructions

Read `PLAN.md` first. This is a source-available, **All Rights Reserved** project
(see `LICENSE`); never label it open source or add an OSI licence. External
patches only with a copyright-assignment CLA (not yet written).

## Hard rules

- **Never commit secrets.** Tokens are referenced by environment-variable name
  (`token_env`), read from the process environment at sync time and never stored
  in the DB, logs, errors, fixtures or git.
- **Read-only until RBAC exists.** Connectors must not call HA services that
  change state. All HA calls in M0 are GET + WebSocket registry reads.
- **Verify by read-back.** A successful call/HTTP 200 is not proof: re-read the
  stored status/entity cache and report observed values.
- **Licence header:** new files inherit `LICENSE`; third-party code stays in
  clearly separated files with original headers/NOTICE (HA frontend = Apache-2.0).
- Test against both live instances (`10.0.0.11`, `10.0.0.12`) where reachable;
  never print tokens or full `/api/states` bodies.

## Dev checks

```bash
python3 -m venv .venv && . .venv/bin/activate
pip install -e '.[dev]'
pytest -q

cd core-rs
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```
