#!/usr/bin/env bash
# A worktree of the local gate (ADR 0135), shared by `just merge`
# (ci/merge-pr.sh), whose worktree is `merge-gate`, and the backstop's full
# run (ci/gate-backstop.sh), whose own is `gate-backstop`, named by
# `gate_worktree_name` before this file is sourced. Each is at a fixed path
# beside the other worktrees in the main checkout, so Cargo's fingerprints,
# sccache's keys and the perf container's build volume, all keyed by
# absolute paths, still hold at its next run; the gate's records live in the
# repository's common directory (ci/gate-records.sh), outside it. Locked, so a `git worktree prune`
# from another session cannot drop it, and held by one run at a time
# through a lock folder, which the other worktree's runs read before they
# start. Sourced, never run. It
# keeps to bash 3.2, which stock macOS runs.

gate_worktree_ci_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$(git rev-parse --path-format=absolute --git-common-dir)/.." && pwd)
worktree="$root/.claude/worktrees/${gate_worktree_name:-merge-gate}"
lock="$worktree.lock"
# The lock is only ever made, judged and removed under its guard, a flock(2)
# on this file, which the kernel lets go when its holder ends; `$aside` is
# where the lock is made, or put before it goes, under the guard.
guard="$lock-guard"
aside="$lock.aside"

# Prints when process `$1` started, in a form two shells print alike for one
# process and no later process of that number shares: on Linux its start in
# clock ticks since the boot (/proc/<pid>/stat, the 22nd field, past the
# command's name in parentheses), elsewhere `ps`'s start time in UTC and the C
# locale. Nothing when the process no longer runs.
process_started() {
  local stat
  if [[ -d /proc/self ]]; then
    stat=$(cat "/proc/$1/stat" 2>/dev/null) || return 0
    awk '{ print $20 }' <<<"${stat##*) }"
  else
    TZ=UTC LC_ALL=C ps -o lstart= -p "$1" 2>/dev/null | awk '{ $1 = $1; print }'
  fi
}

# Prints the process that holds the lock folder `$1`, when it still runs; a
# lock whose holder ended holds nothing, and prints nothing. Neither does a
# lock whose process number another process has since taken, as one may after
# a reboot: the lock names when its holder started (`started`), which that
# process does not match, so no run waits for ever for a run long gone.
#
# Only two readings that differ make a lock stale. A start that cannot be
# told, the lock's or the process's, leaves the lock judged by its process
# alone, as a lock with no `started` is, which a script from before it wrote
# one takes. The two mistakes do not cost the same: a live lock read as stale
# lets two heavy suites run together, with nothing to show it but tests that
# fail on timing; a dead lock read as live makes a caller wait, which its log
# says and a stop ends, and the process is looked at again each second.
gate_worktree_holder() {
  local holder recorded current
  holder=$(cat "$1/pid" 2>/dev/null || true)
  if [[ -z $holder ]] || ! kill -0 "$holder" 2>/dev/null; then return 0; fi
  recorded=$(cat "$1/started" 2>/dev/null || true)
  current=$(process_started "$holder")
  if [[ -n $recorded && -n $current && $recorded != "$current" ]]; then return 0; fi
  echo "$holder"
}

# `just merge`'s gate and the runs in the backstop's worktree read each
# other's lock, whichever worktree this file was sourced for, so no two of
# them run their suites on the host at once.

# Prints the process of `just merge`'s gate, when one runs.
merge_gate_holder() {
  gate_worktree_holder "$root/.claude/worktrees/merge-gate.lock"
}

# Prints the process of the nightly fuzzing (ci/fuzz-nightly.sh), when one
# runs: a gate stops it before it starts (ci/merge-pr.sh).
fuzz_nightly_holder() {
  gate_worktree_holder "$root/.claude/worktrees/fuzz-nightly.lock"
}

# Prints the run that holds the backstop's lock and that `just merge`'s
# gate, process `$1`, lets end before it starts, as `the test-health run,
# process <n>` or `the backstop, process <n>`; nothing when the gate may
# start. ci/test-health/scheduled.sh marks the lock it takes with a
# `test-health` file. The backstop's own run that found a gate running names
# it in `waits-for` and lets it end first (ci/gate-backstop.sh): that gate
# does not wait for the backstop in turn, and any later gate does, since the
# backstop was there before it. A run that died holds nothing.
run_in_the_backstops_worktree() {
  local gate=$1 holder backstop_lock="$root/.claude/worktrees/gate-backstop.lock"
  holder=$(gate_worktree_holder "$backstop_lock")
  if [[ -z $holder ]]; then
    return 0
  elif [[ -f $backstop_lock/test-health ]]; then
    echo "the test-health run, process $holder"
  elif [[ $(cat "$backstop_lock/waits-for" 2>/dev/null || true) != "$gate" ]]; then
    echo "the backstop, process $holder"
  fi
}

# Holds the lock's guard until guard_release, waiting while another run
# holds it, which it does for milliseconds. The guard is file descriptor 9 of
# this shell: Perl locks it, since stock macOS has no flock(1), and the lock,
# which belongs to the open file and not to Perl, stays with the shell.
guard_take() {
  exec 9>>"$guard"
  perl -MFcntl=:flock -e 'open(my $guard, ">>&=", 9) or die "error: the gate lock'"'"'s guard: $!\n";
    flock($guard, LOCK_EX) or die "error: the gate lock'"'"'s guard: $!\n";'
}

guard_release() {
  exec 9>&-
}

# Takes the worktree's lock for this process, or fails while another run's
# process holds it; gate_worktree_unlock lets it go. One run at a time judges
# the lock, under its guard, so two runs never both find it free; and it
# appears with its owner inside, made aside and renamed into place, so a
# reader, under the guard or not, never sees it without one. A lock whose
# holder ended holds nothing, nor does one with no owner recorded, as a run
# killed while it removed a dead owner's lock leaves it: the run removes it
# and takes its own.
gate_worktree_lock() {
  local holder
  mkdir -p "${lock%/*}"
  guard_take
  holder=$(gate_worktree_holder "$lock")
  if [[ -n "$holder" ]]; then
    guard_release
    echo "error: another gate (process $holder) is running in $worktree; run the command again when it ends" >&2
    exit 1
  fi
  rm -rf "$lock" "$aside"
  mkdir "$aside"
  process_started "$$" >"$aside/started"
  echo "$$" >"$aside/pid"
  mv "$aside" "$lock"
  guard_release
}

# Lets the lock this process holds go, at once for every reader: it is moved
# aside, under the guard, and removed there.
gate_worktree_unlock() {
  guard_take
  rm -rf "$aside"
  [[ ! -e $lock ]] || mv "$lock" "$aside"
  rm -rf "$aside"
  guard_release
}

# Resolves the tracked preserved-directories registry for `target/`, preferring
# the checked-out commit's copy and falling back to this script's directory.
gate_preserved_target_dirs_file() {
  if [[ -f "$worktree/ci/preserved-target-dirs.txt" ]]; then
    echo "$worktree/ci/preserved-target-dirs.txt"
  else
    echo "$gate_worktree_ci_dir/preserved-target-dirs.txt"
  fi
}

# Returns 0 when `$2` is listed in the preserved-directories registry `$1`.
gate_is_preserved_target_dir() {
  local registry=$1 name=$2 line
  while IFS= read -r line || [[ -n "$line" ]]; do
    line=${line%%#*}
    line=${line#"${line%%[![:space:]]*}"}
    line=${line%"${line##*[![:space:]]}"}
    [[ -n "$line" ]] || continue
    if [[ "$line" == "$name" ]]; then
      return 0
    fi
  done <"$registry"
  return 1
}

# Invokes `xtask gate target-pool "$@"` using a prebuilt binary when available
# (preferring `GOODFETCH_XTASK_BIN`, then `gate_xtask_bin`, then `$root`'s or
# `$worktree`'s debug build) and falling back to `cargo run` from `$root` so
# calling `park` never mutates `$worktree/target` before a slot swap.
gate_target_pool_run() {
  local xtask_cmd=""
  if [[ -n ${GOODFETCH_XTASK_BIN:-} && -x ${GOODFETCH_XTASK_BIN:-} ]]; then
    xtask_cmd=$GOODFETCH_XTASK_BIN
  elif [[ -n ${gate_xtask_bin:-} && -x ${gate_xtask_bin:-} ]]; then
    xtask_cmd=$gate_xtask_bin
  elif [[ -x "$root/target/debug/xtask" ]]; then
    xtask_cmd="$root/target/debug/xtask"
  elif [[ -x "$worktree/target/debug/xtask" ]]; then
    xtask_cmd="$worktree/target/debug/xtask"
  fi
  if [[ -n $xtask_cmd ]]; then
    "$xtask_cmd" gate target-pool "$@"
  else
    (cd "$root" && cargo run --quiet --locked --bin xtask -- gate target-pool "$@")
  fi
}

# Resets the worktree to `commit` and nothing else: tracked files as
# committed, every other file removed but the build caches (`target/`, the
# root and competitor Python virtual environments `.venv/`, and the root and
# competitor npm package directories `node_modules/`, which `just fetch` brings
# to the head's lockfiles, without Vite's pre-bundled dependencies), and no
# step's output from an earlier gate in `target/`. When a slot key is supplied
# (as `$2` or `gate_target_slot_key`), parks the previous slot's clean
# tracked-file mtimes before `git checkout --force`, activates the requested
# PR's target slot via `O(1)` atomic rename, wipes non-preserved ephemeral
# entries inside the activated slot, and restores mtimes strictly on verified
# clean tracked files whose Git blob OID matches the parked manifest.
gate_worktree_checkout() {
  local commit=$1 slot_key=${2:-${gate_target_slot_key:-}} entry registry
  local pool_out="" restore_out="" k="" v=""
  gate_target_pool_slot_key=""
  gate_target_pool_outcome=""
  gate_target_pool_slots_active=""
  gate_target_pool_free_gb_before=""
  gate_target_pool_mtimes_restored=""

  if [[ -n $slot_key && -e "$worktree/.git" ]]; then
    gate_target_pool_run park --worktree "$worktree" >/dev/null ||
      echo "warning: target-pool park failed before checkout; continuing without parked mtimes" >&2
  fi

  if [[ -e "$worktree/.git" ]]; then
    git -C "$worktree" checkout --quiet --force --detach "$commit"
    # Exclude `/target` without a trailing slash so both a real `target/`
    # directory and an external-pool symlink `target -> $pool/active` survive.
    git -C "$worktree" clean -ffdxq -e /target -e .venv/ -e node_modules/
  else
    git worktree add --quiet --lock --detach "$worktree" "$commit"
  fi

  if [[ -n $slot_key ]]; then
    if pool_out=$(gate_target_pool_run activate --worktree "$worktree" --key "$slot_key"); then
      while IFS='=' read -r k v; do
        case "$k" in
          slot_key) gate_target_pool_slot_key=$v ;;
          outcome) gate_target_pool_outcome=$v ;;
          slots_active) gate_target_pool_slots_active=$v ;;
          free_gb_before) gate_target_pool_free_gb_before=$v ;;
        esac
      done <<<"$pool_out"
    else
      echo "warning: target-pool activate failed for $slot_key; continuing with current target/" >&2
    fi
  fi

  registry=$(gate_preserved_target_dirs_file)
  shopt -s nullglob
  for entry in "$worktree"/target/*; do
    if ! gate_is_preserved_target_dir "$registry" "${entry##*/}"; then
      rm -rf "$entry"
    fi
  done
  shopt -u nullglob
  # Vite's pre-bundled dependencies (Vitest's in `node_modules/.vite/`, any
  # `deps` folder with Vite's `_metadata.json`) are not kept: Vite keys them
  # by the lockfile and the config alone, so a head that imports a package the last gate's head
  # did not would have Vite bundle it mid-run and reload, which fails every
  # browser test file at import ("Vitest failed to find the current suite").
  find "$worktree" \( -path "$worktree/target" -o -name .venv -o -name .pnpm \) -prune -o \
    -type f -path '*/node_modules/*/deps/_metadata.json' -print |
    while IFS= read -r entry; do rm -rf "${entry%/_metadata.json}"; done
  if [[ -n "$(git -C "$worktree" status --porcelain)" || $(git -C "$worktree" rev-parse HEAD) != "$(git rev-parse "$commit^{commit}")" ]]; then
    echo "error: the gate's worktree $worktree is not a clean checkout of $commit" >&2
    exit 1
  fi

  if [[ -n $slot_key ]]; then
    if restore_out=$(gate_target_pool_run restore-mtimes --worktree "$worktree" --key "$slot_key"); then
      while IFS='=' read -r k v; do
        case "$k" in
          mtimes_restored) gate_target_pool_mtimes_restored=$v ;;
        esac
      done <<<"$restore_out"
    else
      echo "warning: target-pool restore-mtimes failed for $slot_key; continuing with checkout mtimes" >&2
    fi
    if [[ -n $gate_target_pool_slot_key ]]; then
      echo "Target pool: slot=$gate_target_pool_slot_key outcome=$gate_target_pool_outcome slots=$gate_target_pool_slots_active free_gb=$gate_target_pool_free_gb_before mtimes_restored=${gate_target_pool_mtimes_restored:-0}"
    fi
  fi
}
