# Castellan — agent instructions

Read `PLAN.md` first. This is a source-available, **All Rights Reserved** project
(see `LICENSE`); never label it open source or add an OSI licence. External
patches only with a copyright-assignment CLA (not yet written).

## Hard rules

- **Never commit secrets.** Tokens are referenced by environment-variable name
  (`token_env`), read from the process environment at sync time and never stored
  in the DB, logs, errors, fixtures or git.
- **State changes only through the restricted action path.** Sync and connector
  reads must remain GET + WebSocket registry reads. The only allowed state-changing
  HA call is the allowlisted dashboard action endpoint (`switch`/`light`/`fan`/
  `input_boolean`, `toggle`/`turn_on`/`turn_off`; `light` brightness 1–100 %;
  `climate` single target temperature within 5–30 °C / 41–86 °F and the
  device's own range), which requires a present device
  and live re-authorization of the exact session/user, admin status, and effective
  bucket `interacter` role (direct user grant or via group membership, highest
  role wins) before the call; it then reads state back.
- **Verify by read-back.** A successful call/HTTP 200 is not proof: re-read the
  stored status/entity cache and report observed values.
- **Licence header:** new files inherit `LICENSE`; third-party code stays in
  clearly separated files with original headers/NOTICE (HA frontend = Apache-2.0).
- Test against both live instances (`10.0.0.11`, `10.0.0.12`) where reachable;
  never print tokens or full `/api/states` bodies.

## Dev checks

```bash
cd core-rs
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

The optional real-browser tests under `core-rs/web/test_*_browser.py` are
Python/Playwright scripts (not part of CI): after `cargo build` in `core-rs`,
run them with `python3 -m venv .venv && . .venv/bin/activate && pip install
pytest playwright && playwright install chromium && pytest -q
core-rs/web/`.
