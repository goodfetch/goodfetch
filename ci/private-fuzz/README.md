# Private fuzzing repository workflows and private gates App (spec #130,
# issue 320; ADR 0067).
#
# Installed into the private `goodfetch/goodfetch-fuzz` repository once the
# owner provisions its runner instance (#2550). Every workflow pins its
# container image by SHA-256 digest and isolates the `build` job with zero
# permissions and zero secrets before fuzzing and crash reporting.
#
# Workflows:
#   - `workflows/fuzz-push.yml`    — short push fuzzing on `main`
#   - `workflows/fuzz-nightly.yml` — overnight fuzzing across all targets
#   - `workflows/fuzz-corpus.yml`  — weekly corpus minimization and coverage
#
# Crash reporting:
#   `xtask release fuzz-report` opens a private issue before publication or a
#   repository security advisory draft after publication, and joins an existing
#   issue/advisory when the crash signature is already tracked.
#
# Private gates App reader:
#   `xtask release private-gates` queries the App's read-only endpoint and
#   returns `pass` (exit 0) or `hold` (exit 1) without ever posting a status or
#   check on public commits.
