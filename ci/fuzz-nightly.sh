#!/usr/bin/env bash
# `just fuzz-nightly [ref]`: the fuzzing run (TESTING.md, Fuzzing), started
# by hand on the gate host, since no cron or timer runs tests (ADR 0135's
# note of 2026-11-26), on `main`'s head by default, in a worktree of its own
# (ci/gate-worktree.sh's `fuzz-nightly`, whose lock it takes).
#
# It runs every target of every fuzz crate (a tracked `fuzz/Cargo.toml` whose
# package carries `cargo-fuzz = true`, as ci/fuzz-check.sh finds them) with
# `cargo fuzz run`, on the toolchain and cargo-fuzz of
# ci/sanitizer-toolchain.toml, at the lowest CPU and disk priority, on
# GOODFETCH_FUZZ_CORES cores (4) for GOODFETCH_FUZZ_SECONDS seconds (3600) in
# all, controlled by GOODFETCH_FUZZ_MODE (`replay|quick|deep`, default `deep`):
# targets run in a dynamic work-stealing pool (with mild oversubscription into
# one round when `count <= cores + max(2, cores / 8)`). In `replay` mode each
# target runs with `-runs=0`, skips `cmin`, and keeps corpora local; in `quick`
# mode each target defaults to 600s when GOODFETCH_FUZZ_TARGET_SECONDS is unset,
# skips `cmin`, and pushes corpora; in `deep` mode each target runs for
# GOODFETCH_FUZZ_TARGET_SECONDS if set or the night's budget divided by the
# un-oversubscribed round count, and prunes corpora in parallel with `cargo fuzz
# cmin` after the run. Each target's corpus is kept between nights on the
# volume, in `<log>/corpus/<crate>/<target>/`, listed first so a run grows it
# and never the committed seeds. The build and the runs
# get no token and no `.env`: only the variables `untrusted` keeps. They run
# as the system user GOODFETCH_FUZZ_USER (goodfetch-fuzz, which
# ci/fuzz-user.sh sets up; empty runs them as the job's user), which cannot
# read the files that hold the job's credentials: a night whose untrusted
# steps can read gh's hosts.yml, git's credentials or the main checkout's
# `.env` fails before it builds.
#
# It gives way to a gate: a night that finds `just merge`'s gate running, or
# the backstop or a test-health run in the backstop's worktree, starts nothing
# and says it skipped. A gate that starts during a night stops it
# (ci/merge-pr.sh): on TERM, HUP or INT the job stops every process it
# started, waits for them, writes its line and only then lets its lock go,
# which ends the gate's wait.
#
# A crash, a leak, a timeout or an out-of-memory is shrunk with `cargo fuzz
# tmin` and kept in `<log>/crashes/<crate>/<target>/`. With a clone of the
# private fuzzing repository at GOODFETCH_FUZZ_REPOSITORY (~/goodfetch-fuzzing),
# it is filed there as an issue with its input, the night's pruned corpora
# and the kept inputs are pushed there, and a ticket of the main tracker
# names the target and links that issue, without the input; while that
# target's ticket is open, a comment on it does instead. Without a clone, the
# ticket says where the host keeps the input, and the corpora stay on the
# volume. A stop that comes while the night files waits for the filing.
# Nothing here changes a gate's verdict.
#
# Each night appends one line to `<log>/results.txt`, `<UTC day> <commit>
# fuzz=<pass|crash (…)|fail (…)|crash (…) fail (…)|stopped|skipped (…)>`,
# followed, for a night that ran, by `targets=<n> seconds=<each target's share>
# grew=<targets whose corpus grew>/<n> corpora=<pushed|local (…)>`; a night that
# ends on its setup reads `fail`. Its log is `<log>/<day>.log`, each target's
# output in
# `<log>/<day>/`, with `<log>` GOODFETCH_FUZZ_LOG or ~/fuzz-nightly. It fails
# unless the night passed. A night is the scripts of the commit it fuzzes,
# whichever script started it: nothing fast-forwards the checkout cron starts
# in.
set -euo pipefail

dry_run=false
if [[ ${1:-} == --dry-run ]]; then
  dry_run=true
  shift
fi
if [[ ${GOODFETCH_FUZZ_DRY_RUN:-0} == 1 ]]; then
  dry_run=true
fi

in_t3=false
if [[ ${GOODFETCH_FUZZ_IN_T3:-0} == 1 ]]; then
  in_t3=true
fi

fuzz_mode=${GOODFETCH_FUZZ_MODE:-deep}
case $fuzz_mode in
  replay | quick | deep) ;;
  *)
    echo "error: GOODFETCH_FUZZ_MODE must be one of replay, quick, deep (got '$fuzz_mode')" >&2
    exit 2
    ;;
esac

ref=${1:-origin/main}
if [[ -n ${GOODFETCH_FUZZ_LOG:-} ]]; then
  logs=$GOODFETCH_FUZZ_LOG
elif $in_t3; then
  common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null || printf '%s\n' "$HOME")
  logs="$common/goodfetch-fuzz-corpora"
else
  logs=$HOME/fuzz-nightly
fi
corpus_max_mb=${GOODFETCH_FUZZ_CORPUS_MAX_MB:-2048}
cargo_home=${CARGO_HOME:-$HOME/.cargo}
rustup_home=${RUSTUP_HOME:-$HOME/.rustup}

# Runs an untrusted fuzz build/target step with a minimal environment and
# optional `goodfetch-fuzz` user isolation (`#2564`). Retires `nice 19` /
# `ionice -c 3` when running inside a `T3` window (`GOODFETCH_FUZZ_IN_T3=1`).
# On Linux x86_64, passes `-C link-arg=-fuse-ld=mold` via `RUSTFLAGS` when
# `mold` is on `PATH` (`cargo-fuzz` appends incoming `RUSTFLAGS` to its own
# sanitizer/coverage flags, whereas `CARGO_TARGET_*_RUSTFLAGS` is ignored
# whenever `RUSTFLAGS` is set).
untrusted() {
  local keep=() name names=(PATH LANG LC_ALL CARGO_BUILD_JOBS) lower=() as=()
  if ! $in_t3; then
    lower=(nice -n 19)
    if command -v ionice >/dev/null; then lower+=(ionice -c 3); fi
  fi
  if [[ -n $fuzz_user ]]; then
    as=(sudo -n -u "$fuzz_user" --)
    keep=(USER="$fuzz_user" LOGNAME="$fuzz_user" TMPDIR="${untrusted_tmpdir:-$night/tmp}")
  else
    names+=(USER LOGNAME)
    if [[ -n ${untrusted_tmpdir:-} ]]; then
      keep+=("TMPDIR=$untrusted_tmpdir")
    else
      names+=(TMPDIR)
    fi
  fi
  for name in "${names[@]}"; do
    [[ -z ${!name:-} ]] || keep+=("$name=${!name}")
  done
  if [[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] && command -v mold >/dev/null 2>&1; then
    keep+=("RUSTFLAGS=-C link-arg=-fuse-ld=mold")
  fi
  ${as[@]+"${as[@]}"} env -i ${keep[@]+"${keep[@]}"} HOME="$night/home" CARGO_HOME="$cargo_home" \
    RUSTUP_HOME="$rustup_home" ${lower[@]+"${lower[@]}"} "$@"
}

# Verifies that `fuzz_user` can execute commands and cannot read any credential
# file (`.env`, `.git-credentials`, `gh/hosts.yml`).
check_fuzz_credentials() {
  local repo_root=$1 mode=$2 secret
  if [[ -n $fuzz_user ]] && ! untrusted true; then
    if [[ $mode == dry ]]; then
      echo "error: $fuzz_user cannot run the untrusted steps: run ci/fuzz-user.sh" >&2
    else
      echo "== $fuzz_user cannot run the untrusted steps: run ci/fuzz-user.sh"
      result "fail (cannot run as $fuzz_user)"
    fi
    return 1
  fi
  for secret in "${GH_CONFIG_DIR:-${XDG_CONFIG_HOME:-${HOME:-}/.config}/gh}/hosts.yml" \
    "${HOME:-}/.git-credentials" "$repo_root/.env"; do
    if [[ -e $secret ]] && untrusted cat -- "$secret" >/dev/null 2>&1; then
      if [[ $mode == dry ]]; then
        echo "error: the untrusted steps can read $secret: run them as a user that cannot (ci/fuzz-user.sh)" >&2
      else
        echo "== the untrusted steps can read $secret: run them as a user that cannot (ci/fuzz-user.sh)"
        result "fail (the untrusted steps can read $secret)"
      fi
      return 1
    fi
  done
}

# Ensures `fuzz_user` can read `$cargo_home/registry/src` before `untrusted`
# builds start. Fixes restrictive crate-tarball modes (e.g. 0600/0640) only on
# entries owned by the caller; fails closed with an actionable message if any
# entry or parent directory remains unreadable by `fuzz_user`.
check_cargo_registry_readability() {
  local registry_src="$cargo_home/registry/src" find_root me find_out find_rc=0 unreadable
  [[ -n $fuzz_user && -d $registry_src ]] || return 0
  case $registry_src in
    -*) find_root="./$registry_src" ;;
    *) find_root=$registry_src ;;
  esac
  me=$(id -un)
  find -H "$find_root" -user "$me" \
    \( \( -type f ! -perm -o+r \) -o \( -type d ! -perm -o+rx \) \) \
    -exec chmod o+rX -- {} + 2>/dev/null || true
  find_out=$(find -H "$find_root" \
    \( \( -type f ! -perm -o+r \) -o \( -type d ! -perm -o+rx \) \) \
    -print) || find_rc=$?
  unreadable=${find_out%%$'\n'*}
  if [[ -n $unreadable ]]; then
    echo "== cargo registry path is not readable by $fuzz_user: $unreadable (fix with: chmod -R a+rX \"$registry_src\")"
    result "fail (cargo registry not readable by $fuzz_user: $unreadable)"
    return 1
  fi
  if ((find_rc != 0)); then
    echo "== failed to inspect cargo registry readability under $registry_src (exit $find_rc; fix with: chmod -R a+rX \"$registry_src\")"
    result "fail (cargo registry not readable by $fuzz_user: $registry_src)"
    return 1
  fi
  if ! untrusted test -r "$registry_src" || ! untrusted test -x "$registry_src"; then
    echo "== $fuzz_user cannot read or traverse $registry_src (ensure parent directories are traversable and run: chmod -R a+rX \"$registry_src\")"
    result "fail (cargo registry not readable by $fuzz_user)"
    return 1
  fi
}

# Populates `crates`, `names`, `keys`, and `count` from every tracked
# `cargo-fuzz = true` manifest under `$1`.
discover_fuzz_targets() {
  local repo_dir=$1 manifest name
  crates=() names=() keys=()
  while IFS= read -r manifest; do
    grep -q '^cargo-fuzz = true' "$repo_dir/$manifest" || continue
    while IFS= read -r name; do
      crates+=("$(dirname "$manifest")")
      names+=("$name")
      keys+=("$(basename "$(dirname "$(dirname "$manifest")")")/$name")
    done < <(awk '/^\[\[bin\]\]/ { bin = 1; next } /^\[/ { bin = 0 }
      bin && /^name *= *"/ { sub(/^name *= *"/, ""); sub(/".*/, ""); print }' "$repo_dir/$manifest")
  done < <(git -C "$repo_dir" ls-files -- 'fuzz/Cargo.toml' '*/fuzz/Cargo.toml')
  count=${#names[@]}
}

# Computes `lanes`, `rounds`, and `share` from `count`, `cores`, `seconds`, and
# optional `GOODFETCH_FUZZ_TARGET_SECONDS`. Mild oversubscription when
# `count <= cores + max(2, cores / 8)` runs all targets in one round to avoid a
# nearly-idle straggler round while preserving the un-oversubscribed per-target
# time budget.
compute_fuzz_schedule() {
  local oversub_slack rounds_without_oversub
  oversub_slack=$((cores / 8))
  if ((oversub_slack < 2)); then
    oversub_slack=2
  fi
  rounds_without_oversub=$(((count + cores - 1) / cores))
  if ((count <= cores + oversub_slack)); then
    lanes=$count
    rounds=1
  else
    lanes=$cores
    rounds=$rounds_without_oversub
  fi
  if [[ $fuzz_mode == replay ]]; then
    share=0
  elif [[ -n ${GOODFETCH_FUZZ_TARGET_SECONDS:-} ]]; then
    if [[ ! $GOODFETCH_FUZZ_TARGET_SECONDS =~ ^[1-9][0-9]*$ ]]; then
      echo "error: GOODFETCH_FUZZ_TARGET_SECONDS must be a positive integer (got '$GOODFETCH_FUZZ_TARGET_SECONDS')" >&2
      return 1
    fi
    share=$GOODFETCH_FUZZ_TARGET_SECONDS
  elif [[ $fuzz_mode == quick ]]; then
    share=600
  else
    share=$((seconds / rounds_without_oversub))
  fi
  if [[ $fuzz_mode != replay ]] && ((share < 1)); then
    echo "error: computed per-target fuzz share must be at least 1 second (got $share from seconds=$seconds, rounds=$rounds_without_oversub)" >&2
    return 1
  fi
}

if $dry_run; then
  root=$(git rev-parse --show-toplevel)
  fuzz_user=${GOODFETCH_FUZZ_USER-goodfetch-fuzz}
  night=$(mktemp -d)
  mkdir -p "$night/home" "$night/tmp"
  trap 'rm -rf "$night"' EXIT
  check_fuzz_credentials "$root" dry || exit 1
  discover_fuzz_targets "$root"
  if ((count == 0)); then
    echo "error: no fuzz target discovered" >&2
    exit 1
  fi
  crate_count=$(printf '%s\n' "${crates[@]}" | sort -u | wc -l | tr -d ' ')
  if $in_t3; then
    priority=normal
    cores=${GOODFETCH_FUZZ_CORES:-${GOODFETCH_GATE_CORES:-16}}
  else
    priority=nice19
    cores=${GOODFETCH_FUZZ_CORES:-4}
  fi
  seconds=${GOODFETCH_FUZZ_SECONDS:-3600}
  compute_fuzz_schedule || exit 1
  echo "fuzz_dry_run=pass"
  echo "mode=$fuzz_mode"
  echo "fuzz_user=${fuzz_user:-current-user}"
  echo "priority=$priority"
  echo "cores=$cores"
  echo "lanes=$lanes"
  echo "rounds=$rounds"
  echo "share=$share"
  echo "corpus_dir=$logs/corpus"
  echo "corpus_max_mb=$corpus_max_mb"
  echo "crates=$crate_count"
  echo "targets=$count"
  for key in "${keys[@]}"; do
    echo "target=$key"
  done
  exit 0
fi

mkdir -p "$logs"
day=$(date -u +%F)
exec >>"$logs/$day.log" 2>&1
echo "== $(date -u +%FT%TZ) the nightly fuzzing on $ref"

commit=unknown
said=""
locked=""
scripts=${GOODFETCH_GATE_SCRIPTS:-}
result() {
  echo "$day $commit fuzz=$1${2:+ $2}" >>"$logs/results.txt"
  said=yes
}
# `set -e` ends the night on a setup that fails: its line still says so. The
# lock goes last, after the line.
trap '[[ -n $said ]] || result fail; [[ -z $locked ]] || gate_worktree_unlock; [[ -z $scripts ]] || rm -rf "$scripts"' EXIT

git fetch --quiet origin
commit=$(git rev-parse --verify "$ref^{commit}")
if [[ ${GOODFETCH_GATE_SCRIPTS_OF:-} != "$commit" ]]; then
  scripts=$(mktemp -d)
  git archive "$commit" ci | tar -x -C "$scripts"
  GOODFETCH_GATE_SCRIPTS_OF=$commit GOODFETCH_GATE_SCRIPTS=$scripts \
    exec bash "$scripts/ci/fuzz-nightly.sh" "$commit" </dev/null
fi
unset GOODFETCH_GATE_SCRIPTS GOODFETCH_GATE_SCRIPTS_OF

gate_worktree_name="fuzz-nightly"
# shellcheck source=ci/gate-worktree.sh
source "$(dirname "$0")/gate-worktree.sh"

# Every long step runs in a process group of its own (`set -m`), in the
# background, while the job waits for it: a stop is handled at once, not
# when the step ends, and ends the whole group.
set -m
groups=()
fuzz_user=${GOODFETCH_FUZZ_USER-goodfetch-fuzz}
# Sends signal `$1` to process group `$2`, as the job's user and, when the
# untrusted steps run as another user, as that one too, since neither can
# signal the other's processes; it succeeds when a process of the group took
# it.
signal() {
  local sent=1
  if kill "-$1" -- "-$2" 2>/dev/null; then sent=0; fi
  if [[ -n $fuzz_user ]] && sudo -n -u "$fuzz_user" kill "-$1" -- "-$2" 2>/dev/null; then sent=0; fi
  return "$sent"
}
stop() {
  trap '' TERM HUP INT
  echo "== $(date -u +%FT%TZ) stopped: ending what the night started"
  local group tries
  for group in ${groups[@]+"${groups[@]}"}; do
    signal TERM "$group" || true
  done
  for group in ${groups[@]+"${groups[@]}"}; do
    wait "$group" 2>/dev/null || true
    tries=0
    while signal 0 "$group"; do
      tries=$((tries + 1))
      if ((tries == 300)); then signal KILL "$group" || true; fi
      sleep 0.1
    done
  done
  result stopped
  exit 143
}
trap stop TERM HUP INT

# Runs `$@` in folder `$1`, its output appended to file `$2`, as a process
# group of its own, and waits for it; its status is the step's.
step() {
  local folder=$1 output=$2 pid status=0
  shift 2
  (cd "$folder" && "$@") >>"$output" 2>&1 &
  pid=$!
  groups=("$pid")
  wait "$pid" || status=$?
  groups=()
  return "$status"
}

# Runs `$@` at the lowest priority, as `fuzz_user` when it names one, with no
# variable but those that find the toolchain and name the user: no token,
# nothing of `.env`. Its HOME is an empty folder of the night's, so nothing
# it runs finds gh's or git's configuration, which holds the token, under the
# job user's; the toolchain is found through CARGO_HOME and RUSTUP_HOME, set
# to the job user's, which every user can read. As `fuzz_user`, it is named
# by USER and LOGNAME, and its TMPDIR is a folder of the night's; sudo runs
# it in the step's process group (ci/fuzz-user.sh's `!use_pty`).
holder=$(gate_worktree_holder "$lock")
if [[ -n $holder ]]; then
  echo "== skipped: process $holder holds $worktree"
  result "skipped (another nightly fuzzing runs)"
  exit 1
fi
gate_worktree_lock
locked=yes
# The job takes its lock before it reads the gate's, and a gate takes its own
# before it reads this one (ci/merge-pr.sh): of a night and a gate starting
# together, at least one sees the other. A night that sees a gate skips; a
# gate that sees a night stops it.
holder=$(merge_gate_holder)
if [[ -n $holder ]]; then
  echo "== skipped: the merge gate, process $holder, is running"
  result "skipped (the merge gate is running)"
  exit 1
fi
holder=$(gate_worktree_holder "$root/.claude/worktrees/gate-backstop.lock")
if [[ -n $holder ]]; then
  echo "== skipped: process $holder holds the backstop's worktree"
  result "skipped (the backstop's worktree is busy)"
  exit 1
fi

if [[ -e "$worktree/.git" ]]; then
  git -C "$worktree" checkout --quiet --force --detach "$commit"
  git -C "$worktree" clean -ffdxq -e /target/
else
  git worktree add --quiet --lock --detach "$worktree" "$commit"
fi
cd "$worktree"
toolchain=$(sed -n 's/^toolchain = "\(.*\)"$/\1/p' ci/sanitizer-toolchain.toml)
if $in_t3; then
  cores=${GOODFETCH_FUZZ_CORES:-${GOODFETCH_GATE_CORES:-16}}
else
  cores=${GOODFETCH_FUZZ_CORES:-4}
fi
seconds=${GOODFETCH_FUZZ_SECONDS:-3600}
night="$logs/$day"
shared_target_dir="$worktree/target/fuzz/shared"
rm -rf "$night"
mkdir -p "$night/home" "$night/tmp" "$logs/corpus" "$shared_target_dir"

# `fuzz_user` writes the night's folder, the corpora, the build folder and
# the fuzz crates' folders, where `cargo fuzz` keeps its own artifacts and
# `cmin` its new corpus; what it writes there stays the job user's to read
# and remove. Inherited ACLs reach what each night adds below them.
if [[ -n $fuzz_user ]]; then
  grants=("$night" "$night/home" "$night/tmp" "$logs/corpus" "$worktree/target/fuzz" "$shared_target_dir")
  while IFS= read -r manifest; do grants+=("$(dirname "$manifest")"); done < <(
    git ls-files -- 'fuzz/Cargo.toml' '*/fuzz/Cargo.toml'
  )
  setfacl -m "u:$fuzz_user:x" "$logs" "$worktree/target"
  setfacl -m "u:$fuzz_user:rwx,d:u:$fuzz_user:rwx,d:u:$(id -un):rwx" "${grants[@]}"
fi

# No untrusted step may read the files that hold the job's credentials. A
# night that cannot run as `fuzz_user`, or whose untrusted steps can read one
# of them, ends here, before anything builds.
check_fuzz_credentials "$root" live || exit 1
check_cargo_registry_readability || exit 1

# The targets, from the fuzz crates' manifests: `crates[i]` is the fuzz
# crate's folder, `names[i]` the target, `keys[i]` `<crate>/<target>`, the
# crate named by the folder that holds `fuzz/`.
discover_fuzz_targets "$worktree"
if ((count == 0)); then
  echo "== no fuzz target"
  result fail "targets=0"
  exit 1
fi
compute_fuzz_schedule || exit 1
echo "== $count targets, $lanes at once ($rounds round(s)), mode=$fuzz_mode, $share seconds each, on $toolchain"

# Each crate builds sequentially into one shared `--target-dir` with
# `CARGO_BUILD_JOBS=$cores` (avoiding `.cargo-lock` contention while reusing
# shared dependencies across standalone fuzz crates); a crate that does not
# build runs no target, and fails the night.
failed=()
built=" "
for crate in $(printf '%s\n' "${crates[@]}" | sort -u); do
  echo "== $(date -u +%FT%TZ) building $crate"
  if CARGO_BUILD_JOBS=$cores step "$(dirname "$crate")" "$night/build-${crate//\//-}.log" \
    untrusted cargo "+$toolchain" fuzz build --fuzz-dir fuzz --target-dir "$shared_target_dir"; then
    built="$built$crate "
  else
    failed+=("build of $crate")
  fi
done

files() { find "$1" -type f 2>/dev/null | wc -l | tr -d ' '; }

# Runs target `$1` for its share; notes its corpus's size before the run and
# its status in `<night>/status/<key>`.
run_target() {
  local i=$1 crate=${crates[$1]} name=${names[$1]} key=${keys[$1]}
  local corpus="$logs/corpus/$key" artifacts="$night/artifacts/$key/" before status=0
  local inputs=("$corpus") options=()
  if [[ $fuzz_mode == replay ]]; then
    options=("-runs=0" "-artifact_prefix=$artifacts")
  else
    options=("-max_total_time=$share" "-artifact_prefix=$artifacts")
  fi
  mkdir -p "$corpus" "$artifacts" "$night/status/${key%/*}" "$night/logs/${key%/*}"
  before=$(files "$corpus")
  if [[ -d $crate/$name/seeds ]]; then inputs+=("fuzz/$name/seeds"); fi
  if [[ -f $crate/$name/dictionary.dict ]]; then options+=("-dict=fuzz/$name/dictionary.dict"); fi
  (cd "$(dirname "$crate")" && untrusted cargo "+$toolchain" fuzz run --fuzz-dir fuzz \
    --target-dir "$shared_target_dir" "$name" "${inputs[@]}" -- "${options[@]}") \
    >"$night/logs/$key.log" 2>&1 || status=$?
  echo "$before $status" >"$night/status/$key"
}

# Prunes target `$1`'s corpus with `cargo fuzz cmin` using an isolated temp dir.
cmin_target() {
  local i=$1 crate=${crates[$1]} name=${names[$1]} key=${keys[$1]}
  local cmin_tmp="$night/tmp/cmin/$key" status=0
  mkdir -p "$cmin_tmp"
  (cd "$(dirname "$crate")" && untrusted_tmpdir="$cmin_tmp" untrusted cargo "+$toolchain" fuzz cmin \
    --fuzz-dir fuzz --target-dir "$shared_target_dir" "$name" "$logs/corpus/$key") \
    >>"$night/logs/$key.log" 2>&1 || status=$?
  if ((status != 0)); then
    echo "warning: cmin of $key failed; its corpus stays unpruned"
  fi
}

# Drops finished PIDs (and optional `$1` reported by `wait -n -p`) from
# `active_groups`, keeping `groups` synchronized for `stop()` PGID signaling.
prune_active_groups() {
  local finished=${1:-} kept=() pid
  for pid in ${active_groups[@]+"${active_groups[@]}"}; do
    if [[ -n $finished && $pid == "$finished" ]]; then
      continue
    fi
    if kill -0 "$pid" 2>/dev/null; then
      kept+=("$pid")
    fi
  done
  if ((${#kept[@]} > 0)); then
    active_groups=("${kept[@]}")
    groups=("${active_groups[@]}")
  else
    active_groups=()
    groups=()
  fi
}

# Blocks until fewer than `lanes` background worker process groups are active.
wait_for_pool_slot() {
  local finished_pid running_jobs pid
  while ((${#active_groups[@]} >= lanes)); do
    finished_pid=""
    if ((BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1))); then
      wait -n -p finished_pid "${active_groups[@]}" || true
    elif ((BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 3))); then
      wait -n || true
    else
      sleep 0.05
      running_jobs=$(jobs -rp)
      running_jobs=" ${running_jobs//$'\n'/ } "
      for pid in "${active_groups[@]}"; do
        if [[ $running_jobs != *" $pid "* ]]; then
          wait "$pid" 2>/dev/null || true
          finished_pid=$pid
        fi
      done
    fi
    prune_active_groups "$finished_pid"
  done
}

echo "== $(date -u +%FT%TZ) fuzzing ($fuzz_mode)"
active_groups=()
for ((i = 0; i < count; i++)); do
  [[ $built == *" ${crates[$i]} "* ]] || continue
  wait_for_pool_slot
  run_target "$i" &
  active_groups+=("$!")
  groups=("${active_groups[@]}")
done
for group in ${active_groups[@]+"${active_groups[@]}"}; do
  wait "$group" || true
done
active_groups=()
groups=()

# What each target left: a crash (`crash-`, `leak-`, `timeout-` or `oom-`
# artifact), a run that failed without one, a corpus that grew.
crashed=() grew=0
for ((i = 0; i < count; i++)); do
  key=${keys[$i]}
  [[ -f $night/status/$key ]] || continue
  read -r before status <"$night/status/$key"
  artifact=$(find "$night/artifacts/$key" -type f \( -name 'crash-*' -o -name 'leak-*' \
    -o -name 'timeout-*' -o -name 'oom-*' \) 2>/dev/null | sort | head -n 1)
  if [[ -n $artifact ]]; then
    crashed+=("$i:$artifact")
  elif ((status != 0)); then
    failed+=("${names[$i]}")
  fi
  if (($(files "$logs/corpus/$key") > before)); then grew=$((grew + 1)); fi
done

if [[ $fuzz_mode == deep ]]; then
  echo "== $(date -u +%FT%TZ) pruning the corpora ($lanes at once)"
  active_groups=()
  for ((i = 0; i < count; i++)); do
    key=${keys[$i]} crate=${crates[$i]}
    [[ $built == *" $crate "* && $(files "$logs/corpus/$key") -gt 0 ]] || continue
    wait_for_pool_slot
    cmin_target "$i" &
    active_groups+=("$!")
    groups=("${active_groups[@]}")
  done
  for group in ${active_groups[@]+"${active_groups[@]}"}; do
    wait "$group" || true
  done
  active_groups=()
  groups=()
else
  echo "== $(date -u +%FT%TZ) skipping cmin in $fuzz_mode mode"
fi

# Enforce automatic disk-bound corpus pruning (`GOODFETCH_FUZZ_CORPUS_MAX_MB`,
# default 2048 MB) in a single portable O(N log N) pass so persistent corpora
# on the 500 GB volume stay bounded on both Linux and macOS/BSD.
if [[ $fuzz_mode != replay && -d $logs/corpus ]] && [[ $corpus_max_mb =~ ^[0-9]+$ ]] && ((corpus_max_mb > 0)); then
  perl -MFile::Find -e '
    use strict;
    use warnings;
    my ($dir, $max_mb) = @ARGV;
    my $limit = $max_mb * 1024 * 1024;
    my @files;
    my $total = 0;
    find(sub {
      return unless -f $_ && !-l $_;
      my @st = stat($_) or return;
      push @files, [$st[9], $st[7], $File::Find::name];
      $total += $st[7];
    }, $dir);
    exit 0 if $total <= $limit;
    my $before_mb = int(($total + 1048575) / 1048576);
    print "== corpus size ${before_mb} MB exceeds ${max_mb} MB bound; pruning oldest entries\n";
    @files = sort { $a->[0] <=> $b->[0] || $a->[2] cmp $b->[2] } @files;
    my $pruned = 0;
    for my $entry (@files) {
      last if $total <= $limit;
      if (unlink $entry->[2]) {
        $total -= $entry->[1];
        $pruned++;
      }
    }
    my $after_mb = int(($total + 1048575) / 1048576);
    print "== pruned $pruned corpus file(s); corpus now ${after_mb} MB\n";
  ' "$logs/corpus" "$corpus_max_mb"
fi

# Shrinks each crash and keeps it: each entry of `kept` is `<i>:<input>`,
# target `i`'s kept input.
kept=()
for entry in ${crashed[@]+"${crashed[@]}"}; do
  i=${entry%%:*} artifact=${entry#*:}
  key=${keys[$i]} crate=${crates[$i]}
  echo "== $(date -u +%FT%TZ) shrinking the crash of $key"
  shrunk="$night/artifacts/$key.min"
  step "$(dirname "$crate")" "$night/logs/$key.log" untrusted cargo "+$toolchain" fuzz tmin \
    --fuzz-dir fuzz --target-dir "$shared_target_dir" "${names[$i]}" "$artifact" -- \
    "-exact_artifact_path=$shrunk" || true
  [[ -s $shrunk ]] || shrunk=$artifact
  mkdir -p "$logs/crashes/$key"
  input="$logs/crashes/$key/$day-$(basename "$artifact")"
  cp "$shrunk" "$input"
  kept+=("$i:$input")
done

# From here on the job holds the user's environment: it files and pushes. A
# stop asked now waits for the filing, so no private issue is left without
# its ticket and the line says what was filed; each network call is bounded,
# so that wait is too.
stop_asked=""
trap 'stop_asked=yes' TERM HUP INT
bounded=()
if command -v timeout >/dev/null; then bounded=(timeout 300); fi
clone=${GOODFETCH_FUZZ_REPOSITORY:-$HOME/goodfetch-fuzzing}
have_clone=""
if [[ -e $clone/.git ]]; then have_clone=yes; fi

# The clone's `corpus/` and `crashes/` become the volume's, in one commit.
# Called as a condition, where `set -e` stops nothing: each step says so.
push_corpora() {
  local folder
  ${bounded[@]+"${bounded[@]}"} git -C "$clone" pull --quiet --ff-only || return 1
  for folder in corpus crashes; do
    rm -rf "${clone:?}/$folder" || return 1
    if [[ -d $logs/$folder ]]; then cp -R "$logs/$folder" "$clone/$folder" || return 1; fi
  done
  git -C "$clone" add --all . || return 1
  git -C "$clone" diff --cached --quiet ||
    git -C "$clone" commit --quiet --message "The corpora of $day, at $commit" || return 1
  ${bounded[@]+"${bounded[@]}"} git -C "$clone" push --quiet origin HEAD
}
if [[ $fuzz_mode == replay ]]; then
  corpora="local (replay mode)"
else
  corpora="local (no clone of the fuzzing repository)"
  if [[ -n $have_clone ]]; then
    echo "== $(date -u +%FT%TZ) pushing the corpora"
    if push_corpora; then corpora=pushed; else corpora="local (the push failed)"; fi
  fi
fi

# Runs gh in folder `$1`, bounded.
gh_in() {
  local folder=$1
  shift
  (cd "$folder" && ${bounded[@]+"${bounded[@]}"} gh "$@")
}

crashes=()
for entry in ${kept[@]+"${kept[@]}"}; do
  i=${entry%%:*} input=${entry#*:}
  name=${names[$i]} key=${keys[$i]} crate=${crates[$i]}
  title="Fuzz crash in $name"
  links=() private=""
  if [[ -n $have_clone ]]; then
    body=$(mktemp)
    {
      echo "The nightly fuzzing of $day found a crash in the fuzz target \`$name\` (\`$crate\`), at $commit."
      echo
      if (($(wc -c <"$input") <= 40000)); then
        echo "Its shrunk input, in base64:"
        echo
        echo '```'
        base64 <"$input"
        echo '```'
        echo
      fi
      if [[ $corpora == pushed ]]; then
        echo "The input is in this repository at \`crashes/$key/$(basename "$input")\`. Replay it from \`$(dirname "$crate")\`:"
      else
        echo "The input is kept on the gate host at \`$input\` (not pushed: $corpora). Replay it from \`$(dirname "$crate")\`:"
      fi
      echo
      echo "    cargo +$toolchain fuzz run --fuzz-dir fuzz $name <input>"
      echo
      echo "The end of the run's output:"
      echo
      echo '```'
      tail -n 60 "$night/logs/$key.log"
      echo '```'
    } >"$body"
    if private=$(gh_in "$clone" issue create --title "Crash in $name ($day)" --body-file "$body"); then
      links+=("$private")
    else
      private=""
    fi
    rm -f "$body"
  fi
  body=$(mktemp)
  {
    echo "The nightly fuzzing of $day found a crash in the fuzz target \`$name\` (\`$crate\`), at $commit."
    echo
    if [[ -n $private ]]; then
      echo "Its shrunk input and the run's output are filed in the private fuzzing repository: $private. This ticket holds no input (TESTING.md, Fuzzing)."
    else
      echo "Its shrunk input is kept on the gate host, at \`$input\`, until the private fuzzing repository holds it (#2456). This ticket holds no input (TESTING.md, Fuzzing)."
    fi
  } >"$body"
  # The target's open ticket, found by its exact title, takes a comment in
  # place of a second ticket. A search that fails finds none.
  open=$(gh_in "$root" issue list --state open --search "\"$title\" in:title" --json number,title \
    --jq "map(select(.title == \"$title\")) | .[0].number // empty") || {
    echo "warning: the search for an open ticket of $name failed; filing a new one"
    open=""
  }
  if [[ -n $open ]]; then
    if ticket=$(gh_in "$root" issue comment "$open" --body-file "$body"); then links+=("$ticket"); fi
  elif ticket=$(gh_in "$root" issue create --title "$title" --label ready-for-agent --body-file "$body"); then
    links+=("$ticket")
  fi
  rm -f "$body"
  if ((${#links[@]} == 0)); then
    crashes+=("$name: not filed")
  else
    crashes+=("$name: $(printf '%s, ' "${links[@]}" | sed 's/, $//')")
  fi
done

[[ -z $stop_asked ]] || echo "== a stop came while the night filed; the night ends now"
summary="targets=$count seconds=$share grew=$grew/$count corpora=$corpora"
if ((${#crashes[@]} > 0 && ${#failed[@]} > 0)); then
  result "crash ($(printf '%s; ' "${crashes[@]}" | sed 's/; $//')) fail ($(printf '%s, ' "${failed[@]}" | sed 's/, $//'))" "$summary"
  exit 1
elif ((${#crashes[@]} > 0)); then
  result "crash ($(printf '%s; ' "${crashes[@]}" | sed 's/; $//'))" "$summary"
  exit 1
elif ((${#failed[@]} > 0)); then
  result "fail ($(printf '%s, ' "${failed[@]}" | sed 's/, $//'))" "$summary"
  exit 1
fi
result pass "$summary"
