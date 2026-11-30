#!/usr/bin/env bash
# `just t3-run [--mode quiet-window|disjoint-cores] [--dry-run]`:
# Event-driven, zero-cron `T3` full-workspace safety net on CCX53
# (ADR 0135, spec #4188 / #4213-#4217, D1/D3).
#
# Runs with `fail-fast = false` (GOODFETCH_GATE_FAIL_FAST=0) for a complete
# X-ray across every phase, enforces >= 65 GB free disk and exclusive
# `quiet share` lock coordination (`ci/gate-host.sh`), and resets the
# `N/10 merges since last green T3` debt counter to `0/10` on a green run.
#
# Modes:
#   --mode quiet-window (default): full unselected workspace suite including
#     nextest `[profile.t3]`, TS/Python suites, all 67 Journeys, Playwright
#     visuals/docs, Docker Sinks, full conformance, `counts --deep`,
#     `xtask perf`, isolated `Daemon soak`, 32-target fuzzing, Swarm DST &
#     rotating proptest, heavy stress, constrained/shuffled pass, and local
#     JUnit flake scan.
#   --mode disjoint-cores: reserves 16 dedicated cores / 64 GiB RAM via Linux
#     `cgroup v2` (`systemd-run --user --scope`) for functional suites and
#     fuzzing (excluding metrology workloads `counts --deep`, `xtask perf`,
#     and isolated `Daemon soak`, which require `--mode quiet-window`).
#
# Keeps to bash 3.2, which stock macOS runs.
set -euo pipefail

mode="quiet-window"
dry_run=false
records=""
target_dir="target"

usage="usage: ci/t3-run.sh [--mode quiet-window|disjoint-cores] [--dry-run] [--records <dir>] [--target-dir <dir>]"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode)
      mode=${2:?$usage}
      shift 2
      ;;
    --mode=*)
      mode=${1#--mode=}
      shift
      ;;
    --dry-run)
      dry_run=true
      shift
      ;;
    --records)
      records=${2:?$usage}
      shift 2
      ;;
    --target-dir)
      target_dir=${2:?$usage}
      shift 2
      ;;
    -h | --help)
      echo "$usage"
      exit 0
      ;;
    *)
      echo "error: unknown option: $1 ($usage)" >&2
      exit 2
      ;;
  esac
done

case "$mode" in
  quiet-window | disjoint-cores) ;;
  *)
    echo "error: --mode must be \`quiet-window\` or \`disjoint-cores\`, not \`$mode\`" >&2
    exit 2
    ;;
esac

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
cd "$root"

# shellcheck source=ci/gate-host.sh
source "$here/gate-host.sh"

# T3 always runs with fail-fast = false for a complete X-ray.
export GOODFETCH_GATE_FAIL_FAST=0
export GOODFETCH_T3_MODE="$mode"

if [[ -z $records ]]; then
  records=$("$here/gate-records.sh")
fi
common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null || printf '%s\n' "$root/$target_dir")

# 1. Fail closed on < 65 GB free disk (GOODFETCH_GATE_MIN_FREE_GB).
gate_check_free_disk "$target_dir" "The T3 target/"

# 2. Fail closed if another benchmark or gate holds the shared `quiet share` lock.
gate_acquire_quiet_share_lock "t3-run:$mode" "$common"
trap 'gate_release_quiet_share_lock' EXIT

# 3. Configure mode-specific resource budget and enter cgroup v2 when requested.
if [[ $mode == disjoint-cores ]]; then
  export GOODFETCH_GATE_CORES=${GOODFETCH_T3_CORES:-16}
  export GOODFETCH_GATE_MEMORY_HIGH_GB=${GOODFETCH_T3_MEMORY_HIGH_GB:-64}
  gate_compute_budget
  if ! $dry_run; then
    reexec_args=(--mode "$mode" --records "$records" --target-dir "$target_dir")
    gate_maybe_enter_cgroup "$0" "${reexec_args[@]}"
  fi
else
  gate_detect_host_capacity
  export GOODFETCH_GATE_CORES=${GOODFETCH_T3_CORES:-$gate_total_cpus}
  export GOODFETCH_GATE_MEMORY_HIGH_GB=${GOODFETCH_T3_MEMORY_HIGH_GB:-$gate_total_mem_gb}
  gate_compute_budget
fi

commit=$(git rev-parse --verify HEAD)
last_green=$("$here/t3-debt.sh" last-green --records "$records" || true)

# Build ordered phase list for the selected mode.
phases=(
  "nextest-t3"
  "ts-python"
  "journeys"
  "visual-docs"
  "docker-sinks"
  "conformance"
)
if [[ $mode == quiet-window ]]; then
  phases+=(
    "counts-deep"
    "perf"
    "daemon-soak"
  )
fi
phases+=(
  "fuzz-32"
  "swarm-dst-proptest"
  "heavy-stress"
  "constrained-shuffled"
  "junit-scan"
)

echo "T3 safety net ($mode) at $commit (fail-fast=false, cores=$gate_cores, memory_high=${gate_memory_high_gb}G)"
echo "Phases: ${phases[*]}"
if [[ -n $last_green ]]; then
  echo "Last green T3: $last_green"
else
  echo "Last green T3: none recorded"
fi

if $dry_run; then
  echo "T3 dry-run preflight passed."
  exit 0
fi

just_bin=${JUST:-just}
results_dir=${GOODFETCH_RESULTS_DIR:-$common/goodfetch-test-results}
export GOODFETCH_RESULTS_DIR="$results_dir"
mkdir -p "$results_dir"

# Build test executables once for the integration phases (`nextest-t3`,
# `docker-sinks`, `daemon-soak`), matching `just test pre-merge`.
"$just_bin" _test-tools
export GOODFETCH_TEST_TOOLS="$root/target/test-tools.json"
export GOODFETCH_TEST_SUITE=pre-merge

failed_phases=()
verdict=0

run_ts_python() {
  "$just_bin" test pre-merge --shuffled-all --non-rust-only
}

run_visual_docs() {
  local s=0
  "$just_bin" visual || s=$?
  "$just_bin" lint-documents || s=$?
  return "$s"
}

run_docker_sinks() {
  cargo nextest run --locked -P container --workspace
}

run_daemon_soak() {
  cargo nextest run --locked -P t3 -p goodfetch-foxhound --test it -E 'test(/^soak::/)'
}

run_fuzz_32() {
  GOODFETCH_FUZZ_IN_T3=1 \
    GOODFETCH_FUZZ_LOG="${GOODFETCH_FUZZ_LOG:-$common/goodfetch-fuzz-corpora}" \
    GOODFETCH_FUZZ_CORES="${GOODFETCH_FUZZ_CORES:-$gate_cores}" \
    "$here/fuzz-nightly.sh" "$commit"
}

run_swarm_dst_proptest() {
  local s=0 raw_hex rotating_seed
  raw_hex=$(od -An -tx1 -N7 /dev/urandom 2>/dev/null | tr -d '[:space:]' || printf '%x' "$(date +%s)")
  rotating_seed=$((0x${raw_hex} & 0x1fffffffffffff))
  ((rotating_seed > 0)) || rotating_seed=1
  echo "T3 Swarm DST + extended proptest rotating_seed=$rotating_seed PROPTEST_CASES=${PROPTEST_CASES:-256}"
  GOODFETCH_SWARM_T3=1 GOODFETCH_SWARM_BASE_SEED="$rotating_seed" "$just_bin" simulation || s=$?
  env -u GOODFETCH_TEST_TOOLS \
    GOODFETCH_TEST_SUITE=quick \
    PROPTEST_CASES="${PROPTEST_CASES:-256}" \
    GOODFETCH_PROPTEST_ROTATING=1 \
    GOODFETCH_TEST_SEED="$rotating_seed" \
    cargo nextest run --locked -P quick --workspace || s=$?
  return "$s"
}

run_heavy_stress() {
  local base=${last_green:-HEAD~1}
  GOODFETCH_STRESS_TIER=t3 "$just_bin" stress "$base"
}

run_constrained_shuffled() {
  "$here/test-health/constrained.sh" --t3
}

run_junit_scan() {
  local ingest_status="pass"
  if ((verdict != 0)); then
    ingest_status="fail"
  fi
  local junit_args=()
  for candidate in target/nextest/t3/junit.xml target/nextest/ci/junit.xml target/junit; do
    if [[ -e $candidate ]]; then
      junit_args+=(--junit "$candidate")
    fi
  done
  if [[ ${#junit_args[@]} -gt 0 ]]; then
    cargo run --quiet --locked --bin xtask -- results ingest --local \
      --form t3 --tier t3 --status "$ingest_status" \
      --store "$results_dir" "${junit_args[@]}" || true
  fi
  local scan_args=(results scan --store "$results_dir" --summary "$results_dir/t3-health-summary.md")
  if [[ -z ${GITHUB_TOKEN:-}${GH_TOKEN:-} ]]; then
    scan_args+=(--local-only)
  fi
  cargo run --quiet --locked --bin xtask -- "${scan_args[@]}"
}

dispatch_phase() {
  case "$1" in
    nextest-t3) cargo nextest run --locked -P t3 --workspace ;;
    ts-python) run_ts_python ;;
    journeys) "$just_bin" journeys ;;
    visual-docs) run_visual_docs ;;
    docker-sinks) run_docker_sinks ;;
    conformance) "$just_bin" conformance ;;
    counts-deep) "$just_bin" counts --deep ;;
    perf) "$just_bin" perf ;;
    daemon-soak) run_daemon_soak ;;
    fuzz-32) run_fuzz_32 ;;
    swarm-dst-proptest) run_swarm_dst_proptest ;;
    heavy-stress) run_heavy_stress ;;
    constrained-shuffled) run_constrained_shuffled ;;
    junit-scan) run_junit_scan ;;
    *)
      echo "error: unknown T3 phase: $1" >&2
      return 2
      ;;
  esac
}

run_phase() {
  local name=$1
  local status=0 started elapsed
  started=$(date -u +%s)
  echo "=== T3 phase $name: started at $(date -u +%Y-%m-%dT%H:%M:%SZ) ==="
  dispatch_phase "$name" || status=$?
  elapsed=$(($(date -u +%s) - started))
  echo "=== T3 phase $name: ended after ${elapsed}s with exit status $status ==="
  if ((status != 0)); then
    failed_phases+=("$name:$status")
    if ((verdict == 0)); then
      verdict=$status
    fi
  fi
}

for phase in "${phases[@]}"; do
  run_phase "$phase"
done

if ((verdict == 0)); then
  "$here/t3-debt.sh" record-green "$commit" --mode "$mode" --records "$records"
  echo "T3 safety net ($mode) passed at $commit."
  exit 0
fi

echo "T3 safety net ($mode) failed at $commit; failing phases: ${failed_phases[*]}" >&2
if [[ -n ${GOODFETCH_T3_AUTO_TRIAGE:-1} && ${GOODFETCH_T3_AUTO_TRIAGE:-1} != 0 ]]; then
  if [[ -f target/nextest/t3/junit.xml ]]; then
    cargo run --quiet --locked --bin xtask -- triage-from-junit --junit target/nextest/t3/junit.xml --records "$records" || true
  fi
fi
exit "$verdict"
