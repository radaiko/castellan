# Contributing to Castellan

Castellan is a **source-available, All Rights Reserved** project (see
[LICENSE](LICENSE)). Nothing in this file grants a licence to use, copy, modify
or redistribute the project; it describes how accepted changes enter the
repository and the copyright terms for outside contributions.

## Workflow

1. Branch from `main` (`feat/...`, `fix/...`, `chore/...`).
2. Keep commits focused; run the checks before pushing:
   - `cd core-rs && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
   - `cargo audit` (install with `cargo install cargo-audit --locked` if needed)
   - for container changes: `scripts/container-smoke.sh castellan-core:dev`
3. Open a pull request. CI must be green and the change must pass review.
4. `main` is squash-merged only: one PR becomes one commit, so `main` history
   stays linear and readable. Feature branches are deleted after merge.
5. Never commit secrets. Site tokens are referenced by environment-variable
   name (`token_env`); credentials, generated passwords and `.env`/secret files
   never belong in git, logs, errors or fixtures.

## Outside contributions (CLA)

External patches are accepted **only** from contributors who agree to the
Castellan Contributor Licence Agreement (CLA) below. Open an issue or contact
the copyright holder before sending a patch; do not open PRs with code you are
not willing to assign.

### Contributor Licence Agreement (individual)

By submitting a contribution (patch, pull request, or any other copyrighted
work) to this repository, you agree that:

1. You are the sole author of the contribution, or you have the right to
   assign it, and it does not knowingly infringe third-party rights.
2. You **assign to Aiko Radlingmayr** all right, title and interest worldwide
   in and to the contribution, including all copyright and moral rights (to
   the extent permitted by law), effective on submission.
3. The contribution is provided "as is", without warranty of any kind.
4. You will identify any third-party material included in the contribution
   together with its licence; third-party code must stay in clearly separated
   files with its original headers.
5. The copyright holder may relicense or use the contribution under any
   terms, including the project's All Rights Reserved licence.

If you contribute on behalf of an employer or other entity, you confirm you
are authorised to make this assignment.

## Third-party code

Third-party code (for example Home Assistant frontend components under
Apache-2.0) stays in clearly separated files or directories, keeps its original
headers, and is listed in [NOTICE](NOTICE).
