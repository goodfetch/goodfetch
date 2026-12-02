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

# T3 always runs with fail-fast = false for a complete X-ray (including
# inside multi-runner `just test` / `just journeys` recipes).
export GOODFETCH_GATE_FAIL_FAST=0
export GOODFETCH_TEST_KEEP_GOING=1
export GOODFETCH_T3_MODE="$mode"

if [[ -z $records ]]; then
  records=$("$here/gate-records.sh")
fi
common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null || printf '%s\n' "$root/$target_dir")

# 1. Fail closed on < 65 GB free disk (GOODFETCH_GATE_MIN_FREE_GB).
gate_check_free_disk "$target_dir" "The T3 target/"

# 2. Configure mode-specific resource budget through the unified portable
# budget contract (`xtask gate host-check --profile t3-<mode>`, with shell
# bootstrap parity before `xtask` is built) and enter cgroup v2 BEFORE
# acquiring the quiet-share lock, so `exec systemd-run` never replaces the
# shell after installing the lock's EXIT trap (preventing leaked `.holder`).
if [[ -n ${GOODFETCH_T3_CORES:-} ]]; then
  export GOODFETCH_GATE_CORES="$GOODFETCH_T3_CORES"
fi
if [[ -n ${GOODFETCH_T3_MEMORY_HIGH_GB:-} ]]; then
  export GOODFETCH_GATE_MEMORY_HIGH_GB="$GOODFETCH_T3_MEMORY_HIGH_GB"
fi
gate_compute_budget "t3-$mode"
if [[ $mode == disjoint-cores ]] && ! $dry_run; then
  reexec_args=(--mode "$mode" --records "$records" --target-dir "$target_dir")
  gate_maybe_enter_cgroup "$0" "${reexec_args[@]}"
fi

# 3. Fail closed if another benchmark or gate holds the shared `quiet share` lock.
gate_acquire_quiet_share_lock "t3-run:$mode" "$common"
trap 'gate_release_quiet_share_lock' EXIT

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

t3_junit_dir="$root/target/t3-junit"
rm -rf "$t3_junit_dir"
mkdir -p "$t3_junit_dir"

# Build test executables once for the integration phases (`nextest-t3`,
# `docker-sinks`, `daemon-soak`), matching `just test pre-merge`.
"$just_bin" _test-tools
export GOODFETCH_TEST_TOOLS="$root/target/test-tools.json"
export GOODFETCH_TEST_SUITE=pre-merge

failed_phases=()
verdict=0

# Snapshots any JUnit XMLs produced by `<phase>` into `target/t3-junit/<phase>/`
# using canonical runner filenames and removes the transient originals so later
# phases (`daemon-soak`, `heavy-stress`, `journeys`, `constrained-shuffled`)
# never overwrite or delete earlier JUnit results before `junit-scan` or
# auto-triage.
snapshot_phase_junit() {
  local phase=$1
  local dest="$t3_junit_dir/$phase"
  local report profile rel
  for report in target/nextest/*/junit.xml; do
    [[ -f $report ]] || continue
    profile=$(basename "$(dirname "$report")")
    mkdir -p "$dest"
    cp "$report" "$dest/nextest-$profile.xml"
    rm -f "$report"
  done
  if [[ -d target/junit ]]; then
    while IFS= read -r report; do
      [[ -f $report ]] || continue
      rel=${report#target/junit/}
      mkdir -p "$dest/$(dirname "$rel")"
      cp "$report" "$dest/$rel"
      rm -f "$report"
    done < <(find target/junit -type f -name '*.xml' | LC_ALL=C sort)
  fi
}

run_nextest_t3() {
  # Exclude `soak::` here so `--mode disjoint-cores` never runs metrology soak
  # and `--mode quiet-window` runs `soak::` once in its isolated `daemon-soak`
  # phase.
  cargo nextest run --locked -P t3 --workspace \
    -E 'not (binary_id(goodfetch-foxhound::it) & test(/^soak::/))'
}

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

run_perf() {
  local perf_base
  if [[ -n $last_green && $last_green != "$commit" ]]; then
    perf_base=$last_green
  else
    perf_base=HEAD~1
  fi
  "$just_bin" perf --all "$perf_base"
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
  local s=0 raw_hex rotating_seed cases
  raw_hex=$(od -An -tx1 -N7 /dev/urandom 2>/dev/null | tr -d '[:space:]' || printf '%x' "$(date +%s)")
  rotating_seed=$((0x${raw_hex} & 0x1fffffffffffff))
  ((rotating_seed > 0)) || rotating_seed=1
  cases=${PROPTEST_CASES:-256}
  echo "T3 Swarm DST + extended proptest rotating_seed=$rotating_seed PROPTEST_CASES=$cases"
  GOODFETCH_SWARM_T3=1 GOODFETCH_SWARM_BASE_SEED="$rotating_seed" "$just_bin" simulation || s=$?
  env -u GOODFETCH_TEST_TOOLS \
    GOODFETCH_TEST_SUITE=quick \
    PROPTEST_CASES="$cases" \
    GOODFETCH_PROPTEST_ROTATING=1 \
    GOODFETCH_TEST_SEED="$rotating_seed" \
    cargo nextest run --locked -P quick --workspace || s=$?
  # Also run the 3 `tests/it/` suites that use `proptest_config()`.
  env -u GOODFETCH_TEST_TOOLS \
    GOODFETCH_TEST_SUITE=pre-merge \
    PROPTEST_CASES="$cases" \
    GOODFETCH_PROPTEST_ROTATING=1 \
    GOODFETCH_TEST_SEED="$rotating_seed" \
    cargo nextest run --locked -p goodfetch-identity-profile --test it -E 'test(/^drawing::/)' || s=$?
  env -u GOODFETCH_TEST_TOOLS \
    GOODFETCH_TEST_SUITE=pre-merge \
    PROPTEST_CASES="$cases" \
    GOODFETCH_PROPTEST_ROTATING=1 \
    GOODFETCH_TEST_SEED="$rotating_seed" \
    cargo nextest run --locked -p goodfetch-extractor --test it -E 'test(/^microdata_budget::/)' || s=$?
  PROPTEST_CASES="$cases" \
    GOODFETCH_PROPTEST_ROTATING=1 \
    GOODFETCH_TEST_SEED="$rotating_seed" \
    cargo nextest run --locked -p goodfetch-collie --test it -E 'test(/^invalid_calls::/)' || s=$?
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
  if find "$t3_junit_dir" -type f -name '*.xml' -print -quit | grep -q .; then
    cargo run --quiet --locked --bin xtask -- results ingest --local \
      --form t3 --tier t3 --status "$ingest_status" \
      --store "$results_dir" --junit "$t3_junit_dir" || true
  fi
  local scan_args=(results scan --store "$results_dir" --summary "$results_dir/t3-health-summary.md")
  if [[ -z ${GITHUB_TOKEN:-}${GH_TOKEN:-} ]]; then
    scan_args+=(--local-only)
  fi
  cargo run --quiet --locked --bin xtask -- "${scan_args[@]}"
}

dispatch_phase() {
  case "$1" in
    nextest-t3) run_nextest_t3 ;;
    ts-python) run_ts_python ;;
    journeys) "$just_bin" journeys ;;
    visual-docs) run_visual_docs ;;
    docker-sinks) run_docker_sinks ;;
    conformance) "$just_bin" conformance ;;
    counts-deep) "$just_bin" counts --deep ;;
    perf) run_perf ;;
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
  if [[ $name != junit-scan ]]; then
    snapshot_phase_junit "$name"
  fi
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
  if find "$t3_junit_dir" -type f -name '*.xml' -print -quit | grep -q .; then
    cargo run --quiet --locked --bin xtask -- triage-from-junit --junit "$t3_junit_dir" --records "$records" || true
  fi
fi
exit "$verdict"
