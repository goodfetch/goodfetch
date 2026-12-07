#!/usr/bin/env bash
# `just pre-merge [all|t2|quick|batch|docs|preflight]`: the Pre-merge suite on
# this host (TESTING.md, The three suites), which `just merge` runs before every
# merge (ADR 0135); `all` runs it over the whole workspace, else over what
# changed.
#
# Step orchestration runs through the declarative resource-token step DAG
# scheduler in `xtask` (`just _gate-run` -> `xtask gate run`; `S3`, spec #4312
# / #4331), replacing bash `beside`/`after` background job control. This script
# handles preflight validation, budget & cgroup v2 entry, gate locking, Linux
# OS-service setup, plan capture, and `SIGTERM`/`SIGINT` forwarding.
#
# Keeps to bash 3.2, which stock macOS runs.
set -euo pipefail

# Runs a setup command between UTC start/end timing lines, stripping
# launcher-internal `GOODFETCH_GATE_RUNTIME_LAUNCHER_*` variables (#4329).
# When telemetry is active, also samples observational Linux cgroup v2 counters
# at step entry and exit (`M2`).
timed() {
  local step=$1 status=0 timed_started timed_ended elapsed cg_dir="" cg_before="" cg_after="" cg_json="null"
  shift
  timed_started=$(date -u +%s)
  if [[ -n ${GOODFETCH_GATE_TIMING_FILE:-} ]]; then
    cg_dir=$(gate_resolve_cgroup_dir)
    cg_before=$(gate_sample_cgroup_snapshot "$cg_dir")
  fi
  echo "Gate step $step: started at $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  if declare -F gate_exec_without_launcher_vars >/dev/null 2>&1; then
    gate_exec_without_launcher_vars "$@" 8>&- || status=$?
  else
    "$@" 8>&- || status=$?
  fi
  timed_ended=$(date -u +%s)
  elapsed=$((timed_ended - timed_started))
  echo "Gate step $step: ended at $(date -u +%Y-%m-%dT%H:%M:%SZ) after $elapsed s, exit status $status"
  if [[ -n ${GOODFETCH_GATE_TIMING_FILE:-} ]]; then
    cg_after=$(gate_sample_cgroup_snapshot "$cg_dir")
    cg_json=$(gate_format_step_cgroup "$cg_before" "$cg_after")
    printf 'step\t%s\t%s\t%s\t%s\t%s\t%s\n' "$step" "$elapsed" "$status" "$timed_started" "$timed_ended" "$cg_json" >>"$GOODFETCH_GATE_TIMING_FILE" || true
  fi
  return "$status"
}

orig_args=("$@")
gate_xtask_bin=""
no_resume=""
all=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --xtask)
      gate_xtask_bin=${2:?usage: ci/pre-merge.sh [--xtask <path>] [--no-resume] [all|t2|quick|batch|docs|preflight]}
      shift 2
      ;;
    --no-resume)
      no_resume=1
      shift
      ;;
    *)
      if [[ -z $all ]]; then
        all=$1
        shift
      else
        echo "error: the argument is \`all\`, \`t2\`, \`quick\`, \`batch\`, \`docs\` or \`preflight\`, not $1" >&2
        exit 2
      fi
      ;;
  esac
done
case "${GOODFETCH_GATE_NO_RESUME:-}" in
  "" | 0 | false | FALSE | no | NO) ;;
  *) no_resume=1 ;;
esac
if [[ -n $gate_xtask_bin ]]; then
  # Pass the resolved xtask binary path explicitly into every `just` recipe
  # invoked by this gate (never via an ambient environment variable; Spec #4301 / #4311).
  just() {
    command just xtask_bin="$gate_xtask_bin" "$@"
  }
fi
case "$all" in
  all | t2 | quick | batch | docs | preflight | "") ;;
  *)
    echo "error: the argument is \`all\`, \`t2\`, \`quick\`, \`batch\`, \`docs\` or \`preflight\`, not $all" >&2
    exit 2
    ;;
esac
form=${all:-changed}
# The forms the plan reads and the record keeps: the full gate's,
# preflight's units of it, `t2` (no-new-red ratchet mode, D2), `quick`,
# `batch`, and `docs` (`N5`, spec #4339 / #4344; ADR 0135).
planning=""
[[ $form != all && $form != t2 && $form != preflight && $form != quick && $form != batch && $form != docs ]] || planning=yes
layer=${GOODFETCH_GATE_LAYER:-merge}
[[ $form != preflight ]] || layer=preflight

# shellcheck source=ci/gate-host.sh
source "$(dirname "${BASH_SOURCE[0]}")/gate-host.sh"

# On Linux the host runs the tests only Linux decides itself (ci/linux.sh),
# so it sets up every OS service they use first, as a CI job does, and every
# later step finds them through the setup's environment file.
os_services() {
  [[ "$(uname -s)" == Linux ]] || return 0
  timed os-services just _os-services
  set -a
  # shellcheck source=/dev/null
  source "${RUNNER_TEMP:-/tmp}/goodfetch-os-services/env"
  set +a
  export GOODFETCH_OS_SERVICES=required
  export GOODFETCH_TEST_DNS_NAMESPACE=${GOODFETCH_TEST_DNS_NAMESPACE:-sudo}
}

# Dynamically size NEXTEST_TEST_THREADS, CARGO_BUILD_JOBS, and reserved-prefix
# runner grants from the gate's portable elastic budget (#4201, #4328, #4329, #4330).
# A run over what changed keeps the caller's thread/job values.
gate_cores=1
gate_memory_high_gb=4
gate_slot_job_budget=1
gate_co_tenant_slots=0
if [[ $form != changed ]]; then
  gate_compute_budget standard "$gate_xtask_bin"
  if [[ -z ${GOODFETCH_GATE_IN_CGROUP:-} ]]; then
    echo "Gate budget: cores=$gate_cores/$gate_total_cpus (AllowedCPUs=$gate_cpus, co_tenant_slots=$gate_co_tenant_slots, slot_job_budget=$gate_slot_job_budget), MemoryHigh=${gate_memory_high_gb}G, NEXTEST_TEST_THREADS=$NEXTEST_TEST_THREADS, CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS"
  fi
else
  gate_detect_host_capacity
  gate_cores=$gate_total_cpus
  gate_memory_high_gb=$gate_total_mem_gb
fi

# Pre-flight checks and Linux cgroup v2 isolation for planned T1/T2 gates:
# reject narrowing variables, fail closed below the free disk floor (default
# 65 GB), and enter the delegated cgroup v2 scope before taking locks.
records=""
if [[ -n $planning ]]; then
  narrowing=$(gate_find_narrowing_variables)
  for variable in $narrowing; do
    echo "error: $variable is set, which narrows or changes what \`just pre-merge $form\` runs; unset it for a gate run" >&2
  done
  [[ -z $narrowing ]] || exit 2

  records=$("$(dirname "${BASH_SOURCE[0]}")/gate-records.sh")
  if [[ -z ${GOODFETCH_GATE_IN_CGROUP:-} ]]; then
    gate_check_free_disk target "The gate's target/"
    gate_maybe_enter_cgroup "${BASH_SOURCE[0]}" ${orig_args[@]+"${orig_args[@]}"}
  fi
fi

run_tmp=$(mktemp -d)
locks=()
dag_pid=""

# A stop reaches this script twice under `just merge`'s stop, through its
# process group and again from the `just` above it, and the second must not
# cut cleanup short while `xtask gate run` terminates active child process
# groups and records steps that already finished.
trap '
  trap "" TERM INT
  if [[ -n ${dag_pid:-} ]]; then
    kill -TERM "$dag_pid" 2>/dev/null || true
    wait "$dag_pid" 2>/dev/null || true
    dag_pid=""
  fi
  [[ -z ${run_tmp:-} ]] || rm -rf "$run_tmp"
  gate_restore_slot_job_budget
  gate_release_quiet_share_lock
  [[ ${#locks[@]} -eq 0 ]] || rm -rf "${locks[@]}"
  just _skips-report
' EXIT
trap '
  trap "" TERM INT
  if [[ -n ${dag_pid:-} ]]; then
    kill -TERM "$dag_pid" 2>/dev/null || true
    wait "$dag_pid" 2>/dev/null || true
    dag_pid=""
  fi
  exit 143
' TERM INT

# Fetch step list from `xtask gate steps` (validated by `xtask gate run`).
just _gate-steps "$form" >"$run_tmp/listing"

rm -rf target/skipped.txt target/red-steps target/t2-junit target/t2-smoke-evidence target/t2-logs target/smoke-junit target/non-junit-failure.txt target/junit target/nextest/*/junit.xml target/gate-evidence

fail_fast_flag=true
[[ ${GOODFETCH_GATE_FAIL_FAST:-1} != 0 ]] || fail_fast_flag=false

t2_chunk_size=${GOODFETCH_GATE_T2_CHUNK_SIZE:-8}
[[ $t2_chunk_size =~ ^[0-9]+$ ]] || t2_chunk_size=0

min_free_gb=${GOODFETCH_GATE_MIN_FREE_GB:-$GATE_DEFAULT_MIN_FREE_GB}

build_dag_args() {
  dag_args=(
    --form "$form"
    --layer "$layer"
    --listing-file "$run_tmp/listing"
    --budget-cores "$gate_cores"
    --budget-memory-gib "$gate_memory_high_gb"
    --fail-fast "$fail_fast_flag"
    --t2-chunk-size "$t2_chunk_size"
    --min-free-gb "$min_free_gb"
  )
  [[ -z $records ]] || dag_args+=(--records "$records")
  [[ ${GOODFETCH_OBSERVE_T2:-0} != 1 ]] || dag_args+=(--observe-t2)
  [[ -z $no_resume ]] || dag_args+=(--no-resume)
  [[ -z ${GOODFETCH_GATE_ONLY:-} ]] || dag_args+=(--only "$GOODFETCH_GATE_ONLY")
  [[ -z ${GOODFETCH_GATE_TIMING_FILE:-} ]] || dag_args+=(--timing-file "$GOODFETCH_GATE_TIMING_FILE")
  [[ ! -f $run_tmp/plan ]] || dag_args+=(--plan-file "$run_tmp/plan")
  [[ -z $gate_xtask_bin ]] || dag_args+=(--xtask-bin "$gate_xtask_bin")
}

# Spawns `xtask gate run` directly when an explicit `--xtask` binary is provided
# so `dag_pid` IS `xtask` and receives `SIGTERM`/`SIGINT` directly (real `just`
# traps `SIGTERM` without forwarding it to a shebang child; never reading an
# unverified ambient `GOODFETCH_XTASK_BIN`, Spec #4301 / #4311).
start_gate_dag() {
  if [[ -n $gate_xtask_bin && -x $gate_xtask_bin ]]; then
    "$gate_xtask_bin" gate run "${dag_args[@]}" 8>&- &
  else
    just _gate-run "${dag_args[@]}" 8>&- &
  fi
  dag_pid=$!
}

# Takes the lock `$1` for this run, a folder holding its process ID, or fails
# before any step naming what it guards (`$2`) while the process that holds it
# lives; a lock whose holder ended without releasing it is taken.
take_lock() {
  local holder
  mkdir -p "$(dirname "$1")"
  if ! mkdir "$1" 2>/dev/null; then
    holder=$(cat "$1/pid" 2>/dev/null || true)
    if [[ -n "$holder" ]] && kill -0 "$holder" 2>/dev/null; then
      echo "error: another gate run (process $holder) holds $2; run it again when that run ends" >&2
      exit 1
    fi
    rm -rf "$1"
    mkdir "$1"
  fi
  locks+=("$1")
  echo "$$" >"$1/pid"
}

if [[ -n $planning ]]; then
  take_lock target/gate-lock "this worktree's gate"
  take_lock "$records/$(git rev-parse --verify --quiet HEAD 2>/dev/null || echo none).lock" "the record of this head"
  gate_acquire_quiet_share_lock "gate:$form" "$records"
  gate_mirror_slot_job_budget
fi

os_services

if [[ -n $planning ]]; then
  [[ $form != preflight ]] || echo "Preflight: the full gate's units only the gate host runs, the counted rows and the stress run, recorded by the layer preflight in $records, so the full gate on the same tree reuses them (ADR 0135)."
  [[ $form != docs ]] || echo "The docs gate: the change is documents alone, running planned, recorded commit checks, document lints, and (when Job::Docs is selected) docs-site build, offline links, incremental N4 accessibility check, and changed docs-samples (xtask affected's gate=docs, ADR 0135)."
  [[ $form != quick ]] || echo "The quick gate: perf, the Linux-only and visual tests, the Pre-merge suite, T2 integration suites, the stress run, smoke journeys, TLC, the MSRV build, Miri, loom and the Simulation do not run (xtask affected's gate=quick or owner --quick override, ADR 0135)."
  if [[ $form == t2 ]]; then
    if [[ ${GOODFETCH_OBSERVE_T2:-0} == 1 ]]; then
      echo "The T2 gate (no-new-red ratchet mode, --observe-t2 observation window; ADR 0135, D2): runs affected hermetic integration suites, non-Rust surfaces, path-triggered formal checks, lightweight stress and the 8-Journey E2E Smoke Core."
    else
      echo "The T2 gate (no-new-red ratchet mode; ADR 0135, D2): runs affected hermetic integration suites, non-Rust surfaces, path-triggered formal checks, lightweight stress and the 8-Journey E2E Smoke Core."
    fi
  fi
  plan_started=$(date -u +%s)
  gate_exec_without_runtime_vars just _gate-plan "$form" "$layer" 8>&- >"$run_tmp/plan"
  plan_ended=$(date -u +%s)
  if [[ -n ${GOODFETCH_GATE_TIMING_FILE:-} ]]; then
    printf 'lead_in\tgate-plan\t%s\t0\t%s\t%s\n' "$((plan_ended - plan_started))" "$plan_started" "$plan_ended" >>"$GOODFETCH_GATE_TIMING_FILE" || true
  fi
fi

# Extract docs samples once before Stage 2 (`quick-and-lint` / `cross-compile`)
# so Collie and Foxhound `build.rs` compile against up-to-date `include.rs`
# files on the first build, `lint` causes zero mid-gate mtime invalidation
# (Spec #4301 / #4304), and `docs-site-build` can skip redundant extraction
# without breaking standalone or `gate=docs` runs (`R-7`, #4529).
if [[ $form != docs && -z ${GOODFETCH_GATE_ONLY:-} && -d docs ]]; then
  if [[ -n $gate_xtask_bin ]]; then
    "$gate_xtask_bin" docs-samples extract 8>&-
    export GOODFETCH_DOCS_SAMPLES_EXTRACTED=1
  elif command -v cargo >/dev/null 2>&1 && [[ -f xtask/Cargo.toml ]]; then
    cargo run --quiet --bin xtask -- docs-samples extract 8>&-
    export GOODFETCH_DOCS_SAMPLES_EXTRACTED=1
  fi
fi

build_dag_args
status=0
start_gate_dag
wait "$dag_pid" || status=$?
dag_pid=""
exit "$status"
