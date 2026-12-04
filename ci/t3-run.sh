#!/usr/bin/env bash
# `just t3-run [--mode quiet-window|disjoint-cores] [--dry-run] [--no-resume]`:
# Event-driven, zero-cron `T3` full-workspace safety net on CCX53
# (ADR 0135, spec #4188 / #4213-#4217, D1/D3; spec #4371 / #4377, MR6).
#
# Runs with `fail-fast = false` (GOODFETCH_GATE_FAIL_FAST=0) for a complete
# X-ray across every phase, enforces >= 65 GB free disk and exclusive
# `quiet share` lock coordination (`ci/gate-host.sh`), wires deterministic
# phases into signed Level 1 + Level 2 sub-block resume (`xtask gate t3
# phase-plan` / `phase-record`), wires stochastic/metrology phases into
# same-commit-only `PhaseCheckpoint` (`xtask gate phase-checkpoint`), restores
# `target/t3-junit/<phase>/` for `junit-scan` and `triage-from-junit`, and
# resets the `N/10 merges since last green T3` debt counter to `0/10` on green.
#
# Modes:
#   --mode quiet-window (default): full unselected workspace suite including
#     nextest `[profile.t3]` (excluding `soak::` and `[profile.container]`),
#     TS/Python suites, Journeys verification over Phases 1-2 JUnit +
#     `target/result-documents/`, Playwright visuals/docs, disjoint Docker
#     Sinks (`[profile.container]` via prebuilt workspace metadata),
#     Conformance verification over Phases 1-2 JUnit + `target/case-logs/`,
#     `counts --deep`, `xtask perf`, isolated `Daemon soak`, 32-target
#     fuzzing, Swarm DST & rotating proptest, heavy stress,
#     constrained/shuffled pass, and local JUnit flake scan.
#   --mode disjoint-cores: reserves 16 dedicated cores / 64 GiB RAM via Linux
#     `cgroup v2` (`systemd-run --user --scope`) for functional suites and
#     fuzzing (excluding metrology workloads `counts --deep`, `xtask perf`,
#     and isolated `Daemon soak`, which require `--mode quiet-window`).
#   --no-resume (or GOODFETCH_GATE_NO_RESUME=1): forces fresh execution of
#     every phase, bypassing Level 1 cache, Level 2 journal, and
#     `PhaseCheckpoint` reads/writes.
#
# Keeps to bash 3.2, which stock macOS runs.
set -euo pipefail

mode="quiet-window"
dry_run=false
no_resume=false
records=""
target_dir="target"

case "${GOODFETCH_GATE_NO_RESUME:-}" in
  "" | 0 | false | FALSE | no | NO) ;;
  *) no_resume=true ;;
esac

usage="usage: ci/t3-run.sh [--mode quiet-window|disjoint-cores] [--dry-run] [--no-resume] [--records <dir>] [--target-dir <dir>]"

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
    --no-resume)
      no_resume=true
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
# inside multi-runner `just test` / `just journeys` recipes), and never
# rewrites insta snapshots.
export GOODFETCH_GATE_FAIL_FAST=0
export GOODFETCH_TEST_KEEP_GOING=1
export INSTA_UPDATE=no
export GOODFETCH_T3_MODE="$mode"
if $no_resume; then
  export GOODFETCH_GATE_NO_RESUME=1
fi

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
  if $no_resume; then
    reexec_args+=(--no-resume)
  fi
  gate_maybe_enter_cgroup "$0" "${reexec_args[@]}"
fi

# 3. Fail closed if another benchmark or gate holds the shared `quiet share` lock.
gate_acquire_quiet_share_lock "t3-run:$mode" "$common"
interrupted=false
trap 'interrupted=true' INT TERM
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
if $no_resume; then
  echo "Resume: disabled (--no-resume)"
else
  echo "Resume: enabled (L1+L2 deterministic sub-blocks + same-commit PhaseCheckpoint)"
fi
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

xtask_target_root="${CARGO_TARGET_DIR:-$root/$target_dir}"
if [[ "$xtask_target_root" != /* ]]; then
  xtask_target_root="$root/$xtask_target_root"
fi

# Clean transient JUnit, docs-samples counts, and Phase 1-2 verification
# artifact folders before Phase 1 so stale XMLs (`nextest-quick.xml`,
# `nextest-default.xml`, etc.) never contaminate `target/t3-junit/<phase>/`.
t3_junit_dir="$root/target/t3-junit"
t3_meta_dir="$root/target/t3-nextest-metadata"
t3_listings_dir="$root/target/t3-listings"
rm -rf "$t3_junit_dir" "$t3_meta_dir" "$t3_listings_dir" \
  "$root/target/nextest" "$root/target/junit" "$root/target/docs-samples-counts" \
  "$root/target/result-documents" "$root/target/case-logs"
if [[ "$xtask_target_root" != "$root/target" ]]; then
  rm -rf "$xtask_target_root/nextest"
fi
mkdir -p "$t3_junit_dir" "$root/target/result-documents" "$root/target/case-logs"
: > "$root/target/case-logs/nextest.jsonl"
export GOODFETCH_TEST_RESULT_DOCUMENTS="$root/target/result-documents"
export GOODFETCH_TEST_CASE_LOGS="$root/target/case-logs"

gate_vars=$("$here/gate-variables.sh")

# Build and export `GOODFETCH_XTASK_BIN` once at startup so neither T3 helpers
# nor nested `just` recipes re-invoke `cargo run --bin xtask`.
if [[ -z ${GOODFETCH_XTASK_BIN:-} || ! -x ${GOODFETCH_XTASK_BIN:-} ]]; then
  cargo build --locked --bin xtask
  GOODFETCH_XTASK_BIN="$xtask_target_root/debug/xtask"
fi
export GOODFETCH_XTASK_BIN

run_xtask() {
  "$GOODFETCH_XTASK_BIN" "$@"
}

run_just() {
  "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" "$@"
}

# shellcheck source=ci/output-value.sh
source "$here/output-value.sh"

# Build workspace test binaries and export nextest metadata once at startup
# (matching `xtask/src/gate/dag_exec.rs`), so `xtask::it_heavy_fixtures::test_tiers`,
# `docker-sinks`, `daemon-soak`, `xtask journeys listings`, and `just stress`
# reuse prebuilt metadata without recompiling.
# Export `RUSTUP_TOOLCHAIN` and `CARGO` so direct `cargo-nextest --binaries-metadata`
# runs (which bypass `cargo`) still give temp-dir fixture tests the pinned toolchain.
if [[ -z ${RUSTUP_TOOLCHAIN:-} && -f "$root/rust-toolchain.toml" ]]; then
  t3_toolchain=$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$root/rust-toolchain.toml" | head -n 1)
  if [[ -n $t3_toolchain ]]; then
    export RUSTUP_TOOLCHAIN="$t3_toolchain"
  fi
fi
if [[ -z ${CARGO:-} ]]; then
  t3_cargo=$(rustup which cargo 2>/dev/null || command -v cargo || true)
  if [[ -n $t3_cargo ]]; then
    export CARGO="$t3_cargo"
  fi
fi
run_just _test-nextest-prepare t3 "$t3_meta_dir"
export GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA="$t3_meta_dir/binaries-metadata.json"
export GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA="$t3_meta_dir/cargo-metadata.json"
GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE=$(cat "$t3_meta_dir/profile.txt")
export GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE
GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE=$(cat "$t3_meta_dir/cargo-profile.txt")
export GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE
if [[ -s "$t3_meta_dir/lpt-priority.toml" ]]; then
  export GOODFETCH_GATE_RUNTIME_NEXTEST_LPT_CONFIG="$t3_meta_dir/lpt-priority.toml"
fi

# Build test executables once for the integration phases (`nextest-t3`,
# `ts-python`, `docker-sinks`, `daemon-soak`), matching `just test pre-merge`.
run_just _test-tools
export GOODFETCH_TEST_TOOLS="$root/target/test-tools.json"
export GOODFETCH_TEST_TOOLS_PREPARED=1
export GOODFETCH_TEST_SUITE=pre-merge

failed_phases=()
verdict=0
nextest_t3_reused=false
ts_python_reused=false

move_nextest_profile_junit() {
  local profile=$1 dest=$2 report
  for report in "$xtask_target_root/nextest/$profile/junit.xml" "$root/target/nextest/$profile/junit.xml"; do
    [[ -f $report ]] || continue
    mkdir -p "$dest"
    cp "$report" "$dest/nextest-$profile.xml"
    rm -f "$report"
  done
}

move_dir_junits() {
  local src_dir=$1 dest=$2 report rel
  [[ -d $src_dir ]] || return 0
  while IFS= read -r report; do
    [[ -f $report ]] || continue
    rel=${report#"$src_dir"/}
    mkdir -p "$dest/$(dirname "$rel")"
    cp "$report" "$dest/$rel"
    rm -f "$report"
  done < <(find "$src_dir" -type f -name '*.xml' | LC_ALL=C sort)
}

# Snapshots ONLY the expected runner/profile JUnit XMLs produced by `<phase>`
# into `target/t3-junit/<phase>/` and removes the transient originals so later
# phases never inherit or overwrite earlier JUnit results before `junit-scan`
# or auto-triage.
snapshot_phase_junit() {
  local phase=$1
  local dest="$t3_junit_dir/$phase"
  local report profile
  case "$phase" in
    nextest-t3 | daemon-soak)
      move_nextest_profile_junit "t3" "$dest"
      ;;
    docker-sinks)
      move_nextest_profile_junit "container" "$dest"
      ;;
    ts-python)
      move_dir_junits "$root/target/junit" "$dest"
      ;;
    visual-docs)
      move_dir_junits "$root/target/visual-image/junit" "$dest"
      move_dir_junits "$root/target/junit" "$dest"
      ;;
    swarm-dst-proptest)
      move_nextest_profile_junit "quick" "$dest"
      move_nextest_profile_junit "default" "$dest"
      move_nextest_profile_junit "ci" "$dest"
      move_dir_junits "$root/target/junit" "$dest"
      ;;
    heavy-stress)
      move_nextest_profile_junit "ci" "$dest"
      move_dir_junits "$root/target/junit" "$dest"
      ;;
    constrained-shuffled)
      for report in "$xtask_target_root"/nextest/*/junit.xml "$root"/target/nextest/*/junit.xml; do
        [[ -f $report ]] || continue
        profile=$(basename "$(dirname "$report")")
        mkdir -p "$dest"
        cp "$report" "$dest/nextest-$profile.xml"
        rm -f "$report"
      done
      move_dir_junits "$root/target/junit" "$dest"
      ;;
    journeys | conformance | counts-deep | perf | fuzz-32 | junit-scan)
      ;;
  esac
}

# Runs nextest against the prebuilt workspace metadata without invoking Cargo.
# Target selection (`missing_targets`) folds crate-level tokens (`<crate>`) into
# `package(=...)` and per-binary tokens (`<crate>::<bin>`) into `binary_id(=...)`
# (mapping `<crate>::lib/crate` to `binary_id(=<crate>)`).
run_prebuilt_nextest() {
  local profile=$1
  local filter_expr=${2:-}
  local missing_targets=${3:-}
  local allow_no_tests=${4:-false}
  local nextest_bin="${GOODFETCH_REAL_CARGO_NEXTEST:-cargo-nextest}"
  local args=(
    nextest run
    --binaries-metadata "$GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA"
    --cargo-metadata "$GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA"
    -P "$profile"
  )
  if [[ $allow_no_tests == true ]]; then
    args+=(--no-tests=pass)
  fi
  if [[ -n ${GOODFETCH_GATE_RUNTIME_NEXTEST_LPT_CONFIG:-} && -s ${GOODFETCH_GATE_RUNTIME_NEXTEST_LPT_CONFIG:-} ]]; then
    args+=(--tool-config-file "goodfetch:$GOODFETCH_GATE_RUNTIME_NEXTEST_LPT_CONFIG")
  fi
  local target_filter="" target clause
  if [[ -n $missing_targets ]]; then
    for target in $missing_targets; do
      if [[ $target == *"::lib/crate" ]]; then
        clause="binary_id(=${target%::lib/crate})"
      elif [[ $target == *"::"* ]]; then
        clause="binary_id(=$target)"
      else
        clause="package(=$target)"
      fi
      target_filter="${target_filter:+$target_filter | }$clause"
    done
  fi
  local combined_filter=""
  if [[ -n $target_filter && -n $filter_expr ]]; then
    combined_filter="($target_filter) & ($filter_expr)"
  elif [[ -n $target_filter ]]; then
    combined_filter="$target_filter"
  elif [[ -n $filter_expr ]]; then
    combined_filter="$filter_expr"
  fi
  if [[ -n $combined_filter ]]; then
    args+=(-E "$combined_filter")
  fi
  "$nextest_bin" "${args[@]}"
}

is_checkpoint_phase() {
  case "$1" in
    counts-deep | perf | daemon-soak | fuzz-32 | swarm-dst-proptest | constrained-shuffled)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

checkpoint_check() {
  local phase=$1
  local dest="$t3_junit_dir/$phase"
  local args=(
    gate phase-checkpoint check
    --records "$records"
    --head "$commit"
    --mode "$mode"
    --phase "$phase"
    --environment "$gate_vars"
    --restore-junit "$dest"
  )
  if $no_resume; then
    args+=(--no-resume)
  fi
  if [[ -n ${GOODFETCH_GATE_KEY:-} ]]; then
    args+=(--key "$GOODFETCH_GATE_KEY")
  fi
  run_xtask "${args[@]}"
}

checkpoint_record() {
  local phase=$1
  local dest="$t3_junit_dir/$phase"
  local args=(
    gate phase-checkpoint record
    --records "$records"
    --head "$commit"
    --mode "$mode"
    --phase "$phase"
    --environment "$gate_vars"
  )
  if [[ -d $dest ]]; then
    args+=(--junit-dir "$dest")
  fi
  if $no_resume; then
    args+=(--no-resume)
  fi
  if [[ -n ${GOODFETCH_GATE_KEY:-} ]]; then
    args+=(--key "$GOODFETCH_GATE_KEY")
  fi
  run_xtask "${args[@]}"
}

t3_phase_plan() {
  local phase=$1
  local dest=$2
  local stress_base=${3:-}
  local args=(
    gate t3 phase-plan
    --records "$records"
    --head "$commit"
    --phase "$phase"
    --environment "$gate_vars"
    --target-dir "$target_dir"
  )
  if [[ -n $dest ]]; then
    args+=(--restore-junit "$dest")
  fi
  if [[ -n $stress_base ]]; then
    args+=(--stress-base "$stress_base")
  fi
  if $no_resume; then
    args+=(--no-resume)
  fi
  if [[ -n ${GOODFETCH_GATE_KEY:-} ]]; then
    args+=(--key "$GOODFETCH_GATE_KEY")
  fi
  run_xtask "${args[@]}"
}

t3_phase_record() {
  local phase=$1
  local exit_status=$2
  local dest=$3
  local crates=${4:-}
  local stress_base=${5:-}
  local targets=${6:-}
  local args=(
    gate t3 phase-record
    --records "$records"
    --head "$commit"
    --phase "$phase"
    --exit-status "$exit_status"
    --environment "$gate_vars"
    --target-dir "$target_dir"
  )
  if $interrupted; then
    args+=(--interrupted)
  fi
  if [[ -n $dest && -d $dest ]]; then
    args+=(--junit-dir "$dest")
  fi
  if [[ -n $crates ]]; then
    args+=(--crates "$crates")
  fi
  if [[ -n $targets ]]; then
    args+=(--targets "$targets")
  fi
  if [[ -n $stress_base ]]; then
    args+=(--stress-base "$stress_base")
  fi
  if $no_resume; then
    args+=(--no-resume)
  fi
  if [[ -n ${GOODFETCH_GATE_KEY:-} ]]; then
    args+=(--key "$GOODFETCH_GATE_KEY")
  fi
  run_xtask "${args[@]}"
}

# Records a deterministic T3 phase and surfaces any non-zero exit or
# `recorded=false` (e.g. DirtyWorktree) clearly on stderr instead of hiding it.
record_t3_phase() {
  local phase=$1
  shift
  local rec_out="" rec_rc=0 rec_recorded="" rec_reason=""
  rec_out=$(t3_phase_record "$phase" "$@") || rec_rc=$?
  if ((rec_rc != 0)); then
    echo "warning: T3 phase $phase L1/L2 record failed (exit $rec_rc)" >&2
    [[ -z $rec_out ]] || printf '%s\n' "$rec_out" >&2
    return 0
  fi
  if rec_recorded=$(output_value recorded "$rec_out"); then
    if [[ $rec_recorded != true ]] && ! $no_resume; then
      rec_reason=$(output_value reason "$rec_out" 2>/dev/null || printf 'unknown reason')
      echo "warning: T3 phase $phase L1/L2 record skipped (recorded=$rec_recorded): $rec_reason" >&2
    fi
  else
    echo "warning: T3 phase $phase L1/L2 record returned unexpected output:" >&2
    printf '%s\n' "$rec_out" >&2
  fi
}

ensure_t3_listings() {
  if [[ -f "$t3_listings_dir/nextest.json" && -f "$t3_listings_dir/vitest.json" && -f "$t3_listings_dir/pytest.json" ]]; then
    return 0
  fi
  run_xtask journeys listings --out "$t3_listings_dir" \
    --cargo-profile "$GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE"
}

run_nextest_t3() {
  local dest="$t3_junit_dir/nextest-t3"
  local plan_out="" action="run" reused="0" missing_crates="" missing_targets="" exclude_expr="" reason=""
  if plan_out=$(t3_phase_plan "nextest-t3" "$dest"); then
    action=$(output_value action "$plan_out")
    reused=$(output_value reused "$plan_out" 2>/dev/null || printf '0')
    missing_crates=$(output_value missing_crates "$plan_out")
    missing_targets=$(output_value missing_targets "$plan_out" 2>/dev/null || printf '%s' "$missing_crates")
    exclude_expr=$(output_value resume_exclude_expr "$plan_out")
    reason=$(output_value reason "$plan_out")
  else
    echo "warning: T3 nextest-t3 resume plan failed; running full workspace fresh" >&2
  fi
  if [[ $action == reuse ]]; then
    nextest_t3_reused=true
    echo "=== T3 phase nextest-t3: reused ($reason) ==="
    return 0
  fi

  # Exclude `soak::` (isolated in `daemon-soak` under `--mode quiet-window`)
  # and `[profile.container]` (run once in Phase 5 `docker-sinks`) so Phases 1
  # and 5 are strictly disjoint. Combine with any L2 exclude expression using `&`.
  local container_filter=""
  container_filter=$(run_xtask test-tiers --print-filter container)
  local filter_expr="not (binary_id(goodfetch-foxhound::it) & test(/^soak::/)) & not ($container_filter)"
  if [[ -n $exclude_expr ]]; then
    filter_expr="($filter_expr) & ($exclude_expr)"
  fi

  local allow_no_tests=false
  if [[ $reused =~ ^[0-9]+$ ]] && ((reused > 0)); then
    allow_no_tests=true
  fi
  if { [[ $reused =~ ^[0-9]+$ ]] && ((reused > 0)); } || [[ -n $exclude_expr ]]; then
    nextest_t3_reused=true
  fi

  local status=0
  run_prebuilt_nextest "t3" "$filter_expr" "$missing_targets" "$allow_no_tests" || status=$?
  snapshot_phase_junit "nextest-t3"
  record_t3_phase "nextest-t3" "$status" "$dest" "$missing_crates" "" "$missing_targets"
  return "$status"
}

run_ts_python() {
  local dest="$t3_junit_dir/ts-python"
  local plan_out="" action="run" reason=""
  if plan_out=$(t3_phase_plan "ts-python" "$dest"); then
    action=$(output_value action "$plan_out")
    reason=$(output_value reason "$plan_out")
  else
    echo "warning: T3 ts-python resume plan failed; running fresh" >&2
  fi
  if [[ $action == reuse ]]; then
    ts_python_reused=true
    echo "=== T3 phase ts-python: reused ($reason) ==="
    return 0
  fi
  local status=0
  run_just test pre-merge --shuffled-all --non-rust-only || status=$?
  snapshot_phase_junit "ts-python"
  record_t3_phase "ts-python" "$status" "$dest"
  return "$status"
}

run_journeys() {
  # Every active Journey test already executed in Phases 1 (`nextest-t3`) and
  # 2 (`ts-python`). Phase 3 runs a verification-only pass checking catalog
  # integrity, carrier listings, Phases 1-2 JUnit coverage/pass status, and
  # Journey result documents (`target/result-documents/`).
  local status=0
  ensure_t3_listings || status=$?
  if ((status == 0)); then
    run_xtask journeys check --listings "$t3_listings_dir" || status=$?
  fi
  local verify_args=(
    gate t3 verify-journeys
    --listings "$t3_listings_dir"
    --junit "$t3_junit_dir/nextest-t3"
    --junit "$t3_junit_dir/ts-python"
    --result-documents "$GOODFETCH_TEST_RESULT_DOCUMENTS"
  )
  if ! $nextest_t3_reused && ! $ts_python_reused; then
    verify_args+=(--require-result-documents)
  fi
  if [[ -f "$t3_listings_dir/nextest.json" ]]; then
    run_xtask "${verify_args[@]}" || status=$?
  fi
  return "$status"
}

run_visual_docs() {
  local dest="$t3_junit_dir/visual-docs"
  local s=0 vs=0 ls=0
  local v_plan="" v_action="run" v_reason=""
  if v_plan=$(t3_phase_plan "visual" "$dest"); then
    v_action=$(output_value action "$v_plan")
    v_reason=$(output_value reason "$v_plan")
  fi
  if [[ $v_action == reuse ]]; then
    echo "=== T3 sub-phase visual: reused ($v_reason) ==="
  else
    run_just visual || vs=$?
    snapshot_phase_junit "visual-docs"
    record_t3_phase "visual" "$vs" "$dest"
    if ((vs != 0)); then
      s=$vs
    fi
  fi

  local l_plan="" l_action="run" l_reason=""
  if l_plan=$(t3_phase_plan "lint-docs" ""); then
    l_action=$(output_value action "$l_plan")
    l_reason=$(output_value reason "$l_plan")
  fi
  if [[ $l_action == reuse ]]; then
    echo "=== T3 sub-phase lint-docs: reused ($l_reason) ==="
  else
    run_just lint-documents || ls=$?
    record_t3_phase "lint-docs" "$ls" ""
    if ((ls != 0 && s == 0)); then
      s=$ls
    fi
  fi
  return "$s"
}

run_docker_sinks() {
  local dest="$t3_junit_dir/docker-sinks"
  local plan_out="" action="run" reused="0" missing_crates="" missing_targets="" exclude_expr="" reason=""
  if plan_out=$(t3_phase_plan "docker-sinks" "$dest"); then
    action=$(output_value action "$plan_out")
    reused=$(output_value reused "$plan_out" 2>/dev/null || printf '0')
    missing_crates=$(output_value missing_crates "$plan_out")
    missing_targets=$(output_value missing_targets "$plan_out" 2>/dev/null || printf '%s' "$missing_crates")
    exclude_expr=$(output_value resume_exclude_expr "$plan_out")
    reason=$(output_value reason "$plan_out")
  else
    echo "warning: T3 docker-sinks resume plan failed; running full workspace fresh" >&2
  fi
  if [[ $action == reuse ]]; then
    echo "=== T3 phase docker-sinks: reused ($reason) ==="
    return 0
  fi

  local allow_no_tests=false
  if [[ $reused =~ ^[0-9]+$ ]] && ((reused > 0)); then
    allow_no_tests=true
  fi

  local status=0
  run_prebuilt_nextest "container" "$exclude_expr" "$missing_targets" "$allow_no_tests" || status=$?
  snapshot_phase_junit "docker-sinks"
  record_t3_phase "docker-sinks" "$status" "$dest" "$missing_crates" "" "$missing_targets"
  return "$status"
}

run_conformance() {
  # Every Rust, TypeScript, and Python conformance suite already executed in
  # Phases 1 (`nextest-t3`) and 2 (`ts-python`). Phase 6 runs a verification-only
  # pass checking Client/MCP conformance declarations, Phases 1-2 JUnit
  # coverage/pass status, and Client conformance case logs (`target/case-logs/`).
  local status=0
  ensure_t3_listings || status=$?
  if ((status == 0)); then
    run_xtask clients check --listings "$t3_listings_dir" || status=$?
  fi
  run_xtask mcp check || {
    local mcp_rc=$?
    ((status != 0)) || status=$mcp_rc
  }
  local verify_args=(
    gate t3 verify-conformance
    --listings "$t3_listings_dir"
    --junit "$t3_junit_dir/nextest-t3"
    --junit "$t3_junit_dir/ts-python"
    --case-logs "$GOODFETCH_TEST_CASE_LOGS"
  )
  if ! $nextest_t3_reused && ! $ts_python_reused; then
    verify_args+=(--require-case-logs)
  fi
  if [[ -f "$t3_listings_dir/vitest.json" && -f "$t3_listings_dir/pytest.json" ]]; then
    run_xtask "${verify_args[@]}" || {
      local vc_rc=$?
      ((status != 0)) || status=$vc_rc
    }
  fi
  return "$status"
}

run_perf() {
  local perf_base
  if [[ -n $last_green && $last_green != "$commit" ]]; then
    perf_base=$last_green
  else
    perf_base=HEAD~1
  fi
  run_just perf --all "$perf_base"
}

run_daemon_soak() {
  run_prebuilt_nextest "t3" 'binary_id(goodfetch-foxhound::it) & test(/^soak::/)'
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
  GOODFETCH_SWARM_T3=1 GOODFETCH_SWARM_BASE_SEED="$rotating_seed" run_just simulation || s=$?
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
  local raw_base=${last_green:-HEAD~1}
  local base
  base=$(git rev-parse --verify "${raw_base}^{commit}" 2>/dev/null || printf '%s' "$raw_base")
  local dest="$t3_junit_dir/heavy-stress"
  local plan_out="" action="run" reason=""
  if plan_out=$(t3_phase_plan "heavy-stress" "$dest" "$base"); then
    action=$(output_value action "$plan_out")
    reason=$(output_value reason "$plan_out")
  else
    echo "warning: T3 heavy-stress resume plan failed; running fresh" >&2
  fi
  if [[ $action == reuse ]]; then
    echo "=== T3 phase heavy-stress: reused ($reason) ==="
    return 0
  fi
  local status=0
  GOODFETCH_STRESS_TIER=t3 run_just stress "$base" || status=$?
  snapshot_phase_junit "heavy-stress"
  record_t3_phase "heavy-stress" "$status" "$dest" "" "$base"
  return "$status"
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
    run_xtask results ingest --local \
      --form t3 --tier t3 --status "$ingest_status" \
      --store "$results_dir" --junit "$t3_junit_dir" || true
  fi
  local scan_args=(results scan --store "$results_dir" --summary "$results_dir/t3-health-summary.md")
  if [[ -z ${GITHUB_TOKEN:-}${GH_TOKEN:-} ]]; then
    scan_args+=(--local-only)
  fi
  run_xtask "${scan_args[@]}"
}

dispatch_phase() {
  case "$1" in
    nextest-t3) run_nextest_t3 ;;
    ts-python) run_ts_python ;;
    journeys) run_journeys ;;
    visual-docs) run_visual_docs ;;
    docker-sinks) run_docker_sinks ;;
    conformance) run_conformance ;;
    counts-deep) run_just counts --deep ;;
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

  if is_checkpoint_phase "$name"; then
    local ck_out="" ck_hit="false" ck_restored="0"
    if ck_out=$(checkpoint_check "$name"); then
      ck_hit=$(output_value hit "$ck_out")
      if [[ $ck_hit == true ]]; then
        ck_restored=$(output_value restored_junit_files "$ck_out")
      fi
    else
      echo "warning: T3 phase $name checkpoint verification failed; running fresh" >&2
    fi
    if [[ $ck_hit == true ]]; then
      echo "=== T3 phase $name: reused same-commit PhaseCheckpoint at $commit (restored_junit_files=$ck_restored) ==="
      return 0
    fi
  fi

  dispatch_phase "$name" || status=$?
  if [[ $name != junit-scan ]]; then
    snapshot_phase_junit "$name"
  fi
  if is_checkpoint_phase "$name" && ((status == 0)) && ! $interrupted && ! $no_resume; then
    local ck_rec_out="" ck_rec_rc=0 ck_recorded="" ck_rec_reason=""
    ck_rec_out=$(checkpoint_record "$name") || ck_rec_rc=$?
    if ((ck_rec_rc != 0)); then
      echo "warning: failed to record PhaseCheckpoint for $name (exit $ck_rec_rc)" >&2
      [[ -z $ck_rec_out ]] || printf '%s\n' "$ck_rec_out" >&2
    elif ck_recorded=$(output_value recorded "$ck_rec_out"); then
      if [[ $ck_recorded != true ]]; then
        ck_rec_reason=$(output_value reason "$ck_rec_out" 2>/dev/null || printf 'unknown reason')
        echo "warning: PhaseCheckpoint record skipped for $name (recorded=$ck_recorded): $ck_rec_reason" >&2
      fi
    else
      echo "warning: PhaseCheckpoint record returned unexpected output for $name:" >&2
      printf '%s\n' "$ck_rec_out" >&2
    fi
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
  if $interrupted; then
    echo "T3 safety net ($mode) interrupted at $commit after phase $phase." >&2
    if ((verdict == 0)); then
      verdict=143
    fi
    break
  fi
done

if ((verdict == 0)); then
  "$here/t3-debt.sh" record-green "$commit" --mode "$mode" --records "$records" --xtask "$GOODFETCH_XTASK_BIN"
  echo "T3 safety net ($mode) passed at $commit."
  exit 0
fi

echo "T3 safety net ($mode) failed at $commit; failing phases: ${failed_phases[*]}" >&2
if [[ -n ${GOODFETCH_T3_AUTO_TRIAGE:-1} && ${GOODFETCH_T3_AUTO_TRIAGE:-1} != 0 ]]; then
  if find "$t3_junit_dir" -type f -name '*.xml' -print -quit | grep -q .; then
    run_xtask triage-from-junit --junit "$t3_junit_dir" --records "$records" || true
  fi
fi
exit "$verdict"
