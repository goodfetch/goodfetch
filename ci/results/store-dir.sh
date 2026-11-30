#!/usr/bin/env bash
# Prints the persistent local JUnit history store directory (`GOODFETCH_RESULTS_DIR`,
# defaulting to `<git-common-dir>/goodfetch-test-results` outside ephemeral
# worktree cleanups; ADR 0064; spec #4186, #4203).
set -euo pipefail

if [[ -n "${GOODFETCH_RESULTS_DIR:-}" ]]; then
  printf '%s\n' "$GOODFETCH_RESULTS_DIR"
  exit 0
fi
if common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null) && [[ -n $common ]]; then
  printf '%s/goodfetch-test-results\n' "$common"
else
  printf '%s/goodfetch-test-results\n' "${PWD}"
fi
