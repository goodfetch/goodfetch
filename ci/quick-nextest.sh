#!/usr/bin/env bash
# The `cargo nextest` that the Quick suite's `cargo insta test` runs, through
# INSTA_CARGO_NEXTEST_BIN: `cargo nextest` with the arguments cargo-insta
# gives, and with a filterset that keeps the tests of the workspace members
# GOODFETCH_QUICK_PACKAGES names, space-separated, when it names any. `just
# test quick` builds every member's in-process tests, so its build is the
# same whatever changed, and selects through this filterset, which
# cargo-insta has no option for: it hands its trailing arguments to the test
# binaries. With no member named, every test runs.
# It keeps to bash 3.2, which stock macOS runs.
set -euo pipefail

cargo=${CARGO:-cargo}
command=$1
shift
filter=
for name in ${GOODFETCH_QUICK_PACKAGES:-}; do
  filter="${filter:+$filter | }package(=$name)"
done
rc=0
if [[ -z $filter ]]; then
  if [[ -n ${GOODFETCH_REAL_CARGO_NEXTEST:-} ]]; then
    "$GOODFETCH_REAL_CARGO_NEXTEST" nextest "$command" "$@" || rc=$?
  else
    "$cargo" nextest "$command" "$@" || rc=$?
  fi
else
  if [[ -n ${GOODFETCH_REAL_CARGO_NEXTEST:-} ]]; then
    "$GOODFETCH_REAL_CARGO_NEXTEST" nextest "$command" -E "$filter" "$@" || rc=$?
  else
    "$cargo" nextest "$command" -E "$filter" "$@" || rc=$?
  fi
fi
if [[ -n ${GOODFETCH_NEXTEST_EXIT_FILE:-} ]]; then
  printf '%s\n' "$rc" >"$GOODFETCH_NEXTEST_EXIT_FILE" || true
fi
exit "$rc"
