# Castellan — agent instructions

Read `PLAN.md` first. This is a source-available, **All Rights Reserved** project
(see `LICENSE`); never label it open source or add an OSI licence. External
patches only with a copyright-assignment CLA (not yet written).

## Hard rules

- **Never commit or expose secrets.** Site tokens entered in the UI are stored
  in the DB only encrypted, with the master key outside it; legacy sites
  reference an environment variable (`token_env`). Plaintext site tokens never go into
  the DB, logs, errors, API responses, fixtures or git.
- **State changes only through the restricted action path.** Sync and connector
  reads must remain GET + WebSocket registry reads; the one other WebSocket read is
  `recorder/statistics_during_period` for dashboard history of a single visible
  entity (owner decision). The only allowed state-changing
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

## Agent workflow

This applies to every change, without being asked. It overrides any personal rule that makes
delegating to a coder opt-in. If your task starts "You are the coder." or "You are the reviewer.",
do only that job: never delegate, push or merge.

| Role | Runs on |
|---|---|
| Lead: orchestration, architecture, design, merging | Claude Sonnet, latest version |
| Coder: all code and tests | Pi, `litellm/deepseek-cheap`, thinking `high` |
| Reviewer: every pull request | Codex, `gpt-6.3-astra`, reasoning `high` |

The lead plans and checks, but does not write the code. Docs and agent config it may edit itself.

### Steps

1. **Plan** on a `feat/`, `fix/` or `chore/` branch from current `origin/main`, never on `main`
   itself. Commit what the coder needs to see.
2. **Code:** `delegate_task` to provider `pi` with `isolation: "worktree"`. The brief starts "You are
   the coder." and gives goal, files, constraints (including the hard rules above), the checks below,
   and asks for a commit. Bring that commit onto the feature branch.
3. **Check** yourself: read the whole diff and run the checks.
4. **Open a PR** against `main`.
5. **Review:** `delegate_task` to provider `codex`. The brief starts "You are the reviewer." and
   gives the PR, its head SHA and the goal. It changes no files and ends with `APPROVE <sha>` or
   `CHANGES REQUESTED` with findings.
6. **Fix** findings through the coder (after two rounds, the lead fixes them itself). Every new
   commit, including an update from `main`, needs a new Codex review.
7. **Merge** without asking the owner, when Codex approved the current head SHA, CI passes on it,
   all review threads are resolved, the branch is up to date with `main` and the PR is mergeable. Squash and pin the head
   (`gh pr merge <n> --squash --match-head-commit <sha>`). Never use `--admin` to get past branch
   protection.

If Pi or Codex is unavailable, stop and say so. Do not swap in another model, and never merge
without the Codex approval. Outside T3 Code, use `pi -p --model litellm/deepseek-cheap --thinking
high` and `codex exec -m gpt-6.3-astra -c model_reasoning_effort=high` with the same briefs.

Merging is not releasing. A semantic version tag (`vX.Y.Z`) on a commit on `main` publishes a container
image: push one only when the owner asks.

### Checks

The dev checks above, plus `cargo audit` in `core-rs`. For changes under `core-rs/web/`, also run the
browser tests; for container changes, also build the image and smoke test it from the repo root:
`docker build -t castellan-core:dev . && scripts/container-smoke.sh castellan-core:dev`.
