#!/usr/bin/env bash
# Release-candidate benchmark and nightly Performance series runner (spec #130,
# issue 147; ADRs 0025, 0064, 0071, 0076 and 0094).
#
# Runs `bench`'s release-gate comparison against the candidate and previous
# release per Product (`collie` and `foxhound`), labels runs on the owner's
# machine as `local-controlled` (never `reference` while there is no revenue,
# ADR 0076), writes summaries to `bench/results/<version>/` with raw-data
# SHA-256 digests, lists behind-competitor rows (gap, measured cause, next cut)
# for owner acceptance without holding up the release (#2252 Q4), and exits:
#   0  - pass (competitor gaps alone never fail)
#   75 - inconclusive (missing campaign input or host-gate refusal)
#   *  - fail (correctness failure or regression beyond delta)
set -euo pipefail

script_dir=$(cd "$(dirname "$0")" && pwd)
repo_root=$(cd "$script_dir/../.." && pwd)

CANDIDATE_VERSION="${CANDIDATE_VERSION:-${GITHUB_REF_NAME:-local}}"
BENCH_MODE="${BENCH_MODE:-release}"
HOST_CLASS="${HOST_CLASS:-local-controlled}"
HOST_LABEL="${HOST_LABEL:-$(hostname -s 2>/dev/null || echo unknown-host)}"
BENCH_GATE_INPUT="${BENCH_GATE_INPUT:-}"
RESULTS_ROOT="${RESULTS_ROOT:-bench/results}"
RAW_DIR="${RAW_DIR:-}"
BENCH_CLI_BIN="${BENCH_CLI_BIN:-}"

# Portable SHA-256 helper supporting GNU Linux (`sha256sum`) and macOS BSD (`shasum -a 256`).
file_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

# ADR 0076: runs on the owner's machine are labelled `local-controlled` and
# never published as `reference` class without explicit reference-host approval.
if [[ "$HOST_CLASS" == "reference" && "${GOODFETCH_REFERENCE_HOST_APPROVED:-0}" != "1" ]]; then
  echo "error: host class 'reference' is declined while there is no revenue (ADR 0076); use HOST_CLASS=local-controlled" >&2
  exit 1
fi

out_dir="${RESULTS_ROOT}/${CANDIDATE_VERSION}"
mkdir -p "$out_dir"

if [[ -z "$BENCH_GATE_INPUT" && -f "${out_dir}/gate-input.json" ]]; then
  BENCH_GATE_INPUT="${out_dir}/gate-input.json"
fi

if [[ -z "$BENCH_GATE_INPUT" || ! -f "$BENCH_GATE_INPUT" ]]; then
  cat >"${out_dir}/summary.md" <<EOF
# Benchmark release gate: ${CANDIDATE_VERSION}

- **Host class:** \`${HOST_CLASS}\` (\`${HOST_LABEL}\`)
- **Mode:** \`${BENCH_MODE}\`
- **Status:** inconclusive (no campaign input provided; owner's benchmark run has not produced \`BENCH_GATE_INPUT\` yet)
EOF
  echo "rc-benchmark: BENCH_GATE_INPUT unset or missing; marking inconclusive (exit 75)" >&2
  exit 75
fi

if [[ -n "$BENCH_CLI_BIN" ]]; then
  bench_bin="$BENCH_CLI_BIN"
elif [[ -x "${repo_root}/target/release/goodfetch-bench" ]]; then
  bench_bin="${repo_root}/target/release/goodfetch-bench"
else
  echo "rc-benchmark: release binary not found at ${repo_root}/target/release/goodfetch-bench (debug binary fallback is forbidden; build with 'cargo build --release -p goodfetch-bench' or set BENCH_CLI_BIN)" >&2
  exit 1
fi

fail_closed() {
  if [[ "$gate_status" -ne 0 ]]; then
    exit "$gate_status"
  fi
  exit 1
}

gate_json="${out_dir}/gate-output.json"
rm -f "$gate_json"
set +e
"$bench_bin" release-gate "$BENCH_GATE_INPUT" --mode "$BENCH_MODE" >"$gate_json"
gate_status=$?
set -e

if [[ ! -f "$gate_json" || ! -s "$gate_json" ]]; then
  echo "rc-benchmark: release-gate produced no output (exit ${gate_status})" >&2
  fail_closed
fi

if ! jq -s -e 'length == 1 and (.[0] | type == "object") and (.[0].decision | type == "string") and (.[0].decision == "pass" or .[0].decision == "insufficient_data" or .[0].decision == "failed" or .[0].decision == "block")' "$gate_json" >/dev/null 2>&1; then
  echo "rc-benchmark: release-gate produced invalid JSON or missing/unknown decision (exit ${gate_status})" >&2
  fail_closed
fi

recorded_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)

# Write normalized summary.json naming the version, host class, and host label.
jq \
  --arg version "$CANDIDATE_VERSION" \
  --arg host_class "$HOST_CLASS" \
  --arg host_label "$HOST_LABEL" \
  --arg mode "$BENCH_MODE" \
  --arg recorded_at "$recorded_at" \
  '{
    version: $version,
    host_class: $host_class,
    host_label: $host_label,
    mode: $mode,
    recorded_at: $recorded_at,
    gate: .
  }' "$gate_json" >"${out_dir}/summary.json"

# Compute SHA-256 digests of raw trial files (if present) for release assets.
if [[ -n "$RAW_DIR" && -d "$RAW_DIR" ]]; then
  {
    echo '{"files":['
    first=1
    while IFS= read -r file; do
      [[ -n "$file" ]] || continue
      rel="${file#"${RAW_DIR}"/}"
      sha=$(file_sha256 "$file")
      if [[ $first -eq 0 ]]; then
        echo ","
      fi
      first=0
      jq -cn --arg path "$rel" --arg sha256 "$sha" '{path: $path, sha256: $sha256}'
    done < <(find "$RAW_DIR" -type f | LC_ALL=C sort)
    echo ']}'
  } | jq '.' >"${out_dir}/raw-digests.json"
else
  printf '{"files":[]}\n' >"${out_dir}/raw-digests.json"
fi

# Render summary.md using `goodfetch-bench`'s exact `ReleaseGateDecision`
# schema (`decision`, `blocking_reasons`, `behind_competitors`).
decision=$(jq -r '.decision // "unknown"' "$gate_json")
{
  echo "# Benchmark release gate: ${CANDIDATE_VERSION}"
  echo ""
  echo "- **Decision:** \`${decision}\`"
  echo "- **Host class:** \`${HOST_CLASS}\` (\`${HOST_LABEL}\`, never \`reference\` under ADR 0076)"
  echo "- **Mode:** \`${BENCH_MODE}\`"
  echo "- **Recorded at:** \`${recorded_at}\`"
  echo ""
  echo "## Blocking reasons"
  echo ""
  reasons_count=$(jq -r '(.blocking_reasons // []) | length' "$gate_json")
  if [[ "$reasons_count" == "0" ]]; then
    echo "None."
  else
    jq -r '(.blocking_reasons // [])[] | "- [\(.product) / \(.family_or_capability)] \(.kind): \(.message)"' "$gate_json"
  fi
  echo ""
  echo "## Rows behind a competitor (owner acceptance before minor promotion; never blocks release)"
  echo ""
  behind_count=$(jq -r '(.behind_competitors // []) | length' "$gate_json")
  if [[ "$behind_count" == "0" ]]; then
    echo "None."
  else
    echo "| Product | Family | Competitor | Metric | Gap | Measured cause | Next cut |"
    echo "|---|---|---|---|---|---|---|"
    jq -r '(.behind_competitors // [])[] | "| \(.product) | \(.family) | \(.competitor) | \(.metric) | \(.gap) | \(.measured_cause) | \(.next_cut) |"' "$gate_json"
  fi
} >"${out_dir}/summary.md"

if [[ "$gate_status" -eq 0 && "$decision" != "pass" ]]; then
  echo "rc-benchmark: release-gate exited 0 with non-pass decision '${decision}'; failing closed" >&2
  if [[ "$decision" == "insufficient_data" ]]; then
    exit 75
  fi
  exit 1
fi

exit "$gate_status"
