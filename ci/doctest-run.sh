#!/usr/bin/env bash
# Runs a compiled Rust doctest binary with every non-allowlisted GOODFETCH_*
# environment variable stripped so `GOODFETCH_DOCS_ORIGIN` (needed at rustdoc
# compile time for `env!("GOODFETCH_DOCS_ORIGIN")`) and harness variables such
# as `GOODFETCH_TEST_TOOLS` or `GOODFETCH_SCCACHE` never fail the engine's
# deployment-variable check at doctest runtime (ADRs 0034, 0059, 0068).
set -euo pipefail

while IFS='=' read -r name _; do
  case "$name" in
    GOODFETCH_BROWSERS_PATH \
    | GOODFETCH_CHANNEL \
    | GOODFETCH_COLLIE_ENGINE_PATH \
    | GOODFETCH_DAEMON_ADDRESS \
    | GOODFETCH_DAEMON_DRAIN_GRACE \
    | GOODFETCH_EKS_FARGATE_PROFILE \
    | GOODFETCH_FOXHOUND_ENGINE_PATH \
    | GOODFETCH_HOME \
    | GOODFETCH_OPS_ADDRESS \
    | GOODFETCH_TEST_SEED \
    | GOODFETCH_TOKEN \
    | GOODFETCH_URL)
      ;;
    GOODFETCH_*)
      unset "$name"
      ;;
  esac
done < <(env)

exec "$@"
