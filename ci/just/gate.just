# Local merge-gate orchestration, preflight, quick wrapper, T3 safety net, and backstop (`R4`, #4347).

# The pre-push tier (T1): the checks of the change's commits (sign-offs,
# subjects, the floor guard, the scan for secrets), which take seconds, then
# the checks the change's own gate runs at merge (ci/quick.sh): for a change
# of documents alone (`xtask affected`'s `gate=docs`) the checks that read
# documents, else the licence allowlist, lints and in-process tests of what
# changed against the change's base (`all`: the allowlist, every lint and
# the whole workspace). The pre-push hook runs it, and not on a tree it
# already passed on.
quick *all:
    PATH="$(dirname "{{ just_executable() }}"):$PATH" ci/quick.sh {{ all }}

# Prints the commands `just quick` runs, in its order (ci/quick.sh), the
# lints read from their recipes, so an implementer can run by name the ones
# its change reaches before its one final `just quick` (TESTING.md, Commands).
quick-steps:
    #!/usr/bin/env bash
    set -euo pipefail
    just="{{ just_executable() }}"
    echo "# Every step runs even after one failed; the run ends with the list of those that failed (ci/keep-going.sh)."
    echo "# <base>: GOODFETCH_QUICK_BASE, else the branch's upstream off main when it is another branch (never its own remote copy), else origin/main."
    echo "# First, always:"
    echo "just compiler-cache"
    echo "just dco <base>"
    echo "just commit-messages <base>"
    echo "just floor-guard <base>"
    echo "just commit-leaks <base>"
    echo "# A run a green one on the same tree already holds (just _quick-held <head> <base> changed|all) runs nothing after them."
    echo "# The change's gate, its gate= line:"
    echo "cargo run --quiet --locked --bin xtask -- affected --local --since <base>"
    echo "# gate=docs: just lint-documents, and nothing after it."
    echo "# Any other gate: just notices, just lint, then the Quick suite, which runs after a red lint too."
    echo "just notices"
    for recipe in fmt-check lint-documents lint-drift lint-types lint; do
      echo "# just $recipe:"
      GOODFETCH_STEPS_LIST=1 "$just" "$recipe"
    done
    echo "# The Quick suite over what changed:"
    echo "just test-affected quick --local --since <base>"
    echo "# When xtask affected prints codegen-tests=true, xtask's codegen tests:"
    echo "just codegen-tests --local --since <base>"

# Before `just merge` of a batch branch (AGENTS.md, Merging), in its
# worktree: the batch's one `just quick` (ci/batch-check.sh). A run's tickets
# push to `spec/<n>` with no `just quick` of their own (TESTING.md, Checks by
# role, the owner's decision of 2026-11-23), so the batch runs it once on the
# combined tree, against `base`, after installing the locked JavaScript and
# Python dependencies its fresh worktree lacks. A failed install skips it.
batch-check base="origin/main":
    PATH="$(dirname "{{ just_executable() }}"):$PATH" ci/batch-check.sh {{ quote(base) }}

# The Pre-merge suite on this host: the tests of what changed, the Quick
# suite's among them, so `all` runs no Quick suite of its own (ADR 0135's
# amendment of 2026-11-22), the stress run of new and changed tests and the
# static checks' proofs (`all`: the whole workspace). The checks that need Linux run beside
# the other steps, each in its own container, with their lines marked:
# `perf`, `linux` (the tests only Linux decides) and `visual` (the visual
# projects in the pinned Playwright image, ADR 0073); TLC,
# Miri, loom and the Simulation run beside them too, on the host, in folders of their own. The suite waits for
# them and fails when one fails (ci/pre-merge.sh). `windows` (the workspace
# built for Windows and tested under Wine, in its own image) runs last,
# alone, once every other step has ended, since its tests' start deadlines
# miss under their load (issue 3780). A red step ends no form:
# every other step still runs, and the end names each red step. `quick` runs only the
# checks every change needs, for a change no test reads (ADR 0135), and
# `batch` those and the Pre-merge suite, the hosted tier's form for a
# batch's pull request, each member's Pre-merge unit covering its Quick unit
# (#3378). `all`
# on a head descending from a head whose gate ran reruns only the steps and
# members' tests the change since then reaches, with every whole-change
# check, and reuses the other green results (ADR 0135, `xtask gate`).
pre-merge *all:
    PATH="$(dirname "{{ just_executable() }}"):$PATH" ci/pre-merge.sh {{ if xtask_bin != "" { "--xtask " + quote(xtask_bin) + " " } else { "" } }}{{ all }}

# Whether this checkout's builds reuse the C and C++ objects other checkouts
# compiled (TESTING.md, Compiler cache): where the Rust compiler wrapper is
# sccache, it reports sccache's base directories not listing this checkout, or
# CMake's compiler launcher bypassing sccache, and fails on them only where
# COMPILER_CACHE_REQUIRED=1 (the shared build server, `just merge`); where no
# build uses sccache it is skipped. `just quick` and `just merge` run it
# before any build.
compiler-cache:
    ci/compiler-cache.sh

# The full gate's units that only the gate host runs, on this worktree's HEAD
# before `just merge` of a pull request that will take it (the 2026-11-13
# retro: six of nine full gates failed on defects the branch could show
# without the gate's lock): the counted rows and the PR-scoped stress run,
# planned and recorded as the full gate's are.
# Each result goes into the record every worktree shares
# (ci/gate-records.sh), by the layer `preflight`, so `just merge`'s full gate
# on the same tree reuses it; a red step ends no step after it, and the end
# names each red step (ci/pre-merge.sh; ADR 0135's amendment of 2026-11-22).
# Run it in the pull request's own worktree, on a head that holds `main`'s
# tip: the stress run's result holds for that base alone.
# Runs the full gate's gate-host units ahead of it: `just preflight`.
preflight:
    PATH="$(dirname "{{ just_executable() }}"):$PATH" ci/pre-merge.sh preflight

# Merges a pull request only when its gate passes on its head, merged with
# the base's tip when it lacks it (ADR 0135's amendment of 2026-11-17), in a
# clean checkout in the gate's own worktree (AGENTS.md, "Merging"): `just
# pre-merge docs` when it is documents alone (`xtask affected`'s
# `gate=docs`), `just pre-merge quick` (`T1`) when no test reads the change
# (`gate=quick`), and `just pre-merge t2` (`T2` no-new-red ratchet mode, D2;
# pass `--observe-t2` during the initial 3-5 merge observation window) when
# a test reads the change (`gate=full`). Only the owner asks for the full
# gate, `just pre-merge all`, which starts with `just quick all`'s lint and
# runs the Quick suite's tests in its Pre-merge suite: `just merge <number> --full`
# (ADR 0135's note of 2026-11-26). Only the owner skips the stress step:
# `just merge <number> --skip-stress` (ADR 0064 / ADR 0135, records `stress:*`
# as `not-run`). It refuses once 10 merges have landed on
# `main` since the backstop's last green run (ci/merge-cap.sh) unless the
# owner passes `--past-cap`: `just merge <number> --past-cap`. It refuses to start a gate
# under GOODFETCH_GATE_MIN_FREE_GB (65) free on the file system of the gate's
# `target/` or, on Linux, a full gate unless GOODFETCH_LAZYFS names the LazyFS
# build `just stress` needs, keeps a failing gate's log and test results in the common Git
# folder's `goodfetch-gate-failures/` for 30 days, and sweeps the gate's
# `target/` after the gate, still holding its lock. The gate outlives the
# shell that starts it: it runs in a session of its own, with its output in
# the common Git folder's `goodfetch-gate-logs/`, and this command follows
# that log and ends with the gate's status. Stopping this command leaves the
# gate running; SIGTERM to the process it names stops the gate and releases
# its lock.
merge number *override:
    ci/merge-pr.sh {{ number }} {{ override }}

# The steps a form of `just pre-merge` runs (`all`, `changed`, `quick`, `t2`,
# `batch`, `docs` or `preflight`), in their order, with each one's `just` command, which
# ci/pre-merge.sh follows (`xtask gate steps`, ADR 0135).
_gate-steps form:
    {{ _xtask }} gate steps --form {{ form }}

# Executes a gate form through the resource-token step DAG scheduler
# (`xtask gate run`, S3, spec #4312 / #4331). Uses a prebuilt `xtask` binary
# when available so `SIGTERM` reaches the scheduler directly via `exec`.
[positional-arguments]
_gate-run *args:
    #!/usr/bin/env bash
    set -euo pipefail
    xtask_bin="${GOODFETCH_XTASK_BIN:-${CARGO_TARGET_DIR:-target}/debug/xtask}"
    if [[ -x "$xtask_bin" ]]; then
      exec "$xtask_bin" gate run "$@"
    fi
    exec cargo run --quiet --bin xtask -- gate run "$@"

# The incremental gate's plan for HEAD (ADR 0135), from the results earlier
# gate runs of every layer recorded in the folder every worktree shares
# (ci/gate-records.sh); GOODFETCH_GATE_FULL=1 reuses nothing.
# Vitest's and Playwright's listings since a recorded head, the evidence of
# what the TypeScript tests read, load each test file, which reads only the
# keys of the test tool manifest: an empty one serves. Before it reuses a
# green lint on the same tree, the plan reads each quarantined test's issue
# again, as lint's quarantine check does, with the same token. The plan is
# of the form `form` of `just pre-merge`, by the layer `layer`; the hosted
# runs' records a hosted job or the Release suite downloaded
# (GOODFETCH_GATE_HOSTED_RECORDS, ci/hosted-records.sh; `just merge` reads
# none, ADR 0135's note of 2026-11-25) count for the
# hosted-owned steps when they name the repository GOODFETCH_GATE_REPOSITORY
# names; a hosted job's fingerprint names its runner image
# (GOODFETCH_GATE_RUNNER_IMAGE).
_gate-plan form="all" layer="merge" *args:
    ci/gate-plan.sh {{ form }} {{ layer }} {{ quote(xtask_bin) }} {{ args }}

# Records a gate step's result (`pass`, `fail`, or `waived`) for the head the plan was
# made for, which must still be checked out on a clean tree (ADR 0135), by
# the layer `by` that ran it (`merge`, `preflight`, `backstop`); a failed
# step run per member's `evidence` (`--junit`, `--selection`) records each
# crate that passed in full green.
_gate-record by head step status *evidence:
    {{ _xtask }} gate record --records "$(ci/gate-records.sh)" --by {{ by }} --head {{ head }} \
      --now "$(date +%s)" --step {{ step }} --status {{ status }} {{ evidence }}

# Appends the signed run-closed marker to the gate record for `head` once the
# gate run concludes cleanly (`R3`, owner decision `P19`, ADR 0135).
_gate-close head *args:
    {{ _xtask }} gate close --records "$(ci/gate-records.sh)" --head {{ head }} {{ args }}

# Evaluates the `t2-integration` bounded circuit breaker (`#4202`): exits 0
# to continue or 1 when tripped (> 15 new failing tests excluding
# `ci/known-failures.toml`, >= 3 failing packages, or an infrastructure fault).
_gate-circuit-breaker *args:
    {{ _xtask }} gate circuit-breaker {{ args }}

# Evaluates T2 JUnit XML outcomes against `ci/known-failures.toml` in
# no-new-red ratchet mode (`D2`, spec #4187 / #4212): exits `0` (`pass`) when
# every failure is accounted for, `10` (`waived`) when `--observe-t2` waives
# unlisted test failures, or `1` (`fail`), and emits `note[ratchet-cleanup]`
# reminders whenever a listed failure now passes.
_gate-evaluate-ratchet *args:
    {{ _xtask }} gate evaluate-ratchet {{ args }}

# Validates an invocation's immutable evidence directory manifest (`E1`, #4320).
_gate-validate-evidence dir:
    {{ _xtask }} gate validate-evidence --dir {{ dir }}

# Enforces expected runner listings against observed JUnit evidence per
# `(runner, member)` (`E6`, #4308): fails closed on unexpected zero-test units,
# missing/unmatched test IDs, or unreadable manifests/listings.
[positional-arguments]
_gate-inventory *args:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ _xtask }} gate inventory "$@"

# Automatically ingests passing and failing JUnit XML outputs from a local T1
# or T2 gate run into the persistent local history store (`GOODFETCH_RESULTS_DIR`,
# defaulting to `<git-common-dir>/goodfetch-test-results`; spec #4186, #4203).
_gate-ingest-results form status:
    {{ _xtask }} results ingest --local --store "$(ci/results/store-dir.sh)" --form {{ form }} --status {{ status }}

# Checks a gate run's signed verdict before `just merge` merges it (ADR 0135):
# every unit of every required step of `form` holds a signed green result on
# `head` or reused from an earlier signed run on an ancestor with that
# ancestor's tree. Prints each reused ancestor as `origin\t<commit>`. Pass
# `--allow-observe-t2-waived` only from `--observe-t2` merges (`E7`), and
# `--skip-stress` only from owner `--skip-stress` merges (ADR 0064 / ADR 0135).
_gate-verify form head *args:
    #!/usr/bin/env bash
    set -euo pipefail
    verify_args=(--records "$(ci/gate-records.sh)" --form "{{ form }}" --head "{{ head }}")
    if [[ ${GOODFETCH_OBSERVE_T2:-0} == 1 ]]; then
      verify_args+=(--observe-t2)
    fi
    extra_args=({{ args }})
    has_skip_stress=0
    for arg in ${extra_args[@]+"${extra_args[@]}"}; do
      if [[ $arg == --skip-stress ]]; then
        has_skip_stress=1
        break
      fi
    done
    if [[ ${GOODFETCH_GATE_SKIP_STRESS:-0} == 1 && $has_skip_stress -eq 0 ]]; then
      verify_args+=(--skip-stress)
    fi
    {{ _xtask }} gate verify "${verify_args[@]}" ${extra_args[@]+"${extra_args[@]}"}

# Content-keyed docs-site Playwright accessibility sweep helper (`N3`, #4340).
[positional-arguments]
_gate-docs-axe *args:
    #!/usr/bin/env bash
    set -euo pipefail
    xtask_bin="{{ xtask_bin }}"
    if [[ -n "$xtask_bin" ]]; then
      exec "$xtask_bin" gate docs-axe "$@"
    fi
    exec cargo run --quiet --bin xtask -- gate docs-axe "$@"

# Exits 0, naming the run, when `just quick` in the form `form` (`changed` or
# `all`) already passed on `head`'s tree against `base`, on this host and in
# this environment, within a day, as a layer recorded it in the gate's
# records (ci/gate-records.sh; ADR 0135's amendment of 2026-11-22); exits 1,
# saying why, when it is due. As `_gate-plan` does before it reuses a lint,
# it reads each quarantined test's issue again.
_quick-held head base form:
    #!/usr/bin/env bash
    set -euo pipefail
    records=$(ci/gate-records.sh)
    variables=$(ci/gate-variables.sh)
    zizmor_token="${GH_TOKEN:-}${GITHUB_TOKEN:-}${ZIZMOR_GITHUB_TOKEN:-}"
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      {{ _xtask }} gate quick held --records "$records" --head "{{ head }}" \
      --base "{{ base }}" --form {{ form }} --now "$(date +%s)" --environment "$variables" \
      ${zizmor_token:+--zizmor-online}

# Records a run of `just quick` in the form `form` on `head`'s tree against
# `base` (`pass` or `fail`), by the layer `by` that ran it (`quick`,
# `pre-push`), in the gate's records; nothing when the working tree is no
# longer `head`'s or lint's zizmor read GitHub.
_quick-record by head base form status:
    #!/usr/bin/env bash
    set -euo pipefail
    variables=$(ci/gate-variables.sh)
    zizmor_token="${GH_TOKEN:-}${GITHUB_TOKEN:-}${ZIZMOR_GITHUB_TOKEN:-}"
    cargo run --quiet --bin xtask -- gate quick record --records "$(ci/gate-records.sh)" --by {{ by }} \
      --head "{{ head }}" --base "{{ base }}" --form {{ form }} --status {{ status }} --now "$(date +%s)" \
      --environment "$variables" ${zizmor_token:+--zizmor-online}

# Event-driven, zero-cron `T3` full-workspace safety net (ADR 0135, spec #4188
# / #4213, D1): runs with `fail-fast = false`, fails closed under 65 GB free
# disk or a held `quiet share` lock, and resets `N/10 merges since last green
# T3` on green. `--mode quiet-window` (default) covers all suites plus
# `counts --deep`, `xtask perf`, and isolated `Daemon soak`; `--mode
# disjoint-cores` reserves 16 cores / 64 GiB RAM via `cgroup v2` for functional
# suites and 32-target fuzzing.
t3-run *args:
    ci/t3-run.sh {{ args }}

# The incremental gate's backstop (ADR 0135), started by hand on `main`'s
# head, since no cron or timer runs tests (ADR 0135's note of 2026-11-26),
# each run with that commit's own scripts: in a gate
# worktree of its own, `just pre-merge all` in full (`GOODFETCH_GATE_FULL=1`), then
# each result an incremental run of `just merge` on the same tree reused and the
# full run found red, a selection miss to fix, and a whole-count stress run of
# each crate whose result in a merge since its last green run counted earned
# passes (ci/gate-backstop.sh). It needs GOODFETCH_LAZYFS on Linux, and its way
# past a miss nothing can clear is TESTING.md's, never an edit of its results.
# It waits for a running gate of `just merge` before its full run, as a gate
# started meanwhile waits for it. After its day's line, still holding its
# lock, it runs `just existing-code-sweep --apply` (ADR 0144) and sweeps its
# worktree's `target/`. It has a switch, the one word of
# ci/gate-backstop.state (`on` or `off`): switched off, a run does nothing.
# Its log and results go to ~/gate-backstop/ (GOODFETCH_GATE_BACKSTOP_LOG). Run
# from the main checkout.
gate-backstop ref="origin/main":
    ci/gate-backstop.sh {{ ref }}

# The test-health runs, started by hand on the gate host while Actions is
# off (TESTING.md, After merge), since no cron or timer runs tests (ADR
# 0135's note of 2026-11-26), on `main`'s head, in the backstop's gate
# worktree: `mutants`, the advisory mutation run over the last day's Rust
# changes, and `constrained`, the constrained test-health run
# (ci/test-health/scheduled.sh). Each skips
# while `just merge`'s gate runs, and a gate started during one waits for it.
# Logs and results go to ~/test-health/ (GOODFETCH_TEST_HEALTH_LOG). Run from
# the main checkout.
test-health run ref="origin/main":
    ci/test-health/scheduled.sh {{ run }} {{ ref }}

# The backstop's comparison (ADR 0135): each result an incremental run in
# `runs` on the full run's tree reused and the full run on `full` found red, and
# each result of a run merged since the green backstop run on `since` that
# counted earned passes, on whichever tree. The full run's record is in the
# gate's records (ci/gate-records.sh), which the backstop names its own.
_gate-compare full runs since="":
    cargo run --quiet --locked --bin xtask -- gate compare --records "$(ci/gate-records.sh)" \
      --runs "{{ runs }}" --full {{ full }} {{ if since == "" { "" } else { "--since " + since } }}

# The duplicate-run check (ADR 0135's amendment of 2026-11-22): fails, naming
# both layers, on each unit a run in the gate's records (ci/gate-records.sh)
# ran, not reused, on a tree where an earlier run had recorded it green.
# `hosted`, a folder of hosted runs' records that `ci/hosted-records.sh`
# downloaded, adds their runs, so a unit the gate ran after a
# hosted job had run it green is found too (spec #3373).
duplicate-runs hosted="":
    cargo run --quiet --locked --bin xtask -- gate duplicates --records "$(ci/gate-records.sh)" \
      {{ if hosted == "" { "" } else { "--hosted-records " + quote(hosted) } }}

# Starts and checks the real OS services the tests use (ci/os-services.sh),
# which `just pre-merge` runs first on a Linux host.
_os-services:
    ci/os-services.sh setup

_skips-report:
    #!/usr/bin/env bash
    if [[ -s target/skipped.txt ]]; then
      echo "Not run on this host:"
      sed 's/^/  - /' target/skipped.txt
    fi
