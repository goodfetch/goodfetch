#!/usr/bin/env bash
# `just pre-merge [all|quick|batch|docs]`: the Pre-merge suite on this host
# (TESTING.md, The three suites), which `just merge` runs before every merge
# (ADR 0135); `all` runs it over the whole workspace, else over what changed.
# `quick` is the gate of a change that no test, benchmark, model, container
# or Evaluation reads (`xtask affected`'s `gate=quick`): only the checks every
# change needs, over the whole workspace, then xtask's codegen tests when the
# change reaches what only they check (`just codegen-tests`, which reads the
# change itself, issue 2892). `batch` is the hosted tier's form for a
# batch's pull request: the quick form's steps and the Pre-merge suite, each
# member's Pre-merge unit covering its Quick unit (`xtask gate`'s plan; the
# hosted shards run the suite itself, .github/workflows/pull-request.yml,
# issue 3378). `docs` is the gate of such a change
# made of documents alone (`gate=docs`): the checks that read its commits and
# the bar, then `just lint-documents`, the checks of `just lint` that read
# documents; no code lint and no suite. `preflight` is `just preflight`: the
# full gate's units that only the gate host runs, the counted rows and the
# stress run, planned and recorded as `all`'s are, by the layer `preflight`,
# so the full gate on the same tree, in whichever worktree, reuses them (ADR
# 0135's amendment of 2026-11-22).
#
# The checks that need Linux run beside the host steps, each in its own
# container, with its lines marked `[<step>]`: `just perf`, the counted
# figures, and `just counted-rows`, the Quality register's counted rows
# (ci/perf.sh); `just linux`, the tests only Linux decides
# (ci/linux.sh), which on a Linux host run among the host's tests, after the
# OS-service setup below; `just visual`, the visual projects in the pinned Playwright
# image (ci/visual/container.sh). TLC, Miri
# (issue 2090's F7), loom (issue 2200) and the Simulation (issue 359) run
# beside them too, on the host: each builds and writes in folders of its own
# (`target/tlc/`, `target/miri/`, `target/loom/`, `target/simulation/`), which
# no other step reads, and its verdict
# follows from the tree and its pinned tools; what it shares with the host's
# steps it only reads or waits for (ADR 0135's note of 2026-11-13). The
# Kennel's check does not: it
# builds the test tools into the folder the suites' own are in, so it runs
# after them. The suite waits for each and fails when one
# fails. `just windows`, the workspace built for Windows and its tests under
# Wine (ci/windows.sh, issue 2767), runs last, alone, once every other step
# has ended and been recorded (the kind `after`): its tests start Proving
# grounds within a 30 s deadline, which the other steps' load made dozens
# miss (issue 3780). The host's checks that take seconds and judge the whole change
# (sign-offs, commit messages, the floor guard, secrets in commits,
# advisories, notices) run first, before the steps
# beside, so their reds show in the gate's first minute; the other checks of
# the whole change (lint, the SDK crates' features, the fuzz targets, the
# proofs), then the MSRV build, in its own `target/msrv/`, run before the
# suites, so a red one shows before hours of suites and stress runs (issue
# 2040); the stress run of the new and changed tests
# (`just stress`) runs after the Pre-merge suite, whose build its listings
# reuse, scoped to the current PR's merge base (cumulative `stress.base`
# walkback was retired in spec #4186 / #4205).
#
# Ordered stage fail-fast and T2 circuit breaker (ADR 0135's note of
# 2026-11-30, spec #4186 / #4202): steps execute in four ordered stages
# (`pre-filter` -> `cross-compile` -> `quick-and-lint` -> `t2-integration`).
# Stages fail fast when an earlier stage goes red, `quick-and-lint` keeps going
# across its sibling steps to report all quick/lint faults together, and
# `t2-integration` halts remaining chunks/steps once the bounded circuit
# breaker trips (> 15 new failing tests, >= 3 failing packages, or an infra
# fault), recording completed green crates via `--halted` so the next gate
# reuses them. Asynchronous `T3` runs (`GOODFETCH_GATE_FAIL_FAST=0`) keep
# running every step for full diagnostics. Any red still means no merge. What
# ends the gate where it is, stopping the steps beside, is a fault of the gate
# itself: a setup of the OS services that fails, a step list or a plan the
# script cannot read, a result that cannot be recorded, or a stop.
#
# `all` and `quick` are incremental (ADR 0135): on a head that descends from
# a head whose gate already ran, they reuse the green results of the steps,
# and of the members' tests, that the change since then does not reach, and
# rerun the rest; see the plan below. Given the records of the
# pull-request workflow's hosted runs (GOODFETCH_GATE_HOSTED_RECORDS), as a
# hosted job is, they also reuse the hosted-owned units those runs hold, and
# end red on one such run's red unit on the head's tree (ADR 0135's
# amendment of 2026-11-22); `just merge` passes none (its note of
# 2026-11-25). `GOODFETCH_GATE_FULL=1` reuses nothing.
#
# Each form's steps, their order and each step's `just` command come from
# `xtask gate steps` (`just _gate-steps`, xtask/src/gate/steps.rs), and the
# full gate's plan from `xtask gate plan`; the script reads both through
# ci/output-value.sh, so a missing key fails the gate instead of skipping
# or rerunning a step.
#
# Each step logs when it started and when it ended, with its exit status,
# so the gate's log says where its time went.
#
# Every step runs through the `just` on PATH, where the recipe puts its own.
# It keeps to bash 3.2, which stock macOS runs.
set -euo pipefail

# Runs a step's command between the lines that say when it started and
# ended, in UTC, and returns its exit status. When telemetry is active, also
# samples observational Linux cgroup v2 counters at step entry and exit (`M2`).
timed() {
  local step=$1 status=0 timed_started timed_ended elapsed cg_dir="" cg_before="" cg_after="" cg_json="null"
  shift
  timed_started=$(date -u +%s)
  if [[ -n ${GOODFETCH_GATE_TIMING_FILE:-} ]]; then
    cg_dir=$(gate_resolve_cgroup_dir)
    cg_before=$(gate_sample_cgroup_snapshot "$cg_dir")
  fi
  echo "Gate step $step: started at $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  "$@" || status=$?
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

# The steps that ended red, each with its exit status, in the order the gate
# met them, and the gate's own status: the first one's.
red=()
verdict=0
halted_reason=""
# Hybrid fail-fast (`spec #4186`, #4202): enabled by default on T1/T2
# (stage-level fail-fast between pre-filter -> cross-compile -> quick-and-lint
# -> t2-integration, keep-going within quick-and-lint, and bounded circuit
# breaker inside t2-integration). Set GOODFETCH_GATE_FAIL_FAST=0 for T3
# (`fail-fast = false`).
fail_fast=${GOODFETCH_GATE_FAIL_FAST:-1}
# Notes that a step ended red with an exit status.
went_red() {
  local code=${2:-1}
  [[ $code -ne 0 ]] || code=1
  red+=("$1: exit status $code")
  [[ $verdict -ne 0 ]] || verdict=$code
}
# Tracks whether any test-producing step actually executed during this gate run
# so early pre-filter or cross-compile halts do not ingest stale JUnit XML.
ran_test_step=0
mark_test_step() {
  case $1 in
    quick | pre-merge | t2-suite | stress | smoke-journeys | linux | visual | features-tests | kennel | simulation)
      ran_test_step=1
      ;;
  esac
}
# Automatically ingests pass and fail JUnit XML outputs from every planned T1
# and T2 gate run that executed at least one test step into the persistent
# local history store (`GOODFETCH_RESULTS_DIR`; spec #4186, #4203). Non-fatal
# if ingestion warns so it never masks a gate verdict.
ingest_local_results() {
  [[ -n ${planning:-} && ${ran_test_step:-0} -eq 1 ]] || return 0
  local outcome=pass
  [[ ${1:-0} -eq 0 ]] || outcome=fail
  just _gate-ingest-results "$form" "$outcome" ||
    echo "warning: local JUnit history ingest failed for $form ($outcome)" >&2
}
# The gate's end: ingests local T1/T2 JUnit results on both pass and fail,
# passes when no step ended red, else names each red step and fails with the
# first one's status.
conclude() {
  if [[ ${#red[@]} -eq 0 ]]; then
    ingest_local_results 0
    exit 0
  fi
  ingest_local_results "$verdict"
  local noun=steps
  [[ ${#red[@]} -gt 1 ]] || noun=step
  if [[ -n $halted_reason ]]; then
    echo "error: the gate is red: ${#red[@]} $noun failed ($halted_reason)" >&2
  else
    echo "error: the gate is red: ${#red[@]} $noun failed, and every other step ran" >&2
  fi
  printf '  %s\n' "${red[@]}" >&2
  exit "$verdict"
}

orig_args=("$@")
gate_xtask_bin=""
while [[ ${1:-} == --xtask ]]; do
  gate_xtask_bin=${2:?usage: ci/pre-merge.sh [--xtask <path>] [all|t2|quick|batch|docs|preflight]}
  shift 2
done
gate_just_args=()
if [[ -n $gate_xtask_bin ]]; then
  gate_just_args=(xtask_bin="$gate_xtask_bin")
  # Pass the resolved xtask binary path explicitly into every `just` recipe
  # invoked by this gate (never via an ambient environment variable; Spec #4301 / #4311).
  just() {
    command just xtask_bin="$gate_xtask_bin" "$@"
  }
fi

all=${1:-}
case "$all" in
  all | t2 | quick | batch | docs | preflight | "") ;;
  *)
    echo "error: the argument is \`all\`, \`t2\`, \`quick\`, \`batch\`, \`docs\` or \`preflight\`, not $all" >&2
    exit 2
    ;;
esac
form=${all:-changed}
# The forms the plan reads and the record keeps: the full gate's,
# preflight's units of it, `t2` (no-new-red ratchet mode, D2), and the quick
# gate's and a batch's, whose hosted-owned units a hosted run on the tree
# already holds (ADR 0135's amendment of 2026-11-22).
planning=""
[[ $form != all && $form != t2 && $form != preflight && $form != quick && $form != batch ]] || planning=yes
# The layer the record names for each result this run gives (`xtask gate
# record --by`): `preflight` for that form, else `GOODFETCH_GATE_LAYER`'s,
# which the backstop and the hosted jobs set, and `merge` by default. A
# hosted job runs one step, `GOODFETCH_GATE_ONLY`, and every other step of
# its form is another job's (.github/workflows/pull-request.yml).
layer=${GOODFETCH_GATE_LAYER:-merge}
[[ $form != preflight ]] || layer=preflight

# shellcheck source=ci/output-value.sh
source "$(dirname "${BASH_SOURCE[0]}")/output-value.sh"
# shellcheck source=ci/gate-host.sh
source "$(dirname "${BASH_SOURCE[0]}")/gate-host.sh"

# On Linux the host runs the tests only Linux decides itself (ci/linux.sh),
# so it sets up every OS service they use first, as a CI job does, and every
# later step finds them through the setup's environment file. A service that
# goes missing fails the suite instead of skipping its tests
# (`GOODFETCH_OS_SERVICES=required`), and the DNS namespace's way is declared
# (TESTING.md, `DnsNamespace`), `sudo -n` as the setup itself needs, so a
# silent fallback fails too.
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

# Dynamically size NEXTEST_TEST_THREADS and CARGO_BUILD_JOBS from the gate's
# allocated core and RAM budget (spec #4186, #4201) instead of blindly
# unsetting them and starving concurrent agents. A run over what changed keeps
# the caller's values.
if [[ $form != changed ]]; then
  gate_compute_budget "$gate_xtask_bin"
  if [[ -z ${GOODFETCH_GATE_IN_CGROUP:-} ]]; then
    echo "Gate budget: cores=$gate_cores/$gate_total_cpus (AllowedCPUs=$gate_cpus), MemoryHigh=${gate_memory_high_gb}G, NEXTEST_TEST_THREADS=$NEXTEST_TEST_THREADS, CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS"
  fi
fi

# Pre-flight checks and Linux cgroup v2 isolation for planned T1/T2 gates
# (spec #4186, #4201): reject narrowing variables, fail closed below the free
# disk floor (default 65 GB), and enter the delegated cgroup v2 scope before
# taking locks or running any step.
records=""
if [[ -n $planning ]]; then
  narrowing=$(compgen -e |
    grep -E '^(GOODFETCH_TEST_SELECTION|GOODFETCH_TEST_ENGINE|GOODFETCH_ORDER_SEED|GOODFETCH_T2_SMOKE_EVIDENCE|GOODFETCH_INVENTORY_LISTING_DIR|PYTEST_ADDOPTS|PYTEST_PLUGINS|PYTEST_DISABLE_PLUGIN_AUTOLOAD|INSTA_.*|VITEST_.*|NEXTEST_.*|PWTEST_.*|PW_TEST_.*)$' |
    grep -Ev '^NEXTEST_(DOUBLE_SPAWN|TEST_THREADS|STATUS_LEVEL|FINAL_STATUS_LEVEL|FAILURE_OUTPUT|SUCCESS_OUTPUT|HIDE_PROGRESS_BAR|SHOW_PROGRESS|MAX_PROGRESS_BAR_WIDTH|NO_INPUT_HANDLER|COLOR)$' || true)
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

# The form's list: its steps' names in order, and each one's kind (`step`,
# `beside`, `after` or `command`) and `just` command. The checks that judge the
# whole change in seconds come first in every form, before any build and
# any step beside the host's, so the gate's log opens with their verdicts.
listing=$(just _gate-steps "$form")
order=$(output_value steps "$listing")
read -ra steps <<<"$order"

rm -rf target/skipped.txt target/red-steps target/t2-junit target/t2-smoke-evidence target/t2-logs target/smoke-junit target/non-junit-failure.txt target/junit target/nextest/*/junit.xml target/gate-evidence
# Immutable per-invocation evidence tracking (`E1`, #4320): every test-producing
# step and chunk invocation gets a fresh `target/gate-evidence/<seq>-<label>/`
# folder and must leave a valid `manifest.json` before completing.
evidence_seq=0
current_evidence_dir=""
step_evidence_dirs=()
allocate_evidence_dir() {
  local step=$1 chunk=${2:-} slug
  evidence_seq=$((evidence_seq + 1))
  slug=$step
  [[ -z $chunk ]] || slug="${step}-${chunk}"
  current_evidence_dir=$(printf 'target/gate-evidence/%03d-%s' "$evidence_seq" "$slug")
  mkdir -p "$current_evidence_dir"
}
step_requires_evidence() {
  case $1 in
    quick | pre-merge | t2-suite | smoke-journeys) return 0 ;;
    *) return 1 ;;
  esac
}
require_evidence_manifest() {
  local step=$1 dir=$2
  if ! just _gate-validate-evidence "$dir"; then
    echo "error: test-producing step $step finished without a valid evidence manifest at $dir/manifest.json" >&2
    return 1
  fi
  return 0
}
# The docs form runs its steps one after the other on the host, recording
# nothing, with stage-level fail-fast between pre-filter and quick-and-lint.
if [[ $form == docs ]]; then
  trap 'just _skips-report' EXIT
  echo "The docs gate: the change is documents alone, so only the checks that read its commits, the bar and documents run; the code lints and every suite do not (xtask affected's gate=docs, ADR 0135)."
  current_stage=""
  for step in "${steps[@]}"; do
    stage=$(output_value "$step.stage" "$listing")
    if [[ -n $current_stage && $stage != "$current_stage" && $fail_fast != 0 && ${#red[@]} -gt 0 ]]; then
      halted_reason="halted after stage $current_stage before $stage"
      echo "Gate stage $current_stage: halted before $stage (stage fail-fast; ${#red[@]} red step(s))" >&2
      conclude
    fi
    current_stage=$stage
    arguments=$(output_value "$step.just" "$listing")
    read -ra command <<<"$arguments"
    status=0
    timed "$step" just "${command[@]}" || status=$?
    [[ $status -eq 0 ]] || went_red "$step" "$status"
  done
  conclude
fi
beside_names=()
beside_pids=()
# Starts a step beside the host's, its command after its name, its lines
# marked with its name, in a process group of its own that it leads (job
# control, `set -m`, for that one command), so stopping the group stops
# every process the step started: `just` passes a stop on to its recipe's
# shell alone, and `just perf`'s `xtask perf build` and its `cargo bench`
# outlived it.
beside() {
  [[ -n $ended ]] || ended=$(mktemp -d)
  set -m
  timed "$1" beside_step "$@" > >(awk -v mark="[$1] " '{ print mark $0; fflush() }') 2>&1 &
  set +m
  beside_names+=("$1")
  beside_pids+=("$!")
}
# A step beside the host's notes its exit status in `ended` once it has
# ended, before its end is logged, so a gate that ends before it has waited
# for the step cannot lose the result of a step beside that had finished.
ended=""
# shellcheck disable=SC2329 # called through timed
beside_step() {
  local name=$1 status=0 log_file="target/t2-logs/$1.log"
  shift
  mkdir -p target/t2-logs
  : >"$log_file"
  just "$@" 2>"$log_file" || status=$?
  [[ ! -s $log_file ]] || cat "$log_file" >&2
  echo "$status" >"$ended/$name"
  return "$status"
}
# At the end, releases the gate's locks, then lists what this host
# skipped. A gate that ends before it has waited for its steps beside, on a
# fault of its own or a stop, first stops the process groups of those still
# running and records each that had already ended. A step stopped while it
# ran records nothing, so the next run reruns it. `kill` signals each group
# it is given, even past one that has ended.
locks=()
# A stop reaches this script twice under `just merge`'s stop, through its
# process group and again from the `just` above it, and the second must not
# end it before it has done this.
# shellcheck disable=SC2329 # called through the EXIT trap
on_exit() {
  trap '' TERM
  if [[ ${#beside_pids[@]} -gt 0 ]]; then
    kill -TERM -- "${beside_pids[@]/#/-}" 2>/dev/null || true
    local name
    for name in "${beside_names[@]}"; do
      if [[ -f $ended/$name ]]; then record "$name" "$(cat "$ended/$name")" || true; fi
    done
  fi
  [[ -z $ended ]] || rm -rf "$ended"
  gate_release_quiet_share_lock
  [[ ${#locks[@]} -eq 0 ]] || rm -rf "${locks[@]}"
  just _skips-report
}
trap on_exit EXIT

# Takes the lock `$1` for this run, a folder holding its process ID, or
# fails before any step naming what it guards (`$2`) while the process that
# holds it lives; a lock whose holder ended without releasing it is taken.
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
# One gate run at a time in a worktree, since two would share the tests'
# JUnit files and exercise records; one at a time on a head, in whichever
# worktree, since every worktree records into the one folder
# (ci/gate-records.sh); and mutually exclusive with `strict-exclusive`
# benchmarks via the shared `quiet share` host lock (#4152, #4201).
if [[ -n $planning ]]; then
  take_lock target/gate-lock "this worktree's gate"
  take_lock "$records/$(git rev-parse --verify --quiet HEAD 2>/dev/null || echo none).lock" "the record of this head"
  gate_acquire_quiet_share_lock "gate:$form" "$records"
fi

os_services

# The incremental gate (ADR 0135), over the whole workspace only: `xtask
# gate plan` reads the results earlier gate runs of every layer recorded in
# the shared folder (ci/gate-records.sh) and, from what `xtask affected` selects for the change
# since the head each green result ran on, says for each step whether this
# run reruns it in full (`run`), reruns its tests of some members only
# (`part`), or reuses its green results (`reuse`); it logs each choice with
# the run and head it reuses from, and checks each reused member against the
# evidence of what it read (`xtask gate`'s `evidence`). Every step's result
# is recorded once its whole step has ended (`just _gate-record`), for the
# planned head only, which is `none` on a working tree with uncommitted
# changes. Over what changed there is no plan, and every step runs in full.
plan=""
previous=""
planned=""
perf_base=""
plan_host_tag=""
if [[ -n $planning ]]; then
  [[ $form != preflight ]] || echo "Preflight: the full gate's units only the gate host runs, the counted rows and the stress run, recorded by the layer preflight in $records, so the full gate on the same tree reuses them (ADR 0135)."
  [[ $form != quick ]] || echo "The quick gate: no test reads this change, so perf, the Linux-only and visual tests, the Pre-merge suite, the stress run, TLC, the MSRV build, Miri, loom and the Simulation do not run (xtask affected's gate=quick, ADR 0135)."
  if [[ $form == t2 ]]; then
    if [[ ${GOODFETCH_OBSERVE_T2:-0} == 1 ]]; then
      echo "The T2 gate (no-new-red ratchet mode, --observe-t2 observation window; ADR 0135, D2): runs affected hermetic integration suites, non-Rust surfaces, path-triggered formal checks, lightweight stress and the 8-Journey E2E Smoke Core."
    else
      echo "The T2 gate (no-new-red ratchet mode; ADR 0135, D2): runs affected hermetic integration suites, non-Rust surfaces, path-triggered formal checks, lightweight stress and the 8-Journey E2E Smoke Core."
    fi
  fi
  plan_started=$(date -u +%s)
  plan=$(just _gate-plan "$form" "$layer")
  plan_ended=$(date -u +%s)
  if [[ -n ${GOODFETCH_GATE_TIMING_FILE:-} ]]; then
    printf 'lead_in\tgate-plan\t%s\t0\t%s\t%s\n' "$((plan_ended - plan_started))" "$plan_started" "$plan_ended" >>"$GOODFETCH_GATE_TIMING_FILE" || true
  fi
  previous=$(output_value previous "$plan")
  planned=$(output_value head "$plan")
  perf_base=$(output_value perf.base "$plan")
  [[ $perf_base != - ]] || perf_base=""
  plan_host_tag=$(printf '%s\n' "$plan" | sed -n 's/^host\.tag=//p' | head -n 1 || true)
fi
# Per-step and per-chunk dirty-worktree guard (`E2`, #4321): when a planned
# run begins on a clean git worktree, verify cleanliness after every step and
# chunk boundary so a step that modifies tracked files or creates untracked
# non-ignored files fails immediately and names the exact dirty files.
worktree_guard=0
dirty_worktree_halted=""
if [[ -n $planning && $planned != none ]] &&
  git rev-parse --is-inside-work-tree >/dev/null 2>&1 &&
  [[ -z $(git status --porcelain --untracked-files=all 2>/dev/null || true) ]]; then
  worktree_guard=1
fi
check_worktree_clean() {
  local label=$1 dirty="" line=""
  [[ ${worktree_guard:-0} -eq 1 ]] || return 0
  dirty=$(git status --porcelain --untracked-files=all 2>/dev/null || true)
  if [[ -n $dirty ]]; then
    echo "error: gate step $label dirtied the worktree:" >&2
    while IFS= read -r line; do
      echo "  $line" >&2
    done <<<"$dirty"
    dirty_worktree_halted="worktree dirtied by $label"
    halted_reason=$dirty_worktree_halted
    return 1
  fi
  return 0
}
# A step's action in the plan: `run` without one.
action() {
  if [[ -z $plan ]]; then
    echo run
  else
    output_value "$1.action" "$plan"
  fi
}
# A part's members as its runners take them, on one line: the tests no
# member owns (`:unowned`) by their files, for `just test`.
members_of() {
  local listed unowned member members=""
  listed=$(output_value "$1.members" "$plan") || return
  unowned=$(output_value unowned "$plan") || return
  for member in $listed; do
    if [[ $member == :unowned ]]; then
      [[ $unowned == - ]] || members="$members $unowned"
    else
      members="$members $member"
    fi
  done
  echo "$members"
}
reused() {
  local why
  why=$(output_value "$1.why" "$plan") || return
  echo "Gate step $1: reused ($why)"
}
# A failed Pre-merge suite or stress run is recorded with the files its
# crates are judged by, crate by crate (`xtask gate record --junit`): its
# nextest JUnit and, for the stress run, its selection, the commands that went
# red and when it began. Each crate that passed in full records green, every other
# member red; a failure they do not account for records every member red. A
# crate a red stress run left short of its counts, with no failing test, keeps
# its clean passes for the next run, unless that failure takes them all.
record() {
  [[ -n $planning && $planned != none ]] || return 0
  local host_args=() record_status=""
  if [[ -n ${plan_host_tag:-} ]]; then
    host_args=(--host-tag "$plan_host_tag")
  fi
  case "$2" in
    0 | pass) record_status=pass ;;
    waived) record_status=waived ;;
    *) record_status=fail ;;
  esac
  if [[ $record_status == pass ]]; then
    if [[ -n ${dirty_worktree_halted:-} ]]; then
      just _gate-record "$layer" "$planned" "$1" pass ${host_args[@]+"${host_args[@]}"} || true
    else
      just _gate-record "$layer" "$planned" "$1" pass ${host_args[@]+"${host_args[@]}"}
    fi
    return
  fi
  local evidence=() folder file halted=${3:-} has_ev=0
  case $1 in
    # Only after nextest's tests alone failed (the suite's 100, kept when
    # the exercise audit passed), after a waived JUnit-only run, or after a
    # circuit-breaker halt that left completed green crates' JUnit files
    # (never when `features-audit` or compilation failed).
    pre-merge | t2-suite)
      local junit_file=target/nextest/ci/junit.xml ev_dir=""
      [[ $1 != t2-suite ]] || junit_file=target/nextest/t2/junit.xml
      if [[ ${suite_audit_failed:-0} -eq 0 && ${suite_compile_failed:-0} -eq 0 && ${suite_inventory_failed:-0} -eq 0 ]]; then
        if [[ $record_status == waived ]]; then
          for ev_dir in ${step_evidence_dirs[@]+"${step_evidence_dirs[@]}"}; do
            if [[ -f $ev_dir/manifest.json ]]; then
              evidence+=(--evidence-dir "$ev_dir")
              has_ev=1
            fi
          done
          if [[ $has_ev -eq 0 ]]; then
            if [[ ${pre_merge_chunked:-0} -eq 1 ]]; then
              for file in target/t2-junit/*.xml; do
                [[ ! -f $file ]] || evidence+=(--junit "$file")
              done
            else
              [[ ! -f $junit_file ]] || evidence+=(--junit "$junit_file")
            fi
          fi
        elif [[ ${pre_merge_chunked:-0} -eq 1 ]]; then
          if [[ $halted == --halted || ${suite_nextest_status:-0} -eq 100 ]]; then
            for ev_dir in ${step_evidence_dirs[@]+"${step_evidence_dirs[@]}"}; do
              if [[ -f $ev_dir/manifest.json ]]; then
                evidence+=(--evidence-dir "$ev_dir")
                has_ev=1
              fi
            done
            if [[ $has_ev -eq 0 ]]; then
              for file in target/t2-junit/*.xml; do
                [[ ! -f $file ]] || evidence+=(--junit "$file")
              done
            fi
            if [[ $halted == --halted && ${#evidence[@]} -gt 0 ]]; then
              evidence+=(--halted)
            fi
          fi
        elif [[ $halted == --halted && ${suite_nextest_status:-0} -ne 0 ]]; then
          for ev_dir in ${step_evidence_dirs[@]+"${step_evidence_dirs[@]}"}; do
            if [[ -f $ev_dir/manifest.json ]]; then
              evidence+=(--evidence-dir "$ev_dir")
              has_ev=1
            fi
          done
          if [[ $has_ev -eq 0 ]]; then
            [[ ! -f $junit_file ]] || evidence+=(--junit "$junit_file")
          fi
          [[ ${#evidence[@]} -eq 0 ]] || evidence+=(--halted)
        elif [[ ${suite_nextest_status:-0} -eq 100 && ($2 == 100 || $2 == fail) ]]; then
          for ev_dir in ${step_evidence_dirs[@]+"${step_evidence_dirs[@]}"}; do
            if [[ -f $ev_dir/manifest.json ]]; then
              evidence+=(--evidence-dir "$ev_dir")
              has_ev=1
            fi
          done
          if [[ $has_ev -eq 0 ]]; then
            [[ ! -f $junit_file ]] || evidence+=(--junit "$junit_file")
          fi
        fi
      fi
      ;;
    stress)
      evidence=(--selection target/stress-selection.tsv
        --red-commands target/stress-red-commands.tsv --started "$started")
      for folder in target/junit/repeat-*/; do
        [[ ! -d $folder ]] || evidence+=(--junit "$folder")
      done
      ;;
  esac
  if [[ -n ${dirty_worktree_halted:-} ]]; then
    just _gate-record "$layer" "$planned" "$1" "$record_status" ${host_args[@]+"${host_args[@]}"} ${evidence[@]+"${evidence[@]}"} || true
  else
    just _gate-record "$layer" "$planned" "$1" "$record_status" ${host_args[@]+"${host_args[@]}"} ${evidence[@]+"${evidence[@]}"}
  fi
}
# Active fail-closed test inventory guard (`E6`, #4308): compares expected
# runner listings against observed JUnit evidence per `(runner, member)` during
# planned runs. Fails closed on any unexpected zero-test unit, listing-to-JUnit
# mismatch, unreadable manifest, or missing/unparseable listing.
suite_inventory_failed=0
inventory_check() {
  local step_name=$1 ev_dir="" members_list="" step_action="" inv_args=()
  suite_inventory_failed=0
  [[ -n $planning && $planned != none ]] || return 0
  [[ ${#step_evidence_dirs[@]} -gt 0 ]] || return 0
  inv_args=(--step "$step_name" --summary-file "target/gate-evidence/${step_name}-inventory.json")
  step_action=$(action "$step_name" 2>/dev/null || true)
  if [[ $step_action == part ]]; then
    members_list=$(output_value "$step_name.members" "$plan" 2>/dev/null || true)
  elif [[ $step_action == run ]]; then
    members_list=$(output_value members "$plan" 2>/dev/null || true)
  fi
  if [[ -n $members_list && $members_list != - ]]; then
    inv_args+=(--members "$members_list")
  fi
  for ev_dir in "${step_evidence_dirs[@]}"; do
    [[ ! -f $ev_dir/manifest.json ]] || inv_args+=(--evidence-dir "$ev_dir")
  done
  if ! just _gate-inventory "${inv_args[@]}"; then
    suite_inventory_failed=1
    mkdir -p target
    echo "inventory-fault:$step_name" >>target/non-junit-failure.txt
    return 1
  fi
  return 0
}
# Evaluates the `t2-integration` bounded circuit breaker (#4202): returns 0
# to continue or 1 when tripped (setting `breaker_tripped` and `halted_reason`).
breaker_tripped=""
check_t2_circuit_breaker() {
  local step=$1 status=$2 log_file=${3:-} min_free_gb on free_gb file ev_dir breaker_args=() has_chunks=0 has_ev=0
  [[ $fail_fast != 0 ]] || return 0
  min_free_gb=${GOODFETCH_GATE_MIN_FREE_GB:-$GATE_DEFAULT_MIN_FREE_GB}
  on=$(gate_existing_path target)
  free_gb=$(df -Pk "$on" | awk 'NR == 2 { print int($4 / 1048576) }')
  breaker_args=(--min-free-gb "$min_free_gb" --free-disk-gb "$free_gb" --exit-status "$status")
  if [[ -n $log_file && -f $log_file ]]; then
    breaker_args+=(--log "$log_file")
  fi
  for ev_dir in ${step_evidence_dirs[@]+"${step_evidence_dirs[@]}"}; do
    if [[ -f $ev_dir/manifest.json ]]; then
      breaker_args+=(--evidence-dir "$ev_dir")
      has_ev=1
    fi
  done
  if [[ $has_ev -eq 0 ]]; then
    for file in target/t2-junit/*.xml; do
      if [[ -f $file ]]; then
        breaker_args+=(--junit "$file")
        has_chunks=1
      fi
    done
  fi
  if [[ $has_chunks -eq 0 && $has_ev -eq 0 && -f target/nextest/ci/junit.xml ]]; then
    breaker_args+=(--junit target/nextest/ci/junit.xml)
  fi
  if [[ $has_chunks -eq 0 && $has_ev -eq 0 && -f target/nextest/t2/junit.xml ]]; then
    breaker_args+=(--junit target/nextest/t2/junit.xml)
  fi
  if [[ $has_ev -eq 0 ]]; then
    for file in target/junit/*.xml; do
      [[ ! -f $file ]] || breaker_args+=(--junit "$file")
    done
  fi
  if ! just _gate-circuit-breaker "${breaker_args[@]}"; then
    breaker_tripped="circuit breaker tripped after $step"
    halted_reason="circuit breaker tripped in stage t2-integration after $step"
    return 1
  fi
  return 0
}
# Evaluates `T2` test results against the known-failures ratchet in no-new-red
# mode (`D2`, spec #4187 / #4212; `E7`, #4306): sets `ratchet_outcome` to
# `pass` (all tests passed or every failure is in `ci/known-failures.toml`),
# `waived` (ONLY when `--observe-t2` is active, at least one unlisted JUnit
# test failed, and zero non-JUnit/crash/policy/inventory faults occurred), or
# `fail` (blocking fault). Strictly isolates JUnit inputs per step (or explicit
# chunk/evidence path `$3`) so stale JUnit from an earlier step or chunk can
# never mask a failure in another.
ratchet_outcome="fail"
evaluate_t2_ratchet() {
  local step=$1 status=$2 explicit_junit=${3:-} inv_fault=${4:-0} file has_junit=0 rc=0 ratchet_args=()
  ratchet_outcome="fail"
  [[ $form == t2 ]] || return "$status"
  ratchet_args=(--exit-status "$status")
  if [[ ${GOODFETCH_OBSERVE_T2:-0} == 1 ]]; then
    ratchet_args+=(--observe-t2)
  fi
  if [[ -s target/non-junit-failure.txt ]]; then
    ratchet_args+=(--non-test-failure)
  fi
  if [[ $inv_fault -eq 1 ]]; then
    ratchet_args+=(--inventory-fault)
  fi
  if [[ -n $explicit_junit ]]; then
    if [[ -d $explicit_junit && -f $explicit_junit/manifest.json ]]; then
      ratchet_args+=(--evidence-dir "$explicit_junit")
      has_junit=1
    elif [[ -f $explicit_junit || -d $explicit_junit ]]; then
      ratchet_args+=(--junit "$explicit_junit")
      has_junit=1
    fi
  elif [[ $step == smoke-journeys ]]; then
    for file in target/smoke-junit/*.xml; do
      if [[ -f $file ]]; then
        ratchet_args+=(--junit "$file")
        has_junit=1
      fi
    done
  else
    if [[ -f target/nextest/t2/junit.xml ]]; then
      ratchet_args+=(--junit target/nextest/t2/junit.xml)
      has_junit=1
    fi
    for file in target/junit/*.xml; do
      if [[ -f $file ]]; then
        ratchet_args+=(--junit "$file")
        has_junit=1
      fi
    done
  fi
  if [[ $status -eq 0 && $has_junit -eq 0 && $inv_fault -eq 0 && ! -s target/non-junit-failure.txt ]]; then
    ratchet_outcome="pass"
    return 0
  fi
  just _gate-evaluate-ratchet "${ratchet_args[@]}" || rc=$?
  if [[ $rc -eq 0 ]]; then
    ratchet_outcome="pass"
    if [[ $status -ne 0 ]]; then
      echo "Gate step $step: all failures accounted for in the known-failures ratchet (no-new-red T2 pass)" >&2
    fi
    return 0
  elif [[ $rc -eq 10 && ${GOODFETCH_OBSERVE_T2:-0} == 1 ]]; then
    ratchet_outcome="waived"
    echo "Gate step $step: JUnit-only unlisted failures recorded as waived under --observe-t2 (raw exit status $status)" >&2
    return 0
  fi
  ratchet_outcome="fail"
  return 1
}
# Captures a `t2-integration` command's stderr into `$1` while echoing it back
# to stderr unchanged so `check_t2_circuit_breaker --log` can inspect service
# and infrastructure fault markers without disturbing stdout.
# shellcheck disable=SC2329 # called through timed
run_logged() {
  local log_file=$1 status=0
  shift
  mkdir -p target/t2-logs
  : >"$log_file"
  "$@" 2>"$log_file" || status=$?
  [[ ! -s $log_file ]] || cat "$log_file" >&2
  return "$status"
}
# Removes what an earlier run of a step left of the files its record reads,
# so they are this run's.
clear_evidence() {
  case $1 in
    stress) rm -rf target/stress-selection.tsv target/stress-red-commands.tsv target/junit/repeat-* ;;
    smoke-journeys) rm -rf target/smoke-junit target/non-junit-failure.txt ;;
    pre-merge | t2-suite) rm -rf target/t2-junit target/t2-smoke-evidence target/nextest/t2/junit.xml target/junit/*.xml target/non-junit-failure.txt target/docs-samples-counts ;;
  esac
}
# When the gated step began, which a failed stress run's clean passes age from.
started=""
# Copies what the test runners have written, as it is when a step ends red,
# to target/red-steps/<step>/, for the failing gate's kept results
# (ci/merge-pr.sh): the gate goes on, and the steps after a red one clear or
# write over those files. The stress run removes nextest's JUnit files before
# each of its counts, and each suite writes Vitest's, Playwright's and
# pytest's anew. It covers the host's steps the gate records; the steps
# beside and the docs form get no folder. A
# folder or a copy that cannot be made only warns: it changes no verdict.
keep_results() {
  local kept=target/red-steps/$1 results
  for results in target/nextest target/junit target/smoke-junit target/gate-evidence; do
    [[ -e $results ]] || continue
    if ! { mkdir -p "$kept" && cp -R "$results" "$kept/"; }; then
      echo "warning: $results, as the red step $1 left it, was not kept in $kept" >&2
    fi
  done
}
# Verified `t2-suite` non-Rust JUnit evidence captured on the current head for
# `smoke-journeys` deduplication (`#4309` `N2`). Empty whenever `t2-suite` did
# not run in this gate run, was waived/red/halted, or produced no non-Rust JUnit.
t2_smoke_evidence=""
capture_t2_smoke_evidence() {
  local effective_status=$1 halted=${2:-} ev_dir=${3:-} head copied=0 runner rel
  t2_smoke_evidence=""
  rm -rf target/t2-smoke-evidence
  [[ $form == t2 ]] || return 0
  [[ $effective_status -eq 0 && -z $halted && ${suite_inventory_failed:-0} -eq 0 ]] || return 0
  [[ ! -s target/non-junit-failure.txt ]] || return 0
  [[ -n $ev_dir && -f "$ev_dir/manifest.json" ]] || return 0
  jq -e '(.non_test_failures // []) | length == 0' "$ev_dir/manifest.json" >/dev/null 2>&1 || return 0
  head=$(git rev-parse --verify --quiet HEAD 2>/dev/null || echo "")
  [[ -n $head ]] || return 0
  mkdir -p target/t2-smoke-evidence
  for runner in vitest pytest; do
    rel=$(jq -r --arg r "$runner" '
      (.runners // [])
      | map(select(.runner == $r and .exit_status == 0 and ((.junit_paths // []) | length > 0)))
      | .[0].junit_paths[0] // empty
    ' "$ev_dir/manifest.json" 2>/dev/null || true)
    if [[ -n $rel && $rel != /* && $rel != *..* && -f "$ev_dir/$rel" ]]; then
      cp "$ev_dir/$rel" "target/t2-smoke-evidence/${runner}.xml"
      copied=1
    fi
  done
  if [[ $copied -eq 0 ]]; then
    rm -rf target/t2-smoke-evidence
    return 0
  fi
  printf '{"head":"%s","step":"t2-suite","status":"pass","waived":false,"inventory_fault":false}\n' \
    "$head" >target/t2-smoke-evidence/provenance.json
  t2_smoke_evidence="target/t2-smoke-evidence"
}
# Runs a step's command, records its result, and, when it ended red, keeps
# its result files and notes the step. A result that cannot be recorded ends
# the gate.
gated() {
  local step=$1 status=0 log_file="" ev_dir="" manifest_missing=0 cmd_env=()
  shift
  mark_test_step "$step"
  clear_evidence "$step"
  step_evidence_dirs=()
  if step_requires_evidence "$step"; then
    allocate_evidence_dir "$step"
    ev_dir=$current_evidence_dir
    step_evidence_dirs=("$ev_dir")
    cmd_env=(env "GOODFETCH_EVIDENCE_DIR=$ev_dir" "GOODFETCH_EVIDENCE_STEP=$step")
  fi
  local cmd=("$@")
  if [[ ${1:-} == just ]]; then
    shift
    if [[ ${#cmd_env[@]} -gt 0 || ($form == t2 && $step == smoke-journeys) ]]; then
      cmd=(just ${gate_just_args[@]+"${gate_just_args[@]}"} "$@")
    else
      cmd=(just "$@")
    fi
  fi
  started=$(date +%s)
  if [[ ${current_stage:-} == t2-integration && $fail_fast != 0 ]]; then
    log_file="target/t2-logs/${step}.log"
    if [[ $form == t2 && $step == smoke-journeys ]]; then
      if [[ -n $t2_smoke_evidence ]]; then
        timed "$step" run_logged "$log_file" ${cmd_env[@]+"${cmd_env[@]}"} env GOODFETCH_TEST_KEEP_GOING=1 GOODFETCH_T2_SMOKE_EVIDENCE="$t2_smoke_evidence" "${cmd[@]}" || status=$?
      else
        timed "$step" run_logged "$log_file" ${cmd_env[@]+"${cmd_env[@]}"} env GOODFETCH_TEST_KEEP_GOING=1 "${cmd[@]}" || status=$?
      fi
    else
      timed "$step" run_logged "$log_file" ${cmd_env[@]+"${cmd_env[@]}"} "${cmd[@]}" || status=$?
    fi
  else
    if [[ $form == t2 && $step == smoke-journeys ]]; then
      if [[ -n $t2_smoke_evidence ]]; then
        timed "$step" ${cmd_env[@]+"${cmd_env[@]}"} env GOODFETCH_TEST_KEEP_GOING=1 GOODFETCH_T2_SMOKE_EVIDENCE="$t2_smoke_evidence" "${cmd[@]}" || status=$?
      else
        timed "$step" ${cmd_env[@]+"${cmd_env[@]}"} env GOODFETCH_TEST_KEEP_GOING=1 "${cmd[@]}" || status=$?
      fi
    else
      timed "$step" ${cmd_env[@]+"${cmd_env[@]}"} "${cmd[@]}" || status=$?
    fi
  fi
  if [[ -n $ev_dir ]]; then
    if ! require_evidence_manifest "$step" "$ev_dir"; then
      manifest_missing=1
      [[ $status -ne 0 ]] || status=1
    fi
  fi
  local dirty_tree=0 inv_failed=0
  suite_inventory_failed=0
  if ! check_worktree_clean "$step"; then
    dirty_tree=1
    [[ $status -ne 0 ]] || status=1
  fi
  if [[ -n $ev_dir && $manifest_missing -eq 0 && $dirty_tree -eq 0 ]]; then
    if ! inventory_check "$step"; then
      inv_failed=1
      [[ $status -ne 0 ]] || status=1
    fi
  fi
  local raw_status=$status record_status=pass
  [[ $status -eq 0 ]] || record_status=fail
  if [[ $form == t2 && ${current_stage:-} == t2-integration && $step == smoke-journeys && $manifest_missing -eq 0 && $dirty_tree -eq 0 ]]; then
    evaluate_t2_ratchet "$step" "$status" "$ev_dir" "$inv_failed" || true
    record_status=$ratchet_outcome
  fi
  if [[ $record_status != pass && ${current_stage:-} == t2-integration && $fail_fast != 0 ]]; then
    if ! check_t2_circuit_breaker "$step" "$raw_status" "$log_file"; then
      record_status=fail
    fi
  fi
  record "$step" "$record_status"
  [[ $record_status == pass ]] || keep_results "$step"
  if [[ $record_status == fail ]]; then
    local fail_status=$status
    [[ $fail_status -ne 0 ]] || fail_status=1
    went_red "$step" "$fail_status"
  fi
}
# The Pre-merge suite's tests (`just` with these arguments), then the
# exercise audit of the tests that ran (ADR 0072): one step, recorded once
# both have ended. The audit also runs after the suite's 100, nextest's
# tests red and its doctests green, which stays the step's status when the
# audit passes: `record` then judges each crate by the run's JUnit file (the
# test-gate audit's option 4b).
suite=()
suite_step=pre-merge
suite_evidence_dir=""
suite_nextest_status=0
suite_audit_failed=0
pre_merge_chunked=0
# shellcheck disable=SC2329 # called through timed
suite_and_audit() {
  local status=0 audit_status=0
  suite_nextest_status=0
  suite_audit_failed=0
  if [[ $suite_step == t2-suite ]]; then
    GOODFETCH_EVIDENCE_DIR="$suite_evidence_dir" GOODFETCH_EVIDENCE_STEP="$suite_step" GOODFETCH_TEST_KEEP_GOING=1 just "${suite[@]}" || status=$?
  else
    GOODFETCH_EVIDENCE_DIR="$suite_evidence_dir" GOODFETCH_EVIDENCE_STEP="$suite_step" just "${suite[@]}" || status=$?
  fi
  suite_nextest_status=$status
  [[ $suite_step == pre-merge ]] || return "$status"
  [[ $status -eq 0 || $status -eq 100 ]] || return "$status"
  just features-audit || audit_status=$?
  if [[ $audit_status -ne 0 ]]; then
    suite_audit_failed=1
    return "$audit_status"
  fi
  return "$status"
}
pre_merge_suite() {
  local step_name=$1 status=0 raw_status=0 halted="" log_file="" manifest_missing=0
  shift
  suite_step=$step_name
  log_file="target/t2-logs/${step_name}.log"
  mark_test_step "$step_name"
  clear_evidence "$step_name"
  allocate_evidence_dir "$step_name"
  suite_evidence_dir=$current_evidence_dir
  step_evidence_dirs=("$suite_evidence_dir")
  pre_merge_chunked=0
  suite=("$@")
  mkdir -p target/docs-samples-counts
  local docs_counts_dir="$PWD/target/docs-samples-counts"
  local docs_run_id
  docs_run_id="gate-$(date -u +%Y%m%dT%H%M%SZ)-$$-${step_name}"
  local docs_expected_products="" has_shuffled_all=0 has_collie=0 has_foxhound=0 arg
  for arg in "$@"; do
    case "$arg" in
      --shuffled-all) has_shuffled_all=1 ;;
      goodfetch-collie) has_collie=1 ;;
      goodfetch-foxhound) has_foxhound=1 ;;
    esac
  done
  if [[ $has_shuffled_all -eq 0 ]]; then
    if [[ $has_collie -eq 1 && $has_foxhound -eq 1 ]]; then
      docs_expected_products=""
    elif [[ $has_collie -eq 1 ]]; then
      docs_expected_products="collie"
    elif [[ $has_foxhound -eq 1 ]]; then
      docs_expected_products="foxhound"
    else
      docs_expected_products="none"
    fi
  fi
  export GOODFETCH_DOCS_SAMPLES_COUNTS_DIR="$docs_counts_dir"
  export GOODFETCH_DOCS_SAMPLES_RUN_ID="$docs_run_id"
  export GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS="$docs_expected_products"
  if [[ $fail_fast != 0 ]]; then
    timed "$step_name" run_logged "$log_file" suite_and_audit || status=$?
  else
    timed "$step_name" suite_and_audit || status=$?
  fi
  unset GOODFETCH_DOCS_SAMPLES_COUNTS_DIR GOODFETCH_DOCS_SAMPLES_RUN_ID GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS
  raw_status=$status
  if ! require_evidence_manifest "$step_name" "$suite_evidence_dir"; then
    manifest_missing=1
    [[ $status -ne 0 ]] || status=1
  fi
  local dirty_tree=0 inv_failed=0
  suite_inventory_failed=0
  if ! check_worktree_clean "$step_name"; then
    dirty_tree=1
    [[ $status -ne 0 ]] || status=1
  fi
  if [[ $manifest_missing -eq 0 && $dirty_tree -eq 0 ]]; then
    if ! inventory_check "$step_name"; then
      inv_failed=1
      [[ $status -ne 0 ]] || status=1
    fi
  fi
  local record_status=pass
  [[ $status -eq 0 ]] || record_status=fail
  if [[ $step_name == t2-suite && $manifest_missing -eq 0 && $dirty_tree -eq 0 ]]; then
    evaluate_t2_ratchet "$step_name" "$status" "$suite_evidence_dir" "$inv_failed" || true
    record_status=$ratchet_outcome
  fi
  if [[ $record_status != pass && $fail_fast != 0 ]]; then
    if ! check_t2_circuit_breaker "$step_name" "$raw_status" "$log_file"; then
      halted="--halted"
      record_status=fail
    fi
  fi
  if [[ $step_name == t2-suite ]]; then
    local smoke_effective=1
    [[ $record_status != pass ]] || smoke_effective=0
    capture_t2_smoke_evidence "$smoke_effective" "$halted" "$suite_evidence_dir"
  fi
  record "$step_name" "$record_status" "$halted"
  [[ $record_status == pass ]] || keep_results "$step_name"
  if [[ $record_status == fail ]]; then
    local fail_status=$status
    [[ $fail_status -ne 0 ]] || fail_status=1
    went_red "$step_name" "$fail_status"
  fi
}
# Runs a `pre-merge` or `t2-suite` Rust crate list in chunks of
# `GOODFETCH_GATE_T2_CHUNK_SIZE` (default 8 when `$fail_fast != 0`), checking
# the bounded circuit breaker after each failing chunk and preserving collected
# JUnit XML from every completed green chunk (#4202). Runs non-Rust suites
# (`--shuffled-all --non-rust-only`) and, for `pre-merge`, `just features-audit`
# once after Rust chunks finish without tripping the breaker.
pre_merge_suite_chunked() {
  local step_name=$1 chunk_size=$2 suite_name=pre-merge junit_file=target/nextest/ci/junit.xml
  shift 2
  if [[ $step_name == t2-suite ]]; then
    suite_name=t2
    junit_file=target/nextest/t2/junit.xml
  fi
  local rust_crates=("$@") idx=0 chunk_num=0 overall=0 chunk_status halted="" non_rust_status=0 non_rust_ran=0 any_waived=0 non_rust_record_status=fail chunk_log="" chunk_ev_dir="" chunk_manifest_missing=0 non_rust_ev_dir="" non_rust_manifest_missing=0
  mark_test_step "$step_name"
  pre_merge_chunked=1
  suite_nextest_status=0
  suite_audit_failed=0
  suite_compile_failed=0
  suite_inventory_failed=0
  step_evidence_dirs=()
  rm -rf target/t2-junit target/t2-smoke-evidence target/t2-references target/t2-quarantine.json target/non-junit-failure.txt target/docs-samples-counts
  mkdir -p target/t2-junit target/t2-references target/docs-samples-counts
  local docs_run_id docs_counts_dir="$PWD/target/docs-samples-counts"
  local quarantine_file="$PWD/target/t2-quarantine.json"
  local tools_manifest="$PWD/target/test-tools.json"
  docs_run_id="gate-$(date -u +%Y%m%dT%H%M%SZ)-$$-${step_name}"
  # Hoist test-tool builds and quarantine exclusions once before chunk 1 (Spec #4301 / #4307).
  local tools_status=0
  if [[ -n ${GOODFETCH_TEST_ENGINE:-} ]]; then
    timed "$step_name" just _test-tools --engine "$GOODFETCH_TEST_ENGINE" || tools_status=$?
  else
    timed "$step_name" just _test-tools || tools_status=$?
  fi
  if [[ $tools_status -ne 0 ]]; then
    suite_compile_failed=1
    overall=$tools_status
    halted="--halted"
  fi
  if [[ -z $halted ]]; then
    local quarantine_status=0
    timed "$step_name" just _quarantine-exclude >"$quarantine_file" || quarantine_status=$?
    if [[ $quarantine_status -ne 0 ]]; then
      suite_compile_failed=1
      overall=$quarantine_status
      halted="--halted"
    fi
  fi
  for ((idx = 0; idx < ${#rust_crates[@]}; idx += chunk_size)); do
    [[ -z $halted ]] || continue
    local chunk=("${rust_crates[@]:idx:chunk_size}")
    chunk_num=$((chunk_num + 1))
    chunk_status=0
    chunk_manifest_missing=0
    chunk_log="target/t2-logs/${step_name}-chunk-${chunk_num}.log"
    allocate_evidence_dir "$step_name" "chunk-${chunk_num}"
    chunk_ev_dir=$current_evidence_dir
    step_evidence_dirs+=("$chunk_ev_dir")
    rm -f "$junit_file" target/non-junit-failure.txt
    local chunk_env=(
      GOODFETCH_EVIDENCE_DIR="$chunk_ev_dir"
      GOODFETCH_EVIDENCE_STEP="$step_name"
      GOODFETCH_EVIDENCE_CHUNK="chunk-${chunk_num}"
      GOODFETCH_TEST_UNIFIED_WORKSPACE=1
      GOODFETCH_TEST_TOOLS="$tools_manifest"
      GOODFETCH_TEST_TOOLS_PREPARED=1
      GOODFETCH_TEST_QUARANTINE_FILE="$quarantine_file"
      GOODFETCH_TEST_SKIP_DOCTESTS=1
      GOODFETCH_TEST_DEFER_UNREFERENCED=1
      GOODFETCH_DOCS_SAMPLES_DEFER_CHECK=1
      GOODFETCH_DOCS_SAMPLES_COUNTS_DIR="$docs_counts_dir"
      GOODFETCH_DOCS_SAMPLES_RUN_ID="$docs_run_id"
    )
    if [[ $step_name == t2-suite ]]; then
      chunk_env+=(GOODFETCH_TEST_KEEP_GOING=1)
    else
      chunk_env+=(INSTA_SNAPSHOT_REFERENCES_FILE="$PWD/target/t2-references/chunk-${chunk_num}.txt")
    fi
    timed "$step_name" run_logged "$chunk_log" env "${chunk_env[@]}" just ${gate_just_args[@]+"${gate_just_args[@]}"} test "$suite_name" "${chunk[@]}" || chunk_status=$?
    if [[ -f $junit_file ]]; then
      cp "$junit_file" "target/t2-junit/chunk-${chunk_num}.xml"
    fi
    # A Rust compile error or runner crash (non-zero non-100 without JUnit, or
    # a recorded `nextest-crash:` in target/non-junit-failure.txt) must fail
    # closed and mark every planned crate red so no crate is recorded green.
    local chunk_compile_error=0
    if [[ -s target/non-junit-failure.txt ]] || { [[ $chunk_status -ne 0 && $chunk_status -ne 100 && ! -f $junit_file ]]; }; then
      chunk_compile_error=1
    fi
    if ! require_evidence_manifest "$step_name" "$chunk_ev_dir"; then
      chunk_manifest_missing=1
      [[ $chunk_status -ne 0 ]] || chunk_status=1
    fi
    if ! check_worktree_clean "${step_name} chunk-${chunk_num}"; then
      [[ $chunk_status -ne 0 ]] || chunk_status=1
      [[ $overall -ne 0 ]] || overall=$chunk_status
      halted="--halted"
      breaker_tripped=$dirty_worktree_halted
      continue
    fi
    local chunk_record_status=pass
    [[ $chunk_status -eq 0 ]] || chunk_record_status=fail
    if [[ $step_name == t2-suite && $chunk_compile_error -eq 0 && $chunk_manifest_missing -eq 0 ]]; then
      evaluate_t2_ratchet "$step_name" "$chunk_status" "$chunk_ev_dir" || true
      chunk_record_status=$ratchet_outcome
    fi
    if [[ $chunk_record_status == waived ]]; then
      if ! check_t2_circuit_breaker "$step_name" "$chunk_status" "$chunk_log"; then
        chunk_record_status=fail
        halted="--halted"
      else
        any_waived=1
      fi
    fi
    if [[ $chunk_record_status == fail ]]; then
      if [[ $overall -eq 0 ]]; then
        overall=$chunk_status
        [[ $overall -ne 0 ]] || overall=1
      fi
      if [[ $suite_nextest_status -eq 0 ]]; then
        suite_nextest_status=$chunk_status
      elif [[ $chunk_status -ne 100 ]]; then
        suite_nextest_status=$chunk_status
      fi
      if [[ $chunk_compile_error -eq 1 ]]; then
        suite_compile_failed=1
        halted="--halted"
      elif [[ -z $halted ]] && ! check_t2_circuit_breaker "$step_name" "$chunk_status" "$chunk_log"; then
        halted="--halted"
      fi
    fi
  done
  # Run doctests once over all planned Rust crates after all Rust chunks finish (Spec #4301 / #4307).
  if [[ -z $halted && $overall -eq 0 && ${#rust_crates[@]} -gt 0 ]]; then
    local doc_status=0 doc_log="target/t2-logs/${step_name}-doctests.log"
    timed "$step_name" run_logged "$doc_log" env \
      GOODFETCH_TEST_TOOLS="$tools_manifest" \
      GOODFETCH_DOCS_SAMPLES_COUNTS_DIR="$docs_counts_dir" \
      GOODFETCH_DOCS_SAMPLES_RUN_ID="$docs_run_id" \
      just ${gate_just_args[@]+"${gate_just_args[@]}"} _test-doctests "${rust_crates[@]}" || doc_status=$?
    if [[ $doc_status -ne 0 ]]; then
      mkdir -p target
      echo "doctests:$doc_status" >>target/non-junit-failure.txt
      suite_compile_failed=1
      overall=$doc_status
    fi
  fi
  # Judge unreferenced insta snapshots once after all Rust chunks finish for `pre-merge` (Spec #4301 / #4307).
  if [[ $step_name == pre-merge && -z $halted && $overall -eq 0 && ${#rust_crates[@]} -gt 0 ]]; then
    local unref_status=0
    timed "$step_name" just _test-unreferenced-snapshots "$quarantine_file" target/t2-references "${rust_crates[@]}" || unref_status=$?
    if [[ $unref_status -ne 0 ]]; then
      mkdir -p target
      echo "unreferenced-snapshots:$unref_status" >>target/non-junit-failure.txt
      suite_compile_failed=1
      overall=$unref_status
    fi
  fi
  if [[ -z $halted && $suite_compile_failed -eq 0 ]]; then
    local non_rust_log="target/t2-logs/${step_name}-non-rust.log"
    allocate_evidence_dir "$step_name" "non-rust"
    non_rust_ev_dir=$current_evidence_dir
    step_evidence_dirs+=("$non_rust_ev_dir")
    non_rust_manifest_missing=0
    local non_rust_dirty=0
    rm -rf target/junit/*.xml target/non-junit-failure.txt
    local non_rust_env=(
      GOODFETCH_EVIDENCE_DIR="$non_rust_ev_dir"
      GOODFETCH_EVIDENCE_STEP="$step_name"
      GOODFETCH_EVIDENCE_CHUNK="non-rust"
      GOODFETCH_TEST_TOOLS="$tools_manifest"
      GOODFETCH_TEST_TOOLS_PREPARED=1
      GOODFETCH_TEST_QUARANTINE_FILE="$quarantine_file"
      GOODFETCH_DOCS_SAMPLES_DEFER_CHECK=1
      GOODFETCH_DOCS_SAMPLES_COUNTS_DIR="$docs_counts_dir"
      GOODFETCH_DOCS_SAMPLES_RUN_ID="$docs_run_id"
    )
    if [[ $step_name == t2-suite ]]; then
      non_rust_ran=1
      non_rust_env+=(GOODFETCH_TEST_KEEP_GOING=1)
      timed "$step_name" run_logged "$non_rust_log" env "${non_rust_env[@]}" just ${gate_just_args[@]+"${gate_just_args[@]}"} test "$suite_name" --shuffled-all --non-rust-only || non_rust_status=$?
      if ! require_evidence_manifest "$step_name" "$non_rust_ev_dir"; then
        non_rust_manifest_missing=1
        [[ $non_rust_status -ne 0 ]] || non_rust_status=1
      fi
      if ! check_worktree_clean "${step_name} non-rust"; then
        non_rust_dirty=1
        [[ $non_rust_status -ne 0 ]] || non_rust_status=1
      fi
      non_rust_record_status=pass
      [[ $non_rust_status -eq 0 ]] || non_rust_record_status=fail
      if [[ $non_rust_manifest_missing -eq 0 && $non_rust_dirty -eq 0 ]]; then
        evaluate_t2_ratchet "$step_name" "$non_rust_status" "$non_rust_ev_dir" || true
        non_rust_record_status=$ratchet_outcome
      fi
    else
      timed "$step_name" run_logged "$non_rust_log" env "${non_rust_env[@]}" just ${gate_just_args[@]+"${gate_just_args[@]}"} test "$suite_name" --shuffled-all --non-rust-only || non_rust_status=$?
      if ! require_evidence_manifest "$step_name" "$non_rust_ev_dir"; then
        non_rust_manifest_missing=1
        [[ $non_rust_status -ne 0 ]] || non_rust_status=1
      fi
      if ! check_worktree_clean "${step_name} non-rust"; then
        non_rust_dirty=1
        [[ $non_rust_status -ne 0 ]] || non_rust_status=1
      fi
      non_rust_record_status=pass
      [[ $non_rust_status -eq 0 ]] || non_rust_record_status=fail
    fi
    if [[ $non_rust_record_status == waived ]]; then
      if ! check_t2_circuit_breaker "$step_name" "$non_rust_status" "$non_rust_log"; then
        non_rust_record_status=fail
        halted="--halted"
      else
        any_waived=1
      fi
    fi
    if [[ $non_rust_record_status == fail ]]; then
      if [[ $overall -eq 0 ]]; then
        overall=$non_rust_status
        [[ $overall -ne 0 ]] || overall=1
      fi
      if [[ $non_rust_dirty -eq 1 ]]; then
        halted="--halted"
        breaker_tripped=$dirty_worktree_halted
      elif [[ -z $halted ]] && ! check_t2_circuit_breaker "$step_name" "$non_rust_status" "$non_rust_log"; then
        halted="--halted"
      fi
    fi
  fi
  if [[ -z $halted && $overall -eq 0 && -f "target/docs-samples/manifest.json" ]]; then
    local has_collie=0 has_foxhound=0 crate_name
    for crate_name in "${rust_crates[@]}"; do
      [[ $crate_name != goodfetch-collie ]] || has_collie=1
      [[ $crate_name != goodfetch-foxhound ]] || has_foxhound=1
    done
    local docs_check_args=(--runner-counts-dir "$docs_counts_dir" --expected-run-id "$docs_run_id")
    if [[ $has_collie -eq 1 && $has_foxhound -eq 1 ]]; then
      docs_check_args+=(--require-runner-counts)
    elif [[ $has_collie -eq 1 ]]; then
      docs_check_args+=(--require-runner-counts --expected-product collie)
    elif [[ $has_foxhound -eq 1 ]]; then
      docs_check_args+=(--require-runner-counts --expected-product foxhound)
    else
      docs_check_args+=(--expected-product none)
    fi
    if [[ -f "target/docs-site/language-check.json" ]]; then
      docs_check_args+=(--language-check target/docs-site/language-check.json)
    fi
    local docs_check_status=0
    if [[ -n $gate_xtask_bin ]]; then
      timed "$step_name" "$gate_xtask_bin" docs-samples check "${docs_check_args[@]}" || docs_check_status=$?
    else
      timed "$step_name" cargo run --quiet --bin xtask -- docs-samples check "${docs_check_args[@]}" || docs_check_status=$?
    fi
    if [[ $docs_check_status -ne 0 ]]; then
      mkdir -p target
      echo "docs-samples-check:$docs_check_status" >> target/non-junit-failure.txt
      overall=$docs_check_status
    fi
  fi
  if [[ $step_name == pre-merge && -z $halted && ( $overall -eq 0 || $overall -eq 100 ) ]]; then
    local audit_status=0
    timed "$step_name" just features-audit || audit_status=$?
    if [[ $audit_status -ne 0 ]]; then
      suite_audit_failed=1
      overall=$audit_status
    fi
  fi
  if [[ -z $halted && $suite_compile_failed -eq 0 ]]; then
    if ! inventory_check "$step_name"; then
      [[ $overall -ne 0 ]] || overall=1
      if [[ $step_name == t2-suite ]]; then
        evaluate_t2_ratchet "$step_name" "$overall" "" 1 || true
      fi
    fi
  fi
  local step_record_status=pass
  if [[ $overall -ne 0 || -n $halted || ${suite_inventory_failed:-0} -eq 1 ]]; then
    step_record_status=fail
  elif [[ $any_waived -eq 1 ]]; then
    step_record_status=waived
  fi
  if [[ $step_name == t2-suite && $non_rust_ran -eq 1 ]]; then
    local smoke_effective=1
    [[ $non_rust_record_status != pass || $step_record_status != pass ]] || smoke_effective=0
    capture_t2_smoke_evidence "$smoke_effective" "$halted" "$non_rust_ev_dir"
  fi
  record "$step_name" "$step_record_status" "$halted"
  [[ $step_record_status == pass ]] || keep_results "$step_name"
  if [[ $step_record_status == fail ]]; then
    local fail_status=1
    [[ $overall -eq 0 ]] || fail_status=$overall
    went_red "$step_name" "$fail_status"
  fi
}
# Routes `pre-merge` or `t2-suite` (`action=part` or `action=run`) through
# chunked Rust execution whenever `$fail_fast != 0` and the planned Rust crate
# count exceeds `GOODFETCH_GATE_T2_CHUNK_SIZE` (default 8; set `0` to disable
# chunking).
maybe_run_pre_merge() {
  local step_name=$1 mode=$2 suite_name=pre-merge
  shift 2
  [[ $step_name != t2-suite ]] || suite_name=t2
  local t2_chunk_size=${GOODFETCH_GATE_T2_CHUNK_SIZE:-8}
  local members_raw="" members=() rust_crates=() member
  if [[ $mode == part ]]; then
    members=("$@")
  elif [[ -n $plan ]]; then
    members_raw=$(output_value members "$plan" 2>/dev/null || true)
    read -ra members <<<"$members_raw"
  fi
  for member in ${members[@]+"${members[@]}"}; do
    if [[ $member != */* && $member != :* && ! -f "$member/package.json" && ! -f "$member/pyproject.toml" && ! -f "$member" ]]; then
      rust_crates+=("$member")
    fi
  done
  if [[ $fail_fast != 0 && $t2_chunk_size =~ ^[0-9]+$ ]] && ((t2_chunk_size > 0 && ${#rust_crates[@]} > t2_chunk_size)); then
    pre_merge_suite_chunked "$step_name" "$t2_chunk_size" "${rust_crates[@]}"
  elif [[ $mode == part ]]; then
    pre_merge_suite "$step_name" test "$suite_name" --shuffled-all "${members[@]}"
  else
    pre_merge_suite "$step_name" "$@"
  fi
}
# A part of a step run per member: the Pre-merge suite reruns every Vitest,
# Playwright and pytest test, as a full run does, in the head's order
# (`--shuffled-all`), and nextest over its crates; the stress
# run takes the new and changed tests of the members the change since the
# earlier run reaches, and each test that change changed, each running what
# its count still owes after the clean passes the plan kept (#2233) against
# the change's own merge base.
run_part() {
  local part members=()
  case $1 in
    pre-merge | t2-suite)
      part=$(members_of "$1")
      read -ra members <<<"$part"
      maybe_run_pre_merge "$1" part ${members[@]+"${members[@]}"}
      ;;
    stress)
      part=$(output_value stress.members "$plan")
      read -ra members <<<"$part"
      local earned_rel=""
      earned_rel=$(output_value earned.file "$plan" 2>/dev/null || printf '%s.earned\n' "$planned")
      gated stress just stress "" "$previous" "$records/$earned_rel" "" "${members[@]}"
      ;;
    quick)
      part=$(members_of "$1")
      read -ra members <<<"$part"
      gated quick just test quick --shuffled-all "${members[@]}"
      ;;
    *)
      echo "error: the plan runs a part of $1, which runs no member's tests" >&2
      exit 1
      ;;
  esac
}
# A step the plan runs nowhere here: covered by another step of the form,
# or, in a hosted job, another layer's (`left`); its why says which.
not_run() {
  local why
  why=$(output_value "$1.why" "$plan") || return
  echo "Gate step $1: not run ($why)"
}
# A step a hosted run on the head's tree ended red (`red`): the gate is
# red, naming it, and runs it not again (ADR 0064).
red_elsewhere() {
  local why
  why=$(output_value "$1.why" "$plan") || return
  echo "Gate step $1: red ($why)"
  went_red "$1 ($why)" 1
}
# A step on the host, as its plan has it: reused, run in part, or run in
# full with its `just` command.
run_step() {
  local step=$1 planned_action
  shift
  planned_action=$(action "$step")
  case $planned_action in
    reuse) reused "$step" ;;
    covered | left) not_run "$step" ;;
    red) red_elsewhere "$step" ;;
    part) run_part "$step" ;;
    run)
      if [[ $step == pre-merge || $step == t2-suite ]]; then
        maybe_run_pre_merge "$step" run "$@"
      else
        gated "$step" just "$@"
      fi
      ;;
    *)
      echo "error: the plan's action for $step is $planned_action, not run, part, reuse, covered, left or red" >&2
      exit 1
      ;;
  esac
}
# A step beside the host's, as its plan has it: reused, not run here, red
# elsewhere, or started beside the host's.
start_beside() {
  local planned_action
  planned_action=$(action "$1")
  case $planned_action in
    reuse) reused "$1" ;;
    covered | left) not_run "$1" ;;
    red) red_elsewhere "$1" ;;
    *)
      mark_test_step "$1"
      if [[ $1 == perf && -n $perf_base ]]; then
        beside "$@" "$perf_base"
      else
        beside "$@"
      fi
      ;;
  esac
}
# Waits for each step started beside the host's and records it: they run
# to their own end, whatever the host's steps gave.
wait_beside() {
  local i status
  for i in "${!beside_names[@]}"; do
    echo "Waiting for ${beside_names[i]}…"
    status=0
    wait "${beside_pids[i]}" || status=$?
    if [[ -z $dirty_worktree_halted ]] && ! check_worktree_clean "${beside_names[i]}"; then
      [[ $status -ne 0 ]] || status=1
    fi
    if [[ $status -ne 0 && $fail_fast != 0 ]]; then
      check_t2_circuit_breaker "${beside_names[i]}" "$status" "target/t2-logs/${beside_names[i]}.log" || true
    fi
    record "${beside_names[i]}" "$status"
    [[ $status -eq 0 ]] || went_red "${beside_names[i]}" "$status"
  done
  beside_names=()
  beside_pids=()
}
# Extract docs samples once before Stage 2 (`cross-compile`) so Collie and
# Foxhound `build.rs` compile against up-to-date `include.rs` files on the first
# build and Stage 3 (`lint`) causes zero mid-gate mtime invalidation (Spec #4301 / #4304).
if [[ $form != docs && -z ${GOODFETCH_GATE_ONLY:-} && -d docs ]]; then
  if [[ -n $gate_xtask_bin ]]; then
    "$gate_xtask_bin" docs-samples extract
  elif command -v cargo >/dev/null 2>&1 && [[ -f xtask/Cargo.toml ]]; then
    cargo run --quiet --bin xtask -- docs-samples extract
  fi
fi
# The form's steps in explicit ordered stages (`pre-filter` -> `cross-compile`
# -> `quick-and-lint` -> `t2-integration`; spec #4186, #4202).
after=()
current_stage=""
for step in "${steps[@]}"; do
  if [[ -n ${GOODFETCH_GATE_ONLY:-} && $step != "$GOODFETCH_GATE_ONLY" ]]; then
    echo "Gate step $step: not run (this job runs $GOODFETCH_GATE_ONLY alone)"
    continue
  fi
  stage=$(output_value "$step.stage" "$listing")
  if [[ -n $current_stage && $stage != "$current_stage" && $fail_fast != 0 && ${#red[@]} -gt 0 ]]; then
    wait_beside
    halted_reason="halted after stage $current_stage before $stage"
    echo "Gate stage $current_stage: halted before $stage (stage fail-fast; ${#red[@]} red step(s))" >&2
    conclude
  fi
  current_stage=$stage
  if [[ -n $breaker_tripped && $stage == t2-integration ]]; then
    echo "Gate step $step: skipped ($breaker_tripped)" >&2
    continue
  fi
  arguments=$(output_value "$step.just" "$listing")
  read -ra command <<<"$arguments"
  kind=$(output_value "$step.kind" "$listing")
  case $kind in
    command)
      status=0
      timed "$step" just "${command[@]}" || status=$?
      if ! check_worktree_clean "$step"; then
        [[ $status -ne 0 ]] || status=1
      fi
      [[ $status -eq 0 ]] || went_red "$step" "$status"
      ;;
    beside) start_beside "$step" "${command[@]}" ;;
    after) after+=("$step") ;;
    step) run_step "$step" "${command[@]}" ;;
    *)
      echo "error: the kind of $step is $kind, not step, beside, after or command" >&2
      exit 1
      ;;
  esac
  if [[ -n $dirty_worktree_halted ]]; then
    wait_beside
    conclude
  fi
done
wait_beside

# Each step after every other starts once those have ended and been
# recorded, alone on the host, as a step beside it is started and waited
# for, so a stop of the gate stops it the same way; skipped when the
# `t2-integration` circuit breaker already tripped.
if [[ -z $breaker_tripped ]]; then
  for step in ${after[@]+"${after[@]}"}; do
    arguments=$(output_value "$step.just" "$listing")
    read -ra command <<<"$arguments"
    start_beside "$step" "${command[@]}"
    wait_beside
  done
else
  for step in ${after[@]+"${after[@]}"}; do
    echo "Gate step $step: skipped ($breaker_tripped)" >&2
  done
fi
conclude
