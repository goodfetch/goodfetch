# Private fuzzing repository workflows and private gates App (spec #130,
# issue 320; ADR 0067).
#
# Installed into the private `goodfetch/goodfetch-fuzzing` repository once the
# owner provisions its runner instance (#2550). Every workflow pins its
# container image by SHA-256 digest, runs the untrusted `build-and-fuzz` or
# `build-and-minimize` job with zero permissions, zero secrets, and
# `--network=none` (ADR 0043), and delegates crash reporting or corpus storage
# to a separate second job that never executes fuzz binaries.
#
# Workflows:
#   - `workflows/fuzz-push.yml`    — 600s `code-change` push fuzzing on `main`
#   - `workflows/fuzz-nightly.yml` — 3600s `batch` nightly fuzzing across all targets
#   - `workflows/fuzz-corpus.yml`  — weekly corpus minimization and coverage storage
#
# Runner script:
#   `ci/private-fuzz/run.sh` drives `fetch`, `run --mode code-change|batch`,
#   and `minimize` using the nightly toolchain pinned in `ci/sanitizer-toolchain.toml`.
#
# Crash reporting:
#   `xtask release fuzz-report` (using `GITHUB_TOKEN` from the environment)
#   opens a private issue in `goodfetch/goodfetch-fuzzing` before publication
#   or a repository security advisory draft on `goodfetch/goodfetch` after
#   publication, and joins an existing issue (comment) or advisory draft
#   (`PATCH`) when the crash signature is already tracked.
#
# Private gates App reader:
#   `xtask release private-gates` (using `GOODFETCH_PRIVATE_GATES_TOKEN` from
#   the environment) reads private workflow runs, open fuzz crash issues, and
#   open draft advisories strictly read-only (`GET` only). On hold it logs only
#   `HOLD: private gates hold commit <sha>` without leaking crash details or
#   posting any status or check on public commits.
