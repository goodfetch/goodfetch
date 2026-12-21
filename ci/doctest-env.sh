#!/usr/bin/env bash
# Runs a Rust doctest command with `goodfetch-test-env` (local Proving ground +
# browser cache env vars) and `ci/doctest-run.sh` configured as the target
# runner, cleaning up the FIFO and background process on exit.
#
# Shared by `just docs-samples-changed` and `just test` (ADRs 0034, 0059, 0068).
set -euo pipefail

if [[ $# -eq 0 ]]; then
  echo "usage: ci/doctest-env.sh <command> [args...]" >&2
  exit 2
fi

doc_env_pid=""
doc_env_fifo=""
doc_env_out=""

cleanup_doc_env() {
  if [[ -n "$doc_env_pid" ]]; then
    exec 9>&- 2>/dev/null || true
    wait "$doc_env_pid" 2>/dev/null || true
    doc_env_pid=""
  fi
  rm -f "$doc_env_fifo" "$doc_env_out"
  doc_env_fifo=""
  doc_env_out=""
}
trap cleanup_doc_env EXIT

doc_cmd_env=()
if [[ -f "target/docs-samples/manifest.json" ]]; then
  doc_cmd_env+=("GOODFETCH_DOCS_SAMPLES_DIR=${PWD}/target/docs-samples")
fi

if [[ -z "${GOODFETCH_DOCS_ORIGIN:-}" && -f "${GOODFETCH_TEST_TOOLS:-}" ]]; then
  test_env_bin=$(jq -r '.test_env // empty' "$GOODFETCH_TEST_TOOLS")
  if [[ -n "$test_env_bin" && -x "$test_env_bin" ]]; then
    doc_env_fifo=$(mktemp -u "${TMPDIR:-/tmp}/goodfetch-doctest-env.XXXXXX")
    mkfifo "$doc_env_fifo"
    doc_env_out=$(mktemp "${TMPDIR:-/tmp}/goodfetch-doctest-out.XXXXXX")
    "$test_env_bin" --browser --proving-ground 0 < "$doc_env_fifo" > "$doc_env_out" &
    doc_env_pid=$!
    exec 9>"$doc_env_fifo"
    for _ in $(seq 1 300); do
      if [[ $(wc -l < "$doc_env_out") -ge 1 ]]; then
        break
      fi
      sleep 0.1
    done
    pg_addr=$(jq -r '.proving_ground.address // empty' "$doc_env_out" 2>/dev/null || true)
    if [[ -n "$pg_addr" ]]; then
      pg_port="${pg_addr##*:}"
      doc_cmd_env+=("GOODFETCH_DOCS_ORIGIN=http://search.test:${pg_port}")
    fi
    while IFS= read -r kv; do
      [[ -n "$kv" ]] && doc_cmd_env+=("$kv")
    done < <(jq -r '.env // {} | to_entries[] | select(.key | startswith("GOODFETCH_")) | "\(.key)=\(.value)"' "$doc_env_out" 2>/dev/null || true)
  fi
fi

host_triple=$(rustc -vV | awk '/^host:/ { print $2 }')
host_upper=$(printf '%s' "$host_triple" | LC_ALL=C tr 'a-z-' 'A-Z_')
runner_var="CARGO_TARGET_${host_upper}_RUNNER"
doc_cmd_env+=("${runner_var}=${PWD}/ci/doctest-run.sh")

env "${doc_cmd_env[@]}" "$@"
