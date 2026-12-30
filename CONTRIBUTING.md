# Contributing to Castellan

Castellan is a **source-available, All Rights Reserved** project (see
[LICENSE](LICENSE)). Nothing in this file grants a licence to use, copy, modify
or redistribute the project; it describes how accepted changes enter the
repository and the copyright terms for outside contributions.

External contributors must obtain the copyright holder's written permission before preparing or submitting a patch. An executed copyright-assignment agreement is also required before any external patch can be accepted; its terms require legal review and are not yet provided. The workflow below does not grant permission.

## Workflow

1. Branch from `main` (`feat/...`, `fix/...`, `chore/...`).
2. Keep commits focused; run the checks before pushing:
   - `cd core-rs && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
   - `cargo audit` (install with `cargo install cargo-audit --locked` if needed)
   - for container changes: `scripts/container-smoke.sh castellan-core:dev`
3. Open a pull request. CI must be green and the change must pass review.
4. `main` is squash-merged only: one PR becomes one commit, so `main` history
   stays linear and readable. Feature branches are deleted after merge.
5. Never commit secrets. Site tokens entered in the UI are stored only
   encrypted (`token_env` references are legacy support); credentials, generated
   passwords and `.env`/secret files never belong in git, logs, errors or
   fixtures.

## Outside contributions

Contact the copyright holder before preparing a contribution. External patches
will only be considered after prior written permission and an appropriate
copyright-assignment agreement signed by the rights holder. Employer-owned
contributions require authorisation from the employer. The agreement has not yet
been drafted or legally reviewed; submitting a pull request alone does not
constitute acceptance of an agreement or grant any project licence.

## Third-party code

Third-party code (for example Home Assistant frontend components under
Apache-2.0) stays in clearly separated files or directories, keeps its original
headers, and is listed in [NOTICE](NOTICE).
