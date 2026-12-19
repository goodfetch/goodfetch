#!/usr/bin/env bash
# `just test-health <constrained|mutants|mutants-sdks> [ref]`: the test-health runs,
# started by hand while ADR 0135 keeps GitHub Actions to the Release suite
# (TESTING.md, After merge), since no cron or timer runs tests (ADR 0135's
# note of 2026-11-26), on `main`'s head by default. They take the lock of the backstop's gate
# worktree (ci/gate-worktree.sh's `gate-backstop`), so they never run beside
# the backstop or each other, and build in that worktree, reusing its build.
# None starts while `just merge`'s gate runs, and a gate started during a run
# waits for it.
#   constrained   the constrained test-health run (ADR 0064): the Pre-merge
#                 suite on half the host's CPU and memory, with a fresh order
#                 seed and Vitest's `detectAsyncLeaks` (ci/test-health/
#                 constrained.sh), within its 120 minutes. Its egress deny is
#                 the hosted job's alone: the gate host keeps no deny.
#   mutants       ADR 0072's mutation testing, advisory: `just mutants` over
#                 the Rust that `main` changed in the last 24 hours, within
#                 150 minutes; a surviving mutant fails nothing, and the
#                 report is kept beside the log.
#   mutants-sdks  ADR 0072's weekly SDK mutation testing, advisory: `just
#                 mutants-sdks` over the TypeScript and Python SDKs'
#                 hand-written runtimes (never generated code, ADR 0099),
#                 within 180 minutes; a surviving mutant fails nothing, and
#                 the reports are kept beside the log.
# Each run appends one line to `<log>/results.txt`, `<UTC day> <commit>
# <run>=<pass|fail>`, `<run>=skipped (…)` when `just merge`'s gate runs,
# the disk lacks room or the worktree is busy, or
# `mutants=stopped (free disk <n> GB < <floor> GB)` when free disk falls
# below `GOODFETCH_GATE_MIN_FREE_GB` while `just mutants` runs; a run that
# ends on its setup, before its tests, reads `fail`. Its log is `<log>/<day>-<run>.log`, with
# `<log>` GOODFETCH_TEST_HEALTH_LOG or ~/test-health. It fails when the run
# fails or is skipped. A run is the scripts of
# the commit it tests, whichever script started it: nothing fast-forwards the
# checkout it starts in. It keeps to bash 3.2, which stock macOS runs.
set -euo pipefail

run=${1:?usage: just test-health <constrained|mutants|mutants-sdks> [ref]}
ref=${2:-origin/main}
case $run in
  constrained) minutes=120 ;;
  mutants) minutes=150 ;;
  mutants-sdks) minutes=180 ;;
  *)
    echo "error: the run is constrained, mutants, or mutants-sdks, not $run" >&2
    exit 2
    ;;
esac
logs=${GOODFETCH_TEST_HEALTH_LOG:-$HOME/test-health}
mkdir -p "$logs"
day=$(date -u +%F)
exec >>"$logs/$day-$run.log" 2>&1
echo "== $(date -u +%FT%TZ) the $run test-health run on $ref"

commit=unknown
said=""
locked=""
mutants_pid=""
watcher_pid=""
stopped_file=""
scripts=${GOODFETCH_GATE_SCRIPTS:-}
result() {
  echo "$day $commit $run=$1" >>"$logs/results.txt"
  said=yes
}
# A run that cannot run now lists itself as skipped, for the reason `$2`, and
# fails.
skip() {
  echo "== skipped: $1"
  result "skipped ($2)"
  exit 1
}
# `set -e` ends the run on a setup that fails: its line still says so.
trap '[[ -z $watcher_pid ]] || { kill "$watcher_pid" 2>/dev/null || true; wait "$watcher_pid" 2>/dev/null || true; }; [[ -z $mutants_pid ]] || { kill -TERM "$mutants_pid" 2>/dev/null || true; wait "$mutants_pid" 2>/dev/null || true; }; [[ -z $stopped_file ]] || rm -f "$stopped_file"; [[ -n $said ]] || result fail; [[ -z $locked ]] || gate_worktree_unlock; rm -rf "$scripts"' EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
trap 'exit 129' HUP

git fetch --quiet origin
commit=$(git rev-parse --verify "$ref^{commit}")
if [[ ${GOODFETCH_GATE_SCRIPTS_OF:-} != "$commit" ]]; then
  scripts=$(mktemp -d)
  git archive "$commit" ci >"$scripts/ci.tar"
  tar -x -f "$scripts/ci.tar" -C "$scripts"
  rm -f "$scripts/ci.tar"
  GOODFETCH_GATE_SCRIPTS_OF=$commit GOODFETCH_GATE_SCRIPTS=$scripts \
    exec bash "$scripts/ci/test-health/scheduled.sh" "$run" "$commit" </dev/null
fi
unset GOODFETCH_GATE_SCRIPTS GOODFETCH_GATE_SCRIPTS_OF

gate_worktree_name="gate-backstop"
# shellcheck source=ci/gate-worktree.sh
source "$(dirname "$0")/../gate-worktree.sh"
# The `gate-backstop` worktree's floor: the host keeps 60 GB free, and
# the worktree's first build takes about 25 GB, a later one 5 GB
# (GOODFETCH_TEST_HEALTH_MIN_FREE_GB sets the floor itself). The space is
# read on the file system the build goes to (#2619: a run read the
# checkout's disk and built on another): that of the worktree's target/,
# which can be a mount of its own, and before it exists that of the folder
# it is created in.
if [[ -d $worktree/target ]]; then
  on=$worktree/target
  needed=65
elif [[ -d $worktree ]]; then
  on=$worktree
  needed=85
else
  on=$root
  needed=85
fi
needed=${GOODFETCH_TEST_HEALTH_MIN_FREE_GB:-$needed}
# The tests' folders go to TMPDIR, which can be on another disk than the
# build (#2664: on the gate host /g, on `/`, filled while the build's volume
# had room). Its floor, 5 GB (GOODFETCH_TEST_HEALTH_MIN_TMPDIR_GB), stands well
# above the peak TESTING.md measured; on the build's own file system the two
# add up. The build's disk is checked first, so a run short on both names it.
temporary_needed=${GOODFETCH_TEST_HEALTH_MIN_TMPDIR_GB:-5}
read -r temporary_free temporary_mount < <(df -Pk "${TMPDIR:-/tmp}/" | awk 'NR == 2 { print int($4 / 1048576), $6 }')
read -r free mount < <(df -Pk "$on/" | awk 'NR == 2 { print int($4 / 1048576), $6 }')
[[ $temporary_mount != "$mount" ]] || needed=$((needed + temporary_needed))
if ((free >= needed && temporary_free < temporary_needed)); then
  free=$temporary_free
  mount=$temporary_mount
  needed=$temporary_needed
fi
if ((free < needed)); then
  skip "$free GB free on $mount, the run needs $needed GB" "free disk $free GB < $needed GB"
fi
holder=$(gate_worktree_holder "$lock")
if [[ -n $holder ]]; then
  skip "process $holder holds $lock" "the backstop's worktree is busy"
fi
gate_worktree_lock
locked=yes
# A run beside `just merge`'s gate takes its cores: on 2026-11-08 the daily
# mutation run's load failed a gate on a leak timeout. So the lock says it is a
# test-health run's before the gate's lock is read, and a gate reads the two the
# other way round: of a run and a gate starting together, at least one sees the
# other. The gate waits for a run it sees (ci/merge-pr.sh); a run that sees a gate
# skips. A lock whose holder ended holds nothing, and is the next gate's to clear.
: >"$lock/test-health"
holder=$(gate_worktree_holder "$root/.claude/worktrees/merge-gate.lock")
if [[ -n $holder ]]; then
  skip "the merge gate, process $holder, is running" "the merge gate is running"
fi
gate_worktree_checkout "$commit"
cd "$worktree"
just fetch

# Cron gives a run no user session: the runs start the OS services their tests
# use and find them through the setup's environment file, as `just pre-merge`
# does, so a missing one fails instead of skipping its tests.
if [[ "$(uname -s)" == Linux ]]; then
  just _os-services
  set -a
  # shellcheck source=/dev/null
  source "${RUNNER_TEMP:-/tmp}/goodfetch-os-services/env"
  set +a
  export GOODFETCH_OS_SERVICES=required
  export GOODFETCH_TEST_DNS_NAMESPACE=${GOODFETCH_TEST_DNS_NAMESPACE:-sudo}
fi

# Portable bounded-duration runner: prefers GNU `timeout`, then `gtimeout`,
# then a Perl process-group watchdog so stock macOS without GNU coreutils
# enforces the timeout (exit 124) and forwards SIGTERM/SIGINT/SIGHUP cleanly.
# Uses `exec` so backgrounded callers (`exec_with_timeout ... &`) can signal
# `$!` directly without an intermediate subshell orphaning the runner; run
# foreground calls in a subshell `(exec_with_timeout ...)`.
exec_with_timeout() {
  local duration_m=$1
  shift
  local timeout_bin=""
  timeout_bin=$(command -v timeout || command -v gtimeout || true)
  if [[ -n $timeout_bin ]]; then
    exec "$timeout_bin" "${duration_m}m" "$@"
  fi
  local budget_s=$((duration_m * 60))
  exec perl -e '
    use strict;
    use warnings;
    use POSIX qw(:sys_wait_h);
    use Time::HiRes qw(time);
    my ($budget, @cmd) = @ARGV;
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
    my $kill_deadline = time() + 5;
    while (time() < $kill_deadline) {
      my $res = waitpid($pid, WNOHANG);
      exit 124 if $res != 0;
      select(undef, undef, undef, 0.05);
    }
    kill("KILL", -$pid);
    waitpid($pid, 0);
    exit 124;
  ' -- "$budget_s" "$@"
}

status=0
case $run in
  constrained)
    # A fresh seed, as the hosted job draws it, printed to replay the order.
    GOODFETCH_ORDER_SEED=$(shuf --input-range=1-2147483647 --head-count=1)
    export GOODFETCH_ORDER_SEED
    echo "== order seed $GOODFETCH_ORDER_SEED"
    (exec_with_timeout "$minutes" ci/test-health/constrained.sh) || status=$?
    ;;
  mutants | mutants-sdks)
    floor=${GOODFETCH_GATE_MIN_FREE_GB:-65}
    poll=${GOODFETCH_TEST_HEALTH_DISK_POLL_SECONDS:-10}
    stopped_file=$(mktemp "${TMPDIR:-/tmp}/goodfetch-mutants-stopped.XXXXXX")
    rm -f "$stopped_file"
    if [[ $run == mutants ]]; then
      base=$(git rev-list -1 --first-parent --before="24 hours ago" "$commit")
      [[ -n $base ]] || base=$commit
      echo "== mutants of the Rust changed since $base"
      report_dir=target/mutants
      exec_with_timeout "$minutes" just mutants "$base" &
    else
      echo "== weekly SDK mutation testing (TypeScript + Python hand-written runtimes)"
      report_dir=target/mutants-sdks
      exec_with_timeout "$minutes" just mutants-sdks &
    fi
    mutants_pid=$!
    (
      sleep_pid=""
      trap '[[ -z $sleep_pid ]] || kill "$sleep_pid" 2>/dev/null || true; exit 0' TERM INT
      while kill -0 "$mutants_pid" 2>/dev/null; do
        sleep "$poll" &
        sleep_pid=$!
        wait "$sleep_pid" 2>/dev/null || true
        sleep_pid=""
        kill -0 "$mutants_pid" 2>/dev/null || exit 0
        free_gb=$(df -Pk "${TMPDIR:-/tmp}/" | awk 'NR == 2 { print int($4 / 1048576) }')
        if ((free_gb < floor)); then
          printf '%s\n' "$free_gb" >"$stopped_file"
          kill -TERM "$mutants_pid" 2>/dev/null || true
          exit 0
        fi
      done
    ) &
    watcher_pid=$!
    wait "$mutants_pid" || status=$?
    mutants_pid=""
    kill "$watcher_pid" 2>/dev/null || true
    wait "$watcher_pid" 2>/dev/null || true
    watcher_pid=""
    if [[ -f $stopped_file ]]; then
      free_gb=$(cat "$stopped_file")
      rm -f "$stopped_file"
      stopped_file=""
      echo "== stopped: $free_gb GB free on ${TMPDIR:-/tmp}, below the $floor GB floor"
      result "stopped (free disk $free_gb GB < $floor GB)"
      exit 1
    fi
    rm -f "$stopped_file"
    stopped_file=""
    if [[ -d $report_dir ]]; then
      rm -rf "$logs/$day-$run"
      cp -R "$report_dir" "$logs/$day-$run"
    fi
    ;;
esac
if ((status == 124)); then echo "== stopped after $minutes minutes"; fi
if ((status == 0)); then result pass; else result fail; fi
exit "$status"
