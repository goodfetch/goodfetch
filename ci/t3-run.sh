#!/usr/bin/env bash
# `just t3-run [--mode quiet-window|disjoint-cores] [--schedule serial|lanes|lanes-fold] [--serial] [--print-plan] [--fuzz off|replay|quick|deep] [--skip-fuzz] [--perf quick|full] [--stress-base <rev>] [--dry-run] [--no-resume] [--allow-non-main] [--allow-partial]`:
# Event-driven, zero-cron `T3` full-workspace safety net on CCX53
# (ADR 0135, spec #4188 / #4213-#4217, D1/D3; spec #4371 / #4377, MR6; W2-D / PR-E).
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
#     `counts --deep`, `xtask perf`, isolated `Daemon soak`, 33-target
#     fuzzing, Swarm DST & rotating proptest, heavy stress,
#     constrained/shuffled pass, and local JUnit flake scan.
#   --mode disjoint-cores: reserves 16 dedicated cores / 64 GiB RAM via Linux
#     `cgroup v2` (`systemd-run --user --scope`) for functional suites and
#     fuzzing (excluding metrology workloads `counts --deep`, `xtask perf`,
#     and isolated `Daemon soak`, which require `--mode quiet-window`).
#   --fuzz off|replay|quick|deep (default deep): selects `fuzz-32` intensity.
#     `off` (or `--skip-fuzz`) skips `fuzz-32` with an explicit partial-scope
#     banner and does not reset fuzz debt; `replay` replays committed seeds and
#     crashers only (does not reset fuzz debt); `quick` and `deep` run live
#     libFuzzer rounds (`deep` is required for `x.y.0` releases per ADR 0067).
#   --skip-fuzz: explicit alias for `--fuzz=off`.
#   --perf quick|full (default full): `full` runs `just perf --all`; `quick`
#     runs `just perf` (affected benches + cached `[reference]`).
#   --schedule serial|lanes|lanes-fold (default lanes-fold): selects the phase
#     scheduler. `serial` runs the legacy strict serial phase order; `lanes`
#     delegates to `xtask gate t3 schedule` for two disjoint Linux `cgroup v2`
#     `cpuset` sibling scopes (Lane T functional + Lane M `fuzz-build` /
#     `counts-deep` / `perf`) followed by exclusive `fuzz-run` -> `junit-scan`;
#     `lanes-fold` additionally folds `fuzz-run` on `8..C-1` beside
#     `constrained-shuffled` on `0-7` when `C >= 16` with CPU-second-preserving
#     duration scaling (ADR 0067 / ADR 0135).
#   --serial: explicit alias for `--schedule serial`.
#   --print-plan: prints the resolved deterministic schedule plan via
#     `xtask gate t3 schedule --print-plan` and exits without running phases.
#   --run-phase <name>: internal single-phase entry point invoked by
#     `xtask gate t3 schedule` inside each phase's sibling scope.
#   --no-resume (or GOODFETCH_GATE_NO_RESUME=1): forces fresh execution of
#     every phase, bypassing Level 1 cache, Level 2 journal, and
#     `PhaseCheckpoint` reads/writes.
#
# Keeps to bash 3.2, which stock macOS runs.
set -euo pipefail

mode="quiet-window"
schedule="lanes-fold"
fuzz_mode="deep"
perf_mode="full"
dry_run=false
no_resume=false
allow_non_main=false
allow_partial=false
cli_allow_partial=false
stress_base=""
cli_stress_base_set=false
print_plan=false
run_phase_only=""
records=""
target_dir="target"

case "${GOODFETCH_GATE_NO_RESUME:-}" in
  "" | 0 | false | FALSE | no | NO) ;;
  *) no_resume=true ;;
esac

usage="usage: ci/t3-run.sh [--mode quiet-window|disjoint-cores] [--schedule serial|lanes|lanes-fold] [--serial] [--print-plan] [--run-phase <name>] [--fuzz off|replay|quick|deep] [--skip-fuzz] [--perf quick|full] [--stress-base <ref>] [--dry-run] [--no-resume] [--allow-non-main] [--allow-partial] [--records <dir>] [--target-dir <dir>]"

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
    --schedule)
      schedule=${2:?$usage}
      shift 2
      ;;
    --schedule=*)
      schedule=${1#--schedule=}
      shift
      ;;
    --serial)
      schedule="serial"
      shift
      ;;
    --print-plan)
      print_plan=true
      shift
      ;;
    --run-phase)
      run_phase_only=${2:?$usage}
      shift 2
      ;;
    --run-phase=*)
      run_phase_only=${1#--run-phase=}
      shift
      ;;
    --fuzz)
      fuzz_mode=${2:?$usage}
      shift 2
      ;;
    --fuzz=*)
      fuzz_mode=${1#--fuzz=}
      shift
      ;;
    --skip-fuzz)
      fuzz_mode="off"
      shift
      ;;
    --perf)
      perf_mode=${2:?$usage}
      shift 2
      ;;
    --perf=*)
      perf_mode=${1#--perf=}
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
    --allow-non-main)
      allow_non_main=true
      shift
      ;;
    --allow-partial)
      allow_partial=true
      cli_allow_partial=true
      shift
      ;;
    --stress-base)
      stress_base=${2:?$usage}
      cli_stress_base_set=true
      shift 2
      ;;
    --stress-base=*)
      stress_base=${1#--stress-base=}
      cli_stress_base_set=true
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

case "$schedule" in
  serial | lanes | lanes-fold) ;;
  *)
    echo "error: --schedule must be \`serial\`, \`lanes\`, or \`lanes-fold\`, not \`$schedule\`" >&2
    exit 2
    ;;
esac

if $print_plan && [[ -n $run_phase_only ]]; then
  echo "error: --print-plan and --run-phase cannot be combined" >&2
  exit 2
fi

case "$fuzz_mode" in
  off | replay | quick | deep) ;;
  *)
    echo "error: --fuzz must be \`off\`, \`replay\`, \`quick\`, or \`deep\`, not \`$fuzz_mode\`" >&2
    exit 2
    ;;
esac

case "$perf_mode" in
  quick | full) ;;
  *)
    echo "error: --perf must be \`quick\` or \`full\`, not \`$perf_mode\`" >&2
    exit 2
    ;;
esac

# E4: Parse CLI flags before reading or scrubbing internal runtime variables.
# Scheduler-spawned `--run-phase` children keep their full internal runtime
# plumbing; top-level invocations scrub every ambient
# `GOODFETCH_GATE_RUNTIME_T3_*` and `GOODFETCH_GATE_RUNTIME_CONSTRAINED_*`
# variable (preserving only intentional `disjoint-cores` cgroup self-re-exec
# worker capture keyed to `GOODFETCH_GATE_IN_CGROUP=1`).
if [[ -n $run_phase_only ]]; then
  if ! $cli_stress_base_set && [[ -n ${GOODFETCH_GATE_RUNTIME_T3_STRESS_BASE:-} ]]; then
    stress_base="$GOODFETCH_GATE_RUNTIME_T3_STRESS_BASE"
  fi
  if ! $cli_allow_partial; then
    case "${GOODFETCH_GATE_RUNTIME_T3_ALLOW_PARTIAL:-}" in
      "" | 0 | false | FALSE | no | NO) ;;
      *) allow_partial=true ;;
    esac
  fi
else
  scrubbed_runtime_vars=()
  while IFS= read -r runtime_var; do
    [[ -n $runtime_var ]] || continue
    if [[ $mode == disjoint-cores && ${GOODFETCH_GATE_IN_CGROUP:-} == 1 ]]; then
      case "$runtime_var" in
        GOODFETCH_GATE_RUNTIME_T3_CALLER_CAPTURED | \
        GOODFETCH_GATE_RUNTIME_T3_CALLER_PLAYWRIGHT_WORKERS | \
        GOODFETCH_GATE_RUNTIME_T3_CALLER_VITEST_WORKERS | \
        GOODFETCH_GATE_RUNTIME_T3_CALLER_PYTEST_WORKERS)
          continue
          ;;
      esac
    fi
    unset "$runtime_var"
    scrubbed_runtime_vars+=("$runtime_var")
  done < <(
    {
      compgen -v GOODFETCH_GATE_RUNTIME_T3_ || true
      compgen -v GOODFETCH_GATE_RUNTIME_CONSTRAINED_ || true
    } | LC_ALL=C sort -u
  )
  if ((${#scrubbed_runtime_vars[@]} > 0)); then
    echo "warning: scrubbed leaked ambient T3 runtime variable(s) on top-level invocation: ${scrubbed_runtime_vars[*]}" >&2
  fi
fi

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

xtask_target_root="${CARGO_TARGET_DIR:-$root/$target_dir}"
if [[ "$xtask_target_root" != /* ]]; then
  xtask_target_root="$root/$xtask_target_root"
fi

# Non-destructive plan inspection: skips disk checks, locks, artifact cleanup,
# cgroup re-exec, and startup builds.
if $print_plan; then
  if [[ -n ${GOODFETCH_T3_CORES:-} ]]; then
    export GOODFETCH_GATE_CORES="$GOODFETCH_T3_CORES"
  fi
  if [[ -n ${GOODFETCH_T3_MEMORY_HIGH_GB:-} ]]; then
    export GOODFETCH_GATE_MEMORY_HIGH_GB="$GOODFETCH_T3_MEMORY_HIGH_GB"
  fi
  gate_compute_budget "t3-$mode" "${GOODFETCH_XTASK_BIN:-}"
  if [[ -z ${GOODFETCH_XTASK_BIN:-} || ! -x ${GOODFETCH_XTASK_BIN:-} ]]; then
    cargo build --locked --bin xtask
    GOODFETCH_XTASK_BIN="$xtask_target_root/debug/xtask"
  fi
  export GOODFETCH_XTASK_BIN
  plan_args=(
    gate t3 schedule
    --mode "$mode"
    --schedule "$schedule"
    --fuzz-mode "$fuzz_mode"
    --perf-mode "$perf_mode"
    --target-dir "$target_dir"
    --cpus "$gate_cpus"
    --print-plan
  )
  if [[ -n ${GOODFETCH_T3_MEM_AVAILABLE_GIB:-} ]]; then
    plan_args+=(--mem-available-gib "$GOODFETCH_T3_MEM_AVAILABLE_GIB")
  fi
  if [[ -n $records ]]; then
    plan_args+=(--records "$records")
  fi
  if $no_resume; then
    plan_args+=(--no-resume)
  fi
  exec "$GOODFETCH_XTASK_BIN" "${plan_args[@]}"
fi

just_bin=${JUST:-just}
results_dir=${GOODFETCH_RESULTS_DIR:-$common/goodfetch-test-results}
export GOODFETCH_RESULTS_DIR="$results_dir"
mkdir -p "$results_dir"

t3_active_cmd_pids=()
t3_signal_active_pids() {
  local pid
  for pid in ${t3_active_cmd_pids[@]+"${t3_active_cmd_pids[@]}"}; do
    kill -TERM "$pid" 2>/dev/null || true
  done
}
t3_remove_active_pid() {
  local target=$1 pid remaining=()
  for pid in ${t3_active_cmd_pids[@]+"${t3_active_cmd_pids[@]}"}; do
    if [[ $pid != "$target" ]]; then
      remaining+=("$pid")
    fi
  done
  t3_active_cmd_pids=(${remaining[@]+"${remaining[@]}"})
}
# Combines exit codes from concurrent/sequential sub-runners, prioritizing any
# abnormal/fatal exit (`rc != 0 && rc != 1`, e.g. timeout 124, OOM 137, pytest
# internal/collection 2-5, panic 101, shell 126/127) over a normal test
# failure (`1`), so a sibling's test failure never masks an incomplete run.
t3_combine_runner_exit() {
  local cur=$1 next=$2
  if ((next == 0)); then
    printf '%s\n' "$cur"
  elif ((cur == 0 || (cur == 1 && next != 1))); then
    printf '%s\n' "$next"
  else
    printf '%s\n' "$cur"
  fi
}
t3_install_signal_trap() {
  trap 'interrupted=true; t3_signal_active_pids' INT TERM
}

t3_phase_meta=""
load_t3_phase_meta() {
  local cpus_arg=${gate_cores:-32}
  [[ $cpus_arg =~ ^[1-9][0-9]*$ ]] || cpus_arg=32
  if [[ -n ${GOODFETCH_XTASK_BIN:-} && -x ${GOODFETCH_XTASK_BIN:-} ]]; then
    local out=""
    if out=$("$GOODFETCH_XTASK_BIN" gate t3 phase-meta \
      --mode "$mode" --fuzz-mode "$fuzz_mode" --cpus "$cpus_arg" 2>/dev/null) &&
      [[ $out == *"serial_phases="* && $out == *"junit_phases="* ]]; then
      t3_phase_meta=$out
      return 0
    fi
  fi
  return 1
}

if [[ -n $run_phase_only ]]; then
  # Single-phase execution invoked by `xtask gate t3 schedule`: skip global
  # disk check, cgroup re-exec, quiet-share lock, artifact `rm -rf`, and
  # startup builds (the parent scheduler already prepared them).
  interrupted=false
  active_phase=""
  t3_install_signal_trap
  trap 'if [[ -n ${active_phase:-} && $active_phase != junit-scan ]] && declare -F snapshot_phase_junit >/dev/null 2>&1; then snapshot_phase_junit "$active_phase" || true; fi; if [[ ${active_phase:-} == heavy-stress && -n ${xtask_target_root:-} ]]; then rm -rf "$xtask_target_root/stress-base" || true; fi' EXIT

  commit=${GOODFETCH_GATE_RUNTIME_T3_COMMIT:-$(git rev-parse --verify HEAD)}
  last_green=${GOODFETCH_GATE_RUNTIME_T3_LAST_GREEN:-}
  t3_junit_dir=${GOODFETCH_GATE_RUNTIME_T3_JUNIT_DIR:-$root/target/t3-junit}
  t3_meta_dir=${GOODFETCH_GATE_RUNTIME_T3_META_DIR:-$root/target/t3-nextest-metadata}
  t3_listings_dir="$root/target/t3-listings"
  t3_logs_dir=${GOODFETCH_GATE_RUNTIME_T3_LOGS_DIR:-$records/t3-logs/$commit}
  mkdir -p "$t3_junit_dir" "$t3_meta_dir" "$t3_logs_dir" \
    "$root/target/result-documents" "$root/target/case-logs"
  export GOODFETCH_TEST_RESULT_DOCUMENTS="${GOODFETCH_TEST_RESULT_DOCUMENTS:-$root/target/result-documents}"
  export GOODFETCH_TEST_CASE_LOGS="${GOODFETCH_TEST_CASE_LOGS:-$root/target/case-logs}"
  if [[ -r "$t3_meta_dir/gate-vars.env" ]]; then
    gate_vars=$(cat "$t3_meta_dir/gate-vars.env")
  else
    gate_vars=$("$here/gate-variables.sh")
  fi
  if [[ -z ${GOODFETCH_XTASK_BIN:-} || ! -x ${GOODFETCH_XTASK_BIN:-} ]]; then
    cargo build --locked --bin xtask
    GOODFETCH_XTASK_BIN="$xtask_target_root/debug/xtask"
  fi
  export GOODFETCH_XTASK_BIN
  if [[ -z ${GOODFETCH_TEST_QUARANTINE_FILE:-} && -s "$t3_meta_dir/quarantine-exclusions.json" ]]; then
    export GOODFETCH_TEST_QUARANTINE_FILE="$t3_meta_dir/quarantine-exclusions.json"
  fi
  gate_cores=${GOODFETCH_GATE_RUNTIME_T3_CORES:-${GOODFETCH_T3_CORES:-${GOODFETCH_GATE_CORES:-1}}}
  if [[ $gate_cores =~ ^[1-9][0-9]*$ ]]; then
    gate_nextest_threads=$gate_cores
    gate_cargo_jobs=$gate_cores
    gate_derive_runner_grants "$gate_cores" "${GOODFETCH_GATE_RUNTIME_LAUNCHER_MEMORY_HIGH_GB:-64}"
    gate_export_runner_grants
  fi
  load_t3_phase_meta || true
  t3_timings_file="${GOODFETCH_T3_TIMINGS_FILE:-$common/goodfetch-t3-timings.jsonl}"
else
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
  # Capture any caller-supplied ts-python worker overrides BEFORE
  # `gate_compute_budget` populates `GOODFETCH_GATE_RUNTIME_GRANT_*` defaults.
  if [[ -z ${GOODFETCH_GATE_RUNTIME_T3_CALLER_CAPTURED:-} ]]; then
    export GOODFETCH_GATE_RUNTIME_T3_CALLER_CAPTURED=1
    export GOODFETCH_GATE_RUNTIME_T3_CALLER_PLAYWRIGHT_WORKERS="${GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS:-}"
    export GOODFETCH_GATE_RUNTIME_T3_CALLER_VITEST_WORKERS="${GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS:-}"
    export GOODFETCH_GATE_RUNTIME_T3_CALLER_PYTEST_WORKERS="${GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS:-}"
  fi
  gate_compute_budget "t3-$mode" "${GOODFETCH_XTASK_BIN:-}"
  if [[ $mode == disjoint-cores ]] && ! $dry_run; then
    reexec_args=(--mode "$mode" --schedule "$schedule" --fuzz "$fuzz_mode" --perf "$perf_mode" --records "$records" --target-dir "$target_dir")
    if $no_resume; then
      reexec_args+=(--no-resume)
    fi
    if $allow_non_main; then
      reexec_args+=(--allow-non-main)
    fi
    if $allow_partial; then
      reexec_args+=(--allow-partial)
    fi
    if [[ -n $stress_base ]]; then
      reexec_args+=(--stress-base "$stress_base")
    fi
    gate_maybe_enter_cgroup "$0" "${reexec_args[@]}"
  fi

  # 3. Fail closed if another benchmark or gate holds the shared `quiet share` lock.
  gate_acquire_quiet_share_lock "t3-run:$mode" "$common"
  interrupted=false
  active_phase=""
  t3_install_signal_trap
  trap 'if [[ -n ${active_phase:-} && $active_phase != junit-scan ]] && declare -F snapshot_phase_junit >/dev/null 2>&1; then snapshot_phase_junit "$active_phase" || true; fi; if [[ ${active_phase:-} == heavy-stress && -n ${xtask_target_root:-} ]]; then rm -rf "$xtask_target_root/stress-base" || true; fi; gate_release_quiet_share_lock' EXIT

  commit=$(git rev-parse --verify HEAD)

  # H1-A: Refuse off-first-parent or reversed-parent HEAD commits unless the
  # caller explicitly opts in with `--allow-non-main` (which never updates
  # `t3-state.json`).
  canonical_ref="${GOODFETCH_T3_CANONICAL_REF:-origin/main}"
  on_main_first_parent=false
  canonical_tip=""
  if canonical_tip=$(git rev-parse --verify --quiet "${canonical_ref}^{commit}" 2>/dev/null); then
    if [[ $commit == "$canonical_tip" ]]; then
      on_main_first_parent=true
    elif git merge-base --is-ancestor "$commit" "$canonical_tip" 2>/dev/null &&
      git rev-list --first-parent "$canonical_tip" | awk -v target="$commit" '$0 == target { found = 1 } END { exit !found }'; then
      on_main_first_parent=true
    fi
  fi
  if ! $on_main_first_parent; then
    if ! $allow_non_main; then
      if [[ -n $canonical_tip ]] && git merge-base --is-ancestor "$commit" "$canonical_tip" 2>/dev/null; then
        echo "error: HEAD ($commit) is off $canonical_ref's first-parent chain (side-branch or reversed-parent merge commit); check out a canonical $canonical_ref commit or pass --allow-non-main (never updates t3-state.json)" >&2
      else
        echo "error: HEAD ($commit) is not on $canonical_ref's first-parent chain; check out a canonical $canonical_ref commit or pass --allow-non-main (never updates t3-state.json)" >&2
      fi
      exit 2
    fi
    echo "warning: running T3 on non-main commit $commit (--allow-non-main); t3-state.json will NOT be updated" >&2
  fi

  # X-05: Refuse dirty worktrees (ignoring `rnd/`, matching `resolve_clean_head_and_tree`)
  # at canonical top-level T3 startup unless `--allow-non-main` was passed.
  worktree_dirty=""
  if ! worktree_dirty=$(git status --porcelain -- . ':(exclude)rnd'); then
    echo "error: failed to inspect git worktree status" >&2
    exit 1
  fi
  if [[ -n $worktree_dirty ]]; then
    if ! $allow_non_main; then
      echo "error: worktree has uncommitted changes outside rnd/; commit or stash them before running canonical T3, or pass --allow-non-main (never updates t3-state.json)" >&2
      exit 2
    fi
    echo "warning: running T3 on a dirty worktree (--allow-non-main); t3-state.json will NOT be updated" >&2
  fi

  # N-04a: Missing `t3-state.json` yields empty `last_green` with exit 0; an
  # unreadable or corrupt JSON file fails loudly instead of being treated as empty.
  if ! last_green=$("$here/t3-debt.sh" last-green --records "$records"); then
    echo "error: failed to read T3 state in $records/t3-state.json (refusing to treat corrupt/unreadable state as empty)" >&2
    exit 1
  fi

  # X-06: Refuse silent `HEAD~1` fallback when `last_green_commit` is null and
  # `--stress-base` was omitted; mark partial scope when an explicit
  # `--stress-base` is narrower than an existing non-null `last_green_commit`.
  narrow_stress_base_reason=""
  if [[ -z $last_green && -z $stress_base ]]; then
    echo "error: t3-state.json has no last_green_commit and --stress-base was not provided; refusing silent HEAD~1 fallback for heavy-stress (pass --stress-base <ref> to anchor the bootstrap range)" >&2
    exit 2
  fi
  if [[ -n $stress_base ]]; then
    if ! resolved_stress_base=$(git rev-parse --verify "${stress_base}^{commit}" 2>/dev/null); then
      echo "error: --stress-base \`$stress_base\` does not resolve to a valid commit" >&2
      exit 2
    fi
    if [[ -n $last_green && $resolved_stress_base != "$last_green" ]] &&
      ! git merge-base --is-ancestor "$resolved_stress_base" "$last_green" 2>/dev/null; then
      narrow_stress_base_reason="explicit --stress-base ($stress_base -> $resolved_stress_base) is narrower than last_green_commit ($last_green)"
      echo "warning: $narrow_stress_base_reason; marking partial scope (t3-state.json will NOT be updated)" >&2
    fi
  fi

  # Build ordered phase list for the selected mode (legacy serial schedule),
  # delegating to `xtask gate t3 phase-meta` when available.
  load_t3_phase_meta || true
  phases=()
  if [[ -n $t3_phase_meta ]]; then
    meta_k=""
    meta_v=""
    while IFS='=' read -r meta_k meta_v; do
      if [[ $meta_k == serial_phases && -n $meta_v ]]; then
        IFS=' ' read -r -a phases <<<"$meta_v"
        break
      fi
    done <<<"$t3_phase_meta"
  fi
  if ((${#phases[@]} == 0)); then
    phases=(
      "nextest-t3"
      "ts-python"
      "journeys"
      "visual-docs"
      "docker-sinks"
      "lazyfs-smoke"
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
  fi

  echo "T3 safety net ($mode) at $commit (fail-fast=false, schedule=$schedule, cores=$gate_cores, memory_high=${gate_memory_high_gb}G)"
  echo "Scope: fuzz=$fuzz_mode perf=$perf_mode"
  if $no_resume; then
    echo "Resume: disabled (--no-resume)"
  else
    echo "Resume: enabled (L1+L2 deterministic sub-blocks + same-commit PhaseCheckpoint)"
  fi
  if [[ $schedule == serial ]]; then
    echo "Phases: ${phases[*]}"
  else
    echo "Phases: resolved by xtask gate t3 schedule --schedule $schedule (pass --print-plan for details)"
  fi
  if [[ -n $last_green ]]; then
    echo "Last green T3: $last_green"
  else
    echo "Last green T3: none recorded"
  fi

  if $dry_run; then
    echo "T3 dry-run preflight passed."
    exit 0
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
  mkdir -p "$t3_junit_dir" "$t3_meta_dir" "$root/target/result-documents" "$root/target/case-logs"
  if [[ -n ${narrow_stress_base_reason:-} ]]; then
    printf '%s\n' "$narrow_stress_base_reason" >>"$t3_meta_dir/partial-scope.reasons"
  fi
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
  if [[ -z $t3_phase_meta ]]; then
    load_t3_phase_meta || true
  fi

  # N-02 + N-18: Resolve active quarantine exclusions once at T3 startup,
  # export GOODFETCH_TEST_QUARANTINE_FILE for ts-python /
  # _test-unreferenced-snapshots, and feed ci/nextest-skips.sh into
  # run_prebuilt_nextest.
  t3_quarantine_file="$t3_meta_dir/quarantine-exclusions.json"
  if [[ -z ${GOODFETCH_TEST_QUARANTINE_FILE:-} || ! -s ${GOODFETCH_TEST_QUARANTINE_FILE:-} ]]; then
    mkdir -p "$t3_meta_dir"
    if ! "$GOODFETCH_XTASK_BIN" quarantine exclude >"$t3_quarantine_file"; then
      echo "error: xtask quarantine exclude failed" >&2
      exit 1
    fi
    if ! jq -e 'type == "object" and (.nextest | type == "array")' "$t3_quarantine_file" >/dev/null 2>&1; then
      echo "error: xtask quarantine exclude produced invalid JSON in $t3_quarantine_file" >&2
      exit 1
    fi
    export GOODFETCH_TEST_QUARANTINE_FILE="$t3_quarantine_file"
  fi

  if $allow_partial; then
    export GOODFETCH_GATE_RUNTIME_T3_ALLOW_PARTIAL=1
  fi
  if [[ -n $stress_base ]]; then
    export GOODFETCH_GATE_RUNTIME_T3_STRESS_BASE="$stress_base"
  fi

  t3_timings_file="${GOODFETCH_T3_TIMINGS_FILE:-$common/goodfetch-t3-timings.jsonl}"
  mkdir -p "$(dirname "$t3_timings_file")"
  t3_logs_dir="$records/t3-logs/$commit"
  mkdir -p "$t3_logs_dir"
fi

run_xtask() {
  "$GOODFETCH_XTASK_BIN" "$@"
}

# shellcheck source=ci/output-value.sh
source "$here/output-value.sh"

failed_phases=()
verdict=0
if [[ -n ${GOODFETCH_GATE_RUNTIME_T3_PRIOR_VERDICT:-} && ${GOODFETCH_GATE_RUNTIME_T3_PRIOR_VERDICT} =~ ^[0-9]+$ ]]; then
  verdict=$GOODFETCH_GATE_RUNTIME_T3_PRIOR_VERDICT
fi
nextest_journeys_reused=false
nextest_conformance_reused=false
ts_python_reused=false
if [[ -f "$t3_meta_dir/nextest_journeys_reused.flag" ]]; then
  nextest_journeys_reused=true
fi
if [[ -f "$t3_meta_dir/nextest_conformance_reused.flag" ]]; then
  nextest_conformance_reused=true
fi
if [[ -f "$t3_meta_dir/ts_python_reused.flag" ]]; then
  ts_python_reused=true
fi
phase_was_reused=false
phase_was_skipped=false
timing_phases=()
timing_durations=()
timing_codes=()
timing_reused=()
timing_skipped=()

# Samples cgroup v2 `memory.stat` anon and file cache counters from `$1`
# as `<anon> <file>` (`-` when a field is absent). Best-effort; outputs
# nothing when `$1/memory.stat` is absent or exposes neither counter.
t3_sample_memory_stat() {
  local dir=${1:-}
  [[ -n $dir && -r "$dir/memory.stat" ]] || return 0
  perl -e '
    use strict;
    use warnings;
    my ($path) = @ARGV;
    open my $fh, "<", $path or exit 0;
    my ($anon, $file) = ("-", "-");
    while (<$fh>) {
      $anon = $1 if /^anon\s+(\d+)/;
      $file = $1 if /^file\s+(\d+)/;
    }
    close $fh;
    print "$anon $file\n" if $anon ne "-" || $file ne "-";
  ' "$dir/memory.stat" 2>/dev/null || true
}

# Formats before/after `t3_sample_memory_stat` snapshots into one compact
# JSON object with anon/file cache deltas, or literal `null` when both
# snapshots are empty. Strictly observational; never fails.
t3_format_memory_stat() {
  local before=${1:-} after=${2:-}
  if [[ -z $before && -z $after ]]; then
    printf 'null\n'
    return 0
  fi
  perl -e '
    use strict;
    use warnings;
    my ($b_str, $a_str) = @ARGV;
    sub num_or_null {
      my ($v) = @_;
      return (defined $v && $v =~ /^\d+$/) ? $v : "null";
    }
    sub snap_json {
      my ($s) = @_;
      return "null" unless defined $s && $s ne "";
      my @v = split /\s+/, $s;
      return "null" unless @v == 2;
      return sprintf(qq{{"anon_bytes":%s,"file_bytes":%s}}, num_or_null($v[0]), num_or_null($v[1]));
    }
    my @b = ($b_str ne "") ? split(/\s+/, $b_str) : ();
    my @a = ($a_str ne "") ? split(/\s+/, $a_str) : ();
    sub signed_delta {
      my ($idx) = @_;
      return "null" unless @b == 2 && @a == 2;
      return "null" unless $b[$idx] =~ /^\d+$/ && $a[$idx] =~ /^\d+$/;
      return sprintf("%d", $a[$idx] - $b[$idx]);
    }
    printf(
      qq{{"before":%s,"after":%s,"anon_delta_bytes":%s,"file_delta_bytes":%s}\n},
      snap_json($b_str), snap_json($a_str), signed_delta(0), signed_delta(1)
    );
  ' "$before" "$after" 2>/dev/null || printf 'null\n'
}

# Samples this lane's own cgroup v2 `memory.pressure` `some avg10=<val>`
# (NEVER system-wide `/proc/pressure/memory`). Outputs nothing when absent.
t3_sample_lane_psi_avg10() {
  local dir=${1:-}
  [[ -n $dir && -r "$dir/memory.pressure" ]] || return 0
  awk '/^some / { for (i = 2; i <= NF; i++) { if ($i ~ /^avg10=/) { sub(/^avg10=/, "", $i); print $i; exit } } }' "$dir/memory.pressure" 2>/dev/null || true
}

# Writes per-phase metadata consumed by `xtask gate t3 schedule`
# (`SystemdPhaseRunner::read_phase_meta_file`).
write_phase_meta_file() {
  local reused=$1 skipped=$2 cg_json=${3:-null} mem_json=${4:-null} psi_avg10=${5:-}
  local meta_file=${GOODFETCH_GATE_RUNTIME_T3_PHASE_META_FILE:-}
  [[ -n $meta_file ]] || return 0
  {
    printf 'reused=%s\n' "$reused"
    printf 'skipped=%s\n' "$skipped"
    printf 'cgroup_json=%s\n' "$cg_json"
    printf 'memory_stat_json=%s\n' "$mem_json"
    printf 'lane_psi_avg10=%s\n' "$psi_avg10"
  } >"$meta_file"
}

# Appends a perl-escaped JSONL `DeferredRecord::PhaseRecord` line for
# serialized recording by `xtask gate t3 schedule`'s `StepExecutor::record()`.
emit_deferred_phase_record() {
  local phase=$1 exit_status=$2 dest=$3 crates=${4:-} stress_base=${5:-} targets=${6:-}
  local defer_file=${GOODFETCH_GATE_RUNTIME_T3_DEFER_RECORD_FILE:-}
  [[ -n $defer_file ]] || return 0
  local junit_arg=""
  if [[ -n $dest && -d $dest ]]; then
    junit_arg=$dest
  fi
  local interrupted_json="false"
  if $interrupted; then
    interrupted_json="true"
  fi
  perl -e '
    use strict;
    use warnings;
    my ($phase, $exit_status, $interrupted, $junit_dir, $crates, $targets, $stress_base) = @ARGV;
    sub json_str {
      my ($s) = @_;
      $s =~ s/\\/\\\\/g;
      $s =~ s/"/\\"/g;
      $s =~ s/\x08/\\b/g;
      $s =~ s/\x0c/\\f/g;
      $s =~ s/\n/\\n/g;
      $s =~ s/\r/\\r/g;
      $s =~ s/\t/\\t/g;
      $s =~ s/([\x00-\x1f])/sprintf("\\u%04x", ord($1))/ge;
      return qq{"$s"};
    }
    sub opt_str {
      my ($s) = @_;
      return (defined $s && $s ne "") ? json_str($s) : "null";
    }
    printf(
      qq{{"kind":"phase-record","phase":%s,"exit_status":%d,"interrupted":%s,"junit_dir":%s,"crates":%s,"targets":%s,"stress_base":%s}\n},
      json_str($phase),
      int($exit_status),
      $interrupted,
      opt_str($junit_dir),
      opt_str($crates),
      opt_str($targets),
      opt_str($stress_base)
    );
  ' "$phase" "$exit_status" "$interrupted_json" "$junit_arg" "$crates" "$targets" "$stress_base" >>"$defer_file"
}

# Appends a perl-escaped JSONL `DeferredRecord::PhaseCheckpoint` line for
# serialized recording by `xtask gate t3 schedule`'s `StepExecutor::record()`.
emit_deferred_phase_checkpoint() {
  local phase=$1
  local defer_file=${GOODFETCH_GATE_RUNTIME_T3_DEFER_RECORD_FILE:-}
  [[ -n $defer_file ]] || return 0
  local ck_phase
  ck_phase=$(checkpoint_name_for_phase "$phase")
  local dest="$t3_junit_dir/$ck_phase"
  local junit_arg=""
  if [[ -d $dest ]]; then
    junit_arg=$dest
  fi
  local extra_env
  extra_env=$(checkpoint_extra_env "$phase")
  perl -e '
    use strict;
    use warnings;
    my ($phase, $junit_dir, $extra_env) = @ARGV;
    sub json_str {
      my ($s) = @_;
      $s =~ s/\\/\\\\/g;
      $s =~ s/"/\\"/g;
      $s =~ s/\x08/\\b/g;
      $s =~ s/\x0c/\\f/g;
      $s =~ s/\n/\\n/g;
      $s =~ s/\r/\\r/g;
      $s =~ s/\t/\\t/g;
      $s =~ s/([\x00-\x1f])/sprintf("\\u%04x", ord($1))/ge;
      return qq{"$s"};
    }
    sub opt_str {
      my ($s) = @_;
      return (defined $s && $s ne "") ? json_str($s) : "null";
    }
    printf(
      qq{{"kind":"phase-checkpoint","phase":%s,"junit_dir":%s,"extra_env":%s}\n},
      json_str($phase),
      opt_str($junit_dir),
      opt_str($extra_env)
    );
  ' "$ck_phase" "$junit_arg" "$extra_env" >>"$defer_file"
}

append_phase_timing() {
  local phase=$1 start_utc=$2 end_utc=$3 duration_s=$4 exit_code=$5 reused=$6 skipped=${7:-false}
  local log_file=${8:-} cgroup_json=${9:-null} memory_stat_json=${10:-null}
  local log_json="null"
  if [[ -n $log_file ]]; then
    log_json=$(perl -e 'use strict; use warnings; my ($s) = @ARGV; $s =~ s/\\/\\\\/g; $s =~ s/"/\\"/g; $s =~ s/\x08/\\b/g; $s =~ s/\x0c/\\f/g; $s =~ s/\n/\\n/g; $s =~ s/\r/\\r/g; $s =~ s/\t/\\t/g; $s =~ s/([\x00-\x1f])/sprintf("\\u%04x", ord($1))/ge; print qq{"$s"};' "$log_file")
  fi
  timing_phases+=("$phase")
  timing_durations+=("$duration_s")
  timing_codes+=("$exit_code")
  timing_reused+=("$reused")
  timing_skipped+=("$skipped")
  printf '{"phase":"%s","commit":"%s","start_utc":"%s","end_utc":"%s","duration_s":%s,"exit_code":%s,"reused":%s,"skipped":%s,"log_file":%s,"cgroup":%s,"memory_stat":%s}\n' \
    "$phase" "$commit" "$start_utc" "$end_utc" "$duration_s" "$exit_code" "$reused" "$skipped" "$log_json" "$cgroup_json" "$memory_stat_json" \
    >>"$t3_timings_file"
}

run_startup_step() {
  local name=$1
  shift
  local status=0 started elapsed start_utc end_utc
  local cg_dir="" cg_before="" cg_after="" cg_json="null"
  local mem_before="" mem_after="" mem_json="null"
  local log_file="$t3_logs_dir/$name.log"
  started=$(date -u +%s)
  start_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  cg_dir=$(gate_resolve_cgroup_dir)
  cg_before=$(gate_sample_cgroup_snapshot "$cg_dir")
  mem_before=$(t3_sample_memory_stat "$cg_dir")
  echo "=== T3 startup $name: started at $start_utc (log: $log_file) ==="
  "$@" >"$log_file" 2>&1 || status=$?
  cg_after=$(gate_sample_cgroup_snapshot "$cg_dir")
  mem_after=$(t3_sample_memory_stat "$cg_dir")
  cg_json=$(gate_format_step_cgroup "$cg_before" "$cg_after")
  mem_json=$(t3_format_memory_stat "$mem_before" "$mem_after")
  end_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  elapsed=$(($(date -u +%s) - started))
  append_phase_timing "$name" "$start_utc" "$end_utc" "$elapsed" "$status" false false "$log_file" "$cg_json" "$mem_json"
  echo "=== T3 startup $name: ended after ${elapsed}s with exit status $status ==="
  if ((status != 0)); then
    cat "$log_file" >&2
    return "$status"
  fi
}

# Build workspace test binaries and export nextest metadata once at startup
# (matching `xtask/src/gate/dag_exec.rs`), so `xtask::it_heavy_fixtures::test_tiers`,
# `docker-sinks`, `daemon-soak`, `xtask journeys listings`, and `just stress`
# reuse prebuilt metadata without recompiling.
# Export `RUSTUP_TOOLCHAIN` and `CARGO` so direct `cargo-nextest --binaries-metadata`
# runs (which bypass `cargo`) still give temp-dir fixture tests the pinned toolchain.
if [[ -z $run_phase_only ]]; then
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
  run_startup_step "_test-nextest-prepare" "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" _test-nextest-prepare t3 "$t3_meta_dir"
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
  # `ts-python`, `docker-sinks`, `lazyfs-smoke`, `daemon-soak`), matching
  # `just test pre-merge`. Keep `GOODFETCH_TEST_SUITE=pre-merge` (never `t3`
  # or `release`) and export `GOODFETCH_MCP_MATRIX_FULL=1` so the full MCP
  # client-matrix and all 4 protocol revisions run in T3 (`S1`).
  run_startup_step "_test-tools" "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" _test-tools
  export GOODFETCH_TEST_TOOLS="$root/target/test-tools.json"
  export GOODFETCH_TEST_TOOLS_PREPARED=1
  export GOODFETCH_TEST_SUITE=pre-merge
  export GOODFETCH_MCP_MATRIX_FULL=1
fi

# Per-phase command timeout budgets in seconds (`H13`), overridable by the
# scheduler's scaled grant (`GOODFETCH_GATE_RUNTIME_T3_TIMEOUT_S`), per phase
# via `GOODFETCH_T3_TIMEOUT_<PHASE>_S`, or globally via `GOODFETCH_T3_PHASE_TIMEOUT_S`.
phase_timeout_seconds() {
  local phase=$1
  if [[ -n ${GOODFETCH_GATE_RUNTIME_T3_TIMEOUT_S:-} ]]; then
    printf '%s\n' "$GOODFETCH_GATE_RUNTIME_T3_TIMEOUT_S"
    return 0
  fi
  local env_suffix
  env_suffix=$(printf '%s' "$phase" | tr '[:lower:]-' '[:upper:]_')
  local per_var="GOODFETCH_T3_TIMEOUT_${env_suffix}_S"
  if [[ -n ${!per_var:-} ]]; then
    printf '%s\n' "${!per_var}"
    return 0
  fi
  if [[ -n ${GOODFETCH_T3_PHASE_TIMEOUT_S:-} ]]; then
    printf '%s\n' "$GOODFETCH_T3_PHASE_TIMEOUT_S"
    return 0
  fi
  local meta_src="${t3_phase_meta:-}" meta_k="" meta_v=""
  if [[ -z $meta_src && -n ${GOODFETCH_XTASK_BIN:-} && -x ${GOODFETCH_XTASK_BIN:-} ]]; then
    meta_src=$("$GOODFETCH_XTASK_BIN" gate t3 phase-meta 2>/dev/null || true)
  fi
  if [[ -n $meta_src ]]; then
    while IFS='=' read -r meta_k meta_v; do
      if [[ $meta_k == "timeout.$phase" && $meta_v =~ ^[1-9][0-9]*$ ]]; then
        printf '%s\n' "$meta_v"
        return 0
      fi
    done <<<"$meta_src"
  fi
  case "$phase" in
    nextest-t3) printf '2400\n' ;;
    ts-python) printf '1800\n' ;;
    journeys | conformance) printf '300\n' ;;
    junit-scan) printf '900\n' ;;
    visual-docs) printf '1200\n' ;;
    docker-sinks | swarm-dst-proptest | fuzz-build) printf '1800\n' ;;
    lazyfs-smoke) printf '600\n' ;;
    counts-deep) printf '2700\n' ;;
    perf) printf '6000\n' ;;
    daemon-soak) printf '2400\n' ;;
    heavy-stress) printf '3600\n' ;;
    constrained-shuffled) printf '4200\n' ;;
    fuzz-32 | fuzz-run) printf '9000\n' ;;
    *) printf '1800\n' ;;
  esac
}

# Per-phase `--kill-after` grace window in seconds. `fuzz-32` / `fuzz-build` /
# `fuzz-run` need > 300s so GitHub issue filing (`ci/fuzz-nightly.sh`, bounded
# at 300s) can finish cleanly after SIGTERM without leaving an orphaned private
# fuzzing issue.
phase_kill_after_seconds() {
  if [[ -n ${GOODFETCH_GATE_RUNTIME_T3_KILL_AFTER_S:-} ]]; then
    printf '%s\n' "$GOODFETCH_GATE_RUNTIME_T3_KILL_AFTER_S"
    return 0
  fi
  local phase=$1 meta_src="${t3_phase_meta:-}" meta_k="" meta_v=""
  if [[ -z $meta_src && -n ${GOODFETCH_XTASK_BIN:-} && -x ${GOODFETCH_XTASK_BIN:-} ]]; then
    meta_src=$("$GOODFETCH_XTASK_BIN" gate t3 phase-meta 2>/dev/null || true)
  fi
  if [[ -n $meta_src ]]; then
    while IFS='=' read -r meta_k meta_v; do
      if [[ $meta_k == "kill_after.$phase" && $meta_v =~ ^[1-9][0-9]*$ ]]; then
        printf '%s\n' "$meta_v"
        return 0
      fi
    done <<<"$meta_src"
  fi
  case "$phase" in
    fuzz-32 | fuzz-build | fuzz-run) printf '360\n' ;;
    *) printf '30\n' ;;
  esac
}

# Records a partial-scope reason into the shared T3 metadata directory so
# both serial and scheduled runs refuse `t3-debt.sh record-green`.
mark_partial_scope() {
  local reason=$1
  if [[ -n ${t3_meta_dir:-} ]]; then
    mkdir -p "$t3_meta_dir"
    printf '%s\n' "$reason" >>"$t3_meta_dir/partial-scope.reasons"
  fi
}

# Runs an external command under GNU `timeout --signal=TERM --kill-after=<n>s`
# when a positive second budget is given and `timeout` is available (`H13`).
# In Linux `quiet-window` mode, missing `timeout`/`gtimeout` fails closed
# unless `--allow-partial` was passed (`N-06`).
# Never wraps `dispatch_phase` in a subshell, preserving shell state variables.
t3_run_cmd() {
  local budget_s=$1
  shift
  local kill_after_s="${T3_CMD_KILL_AFTER_S:-30}"
  local timeout_bin=""
  timeout_bin=$(command -v timeout || command -v gtimeout || true)
  local cmd_pid="" rc=0
  t3_install_signal_trap
  if [[ -n $budget_s && $budget_s =~ ^[0-9]+$ ]] && ((budget_s > 0)); then
    if [[ -n $timeout_bin ]]; then
      "$timeout_bin" --signal=TERM --kill-after="${kill_after_s}s" "${budget_s}s" "$@" &
    elif command -v perl >/dev/null 2>&1; then
      perl -e '
        use strict;
        use warnings;
        use POSIX qw(:sys_wait_h);
        use Time::HiRes qw(time);
        my ($budget, $kill_after, @cmd) = @ARGV;
        my $pid = fork();
        die "fork: $!" unless defined $pid;
        if ($pid == 0) {
          setpgrp(0, 0);
          exec @cmd;
          exit 127;
        }
        my $forward = sub {
          my ($sig) = @_;
          kill("TERM", -$pid);
          waitpid($pid, 0);
          exit($sig eq "INT" ? 130 : $sig eq "HUP" ? 129 : 143);
        };
        $SIG{TERM} = $forward;
        $SIG{INT}  = $forward;
        $SIG{HUP}  = $forward;
        my $deadline = time() + $budget;
        while (1) {
          my $res = waitpid($pid, WNOHANG);
          if ($res > 0) {
            my $st = $?;
            exit(($st & 127) ? (128 + ($st & 127)) : ($st >> 8));
          }
          exit 1 if $res < 0;
          last if time() >= $deadline;
          select(undef, undef, undef, 0.05);
        }
        kill("TERM", -$pid);
        my $kill_deadline = time() + $kill_after;
        while (time() < $kill_deadline) {
          my $res = waitpid($pid, WNOHANG);
          exit 124 if $res != 0;
          select(undef, undef, undef, 0.05);
        }
        kill("KILL", -$pid);
        waitpid($pid, 0);
        exit 124;
      ' -- "$budget_s" "$kill_after_s" "$@" &
    else
      if [[ $mode == quiet-window && $(uname -s) == Linux ]] && ! $allow_partial; then
        echo "error: GNU timeout/gtimeout is required in Linux quiet-window mode (pass --allow-partial to run unguarded; partial runs never update t3-state.json)" >&2
        return 1
      fi
      mark_partial_scope "timeout/gtimeout unavailable (ran unguarded)"
      echo "warning: GNU timeout/gtimeout unavailable; running command unguarded" >&2
      "$@" &
    fi
  else
    "$@" &
  fi
  cmd_pid=$!
  t3_active_cmd_pids=("$cmd_pid")
  if $interrupted; then
    kill -TERM "$cmd_pid" 2>/dev/null || true
  fi
  wait "$cmd_pid" || rc=$?
  while $interrupted && kill -0 "$cmd_pid" 2>/dev/null; do
    wait "$cmd_pid" || rc=$?
  done
  t3_active_cmd_pids=()
  return "$rc"
}

print_phase_summary_table() {
  local count=${#timing_phases[@]}
  ((count > 0)) || return 0
  local total_s=0 i status_label reused_label
  echo ""
  echo "=== T3 Phase Summary ($mode @ ${commit:0:10}) ==="
  printf '%-22s %10s %8s %8s\n' "Phase" "Duration" "Exit" "Reused"
  printf '%-22s %10s %8s %8s\n' "----------------------" "----------" "--------" "--------"
  for ((i = 0; i < count; i++)); do
    total_s=$((total_s + timing_durations[i]))
    status_label="${timing_codes[$i]}"
    reused_label="no"
    if [[ ${timing_skipped[$i]} == true ]]; then
      status_label="skipped"
    elif [[ ${timing_reused[$i]} == true ]]; then
      reused_label="yes"
    fi
    printf '%-22s %9ss %8s %8s\n' "${timing_phases[$i]}" "${timing_durations[$i]}" "$status_label" "$reused_label"
  done
  printf '%-22s %10s %8s %8s\n' "----------------------" "----------" "--------" "--------"
  printf '%-22s %9ss %8s %8s\n' "TOTAL" "$total_s" "$verdict" "-"
  echo "Timings JSONL: $t3_timings_file"
}

move_nextest_profile_junit() {
  local profile=$1 dest=$2 report
  for report in "$xtask_target_root/nextest/$profile/junit.xml" "$root/target/nextest/$profile/junit.xml"; do
    [[ -f $report ]] || continue
    mkdir -p "$dest" || return 1
    cp "$report" "$dest/nextest-$profile.xml" || return 1
    rm -f "$report" || return 1
  done
}

move_dir_junits() {
  local src_dir=$1 dest=$2 report rel rel_dir
  [[ -d $src_dir ]] || return 0
  while IFS= read -r report; do
    [[ -f $report ]] || continue
    rel=${report#"$src_dir"/}
    rel_dir=$(dirname "$rel") || return 1
    mkdir -p "$dest/$rel_dir" || return 1
    cp "$report" "$dest/$rel" || return 1
    rm -f "$report" || return 1
  done < <(find "$src_dir" -type f -name '*.xml' | LC_ALL=C sort)
}

# Writes `<t3_junit_dir>/<phase>/phase-exit.json` atomically so canonical
# `manifest.json` derives per-runner exit statuses from each owning phase
# (`X-07`).
write_phase_exit_json() {
  local phase=$1
  local exit_status=$2
  local dest="$t3_junit_dir/$phase"
  local tmp="$dest/phase-exit.json.tmp.$$"
  mkdir -p "$dest" || return 1
  if ! printf '{\n  "phase": "%s",\n  "exit_status": %d\n}\n' "$phase" "$exit_status" >"$tmp"; then
    rm -f "$tmp"
    return 1
  fi
  if ! mv -f "$tmp" "$dest/phase-exit.json"; then
    rm -f "$tmp"
    return 1
  fi
}

# Lists non-skipped JUnit-producing phases that recorded a `phase-exit.json`
# under `$t3_junit_dir` (`X-07`). Returns non-zero when none ran.
junit_producing_phases_recorded() {
  local p found=() meta_src="${t3_phase_meta:-}" meta_k="" meta_v=""
  local junit_phases=()
  if [[ -z $meta_src && -n ${GOODFETCH_XTASK_BIN:-} && -x ${GOODFETCH_XTASK_BIN:-} ]]; then
    meta_src=$("$GOODFETCH_XTASK_BIN" gate t3 phase-meta 2>/dev/null || true)
  fi
  if [[ -n $meta_src ]]; then
    while IFS='=' read -r meta_k meta_v; do
      if [[ $meta_k == junit_phases && -n $meta_v ]]; then
        IFS=' ' read -r -a junit_phases <<<"$meta_v"
        break
      fi
    done <<<"$meta_src"
  fi
  if ((${#junit_phases[@]} == 0)); then
    junit_phases=(nextest-t3 ts-python visual-docs docker-sinks lazyfs-smoke counts-deep perf daemon-soak swarm-dst-proptest heavy-stress constrained-shuffled)
  fi
  for p in "${junit_phases[@]}"; do
    if [[ -f "$t3_junit_dir/$p/phase-exit.json" ]]; then
      found+=("$p")
    fi
  done
  if ((${#found[@]} > 0)); then
    printf '%s\n' "${found[*]}"
    return 0
  fi
  return 1
}

# Persists `target/t3-junit/<phase>/phase-env.json` with the phase's cgroup
# CPU/memory limits and optional `order_seed` so `triage-from-junit` can replay
# failures under matching constraints.
write_phase_env_json() {
  local phase=$1
  local dest="$t3_junit_dir/$phase"
  if [[ $phase == constrained-shuffled && -f $dest/phase-env.json ]]; then
    return 0
  fi
  local allowed_cpus="${GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS:-${GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOWED_CPUS:-}}"
  local mem_high=""
  local mem_gb="${GOODFETCH_GATE_RUNTIME_LAUNCHER_MEMORY_HIGH_GB:-${GOODFETCH_T3_MEMORY_HIGH_GB:-${GOODFETCH_GATE_MEMORY_HIGH_GB:-}}}"
  if [[ -n $mem_gb ]]; then
    if [[ $mem_gb =~ ^[0-9]+$ ]]; then
      mem_high="${mem_gb}G"
    else
      mem_high="$mem_gb"
    fi
  fi
  local order_seed="${phase_order_seed:-${GOODFETCH_ORDER_SEED:-}}"
  if ! [[ $order_seed =~ ^[0-9]+$ ]]; then
    order_seed=""
  fi
  local detect_async_leaks="${GOODFETCH_DETECT_ASYNC_LEAKS:-}"
  if [[ $detect_async_leaks != 1 && $detect_async_leaks != 0 ]]; then
    detect_async_leaks=""
  fi
  if [[ -z $allowed_cpus && -z $mem_high && -z $order_seed && -z $detect_async_leaks ]]; then
    return 0
  fi
  mkdir -p "$dest" || return 1
  local tmp="$dest/phase-env.json.tmp.$$"
  if ! perl -e '
    use strict;
    use warnings;
    my ($cpus, $mem, $seed, $detect_leaks) = @ARGV;
    sub json_str {
      my ($s) = @_;
      $s =~ s/\\/\\\\/g;
      $s =~ s/"/\\"/g;
      $s =~ s/\n/\\n/g;
      $s =~ s/\r/\\r/g;
      $s =~ s/\t/\\t/g;
      return qq{"$s"};
    }
    my @parts;
    push @parts, "  \"allowed_cpus\": " . json_str($cpus) if defined $cpus && $cpus ne "";
    push @parts, "  \"memory_high\": " . json_str($mem) if defined $mem && $mem ne "";
    push @parts, "  \"order_seed\": $seed" if defined $seed && $seed =~ /^[0-9]+$/;
    if (defined $detect_leaks && $detect_leaks eq "1") {
      push @parts, "  \"detect_async_leaks\": true";
    } elsif (defined $detect_leaks && $detect_leaks eq "0") {
      push @parts, "  \"detect_async_leaks\": false";
    }
    print "{\n" . join(",\n", @parts) . "\n}\n";
  ' "$allowed_cpus" "$mem_high" "$order_seed" "$detect_async_leaks" >"$tmp"; then
    rm -f "$tmp"
    return 1
  fi
  if ! mv -f "$tmp" "$dest/phase-env.json"; then
    rm -f "$tmp"
    return 1
  fi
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
      move_nextest_profile_junit "t3" "$dest" || return 1
      ;;
    docker-sinks)
      move_nextest_profile_junit "container" "$dest" || return 1
      ;;
    lazyfs-smoke)
      move_nextest_profile_junit "ci" "$dest" || return 1
      ;;
    ts-python)
      move_dir_junits "$root/target/junit" "$dest" || return 1
      ;;
    visual-docs)
      move_dir_junits "$root/target/visual-image/junit" "$dest" || return 1
      move_dir_junits "$root/target/junit" "$dest" || return 1
      ;;
    swarm-dst-proptest)
      move_nextest_profile_junit "t3" "$dest" || return 1
      move_nextest_profile_junit "quick" "$dest" || return 1
      move_nextest_profile_junit "default" "$dest" || return 1
      move_nextest_profile_junit "ci" "$dest" || return 1
      for report in "$xtask_target_root"/nextest/simulation-seed-*/junit.xml "$root"/target/nextest/simulation-seed-*/junit.xml; do
        [[ -f $report ]] || continue
        profile=$(basename "$(dirname "$report")") || return 1
        mkdir -p "$dest" || return 1
        cp "$report" "$dest/nextest-$profile.xml" || return 1
        rm -f "$report" || return 1
      done
      move_dir_junits "$root/target/junit" "$dest" || return 1
      ;;
    heavy-stress)
      move_nextest_profile_junit "ci" "$dest" || return 1
      move_dir_junits "$root/target/junit" "$dest" || return 1
      ;;
    constrained-shuffled)
      for report in "$xtask_target_root"/nextest/*/junit.xml "$root"/target/nextest/*/junit.xml; do
        [[ -f $report ]] || continue
        profile=$(basename "$(dirname "$report")") || return 1
        mkdir -p "$dest" || return 1
        cp "$report" "$dest/nextest-$profile.xml" || return 1
        rm -f "$report" || return 1
      done
      move_dir_junits "$root/target/junit" "$dest" || return 1
      ;;
    counts-deep | perf)
      move_dir_junits "$xtask_target_root/junit/$phase" "$dest" || return 1
      move_dir_junits "$root/target/junit/$phase" "$dest" || return 1
      ;;
    journeys | conformance | fuzz-32 | fuzz-build | fuzz-run | junit-scan)
      ;;
  esac
  if [[ $phase != junit-scan ]]; then
    write_phase_env_json "$phase" || return 1
  fi
}

# Emits a minimal JUnit XML for metrology phases (`counts-deep`, `perf`) when
# the phase did not emit its own JUnit report, so `results ingest` records the
# metrology outcome (#4457).
emit_metrology_junit_if_missing() {
  local phase=$1
  local status=$2
  case "$phase" in
    counts-deep | perf) ;;
    *) return 0 ;;
  esac
  local dest="$t3_junit_dir/$phase"
  if [[ -d $dest ]] && find "$dest" -type f -name '*.xml' -print -quit | grep -q .; then
    return 0
  fi
  mkdir -p "$dest"
  local out_file="$dest/metrology-$phase.xml"
  if [[ -n ${GOODFETCH_XTASK_BIN:-} && -x ${GOODFETCH_XTASK_BIN:-} ]]; then
    if "$GOODFETCH_XTASK_BIN" gate t3 write-metrology-junit \
      --phase "$phase" --status "$status" --out "$out_file" 2>/dev/null &&
      [[ -s $out_file ]]; then
      return 0
    fi
  fi
  if ((status == 0)); then
    cat >"$out_file" <<EOF
<testsuites tests="1" failures="0">
  <testsuite name="t3.metrology" tests="1" failures="0">
    <testcase classname="t3.metrology" name="$phase" time="0"/>
  </testsuite>
</testsuites>
EOF
  else
    cat >"$out_file" <<EOF
<testsuites tests="1" failures="1">
  <testsuite name="t3.metrology" tests="1" failures="1">
    <testcase classname="t3.metrology" name="$phase" time="0">
      <failure message="T3 metrology phase $phase exited with status $status"/>
    </testcase>
  </testsuite>
</testsuites>
EOF
  fi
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
  local ignore_default_filter=${5:-false}
  local nextest_bin="${GOODFETCH_REAL_CARGO_NEXTEST:-cargo-nextest}"
  local args=(
    nextest run
    --binaries-metadata "$GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA"
    --cargo-metadata "$GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA"
    -P "$profile"
  )
  if [[ $ignore_default_filter == true ]]; then
    args+=(--ignore-default-filter)
  fi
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
  local quarantine_json="" nextest_skips="" skip_arg
  if [[ -n ${GOODFETCH_TEST_QUARANTINE_FILE:-} && -s ${GOODFETCH_TEST_QUARANTINE_FILE:-} ]]; then
    quarantine_json=$(cat "$GOODFETCH_TEST_QUARANTINE_FILE")
  else
    quarantine_json=$(run_xtask quarantine exclude)
  fi
  if [[ -n $quarantine_json ]]; then
    nextest_skips=$("$here/nextest-skips.sh" "$quarantine_json")
    while IFS= read -r skip_arg; do
      [[ -z $skip_arg ]] || args+=("$skip_arg")
    done <<<"$nextest_skips"
  fi
  t3_run_cmd "${T3_CMD_TIMEOUT_S:-0}" "$nextest_bin" "${args[@]}"
}

# Maps split fuzz phases (`fuzz-build`, `fuzz-run`) onto the single canonical
# `PhaseCheckpoint` name `fuzz-32` (`phase_checkpoint.rs` contract): checked on
# both stages and recorded only after a green `fuzz-run` (or legacy `fuzz-32`).
checkpoint_name_for_phase() {
  case "$1" in
    fuzz-build | fuzz-run) printf 'fuzz-32\n' ;;
    *) printf '%s\n' "$1" ;;
  esac
}

is_checkpoint_phase() {
  case "$1" in
    fuzz-32 | fuzz-build | fuzz-run)
      [[ $fuzz_mode != off ]]
      ;;
    counts-deep | perf | daemon-soak | swarm-dst-proptest | constrained-shuffled)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

should_record_checkpoint_phase() {
  case "$1" in
    fuzz-build) return 1 ;;
    *) is_checkpoint_phase "$1" ;;
  esac
}

resolve_perf_base() {
  local raw_base
  if [[ -n $last_green && $last_green != "$commit" ]]; then
    raw_base=$last_green
  else
    raw_base=HEAD~1
  fi
  git rev-parse --verify "${raw_base}^{commit}" 2>/dev/null || printf '%s' "$raw_base"
}

realized_fuzz_target_seconds() {
  if [[ $fuzz_mode == replay ]]; then
    printf '0\n'
  elif [[ -n ${GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS:-} ]]; then
    printf '%s\n' "$GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS"
  elif [[ -n ${GOODFETCH_FUZZ_TARGET_SECONDS:-} ]]; then
    printf '%s\n' "$GOODFETCH_FUZZ_TARGET_SECONDS"
  elif [[ $fuzz_mode == quick ]]; then
    printf '600\n'
  else
    # Keep self-contained (unit tests `eval` `checkpoint_name_for_phase..checkpoint_check`
    # with `root`/`gate_cores` unset) and match `ci/fuzz-nightly.sh` deep-mode
    # budget: `share = total / ceil(count / cpus)`.
    local total=${GOODFETCH_FUZZ_SECONDS:-3600}
    if [[ ! $total =~ ^[1-9][0-9]*$ ]]; then
      printf '%s\n' "$total"
      return 0
    fi
    local cpus=${GOODFETCH_FUZZ_CORES:-${gate_cores:-32}}
    if [[ ! $cpus =~ ^[1-9][0-9]*$ ]]; then
      cpus=32
    fi
    if [[ -n ${GOODFETCH_XTASK_BIN:-} && -x ${GOODFETCH_XTASK_BIN:-} ]]; then
      local meta_out="" meta_k="" meta_v=""
      if meta_out=$("$GOODFETCH_XTASK_BIN" gate t3 phase-meta \
        --fuzz-mode "$fuzz_mode" --cpus "$cpus" --fuzz-seconds "$total" 2>/dev/null); then
        while IFS='=' read -r meta_k meta_v; do
          if [[ $meta_k == fuzz_target_seconds && $meta_v =~ ^[0-9]+$ ]]; then
            printf '%s\n' "$meta_v"
            return 0
          fi
        done <<<"$meta_out"
      fi
    fi
    local target_count=0 manifest name
    if [[ -n ${root:-} ]] && git -C "$root" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
      while IFS= read -r manifest; do
        [[ -f "$root/$manifest" ]] || continue
        grep -q '^cargo-fuzz = true' "$root/$manifest" || continue
        while IFS= read -r name; do
          if [[ -n $name ]]; then
            target_count=$((target_count + 1))
          fi
        done < <(awk '/^\[\[bin\]\]/ { bin = 1; next } /^\[/ { bin = 0 }
          bin && /^name *= *"/ { sub(/^name *= *"/, ""); sub(/".*/, ""); print }' "$root/$manifest")
      done < <(git -C "$root" ls-files -- 'fuzz/Cargo.toml' '*/fuzz/Cargo.toml')
    fi
    if ((target_count == 0)); then
      target_count=33
    fi
    local rounds=$(((target_count + cpus - 1) / cpus))
    local share=$((total / rounds))
    if ((share >= 1)); then
      printf '%s\n' "$share"
    else
      printf '0\n'
    fi
  fi
}

checkpoint_extra_env() {
  local ck_phase
  ck_phase=$(checkpoint_name_for_phase "$1")
  case "$ck_phase" in
    fuzz-32)
      local fuzz_secs
      fuzz_secs=$(realized_fuzz_target_seconds)
      printf 'GOODFETCH_FUZZ_MODE=%s\nGOODFETCH_FUZZ_TARGET_SECONDS=%s' "$fuzz_mode" "$fuzz_secs"
      ;;
    perf)
      local resolved_perf_base
      resolved_perf_base=$(resolve_perf_base)
      printf 'GOODFETCH_T3_PERF_MODE=%s\nGOODFETCH_PERF_BASE=%s' "$perf_mode" "$resolved_perf_base"
      ;;
    swarm-dst-proptest)
      printf 'PROPTEST_CASES=%s' "${PROPTEST_CASES:-256}"
      ;;
    *) ;;
  esac
}

checkpoint_env() {
  local extra filtered_vars line key extra_keys nl=$'\n'
  extra=$(checkpoint_extra_env "$1")
  if [[ -n $extra && -n $gate_vars ]]; then
    extra_keys=$nl
    while IFS= read -r line; do
      [[ -n $line ]] || continue
      extra_keys="${extra_keys}${line%%=*}${nl}"
    done <<<"$extra"
    filtered_vars=""
    while IFS= read -r line; do
      [[ -n $line ]] || continue
      key=${line%%=*}
      if [[ $extra_keys == *"${nl}${key}${nl}"* ]]; then
        continue
      fi
      filtered_vars="${filtered_vars:+$filtered_vars$nl}$line"
    done <<<"$gate_vars"
    if [[ -n $filtered_vars ]]; then
      printf '%s\n%s\n' "$filtered_vars" "$extra"
    else
      printf '%s\n' "$extra"
    fi
  elif [[ -n $extra ]]; then
    printf '%s\n' "$extra"
  else
    printf '%s' "$gate_vars"
  fi
}

checkpoint_check() {
  local phase=$1
  local ck_phase
  ck_phase=$(checkpoint_name_for_phase "$phase")
  local dest="$t3_junit_dir/$ck_phase"
  local ck_env
  ck_env=$(checkpoint_env "$phase")
  local args=(
    gate phase-checkpoint check
    --records "$records"
    --head "$commit"
    --mode "$mode"
    --phase "$ck_phase"
    --environment "$ck_env"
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
  local ck_phase
  ck_phase=$(checkpoint_name_for_phase "$phase")
  local dest="$t3_junit_dir/$ck_phase"
  local ck_env
  ck_env=$(checkpoint_env "$phase")
  local args=(
    gate phase-checkpoint record
    --records "$records"
    --head "$commit"
    --mode "$mode"
    --phase "$ck_phase"
    --environment "$ck_env"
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
# When running under `xtask gate t3 schedule`, emits a deferred JSONL record so
# `StepExecutor::record()` writes `subblocks.tsv` strictly serially.
record_t3_phase() {
  local phase=$1
  shift
  if [[ -n ${GOODFETCH_GATE_RUNTIME_T3_DEFER_RECORD_FILE:-} ]]; then
    emit_deferred_phase_record "$phase" "$@"
    return 0
  fi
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
  local budget=${1:-300}
  if [[ -f "$t3_listings_dir/nextest.json" && -f "$t3_listings_dir/vitest.json" && -f "$t3_listings_dir/pytest.json" ]]; then
    return 0
  fi
  t3_run_cmd "$budget" "$GOODFETCH_XTASK_BIN" journeys listings --out "$t3_listings_dir" \
    --cargo-profile "$GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE"
}

# Returns 0 if whitespace-delimited list `$1` contains token `$2`.
list_contains_token() {
  local list=$1 needle=$2 tok
  for tok in $list; do
    if [[ $tok == "$needle" ]]; then
      return 0
    fi
  done
  return 1
}

# Returns 0 if nextest producer target `$1` (crate `$2`) was reused in whole
# via L1 (`reused_count > 0` and absent from `missing_targets`/`missing_crates`)
# or in part via L2 (`exclude_expr` omitting tests in that target/crate).
nextest_producer_reused() {
  local target_id=$1 crate_name=$2 reused_count=$3 missing_targets=$4 missing_crates=$5 exclude_expr=$6
  if [[ $reused_count =~ ^[0-9]+$ ]] && ((reused_count > 0)); then
    if [[ -n $missing_targets ]]; then
      if ! list_contains_token "$missing_targets" "$target_id" &&
        ! list_contains_token "$missing_targets" "$crate_name"; then
        return 0
      fi
    elif [[ -n $missing_crates ]]; then
      if ! list_contains_token "$missing_crates" "$crate_name"; then
        return 0
      fi
    else
      return 0
    fi
  fi
  if [[ -n $exclude_expr ]]; then
    if [[ $exclude_expr != *"binary_id("* && $exclude_expr != *"package("* ]]; then
      return 0
    fi
    if [[ $exclude_expr == *"$target_id"* || $exclude_expr == *"package(=$crate_name)"* ]]; then
      return 0
    fi
  fi
  return 1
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
    nextest_journeys_reused=true
    nextest_conformance_reused=true
    mkdir -p "$t3_meta_dir"
    : >"$t3_meta_dir/nextest_t3_reused.flag"
    : >"$t3_meta_dir/nextest_journeys_reused.flag"
    : >"$t3_meta_dir/nextest_conformance_reused.flag"
    phase_was_reused=true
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
    mkdir -p "$t3_meta_dir"
    : >"$t3_meta_dir/nextest_t3_reused.flag"
    # N-12 (#4489): Track reuse per producer carrier so partial reuse of
    # unrelated crates does not disable `--require-result-documents` or
    # `--require-case-logs` for fresh Journey / Conformance producers.
    if nextest_producer_reused "goodfetch-collie::it" "goodfetch-collie" "$reused" "$missing_targets" "$missing_crates" "$exclude_expr" ||
      nextest_producer_reused "goodfetch-foxhound::it" "goodfetch-foxhound" "$reused" "$missing_targets" "$missing_crates" "$exclude_expr" ||
      nextest_producer_reused "goodfetch-conformance::it" "goodfetch-conformance" "$reused" "$missing_targets" "$missing_crates" "$exclude_expr"; then
      nextest_journeys_reused=true
      : >"$t3_meta_dir/nextest_journeys_reused.flag"
    fi
    if nextest_producer_reused "goodfetch-collie::it" "goodfetch-collie" "$reused" "$missing_targets" "$missing_crates" "$exclude_expr" ||
      nextest_producer_reused "goodfetch-foxhound::it" "goodfetch-foxhound" "$reused" "$missing_targets" "$missing_crates" "$exclude_expr" ||
      nextest_producer_reused "goodfetch-collie-client::it" "goodfetch-collie-client" "$reused" "$missing_targets" "$missing_crates" "$exclude_expr"; then
      nextest_conformance_reused=true
      : >"$t3_meta_dir/nextest_conformance_reused.flag"
    fi
  fi

  local status=0 snap_rc=0
  T3_CMD_TIMEOUT_S="$(phase_timeout_seconds "nextest-t3")" \
    run_prebuilt_nextest "t3" "$filter_expr" "$missing_targets" "$allow_no_tests" || status=$?
  snapshot_phase_junit "nextest-t3" || snap_rc=$?
  if ((snap_rc != 0)); then
    echo "error: failed to snapshot JUnit files for T3 phase nextest-t3 (exit $snap_rc)" >&2
    ((status != 0)) || status=$snap_rc
    return "$status"
  fi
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
    mkdir -p "$t3_meta_dir"
    : >"$t3_meta_dir/ts_python_reused.flag"
    phase_was_reused=true
    echo "=== T3 phase ts-python: reused ($reason) ==="
    return 0
  fi

  local status=0
  local ds_rc=0
  local runner_budget
  runner_budget=$(phase_timeout_seconds "ts-python")

  # H7-T3: Build docs-site + extract docs samples ONCE before spawning
  # Vitest, Playwright, and pytest concurrently with partitioned worker grants.
  t3_run_cmd 600 "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" docs-site-build || status=$?
  if ((status == 0)); then
    # Proportional ~5:1.5:1.5 worker split from granted cores `gate_cores`
    # (at C=24 -> 15 Playwright, 4 Vitest, 5 pytest; at C=32 -> 20 Playwright,
    # 5 Vitest, 7 pytest; floor >= 1 each, sum <= C when C >= 3), preserving any
    # explicit `GOODFETCH_GATE_RUNTIME_GRANT_*` overrides from the caller.
    local pw_workers=$(((gate_cores * 5) / 8))
    local vt_workers=$((gate_cores / 6))
    ((pw_workers >= 1)) || pw_workers=1
    ((vt_workers >= 1)) || vt_workers=1
    local py_workers=$((gate_cores - pw_workers - vt_workers))
    ((py_workers >= 1)) || py_workers=1
    if [[ -n ${GOODFETCH_GATE_RUNTIME_T3_CALLER_PLAYWRIGHT_WORKERS:-} ]]; then
      pw_workers=$GOODFETCH_GATE_RUNTIME_T3_CALLER_PLAYWRIGHT_WORKERS
    fi
    if [[ -n ${GOODFETCH_GATE_RUNTIME_T3_CALLER_VITEST_WORKERS:-} ]]; then
      vt_workers=$GOODFETCH_GATE_RUNTIME_T3_CALLER_VITEST_WORKERS
    fi
    if [[ -n ${GOODFETCH_GATE_RUNTIME_T3_CALLER_PYTEST_WORKERS:-} ]]; then
      py_workers=$GOODFETCH_GATE_RUNTIME_T3_CALLER_PYTEST_WORKERS
    fi
    echo "T3 ts-python concurrent runners: vitest=$vt_workers playwright=$pw_workers pytest=$py_workers (cores=$gate_cores)"

    local vt_pid="" pw_pid="" py_pid="" vt_rc=0 pw_rc=0 py_rc=0
    t3_install_signal_trap
    if $interrupted; then
      status=143
    else
      t3_run_cmd "$runner_budget" env \
        GOODFETCH_DOCS_SITE_PREBUILT=1 \
        GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK=1 \
        "GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS=$vt_workers" \
        "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" \
        test pre-merge --shuffled-all --vitest-only &
      vt_pid=$!
      t3_active_cmd_pids=("$vt_pid")

      t3_run_cmd "$runner_budget" env \
        GOODFETCH_DOCS_SITE_PREBUILT=1 \
        GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK=1 \
        "GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS=$pw_workers" \
        "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" \
        test pre-merge --shuffled-all --playwright-only &
      pw_pid=$!
      t3_active_cmd_pids=("$vt_pid" "$pw_pid")

      t3_run_cmd "$runner_budget" env \
        GOODFETCH_DOCS_SITE_PREBUILT=1 \
        GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK=1 \
        "GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS=$py_workers" \
        "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" \
        test pre-merge --shuffled-all --pytest-only &
      py_pid=$!
      t3_active_cmd_pids=("$vt_pid" "$pw_pid" "$py_pid")

      # M4/D11: Check `$interrupted` and forward SIGTERM before every blocking
      # `wait` so single-PID SIGTERM / `--serial` terminates promptly instead
      # of hanging on the remaining sibling runners. Prune each PID once its
      # non-interrupted `wait` completes so a reaped PID is never signaled or
      # spun on if recycled.
      if $interrupted; then
        t3_signal_active_pids
      else
        wait "$vt_pid" || vt_rc=$?
        if ! $interrupted; then
          t3_remove_active_pid "$vt_pid"
        fi
      fi
      if $interrupted; then
        t3_signal_active_pids
      else
        wait "$pw_pid" || pw_rc=$?
        if ! $interrupted; then
          t3_remove_active_pid "$pw_pid"
        fi
      fi
      if $interrupted; then
        t3_signal_active_pids
      else
        wait "$py_pid" || py_rc=$?
        if ! $interrupted; then
          t3_remove_active_pid "$py_pid"
        fi
      fi
      if $interrupted; then
        t3_signal_active_pids
        local drain_pid drain_rc
        for drain_pid in ${t3_active_cmd_pids[@]+"${t3_active_cmd_pids[@]}"}; do
          while true; do
            drain_rc=0
            wait "$drain_pid" 2>/dev/null || drain_rc=$?
            # Exit 127 means `drain_pid` is already reaped (not a child of this
            # shell); stop immediately instead of spinning on a recycled PID.
            if ((drain_rc == 127)) || ! kill -0 "$drain_pid" 2>/dev/null; then
              t3_remove_active_pid "$drain_pid"
              break
            fi
          done
        done
        ((vt_rc != 0)) || vt_rc=143
      fi
      t3_active_cmd_pids=()

      status=$(t3_combine_runner_exit "$status" "$vt_rc")
      status=$(t3_combine_runner_exit "$status" "$pw_rc")
      status=$(t3_combine_runner_exit "$status" "$py_rc")
    fi

    if ((vt_rc == 0 && py_rc == 0)) && [[ -f "$root/target/docs-samples/manifest.json" ]]; then
      local docs_check_args=(docs-samples check)
      if [[ -f "$root/target/docs-site/language-check.json" ]]; then
        docs_check_args+=(--language-check "$root/target/docs-site/language-check.json")
      fi
      local counts_dir="${GOODFETCH_DOCS_SAMPLES_COUNTS_DIR:-$root/target/docs-samples-counts}"
      local count_file
      for count_file in "$counts_dir"/*.json; do
        if [[ -f $count_file ]]; then
          docs_check_args+=(--runner-counts "$count_file")
        fi
      done
      docs_check_args+=(--expected-runner vitest --expected-runner pytest)
      ds_rc=0
      t3_run_cmd 300 "$GOODFETCH_XTASK_BIN" "${docs_check_args[@]}" || ds_rc=$?
      status=$(t3_combine_runner_exit "$status" "$ds_rc")
    fi
  fi

  local snap_rc=0
  snapshot_phase_junit "ts-python" || snap_rc=$?
  if ((snap_rc != 0)); then
    echo "error: failed to snapshot JUnit files for T3 phase ts-python (exit $snap_rc)" >&2
    ((status != 0)) || status=$snap_rc
    return "$status"
  fi
  local record_status=$status
  if ((ds_rc != 0)); then
    # L-05: A failing `docs-samples check` (typically exit 1) must never pass a
    # promotable test-failure code to `phase-record`, or passing SDK packages
    # would enter signed L1 and let the next run reuse & skip the check.
    record_status=$(t3_combine_runner_exit "$status" 2)
  fi
  record_t3_phase "ts-python" "$record_status" "$dest"
  return "$status"
}

run_journeys() {
  # Every active Journey test already executed in Phases 1 (`nextest-t3`) and
  # 2 (`ts-python`). Phase 3 runs a verification-only pass checking catalog
  # integrity, carrier listings, Phases 1-2 JUnit coverage/pass status, and
  # Journey result documents (`target/result-documents/`).
  local budget status=0
  budget=$(phase_timeout_seconds "journeys")
  ensure_t3_listings "$budget" || status=$?
  if ((status == 0)); then
    t3_run_cmd "$budget" "$GOODFETCH_XTASK_BIN" journeys check --listings "$t3_listings_dir" || status=$?
  fi
  local verify_args=(
    gate t3 verify-journeys
    --listings "$t3_listings_dir"
    --junit "$t3_junit_dir/nextest-t3"
    --junit "$t3_junit_dir/ts-python"
    --result-documents "$GOODFETCH_TEST_RESULT_DOCUMENTS"
  )
  if ! $nextest_journeys_reused && ! $ts_python_reused; then
    verify_args+=(--require-result-documents)
  fi
  local missing_listings=() listing_file
  for listing_file in nextest.json vitest.json pytest.json; do
    [[ -f "$t3_listings_dir/$listing_file" ]] || missing_listings+=("$listing_file")
  done
  if ((${#missing_listings[@]} > 0)); then
    echo "error: T3 journeys verification failed closed: missing expected listing JSON file(s) in $t3_listings_dir: ${missing_listings[*]}" >&2
    ((status != 0)) || status=1
  else
    t3_run_cmd "$budget" "$GOODFETCH_XTASK_BIN" "${verify_args[@]}" || {
      local vj_rc=$?
      ((status != 0)) || status=$vj_rc
    }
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
    t3_run_cmd "$(phase_timeout_seconds "visual-docs")" "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" visual || vs=$?
    local snap_rc=0
    snapshot_phase_junit "visual-docs" || snap_rc=$?
    if ((snap_rc != 0)); then
      echo "error: failed to snapshot JUnit files for T3 phase visual-docs (exit $snap_rc)" >&2
      ((vs != 0)) || vs=$snap_rc
    else
      record_t3_phase "visual" "$vs" "$dest"
    fi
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
    t3_run_cmd "$(phase_timeout_seconds "visual-docs")" "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" lint-documents || ls=$?
    record_t3_phase "lint-docs" "$ls" ""
    if ((ls != 0 && s == 0)); then
      s=$ls
    fi
  fi
  if [[ $v_action == reuse && $l_action == reuse ]]; then
    phase_was_reused=true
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
    phase_was_reused=true
    echo "=== T3 phase docker-sinks: reused ($reason) ==="
    return 0
  fi

  local allow_no_tests=false
  if [[ $reused =~ ^[0-9]+$ ]] && ((reused > 0)); then
    allow_no_tests=true
  fi

  local status=0 snap_rc=0
  T3_CMD_TIMEOUT_S="$(phase_timeout_seconds "docker-sinks")" \
    run_prebuilt_nextest "container" "$exclude_expr" "$missing_targets" "$allow_no_tests" || status=$?
  snapshot_phase_junit "docker-sinks" || snap_rc=$?
  if ((snap_rc != 0)); then
    echo "error: failed to snapshot JUnit files for T3 phase docker-sinks (exit $snap_rc)" >&2
    ((status != 0)) || status=$snap_rc
    return "$status"
  fi
  record_t3_phase "docker-sinks" "$status" "$dest" "$missing_crates" "" "$missing_targets"
  return "$status"
}

# S1: Runs `lazyfs::` power-cut crash-testing smoke when a LazyFS binary and
# `/dev/fuse` are present on the host, scoping `GOODFETCH_TEST_SUITE=release`
# strictly to this single command so `Suite::from_env()` passes without
# expanding any other T3 phase.
run_lazyfs_smoke() {
  local lazyfs_bin="${GOODFETCH_LAZYFS:-}"
  if [[ -z $lazyfs_bin ]]; then
    local xdg_data=""
    if [[ -n ${XDG_DATA_HOME:-} ]]; then
      xdg_data="$XDG_DATA_HOME"
    elif [[ -n ${HOME:-} ]]; then
      xdg_data="$HOME/.local/share"
    fi
    if [[ -n $xdg_data && -x "$xdg_data/goodfetch/lazyfs/bin/lazyfs" ]]; then
      lazyfs_bin="$xdg_data/goodfetch/lazyfs/bin/lazyfs"
    elif [[ -x "$root/target/lazyfs/bin/lazyfs" ]]; then
      lazyfs_bin="$root/target/lazyfs/bin/lazyfs"
    fi
  fi
  local fuse_dev="${GOODFETCH_T3_FUSE_DEV:-/dev/fuse}"
  local missing_reason=""
  if [[ -z $lazyfs_bin || ! -x $lazyfs_bin ]]; then
    missing_reason="lazyfs binary unavailable"
  elif [[ ! -e $fuse_dev ]]; then
    missing_reason="$fuse_dev unavailable"
  elif ! command -v fusermount3 >/dev/null 2>&1 && ! command -v fusermount >/dev/null 2>&1; then
    missing_reason="fusermount3/fusermount unavailable"
  fi
  if [[ -n $missing_reason ]]; then
    if [[ $mode == quiet-window && $(uname -s) == Linux ]] && ! $allow_partial; then
      echo "error: T3 phase lazyfs-smoke requires LazyFS, $fuse_dev, and fusermount in Linux quiet-window mode ($missing_reason; pass --allow-partial to skip — partial runs never update t3-state.json)" >&2
      return 1
    fi
    phase_was_skipped=true
    mark_partial_scope "lazyfs-smoke skipped ($missing_reason)"
    echo "=== T3 phase lazyfs-smoke: skipped ($missing_reason) ==="
    return 0
  fi
  echo "T3 lazyfs-smoke: running lazyfs:: with GOODFETCH_LAZYFS=$lazyfs_bin"
  GOODFETCH_LAZYFS="$lazyfs_bin" \
    GOODFETCH_TEST_SUITE=release \
    T3_CMD_TIMEOUT_S="$(phase_timeout_seconds "lazyfs-smoke")" \
    run_prebuilt_nextest "ci" 'kind(test) & test(/^lazyfs::/)' "" false true
}

run_conformance() {
  # Every Rust, TypeScript, and Python conformance suite already executed in
  # Phases 1 (`nextest-t3`) and 2 (`ts-python`). Phase 6 runs a verification-only
  # pass checking Client/MCP conformance declarations, Phases 1-2 JUnit
  # coverage/pass status, and Client conformance case logs (`target/case-logs/`).
  local budget status=0
  budget=$(phase_timeout_seconds "conformance")
  ensure_t3_listings "$budget" || status=$?
  if ((status == 0)); then
    t3_run_cmd "$budget" "$GOODFETCH_XTASK_BIN" clients check --listings "$t3_listings_dir" || status=$?
  fi
  t3_run_cmd "$budget" "$GOODFETCH_XTASK_BIN" mcp check || {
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
  if ! $nextest_conformance_reused && ! $ts_python_reused; then
    verify_args+=(--require-case-logs)
  fi
  local missing_listings=() listing_file
  for listing_file in vitest.json pytest.json; do
    [[ -f "$t3_listings_dir/$listing_file" ]] || missing_listings+=("$listing_file")
  done
  if ((${#missing_listings[@]} > 0)); then
    echo "error: T3 conformance verification failed closed: missing expected listing JSON file(s) in $t3_listings_dir: ${missing_listings[*]}" >&2
    ((status != 0)) || status=1
  else
    t3_run_cmd "$budget" "$GOODFETCH_XTASK_BIN" "${verify_args[@]}" || {
      local vc_rc=$?
      ((status != 0)) || status=$vc_rc
    }
  fi
  return "$status"
}

require_valgrind_for_phase() {
  local phase=$1
  local missing=()
  command -v valgrind >/dev/null 2>&1 || missing+=("valgrind")
  command -v gungraun-runner >/dev/null 2>&1 || missing+=("gungraun-runner")
  if [[ $phase == counts-deep && $(uname -s) == Linux ]]; then
    command -v strace >/dev/null 2>&1 || missing+=("strace")
  fi
  if ((${#missing[@]} == 0)); then
    return 0
  fi
  local missing_desc required_desc="valgrind and gungraun-runner"
  missing_desc=$(IFS=, ; printf '%s' "${missing[*]}")
  if [[ $phase == counts-deep && $(uname -s) == Linux ]]; then
    required_desc="valgrind, gungraun-runner, and strace"
  fi
  if [[ $mode == quiet-window && $(uname -s) == Linux ]] && ! $allow_partial; then
    echo "error: T3 phase $phase requires $required_desc in Linux quiet-window mode (missing: $missing_desc; pass --allow-partial to skip — partial runs never update t3-state.json)" >&2
    return 1
  fi
  phase_was_skipped=true
  mark_partial_scope "$phase skipped (missing: $missing_desc)"
  echo "=== T3 phase $phase: skipped (missing: $missing_desc) ==="
  return 2
}

run_counts_deep() {
  local vg_rc=0
  require_valgrind_for_phase "counts-deep" || vg_rc=$?
  if ((vg_rc == 2)); then
    return 0
  elif ((vg_rc != 0)); then
    return "$vg_rc"
  fi
  local strict_strace_env=()
  if [[ $mode == quiet-window && $(uname -s) == Linux ]] && ! $allow_partial; then
    strict_strace_env=(env GOODFETCH_COUNTS_REQUIRE_STRACE=1)
  fi
  t3_run_cmd "$(phase_timeout_seconds "counts-deep")" ${strict_strace_env[@]+"${strict_strace_env[@]}"} "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" counts --deep
}

run_perf() {
  local vg_rc=0
  require_valgrind_for_phase "perf" || vg_rc=$?
  if ((vg_rc == 2)); then
    return 0
  elif ((vg_rc != 0)); then
    return "$vg_rc"
  fi
  local perf_base
  perf_base=$(resolve_perf_base)
  if [[ $perf_mode == quick ]]; then
    t3_run_cmd "$(phase_timeout_seconds "perf")" "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" perf "$perf_base"
  else
    t3_run_cmd "$(phase_timeout_seconds "perf")" "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" perf --all "$perf_base"
  fi
}

run_daemon_soak() {
  T3_CMD_TIMEOUT_S="$(phase_timeout_seconds "daemon-soak")" \
    run_prebuilt_nextest "t3" 'binary_id(goodfetch-foxhound::it) & test(/^soak::/)'
}

# Verifies and logs the cgroup placement of a process spawned as `goodfetch-fuzz`
# via `sudo -n -u`, keeping the `#2564` user boundary intact without leaking
# secrets or failing on hosts without `sudo -n -u` configured.
log_fuzz_cgroup_placement() {
  local stage_label=$1
  local fuzz_user=${GOODFETCH_FUZZ_USER-goodfetch-fuzz}
  local self_cg="" fuzz_cg="" cg_status=""
  if [[ -r /proc/self/cgroup ]]; then
    self_cg=$(tr '\n' ' ' </proc/self/cgroup | sed 's/[[:space:]]*$//')
  fi
  if [[ -n $fuzz_user ]] && [[ $(uname -s) == Linux ]] && command -v sudo >/dev/null 2>&1; then
    if fuzz_cg=$(sudo -n -u "$fuzz_user" -- cat /proc/self/cgroup 2>/dev/null | tr '\n' ' ' | sed 's/[[:space:]]*$//'); then
      if [[ -n $self_cg && $fuzz_cg == "$self_cg" ]]; then
        cg_status="match"
      else
        cg_status="mismatch"
      fi
      echo "T3 fuzz cgroup check ($stage_label): user=$fuzz_user status=$cg_status cgroup=${fuzz_cg:-unknown} parent=${self_cg:-unknown}"
      if [[ $cg_status != match ]]; then
        echo "warning: T3 fuzz cgroup mismatch ($stage_label): user=$fuzz_user cgroup=${fuzz_cg:-unknown} parent=${self_cg:-unknown}" >&2
      fi
    else
      echo "T3 fuzz cgroup check ($stage_label): user=$fuzz_user probe unavailable (parent=${self_cg:-unknown})"
    fi
  elif [[ -n $self_cg ]]; then
    echo "T3 fuzz cgroup check ($stage_label): user=${fuzz_user:-current-user} cgroup=$self_cg"
  fi
}

run_fuzz_stage() {
  local stage=$1 phase_name=$2 rc=0
  if [[ $fuzz_mode == off ]]; then
    phase_was_skipped=true
    echo "PARTIAL T3: $phase_name skipped (--fuzz=off / --skip-fuzz)"
    return 0
  fi
  log_fuzz_cgroup_placement "$phase_name"
  if [[ $stage == all ]]; then
    T3_CMD_KILL_AFTER_S="$(phase_kill_after_seconds "$phase_name")" \
      t3_run_cmd "$(phase_timeout_seconds "$phase_name")" env \
      GOODFETCH_FUZZ_IN_T3=1 \
      "GOODFETCH_FUZZ_MODE=$fuzz_mode" \
      "GOODFETCH_FUZZ_LOG=${GOODFETCH_FUZZ_LOG:-$common/goodfetch-fuzz-corpora}" \
      "GOODFETCH_FUZZ_CORES=${GOODFETCH_FUZZ_CORES:-$gate_cores}" \
      "GOODFETCH_FUZZ_RECEIPT_PATH=$t3_junit_dir/$phase_name/fuzz-receipt.json" \
      "$here/fuzz-nightly.sh" "$commit" || rc=$?
  else
    local receipt_env=()
    if [[ $stage == run ]]; then
      receipt_env=("GOODFETCH_FUZZ_RECEIPT_PATH=$t3_junit_dir/$phase_name/fuzz-receipt.json")
    fi
    T3_CMD_KILL_AFTER_S="$(phase_kill_after_seconds "$phase_name")" \
      t3_run_cmd "$(phase_timeout_seconds "$phase_name")" env \
      GOODFETCH_FUZZ_IN_T3=1 \
      "GOODFETCH_FUZZ_MODE=$fuzz_mode" \
      "GOODFETCH_FUZZ_STAGE=$stage" \
      "GOODFETCH_FUZZ_LOG=${GOODFETCH_FUZZ_LOG:-$common/goodfetch-fuzz-corpora}" \
      "GOODFETCH_FUZZ_CORES=${GOODFETCH_FUZZ_CORES:-$gate_cores}" \
      ${receipt_env[@]+"${receipt_env[@]}"} \
      "$here/fuzz-nightly.sh" --stage "$stage" "$commit" || rc=$?
  fi
  if ((rc == 0)) && ! $interrupted && [[ $stage != build ]] && [[ $fuzz_mode == quick || $fuzz_mode == deep ]]; then
    mkdir -p "$t3_meta_dir"
    : >"$t3_meta_dir/fuzz_passed.flag"
  fi
  return "$rc"
}

run_fuzz_32() {
  run_fuzz_stage "all" "fuzz-32"
}

run_fuzz_build() {
  run_fuzz_stage "build" "fuzz-build"
}

run_fuzz_run() {
  run_fuzz_stage "run" "fuzz-run"
}

run_swarm_dst_proptest() {
  local s=0 raw_hex rotating_seed cases budget
  raw_hex=$(od -An -tx1 -N7 /dev/urandom 2>/dev/null | tr -d '[:space:]' || printf '%x' "$(date +%s)")
  rotating_seed=$((0x${raw_hex} & 0x1fffffffffffff))
  ((rotating_seed > 0)) || rotating_seed=1
  cases=${PROPTEST_CASES:-256}
  budget=$(phase_timeout_seconds "swarm-dst-proptest")
  echo "T3 Swarm DST + extended proptest rotating_seed=$rotating_seed PROPTEST_CASES=$cases"
  t3_run_cmd "$budget" env \
    GOODFETCH_SWARM_T3=1 \
    "GOODFETCH_SWARM_BASE_SEED=$rotating_seed" \
    "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" simulation || s=$?
  # H6: Run 100% of workspace `proptest!`, `prop_state_machine!`, and
  # `proptest_config()` tests (both unit and `tests/it/`) via prebuilt nextest
  # metadata, skipping ~12,000 non-proptest unit tests and eliminating Cargo.
  local proptest_filter="" pt_rc=0
  proptest_filter=$(run_xtask test-tiers --print-filter proptest) || pt_rc=$?
  if ((pt_rc != 0)); then
    echo "error: xtask test-tiers --print-filter proptest failed (exit $pt_rc)" >&2
    ((s != 0)) || s=$pt_rc
  elif [[ -n $proptest_filter && $proptest_filter != "none()" ]]; then
    PROPTEST_CASES="$cases" \
      GOODFETCH_PROPTEST_ROTATING=1 \
      GOODFETCH_TEST_SEED="$rotating_seed" \
      T3_CMD_TIMEOUT_S="$budget" \
      run_prebuilt_nextest "t3" "$proptest_filter" "" false true || {
        local nextest_rc=$?
        ((s != 0)) || s=$nextest_rc
      }
  fi
  return "$s"
}

run_heavy_stress() {
  local raw_base=${stress_base:-$last_green}
  if [[ -z $raw_base ]]; then
    echo "error: T3 heavy-stress has neither --stress-base nor last_green_commit; refusing silent HEAD~1 fallback (pass --stress-base <ref>)" >&2
    return 2
  fi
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
    phase_was_reused=true
    echo "=== T3 phase heavy-stress: reused ($reason) ==="
    return 0
  fi
  local status=0
  t3_run_cmd "$(phase_timeout_seconds "heavy-stress")" env \
    GOODFETCH_STRESS_TIER=t3 \
    "$just_bin" xtask_bin="$GOODFETCH_XTASK_BIN" stress "$base" || status=$?
  rm -rf "$xtask_target_root/stress-base" || true
  local snap_rc=0
  snapshot_phase_junit "heavy-stress" || snap_rc=$?
  if ((snap_rc != 0)); then
    echo "error: failed to snapshot JUnit files for T3 phase heavy-stress (exit $snap_rc)" >&2
    ((status != 0)) || status=$snap_rc
    return "$status"
  fi
  record_t3_phase "heavy-stress" "$status" "$dest" "" "$base"
  return "$status"
}

run_constrained_shuffled() {
  local seed="${GOODFETCH_ORDER_SEED:-}"
  if [[ -z $seed ]]; then
    local raw_hex
    raw_hex=$(od -An -tx1 -N7 /dev/urandom 2>/dev/null | tr -d '[:space:]' || printf '%x' "$(date +%s)")
    seed=$((0x${raw_hex} & 0x1fffffffffffff))
    ((seed > 0)) || seed=1
  fi
  phase_order_seed="$seed"
  local constrained_args=(--t3)
  if [[ $mode == quiet-window && $(uname -s) == Linux ]]; then
    constrained_args+=(--require-cgroup)
  fi
  if $allow_partial; then
    constrained_args+=(--allow-partial)
  fi
  if [[ -n ${t3_meta_dir:-} ]]; then
    constrained_args+=(--partial-scope-file "$t3_meta_dir/partial-scope.reasons")
  fi
  t3_run_cmd "$(phase_timeout_seconds "constrained-shuffled")" env \
    "GOODFETCH_ORDER_SEED=$seed" \
    "GOODFETCH_PHASE_ENV_PATH=$t3_junit_dir/constrained-shuffled/phase-env.json" \
    "$here/test-health/constrained.sh" "${constrained_args[@]}"
}

run_junit_scan() {
  local budget status=0
  budget=$(phase_timeout_seconds "junit-scan")
  local ingest_status="pass"
  if ((verdict != 0)) || { [[ -n ${GOODFETCH_GATE_RUNTIME_T3_PRIOR_VERDICT:-} ]] && [[ ${GOODFETCH_GATE_RUNTIME_T3_PRIOR_VERDICT} != 0 ]]; }; then
    ingest_status="fail"
  fi
  if find "$t3_junit_dir" -type f -name '*.xml' -print -quit | grep -q .; then
    local manifest_exit=0
    if [[ $ingest_status == fail ]]; then
      manifest_exit=${verdict:-1}
      ((manifest_exit != 0)) || manifest_exit=1
    fi
    local manifest_rc=0
    t3_run_cmd "$budget" "$GOODFETCH_XTASK_BIN" gate t3 write-junit-manifest \
      --junit-dir "$t3_junit_dir" --exit-status "$manifest_exit" || manifest_rc=$?
    if ((manifest_rc != 0)); then
      echo "error: failed to write canonical $t3_junit_dir/manifest.json (exit code $manifest_rc)" >&2
      status=$manifest_rc
    else
      local ingest_rc=0
      t3_run_cmd "$budget" "$GOODFETCH_XTASK_BIN" results ingest --local \
        --form t3 --tier t3 --status "$ingest_status" \
        --store "$results_dir" --junit "$t3_junit_dir" || ingest_rc=$?
      if ((ingest_rc != 0)); then
        echo "error: xtask results ingest failed with exit code $ingest_rc" >&2
        status=$ingest_rc
      fi
    fi
  else
    local ran_junit_phases=""
    if ran_junit_phases=$(junit_producing_phases_recorded); then
      echo "error: junit-scan found zero JUnit XML files under $t3_junit_dir after non-skipped JUnit-producing phase(s) ran: $ran_junit_phases" >&2
      status=1
    fi
  fi
  local scan_args=(results scan --store "$results_dir" --summary "$results_dir/t3-health-summary.md")
  if [[ -z ${GITHUB_TOKEN:-}${GH_TOKEN:-} ]]; then
    scan_args+=(--local-only)
  fi
  local scan_rc=0
  t3_run_cmd "$budget" "$GOODFETCH_XTASK_BIN" "${scan_args[@]}" || scan_rc=$?
  if ((scan_rc != 0 && status == 0)); then
    status=$scan_rc
  fi
  return "$status"
}

dispatch_phase() {
  case "$1" in
    nextest-t3) run_nextest_t3 ;;
    ts-python) run_ts_python ;;
    journeys) run_journeys ;;
    visual-docs) run_visual_docs ;;
    docker-sinks) run_docker_sinks ;;
    lazyfs-smoke) run_lazyfs_smoke ;;
    conformance) run_conformance ;;
    counts-deep) run_counts_deep ;;
    perf) run_perf ;;
    daemon-soak) run_daemon_soak ;;
    fuzz-32) run_fuzz_32 ;;
    fuzz-build) run_fuzz_build ;;
    fuzz-run) run_fuzz_run ;;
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
  local status=0 started elapsed start_utc end_utc
  local cg_dir="" cg_before="" cg_after="" cg_json="null"
  local mem_before="" mem_after="" mem_json="null"
  local log_file="$t3_logs_dir/$name.log"
  started=$(date -u +%s)
  start_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  phase_was_reused=false
  phase_was_skipped=false
  phase_order_seed=""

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
      if [[ $name == fuzz-32 || $name == fuzz-run ]] && [[ $fuzz_mode == quick || $fuzz_mode == deep ]]; then
        mkdir -p "$t3_meta_dir"
        : >"$t3_meta_dir/fuzz_passed.flag"
      fi
      if [[ $name != junit-scan ]]; then
        write_phase_exit_json "$name" 0
      fi
      end_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
      elapsed=$(($(date -u +%s) - started))
      append_phase_timing "$name" "$start_utc" "$end_utc" "$elapsed" 0 true false "" "null" "null"
      echo "=== T3 phase $name: reused same-commit PhaseCheckpoint at $commit (restored_junit_files=$ck_restored) ==="
      return 0
    fi
  fi

  echo "=== T3 phase $name: started at $start_utc (log: $log_file) ==="

  cg_dir=$(gate_resolve_cgroup_dir)
  cg_before=$(gate_sample_cgroup_snapshot "$cg_dir")
  mem_before=$(t3_sample_memory_stat "$cg_dir")
  active_phase="$name"
  dispatch_phase "$name" >"$log_file" 2>&1 || status=$?
  cg_after=$(gate_sample_cgroup_snapshot "$cg_dir")
  mem_after=$(t3_sample_memory_stat "$cg_dir")
  cg_json=$(gate_format_step_cgroup "$cg_before" "$cg_after")
  mem_json=$(t3_format_memory_stat "$mem_before" "$mem_after")
  if [[ $name != junit-scan ]]; then
    local snap_rc=0
    snapshot_phase_junit "$name" || snap_rc=$?
    if ((snap_rc != 0)); then
      echo "error: failed to snapshot JUnit files for T3 phase $name (exit $snap_rc)" >&2
      if ((status == 0)); then
        status=$snap_rc
      fi
    fi
    if ! $phase_was_skipped; then
      emit_metrology_junit_if_missing "$name" "$status"
      local exit_rec_rc=0
      write_phase_exit_json "$name" "$status" || exit_rec_rc=$?
      if ((exit_rec_rc != 0)); then
        echo "error: failed to write phase exit receipt for T3 phase $name (exit $exit_rec_rc)" >&2
        if ((status == 0)); then
          status=$exit_rec_rc
        fi
      fi
    fi
  fi
  active_phase=""
  if should_record_checkpoint_phase "$name" && ((status == 0)) && ! $phase_was_skipped && ! $interrupted && ! $no_resume; then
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

  end_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  elapsed=$(($(date -u +%s) - started))
  append_phase_timing "$name" "$start_utc" "$end_utc" "$elapsed" "$status" "$phase_was_reused" "$phase_was_skipped" "$log_file" "$cg_json" "$mem_json"
  echo "=== T3 phase $name: ended after ${elapsed}s with exit status $status ==="
  if ((status != 0)); then
    if [[ -s $log_file ]]; then
      cat "$log_file" >&2
    fi
    failed_phases+=("$name:$status")
    if ((verdict == 0)); then
      verdict=$status
    fi
  fi
}

# Executes a single T3 phase for `ci/t3-run.sh --run-phase <name>`, writing
# stdout/stderr directly for `xtask gate t3 schedule` (preserving live `perf`
# tail marker teeing), deferring checkpoint/sub-block writes to JSONL, and
# emitting `GOODFETCH_GATE_RUNTIME_T3_PHASE_META_FILE`.
run_single_phase() {
  local name=$1
  local status=0
  local cg_dir="" cg_before="" cg_after="" cg_json="null"
  local mem_before="" mem_after="" mem_json="null"
  local lane_psi=""
  phase_was_reused=false
  phase_was_skipped=false
  phase_order_seed=""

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
      if [[ $name == fuzz-32 || $name == fuzz-run ]] && [[ $fuzz_mode == quick || $fuzz_mode == deep ]]; then
        mkdir -p "$t3_meta_dir"
        : >"$t3_meta_dir/fuzz_passed.flag"
      fi
      if [[ $name != junit-scan ]]; then
        write_phase_exit_json "$name" 0
      fi
      echo "=== T3 phase $name: reused same-commit PhaseCheckpoint at $commit (restored_junit_files=$ck_restored) ==="
      write_phase_meta_file true false "null" "null" ""
      return 0
    fi
  fi

  cg_dir=$(gate_resolve_cgroup_dir)
  cg_before=$(gate_sample_cgroup_snapshot "$cg_dir")
  mem_before=$(t3_sample_memory_stat "$cg_dir")
  active_phase="$name"
  dispatch_phase "$name" || status=$?
  cg_after=$(gate_sample_cgroup_snapshot "$cg_dir")
  mem_after=$(t3_sample_memory_stat "$cg_dir")
  lane_psi=$(t3_sample_lane_psi_avg10 "$cg_dir")
  cg_json=$(gate_format_step_cgroup "$cg_before" "$cg_after")
  mem_json=$(t3_format_memory_stat "$mem_before" "$mem_after")
  if [[ $name != junit-scan ]]; then
    local snap_rc=0
    snapshot_phase_junit "$name" || snap_rc=$?
    if ((snap_rc != 0)); then
      echo "error: failed to snapshot JUnit files for T3 phase $name (exit $snap_rc)" >&2
      if ((status == 0)); then
        status=$snap_rc
      fi
    fi
    if ! $phase_was_skipped; then
      emit_metrology_junit_if_missing "$name" "$status"
      local exit_rec_rc=0
      write_phase_exit_json "$name" "$status" || exit_rec_rc=$?
      if ((exit_rec_rc != 0)); then
        echo "error: failed to write phase exit receipt for T3 phase $name (exit $exit_rec_rc)" >&2
        if ((status == 0)); then
          status=$exit_rec_rc
        fi
      fi
    fi
  fi
  active_phase=""

  if should_record_checkpoint_phase "$name" && ((status == 0)) && ! $phase_was_skipped && ! $interrupted && ! $no_resume; then
    if [[ -n ${GOODFETCH_GATE_RUNTIME_T3_DEFER_RECORD_FILE:-} ]]; then
      emit_deferred_phase_checkpoint "$name"
    else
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
  fi

  write_phase_meta_file "$phase_was_reused" "$phase_was_skipped" "$cg_json" "$mem_json" "$lane_psi"
  return "$status"
}

if [[ -n $run_phase_only ]]; then
  phase_rc=0
  run_single_phase "$run_phase_only" || phase_rc=$?
  exit "$phase_rc"
fi

if [[ $schedule != serial ]]; then
  mkdir -p "$t3_meta_dir"
  printf '%s' "$gate_vars" >"$t3_meta_dir/gate-vars.env"
  sched_args=(
    gate t3 schedule
    --mode "$mode"
    --schedule "$schedule"
    --fuzz-mode "$fuzz_mode"
    --perf-mode "$perf_mode"
    --records "$records"
    --commit "$commit"
    --target-dir "$target_dir"
    --timings-file "$t3_timings_file"
    --logs-dir "$t3_logs_dir"
    --junit-dir "$t3_junit_dir"
    --meta-dir "$t3_meta_dir"
    --phase-runner "$here/t3-run.sh"
    --xtask-bin "$GOODFETCH_XTASK_BIN"
    --gate-vars-file "$t3_meta_dir/gate-vars.env"
    --cpus "$gate_cpus"
  )
  if [[ -n $last_green ]]; then
    sched_args+=(--last-green "$last_green")
  fi
  if $no_resume; then
    sched_args+=(--no-resume)
  fi
  sched_pid=""
  trap 'interrupted=true; if [[ -n ${sched_pid:-} ]]; then kill -TERM "$sched_pid" 2>/dev/null || true; fi' INT TERM
  "$GOODFETCH_XTASK_BIN" "${sched_args[@]}" 8>&- &
  sched_pid=$!
  if $interrupted; then
    kill -TERM "$sched_pid" 2>/dev/null || true
  fi
  wait "$sched_pid" || verdict=$?
  if $interrupted; then
    while kill -0 "$sched_pid" 2>/dev/null; do
      wait "$sched_pid" 2>/dev/null || true
    done
    if ((verdict == 0)); then
      verdict=143
    fi
  fi
  sched_pid=""
else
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

  print_phase_summary_table
fi

# Verifies worktree cleanliness (ignoring `rnd/`) and that `HEAD` still matches
# `$commit` before writing `t3-state.json` (`X-05`).
t3_worktree_matches_commit() {
  local dirty_now live_head_now
  dirty_now=$(git status --porcelain -- . ':(exclude)rnd' 2>/dev/null) || return 1
  [[ -z $dirty_now ]] || return 1
  live_head_now=$(git rev-parse --verify HEAD 2>/dev/null) || return 1
  [[ $live_head_now == "$commit" ]]
}

# Records a green fuzzing pass (`last_green_fuzz_*` and
# `merges_since_last_green_fuzz = 0`) through the single locked `xtask` state
# writer even when another phase failed or overall `record-green` was skipped
# (`#4493`, D2), without modifying `last_green_commit` or `merges_since_last_green`.
record_fuzz_green_if_eligible() {
  if [[ -f "$t3_meta_dir/fuzz_passed.flag" ]] &&
    ! $allow_non_main && $on_main_first_parent && ! $allow_partial &&
    [[ $fuzz_mode == quick || $fuzz_mode == deep ]]; then
    if ! t3_worktree_matches_commit; then
      echo "REFUSING t3-debt record-fuzz-green: worktree is dirty outside rnd/ or HEAD moved away from $commit" >&2
      return 0
    fi
    "$here/t3-debt.sh" record-fuzz-green "$commit" \
      --fuzz-mode "$fuzz_mode" \
      --records "$records" \
      --xtask "$GOODFETCH_XTASK_BIN" ||
      echo "warning: failed to record partial green fuzz state in t3-state.json" >&2
  fi
}

if ((verdict == 0)); then
  scope_notes=()
  refuse_record_green=false
  if [[ $fuzz_mode == off ]]; then
    refuse_record_green=true
    scope_notes+=("fuzz-32 skipped (--fuzz=off; t3-state.json NOT updated)")
  elif [[ $fuzz_mode == replay ]]; then
    scope_notes+=("fuzz-32 replay-only (--fuzz=replay; fuzz debt not reset)")
  fi
  if [[ $mode == disjoint-cores ]]; then
    scope_notes+=("disjoint-cores mode (quiet-window T3 debt not reset)")
  fi
  if [[ $mode == quiet-window && $perf_mode == quick ]]; then
    refuse_record_green=true
    scope_notes+=("perf quick (--perf=quick; t3-state.json NOT updated)")
  fi
  if $allow_partial; then
    refuse_record_green=true
    scope_notes+=("partial host/tool checks allowed (--allow-partial; t3-state.json NOT updated)")
  fi
  if [[ -s "$t3_meta_dir/partial-scope.reasons" ]]; then
    refuse_record_green=true
    while IFS= read -r partial_reason; do
      [[ -z $partial_reason ]] || scope_notes+=("$partial_reason (t3-state.json NOT updated)")
    done <"$t3_meta_dir/partial-scope.reasons"
  fi
  if $allow_non_main || ! $on_main_first_parent; then
    refuse_record_green=true
    scope_notes+=("non-main commit (--allow-non-main; t3-state.json NOT updated)")
  fi
  if ! t3_worktree_matches_commit; then
    refuse_record_green=true
    scope_notes+=("worktree is dirty outside rnd/ or HEAD no longer matches $commit (t3-state.json NOT updated)")
  fi
  if $refuse_record_green; then
    echo "REFUSING t3-debt record-green: partial or non-canonical T3 scope ($mode @ $commit)"
    record_fuzz_green_if_eligible
  else
    "$here/t3-debt.sh" record-green "$commit" \
      --mode "$mode" \
      --fuzz-mode "$fuzz_mode" \
      --records "$records" \
      --xtask "$GOODFETCH_XTASK_BIN"
  fi
  if ((${#scope_notes[@]} > 0)); then
    echo "PARTIAL T3 SCOPE ($mode @ $commit): ${scope_notes[*]}"
  fi
  echo "T3 safety net ($mode, schedule=$schedule, fuzz=$fuzz_mode, perf=$perf_mode) passed at $commit."
  exit 0
fi

record_fuzz_green_if_eligible

if [[ $schedule == serial ]]; then
  echo "T3 safety net ($mode) failed at $commit; failing phases: ${failed_phases[*]:-none}" >&2
else
  echo "T3 safety net ($mode, schedule=$schedule) failed at $commit (exit $verdict)" >&2
fi
# Single authoritative manifest writer (`X-07`): in scheduled modes (`lanes` /
# `lanes-fold`), `xtask gate t3 schedule` already wrote `manifest.json` with
# per-phase exit statuses; never clobber it here. Only emit a fallback manifest
# when `schedule == serial` or no canonical manifest exists yet, reading
# `<phase>/phase-exit.json` receipts and failing loudly on write error.
if [[ -d $t3_junit_dir ]] &&
  { [[ $schedule == serial ]] || [[ ! -f $t3_junit_dir/manifest.json ]]; } &&
  find "$t3_junit_dir" -type f -name '*.xml' -print -quit | grep -q .; then
  footer_manifest_rc=0
  run_xtask gate t3 write-junit-manifest --junit-dir "$t3_junit_dir" --exit-status "$verdict" || footer_manifest_rc=$?
  if ((footer_manifest_rc != 0)); then
    echo "error: failed to write canonical $t3_junit_dir/manifest.json (exit code $footer_manifest_rc)" >&2
  fi
fi
if ! $interrupted && [[ -n ${GOODFETCH_T3_AUTO_TRIAGE:-1} && ${GOODFETCH_T3_AUTO_TRIAGE:-1} != 0 ]]; then
  if [[ -d $t3_junit_dir ]] && find "$t3_junit_dir" -type f \( -name '*.xml' -o -name 'fuzz-receipt.json' \) -print -quit | grep -q .; then
    mkdir -p "$t3_logs_dir"
    triage_args=(triage-from-junit --junit "$t3_junit_dir" --records "$records")
    if [[ ${GOODFETCH_T3_AUTO_TRIAGE_BISECT:-0} != 1 ]]; then
      triage_args+=(--no-bisect)
    else
      triage_args+=(--bisect-mode "${GOODFETCH_T3_AUTO_TRIAGE_BISECT_MODE:-facf}")
    fi
    if [[ -n ${GOODFETCH_T3_PROFILES_DIR:-} ]]; then
      triage_args+=(--profile-dir "$GOODFETCH_T3_PROFILES_DIR")
    fi
    if [[ -n ${GOODFETCH_SAMPLY_BIN:-} ]]; then
      triage_args+=(--samply-bin "$GOODFETCH_SAMPLY_BIN")
    fi
    triage_rc=0
    t3_run_cmd "${GOODFETCH_T3_TRIAGE_TIMEOUT_S:-900}" \
      "$GOODFETCH_XTASK_BIN" "${triage_args[@]}" >"$t3_logs_dir/triage.log" 2>&1 || triage_rc=$?
    if [[ -s $t3_logs_dir/triage.log ]]; then
      cat "$t3_logs_dir/triage.log"
    fi
    if ((triage_rc != 0)); then
      echo "warning: xtask triage-from-junit failed with exit code $triage_rc (see $t3_logs_dir/triage.log)" >&2
    fi
  fi
fi
exit "$verdict"
