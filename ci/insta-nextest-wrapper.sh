#!/usr/bin/env bash
# Wrapper passed via `INSTA_CARGO_NEXTEST_BIN` when `just test` invokes
# `cargo insta test --test-runner nextest` (`E5`, #4324): runs the real
# `cargo-nextest` binary and records its true raw exit status (0, 100 for test
# failures, or non-100 for compile/runner crashes) to
# `$GOODFETCH_NEXTEST_EXIT_FILE` before returning it to `cargo-insta`, so
# `cargo-insta`'s exit-1 collapse never hides nextest's real status or
# conflates snapshot rejections with nextest exit 100.
set -euo pipefail

rc=0
if [[ -n ${GOODFETCH_REAL_CARGO_NEXTEST:-} ]]; then
  "$GOODFETCH_REAL_CARGO_NEXTEST" nextest "$@" || rc=$?
else
  "${CARGO:-cargo}" nextest "$@" || rc=$?
fi
if [[ -n ${GOODFETCH_NEXTEST_EXIT_FILE:-} ]]; then
  printf '%s\n' "$rc" >"$GOODFETCH_NEXTEST_EXIT_FILE" || true
fi
exit "$rc"
