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
# fuzz=<pass|build-pass|crash (…)|fail (…)|crash (…) fail (…)|stopped|skipped (…)>`,
# followed, for a night that ran, by `targets=<n> seconds=<each target's share>
# grew=<targets whose corpus grew>/<n> corpora=<pushed|local (…)>`; a night that
# ends on its setup reads `fail`. Its log is `<log>/<day>.log`, each target's
# output in
# `<log>/<day>/`, with `<log>` GOODFETCH_FUZZ_LOG or ~/fuzz-nightly. It fails
# unless the night passed. A night is the scripts of the commit it fuzzes,
# whichever script started it: nothing fast-forwards the checkout cron starts
# in. Optional controls: `--stage build|run|all` (`GOODFETCH_FUZZ_STAGE`,
# default `all`), `GOODFETCH_FUZZ_CMIN_TARGET_SECONDS` (default 300), and
# `GOODFETCH_FUZZ_UNIT_TIMEOUT_S` (default unset).
set -euo pipefail

dry_run=false
fuzz_stage=${GOODFETCH_FUZZ_STAGE:-all}
while [[ $# -gt 0 ]]; do
  case $1 in
    --dry-run)
      dry_run=true
      shift
      ;;
    --stage)
      if [[ $# -lt 2 ]]; then
        echo "error: --stage requires an argument (build, run, or all)" >&2
        exit 2
      fi
      fuzz_stage=$2
      shift 2
      ;;
    --stage=*)
      fuzz_stage=${1#--stage=}
      shift
      ;;
    --)
      shift
      break
      ;;
    -*)
      echo "error: unknown option '$1' (expected --dry-run or --stage build|run|all)" >&2
      exit 2
      ;;
    *)
      break
      ;;
  esac
done
if [[ ${GOODFETCH_FUZZ_DRY_RUN:-0} == 1 ]]; then
  dry_run=true
fi
case $fuzz_stage in
  build | run | all) ;;
  *)
    echo "error: fuzz stage must be one of build, run, all (got '$fuzz_stage')" >&2
    exit 2
    ;;
esac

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

cmin_target_seconds=${GOODFETCH_FUZZ_CMIN_TARGET_SECONDS:-300}
if [[ ! $cmin_target_seconds =~ ^[1-9][0-9]*$ ]]; then
  echo "error: GOODFETCH_FUZZ_CMIN_TARGET_SECONDS must be a positive integer (got '$cmin_target_seconds')" >&2
  exit 2
fi

unit_timeout_s=${GOODFETCH_FUZZ_UNIT_TIMEOUT_S:-}
if [[ -n $unit_timeout_s && ! $unit_timeout_s =~ ^[1-9][0-9]*$ ]]; then
  echo "error: GOODFETCH_FUZZ_UNIT_TIMEOUT_S must be a positive integer (got '$unit_timeout_s')" >&2
  exit 2
fi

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

# Returns the `RUSTFLAGS` passed to untrusted fuzz build/run steps.
untrusted_rustflags() {
  if [[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] && command -v mold >/dev/null 2>&1; then
    printf '%s\n' "-C link-arg=-fuse-ld=mold"
  fi
}

# Portable SHA-256 hex digest of stdin (Linux `sha256sum`, macOS `shasum`, or Perl).
sha256_stdin() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 | awk '{print $1}'
  else
    perl -MDigest::SHA=sha256_hex -e 'local $/; print sha256_hex(<STDIN>), "\n"'
  fi
}

# Runs an untrusted fuzz build/target step with a minimal environment and
# optional `goodfetch-fuzz` user isolation (`#2564`). Retires `nice 19` /
# `ionice -c 3` when running inside a `T3` window (`GOODFETCH_FUZZ_IN_T3=1`).
# On Linux x86_64, passes `-C link-arg=-fuse-ld=mold` via `RUSTFLAGS` when
# `mold` is on `PATH` (`cargo-fuzz` appends incoming `RUSTFLAGS` to its own
# sanitizer/coverage flags, whereas `CARGO_TARGET_*_RUSTFLAGS` is ignored
# whenever `RUSTFLAGS` is set).
untrusted() {
  local keep=() name names=(PATH LANG LC_ALL CARGO_BUILD_JOBS) lower=() as=() rustflags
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
  rustflags=$(untrusted_rustflags)
  if [[ -n $rustflags ]]; then
    keep+=("RUSTFLAGS=$rustflags")
  fi
  ${as[@]+"${as[@]}"} env -i ${keep[@]+"${keep[@]}"} HOME="$night/home" CARGO_HOME="$cargo_home" \
    RUSTUP_HOME="$rustup_home" ${lower[@]+"${lower[@]}"} "$@" 3>&-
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
# time budget. When `GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND=1` is passed by a caller
# that verified memory headroom (e.g. `lanes-fold` on a high-RAM host), up to
# `1.5x` single-round oversubscription (`count * 2 <= cores * 3`) is allowed so
# a scaled per-target share keeps CPU-seconds per target invariant without
# burning an extra dedicated-core round.
compute_fuzz_schedule() {
  local oversub_slack rounds_without_oversub
  oversub_slack=$((cores / 8))
  if ((oversub_slack < 2)); then
    oversub_slack=2
  fi
  rounds_without_oversub=$(((count + cores - 1) / cores))
  if [[ ${GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND:-0} == 1 ]] && ((count * 2 <= cores * 3)); then
    lanes=$count
    rounds=1
  elif ((count <= cores + oversub_slack)); then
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
  echo "stage=$fuzz_stage"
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
if [[ -z ${GOODFETCH_GATE_SCRIPTS_OF:-} ]]; then
  exec 3>&1
fi
exec >>"$logs/$day.log" 2>&1
echo "== $(date -u +%FT%TZ) the nightly fuzzing on $ref"

commit=unknown
said=""
locked=""
cmin_done_dir=""
scripts=${GOODFETCH_GATE_SCRIPTS:-}
result() {
  echo "$day $commit fuzz=$1${2:+ $2}" >>"$logs/results.txt"
  said=yes
}
# `set -e` ends the night on a setup that fails: its line still says so. The
# lock goes last, after the line.
trap '[[ -n $said ]] || result fail; [[ -z $cmin_done_dir ]] || rm -rf "$cmin_done_dir"; [[ -z $locked ]] || gate_worktree_unlock; [[ -z $scripts ]] || rm -rf "$scripts"' EXIT

if [[ ! $ref =~ ^[0-9a-fA-F]{40}$ ]] || ! git cat-file -e "${ref}^{commit}" 2>/dev/null; then
  git fetch --quiet origin
fi
commit=$(git rev-parse --verify "$ref^{commit}")
if [[ ${GOODFETCH_GATE_SCRIPTS_OF:-} != "$commit" ]]; then
  scripts=$(mktemp -d)
  git archive "$commit" ci >"$scripts/ci.tar"
  tar -x -f "$scripts/ci.tar" -C "$scripts"
  rm -f "$scripts/ci.tar"
  reexec_args=()
  if [[ $fuzz_stage != all ]]; then
    reexec_args+=(--stage "$fuzz_stage")
  fi
  GOODFETCH_GATE_SCRIPTS_OF=$commit GOODFETCH_GATE_SCRIPTS=$scripts \
    GOODFETCH_FUZZ_STAGE=$fuzz_stage \
    exec bash "$scripts/ci/fuzz-nightly.sh" ${reexec_args[@]+"${reexec_args[@]}"} "$commit" </dev/null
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
watchdogs=()
cmin_wd_pairs=()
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
  local all_groups=() seen=" " group tries running_jobs
  running_jobs=$(jobs -rp)
  for group in ${watchdogs[@]+"${watchdogs[@]}"} ${groups[@]+"${groups[@]}"}; do
    [[ -n $group && $seen != *" $group "* ]] || continue
    seen="$seen$group "
    all_groups+=("$group")
  done
  while IFS= read -r group; do
    [[ -n $group && $seen != *" $group "* ]] || continue
    seen="$seen$group "
    all_groups+=("$group")
  done <<<"$running_jobs"
  for group in ${all_groups[@]+"${all_groups[@]}"}; do
    signal TERM "$group" || true
  done
  for group in ${all_groups[@]+"${all_groups[@]}"}; do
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
# Fails closed if `$1` is a symlink (prevents untrusted symlink-swap attacks
# before purge, `mkdir`, `chmod`, or `setfacl`).
reject_symlink_path() {
  local path=$1
  if [[ -L $path ]]; then
    echo "== refusing symlink at fuzz work path: $path"
    result "fail (symlink at $path)"
    exit 1
  fi
}

# Streams a tracked regular file (path + byte length + contents) for hashing.
hash_manifest_file() {
  local rel=$1 size
  [[ -f $worktree/$rel && ! -L $worktree/$rel ]] || return 0
  size=$(wc -c <"$worktree/$rel" | tr -d ' ')
  printf 'file:%s:%s\n' "$rel" "$size"
  cat "$worktree/$rel"
  printf '\n'
}

night="$logs/$day"
shared_target_root="$worktree/target/fuzz/shared"
state_dir="$worktree/target/fuzz/state"
cache_rustflags=$(untrusted_rustflags)
cache_key=$(
  {
    printf 'toolchain=%s\n' "$toolchain"
    printf 'rustflags=%s\n' "$cache_rustflags"
    hash_manifest_file "ci/sanitizer-toolchain.toml"
    hash_manifest_file ".cargo/config.toml"
    hash_manifest_file "fuzz/Cargo.lock"
    hash_manifest_file "fuzz/Cargo.toml"
    hash_manifest_file "fuzz/union/Cargo.toml"
    while IFS= read -r rel; do
      [[ -n $rel ]] || continue
      hash_manifest_file "$rel"
    done < <(git -C "$worktree" ls-files -- '*/fuzz/Cargo.toml' | LC_ALL=C sort -u)
  } | sha256_stdin
)
if [[ ! $cache_key =~ ^[0-9a-f]{16,64}$ ]]; then
  echo "== invalid fuzz build cache key: '$cache_key'"
  result "fail (invalid build cache key)"
  exit 1
fi
manifest_hash=$(
  {
    while IFS= read -r rel; do
      [[ -n $rel ]] || continue
      hash_manifest_file "$rel"
    done < <(
      git -C "$worktree" ls-files -- 'Cargo.toml' 'crates/*/Cargo.toml' 'vendor/*/Cargo.toml' ':(exclude)*/fuzz/Cargo.toml' |
        LC_ALL=C sort -u
    )
  } | sha256_stdin
)
if [[ ! $manifest_hash =~ ^[0-9a-f]{16,64}$ ]]; then
  echo "== invalid fuzz manifest hash: '$manifest_hash'"
  result "fail (invalid manifest hash)"
  exit 1
fi
shared_target_dir="$shared_target_root/$cache_key"
for checked_path in \
  "$worktree/target" \
  "$worktree/target/fuzz" \
  "$shared_target_root" \
  "$shared_target_dir" \
  "$state_dir" \
  "$logs/.cmin-done-$day"; do
  reject_symlink_path "$checked_path"
done
cmin_done_dir="$logs/.cmin-done-$day"
rm -rf "$cmin_done_dir"
# Purges stale cache-key entries under `$shared_target_root` while preserving
# the `#2564` boundary (`$shared_target_root` stays traverse-only `u:$fuzz_user:x`
# and never writable by `fuzz_user`). When `fuzz_user` is configured, clears
# contents inside each validated non-symlink stale directory as `fuzz_user` first
# so subtrees unpacked with restrictive modes (such as `libduckdb-sys`'s `0755`
# `duckdb/`, which lowers POSIX ACL `mask` to `r-x`) do not block `dev`'s removal.
purge_stale_shared_target_entries() {
  local old base
  [[ -n $worktree && $shared_target_root == "$worktree/target/fuzz/shared" && -d $shared_target_root && $cache_key =~ ^[0-9a-f]{16,64}$ ]] || return 0
  while IFS= read -r -d '' old; do
    reject_symlink_path "$old"
    base=$(basename "$old")
    if [[ $base == "." || $base == ".." || ! $base =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
      echo "== refusing unexpected entry in fuzz shared target root: $old"
      result "fail (unexpected entry in $shared_target_root: $base)"
      exit 1
    fi
    if [[ -n $fuzz_user && -d $old ]]; then
      untrusted find -P "$old" -mindepth 1 -type d -exec chmod 0775 -- {} \; 2>/dev/null || true
      untrusted find -P "$old" -depth -mindepth 1 -delete 2>/dev/null || true
    fi
    rm -rf -- "$old"
  done < <(find -P "$shared_target_root" -mindepth 1 -maxdepth 1 ! -name "$cache_key" -print0)
}

purge_stale_state_entries() {
  [[ -n $worktree && $state_dir == "$worktree/target/fuzz/state" && -d $state_dir && $cache_key =~ ^[0-9a-f]{16,64}$ ]] || return 0
  find "$state_dir" -mindepth 1 -maxdepth 1 ! -name "$cache_key.built-state" ! -name "$cache_key.manifest-hash" -exec rm -rf -- {} +
}

if [[ $fuzz_stage == run ]]; then
  # Keep `$night/build-*.log` written by `--stage build`.
  rm -rf "${night:?}/home" "${night:?}/tmp" "${night:?}/artifacts" "${night:?}/status" "${night:?}/logs"
else
  rm -rf "$night"
fi
mkdir -p "$night/home" "$night/tmp" "$logs/corpus" "$shared_target_root" "$shared_target_dir" "$state_dir"

# `fuzz_user` writes the night's folder, the corpora, the keyed build folder
# and the `cargo-fuzz = true` crates' folders, where `cargo fuzz` keeps its
# own artifacts and `cmin` its new corpus; what it writes there stays the job
# user's to read and remove. Parent directories (`$logs`, `target`,
# `target/fuzz`, `target/fuzz/shared`) stay traverse-only (`:x`, with stale
# default ACLs stripped via `-k`), and `$state_dir` stays `0700` job-user-only
# (`setfacl -b`) so `fuzz_user` cannot swap or tamper with control files
# (`#2564`).
if [[ -n $fuzz_user ]]; then
  grants=("$night" "$night/home" "$night/tmp" "$logs/corpus" "$shared_target_dir")
  while IFS= read -r manifest; do
    grep -q '^cargo-fuzz = true' "$manifest" || continue
    grants+=("$(dirname "$manifest")")
  done < <(
    git ls-files -- 'fuzz/Cargo.toml' '*/fuzz/Cargo.toml'
  )
  setfacl -k "$worktree/target/fuzz" "$shared_target_root"
  setfacl -b "$state_dir"
  setfacl -m "u:$fuzz_user:x" "$logs" "$worktree/target" "$worktree/target/fuzz" "$shared_target_root"
  setfacl -m "u:$fuzz_user:rwx,d:u:$fuzz_user:rwx,d:u:$(id -un):rwx" "${grants[@]}"
fi
chmod 0700 "$state_dir"

# No untrusted step may read the files that hold the job's credentials. A
# night that cannot run as `fuzz_user`, or whose untrusted steps can read one
# of them, ends here, before anything builds.
check_fuzz_credentials "$root" live || exit 1
if [[ $fuzz_stage != run ]]; then
  purge_stale_shared_target_entries
  purge_stale_state_entries
fi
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
echo "== $count targets, $lanes at once ($rounds round(s)), mode=$fuzz_mode, stage=$fuzz_stage, $share seconds each, on $toolchain"

# Writes stdin to `$1` atomically via a same-directory temporary file and rename
# so concurrent readers or interrupted runs never observe truncated state files.
atomic_write_file() {
  local dest=$1 tmp dir base
  dir=$(dirname "$dest")
  base=$(basename "$dest")
  mkdir -p "$dir" || return 1
  tmp=$(mktemp "$dir/.$base.tmp.XXXXXX") || return 1
  if ! cat >"$tmp"; then
    rm -f "$tmp"
    return 1
  fi
  if ! mv -f "$tmp" "$dest"; then
    rm -f "$tmp"
    return 1
  fi
}

# Lists unique regular (non-symlink) `libgoodfetch_engine-*.rlib` paths under
# `$1`, byte-sorted.
list_engine_rlibs() {
  local dir=$1
  perl -MFile::Find -e '
    use strict;
    use warnings;
    my ($dir) = @ARGV;
    exit 0 unless -d $dir && !-l $dir;
    my %seen;
    find(sub {
      return unless -f $_ && !-l $_ && /^libgoodfetch_engine-.*\.rlib$/;
      $seen{$File::Find::name} = 1;
    }, $dir);
    print "$_\n" for sort keys %seen;
  ' -- "$dir"
}

# Unlinks regular (non-symlink) `libgoodfetch_engine-*.rlib` files under `$1`
# when workspace manifests change while `cache_key` stays warm, so Cargo
# rebuilds only active engine units without cold-rebuilding unrelated deps.
clean_engine_rlibs() {
  local dir=$1
  perl -MFile::Find -e '
    use strict;
    use warnings;
    my ($dir) = @ARGV;
    exit 0 unless -d $dir && !-l $dir;
    find(sub {
      return unless -f $_ && !-l $_ && /^libgoodfetch_engine-.*\.rlib$/;
      unlink $_ or die "unlink $File::Find::name: $!\n";
    }, $dir);
  ' -- "$dir"
}

# Each crate builds sequentially into one shared `--target-dir` with
# `CARGO_BUILD_JOBS=$cores` (avoiding `.cargo-lock` contention while reusing
# shared dependencies across fuzz crates); a crate that does not build runs no
# target, and fails the night.
failed=()
built=" "
built_state="$state_dir/$cache_key.built-state"
manifest_state="$state_dir/$cache_key.manifest-hash"
expected_crates_norm=$(printf '%s\n' "${crates[@]}" | sort -u)
if [[ $fuzz_stage == run ]]; then
  if [[ ! -f $built_state || -L $built_state ]]; then
    echo "== error: --stage run requires a prior --stage build ($built_state not found)"
    result "fail (missing .built-state for --stage run)"
    exit 1
  fi
  state_commit="" state_cache_key="" state_built=""
  while IFS= read -r state_line; do
    case $state_line in
      commit=*) state_commit=${state_line#commit=} ;;
      cache_key=*) state_cache_key=${state_line#cache_key=} ;;
      built=*) state_built=${state_line#built=} ;;
    esac
  done <"$built_state"
  state_built_norm=$(printf '%s\n' "$state_built" | tr '[:space:]' '\n' | sed '/^$/d' | sort -u)
  if [[ $state_commit != "$commit" || $state_cache_key != "$cache_key" || -z $state_built_norm ]]; then
    echo "== error: --stage run .built-state does not match commit=$commit cache_key=$cache_key"
    result "fail (stale .built-state for --stage run)"
    exit 1
  fi
  if [[ $state_built_norm != "$expected_crates_norm" ]]; then
    echo "== error: --stage run .built-state built crates do not match discovered crates"
    result "fail (incomplete .built-state for --stage run)"
    exit 1
  fi
  built=" $(printf '%s\n' "$state_built_norm" | tr '\n' ' ')"
  echo "== $(date -u +%FT%TZ) skipping fuzz build (--stage run; reusing .built-state)"
else
  prev_manifest_hash=""
  if [[ -f $manifest_state && ! -L $manifest_state ]]; then
    IFS= read -r prev_manifest_hash <"$manifest_state" || true
  fi
  if [[ $prev_manifest_hash != "$manifest_hash" ]]; then
    clean_engine_rlibs "$shared_target_dir"
    printf '%s\n' "$manifest_hash" | atomic_write_file "$manifest_state"
  fi
  for crate in $expected_crates_norm; do
    echo "== $(date -u +%FT%TZ) building $crate"
    if CARGO_BUILD_JOBS=$cores step "$(dirname "$crate")" "$night/build-${crate//\//-}.log" \
      untrusted cargo "+$toolchain" fuzz build --fuzz-dir fuzz --target-dir "$shared_target_dir"; then
      built="$built$crate "
    else
      failed+=("build of $crate")
    fi
  done
  engine_rlibs=$(list_engine_rlibs "$shared_target_dir")
  if [[ -n $engine_rlibs ]]; then
    engine_rlibs_total=$(printf '%s\n' "$engine_rlibs" | wc -l | tr -d ' ')
  else
    engine_rlibs_total=0
  fi
  if ((engine_rlibs_total > 1)); then
    echo "== error: build left $engine_rlibs_total goodfetch-engine units under $shared_target_dir (expected at most 1):"
    printf '%s\n' "$engine_rlibs"
    rm -f "$built_state"
    result "fail (multiple goodfetch-engine units ($engine_rlibs_total))"
    exit 1
  fi
  if ((${#failed[@]} == 0)); then
    {
      printf 'commit=%s\n' "$commit"
      printf 'cache_key=%s\n' "$cache_key"
      printf 'built=%s\n' "$built"
    } | atomic_write_file "$built_state"
  else
    rm -f "$built_state"
  fi
  if [[ $fuzz_stage == build ]]; then
    if ((${#failed[@]} > 0)); then
      result "fail ($(printf '%s, ' "${failed[@]}" | sed 's/, $//'))"
      exit 1
    fi
    result build-pass
    exit 0
  fi
fi

files() { find "$1" -type f 2>/dev/null | wc -l | tr -d ' '; }
corpus_bytes() {
  [[ -d $1 ]] || {
    printf '0\n'
    return 0
  }
  perl -MFile::Find -e '
    my $sum = 0;
    find(sub { return unless !-l $_ && -f _; $sum += (-s _) // 0; }, $ARGV[0]);
    print "$sum\n";
  ' -- "$1"
}

# Runs target `$1` for its share; notes its corpus's size before the run and
# its status in `<night>/status/<key>`.
run_target() {
  local i=$1 crate=${crates[$1]} name=${names[$1]} key=${keys[$1]}
  local corpus="$logs/corpus/$key" artifacts="$night/artifacts/$key/" before before_bytes status=0
  local inputs=("$corpus") options=()
  if [[ $fuzz_mode == replay ]]; then
    options=("-runs=0" "-artifact_prefix=$artifacts")
  else
    options=("-max_total_time=$share" "-artifact_prefix=$artifacts")
  fi
  if [[ -n $unit_timeout_s ]]; then
    options+=("-timeout=$unit_timeout_s")
  fi
  mkdir -p "$corpus" "$artifacts" "$night/status/${key%/*}" "$night/logs/${key%/*}"
  before=$(files "$corpus")
  before_bytes=$(corpus_bytes "$corpus")
  if [[ -d $crate/$name/seeds ]]; then inputs+=("fuzz/$name/seeds"); fi
  if [[ -f $crate/$name/dictionary.dict ]]; then options+=("-dict=fuzz/$name/dictionary.dict"); fi
  (cd "$(dirname "$crate")" && untrusted cargo "+$toolchain" fuzz run --fuzz-dir fuzz \
    --target-dir "$shared_target_dir" "$name" "${inputs[@]}" -- "${options[@]}") \
    >"$night/logs/$key.log" 2>&1 || status=$?
  printf '%s %s %s\n' "$before" "$status" "$before_bytes" | atomic_write_file "$night/status/$key"
}

# Prunes target `$1`'s corpus with `cargo fuzz cmin` using an isolated temp dir.
# Writes done marker `$2` once `cargo fuzz cmin` exits so the per-target
# watchdog never fires on a completed-but-unreaped worker.
cmin_target() {
  local i=$1 done_file=$2 crate=${crates[$1]} name=${names[$1]} key=${keys[$1]}
  local cmin_tmp="$night/tmp/cmin/$key" status=0 cmin_opts=()
  if [[ -n $unit_timeout_s ]]; then
    cmin_opts=(-- "-timeout=$unit_timeout_s")
  fi
  mkdir -p "$cmin_tmp"
  (cd "$(dirname "$crate")" && untrusted_tmpdir="$cmin_tmp" untrusted cargo "+$toolchain" fuzz cmin \
    --fuzz-dir fuzz --target-dir "$shared_target_dir" "$name" "$logs/corpus/$key" \
    ${cmin_opts[@]+"${cmin_opts[@]}"}) \
    >>"$night/logs/$key.log" 2>&1 || status=$?
  : >"$done_file"
  if ((status != 0)); then
    echo "warning: cmin of $key failed; its corpus stays unpruned"
  fi
}

# Drains process group `$1` via `SIGTERM`, escalating to `SIGKILL` after 5s,
# and waits briefly for the group to exit.
drain_cmin_group() {
  local pgid=$1 tries=0 kill_wait=0
  signal TERM "$pgid" || true
  while signal 0 "$pgid"; do
    tries=$((tries + 1))
    if ((tries == 50)); then
      signal KILL "$pgid" || true
      while signal 0 "$pgid" && ((kill_wait < 50)); do
        sleep 0.02
        kill_wait=$((kill_wait + 1))
      done
      break
    fi
    sleep 0.1
  done
}

# Per-target `cmin` watchdog subshell: runs in its own process group as the job
# user so `signal()` can terminate both wrapper and `goodfetch-fuzz` processes
# on expiry (NEVER GNU `timeout`) while leaving the corpus unpruned.
cmin_watchdog() {
  local target_pgid=$1 key=$2 timeout_s=$3 done_file=$4 sleeper tries=0 kill_wait=0
  sleep "$timeout_s" &
  sleeper=$!
  trap 'kill "$sleeper" 2>/dev/null || true; exit 0' TERM INT HUP
  wait "$sleeper" 2>/dev/null || exit 0
  if [[ ! -f $done_file ]] && signal 0 "$target_pgid"; then
    : >"$done_file.fired"
    echo "warning: cmin of $key exceeded ${timeout_s}s; stopping its process group ($target_pgid) so its corpus stays unpruned"
    signal TERM "$target_pgid" || true
    while [[ ! -f $done_file ]] && signal 0 "$target_pgid"; do
      tries=$((tries + 1))
      if ((tries == 50)); then
        signal KILL "$target_pgid" || true
        while signal 0 "$target_pgid" && ((kill_wait < 50)); do
          sleep 0.02
          kill_wait=$((kill_wait + 1))
        done
        break
      fi
      sleep 0.1
    done
  fi
}

# Reaps any `cmin` watchdog whose worker PID is no longer in `active_groups`.
# If the worker finished normally (`$done_file`), stops its sleeping watchdog.
# If the watchdog already fired (`$done_file.fired`), lets it finish `TERM` ->
# `SIGKILL` escalation while `$cpid` stays in `groups`. Otherwise (abnormal
# wrapper exit without timeout), drains any surviving processes in `$cpid`
# before stopping the watchdog. Bash-3.2 safe (no associative arrays).
reap_finished_cmin_watchdogs() {
  local kept_pairs=() kept_wds=() pair cpid rest wpid done_file active found
  for pair in ${cmin_wd_pairs[@]+"${cmin_wd_pairs[@]}"}; do
    cpid=${pair%%:*}
    rest=${pair#*:}
    wpid=${rest%%:*}
    done_file=${rest#*:}
    found=false
    for active in ${active_groups[@]+"${active_groups[@]}"}; do
      if [[ $active == "$cpid" ]]; then
        found=true
        break
      fi
    done
    if $found; then
      kept_pairs+=("$pair")
      kept_wds+=("$wpid")
    elif [[ -f $done_file ]]; then
      signal TERM "$wpid" || true
      wait "$wpid" 2>/dev/null || true
    elif [[ -f $done_file.fired ]]; then
      wait "$wpid" 2>/dev/null || true
    else
      if signal 0 "$cpid"; then
        drain_cmin_group "$cpid"
      fi
      signal TERM "$wpid" || true
      wait "$wpid" 2>/dev/null || true
    fi
  done
  if ((${#kept_pairs[@]} > 0)); then
    cmin_wd_pairs=("${kept_pairs[@]}")
    watchdogs=("${kept_wds[@]}")
  else
    cmin_wd_pairs=()
    watchdogs=()
  fi
}

# Records the wait exit status `$2` for fuzz worker PID `$1` when tracked in
# `fuzz_worker_pairs` (`<pid>:<target_index>`).
record_fuzz_worker_exit() {
  local pid=$1 rc=$2 pair p idx
  for pair in ${fuzz_worker_pairs[@]+"${fuzz_worker_pairs[@]}"}; do
    p=${pair%%:*}
    if [[ $p == "$pid" ]]; then
      idx=${pair#*:}
      worker_rc[idx]=$rc
      return 0
    fi
  done
}

# Drops finished PIDs (and optional `$1` reported by `wait -n -p`) from
# `active_groups`, reaps finished `cmin` watchdogs while finished `$cpid`s
# stay in `groups`, then synchronizes `groups` for `stop()` PGID signaling.
prune_active_groups() {
  local finished=${1:-} kept=() pid rc
  for pid in ${active_groups[@]+"${active_groups[@]}"}; do
    if [[ -n $finished && $pid == "$finished" ]]; then
      continue
    fi
    if kill -0 "$pid" 2>/dev/null; then
      kept+=("$pid")
    else
      rc=0
      wait "$pid" 2>/dev/null || rc=$?
      record_fuzz_worker_exit "$pid" "$rc"
    fi
  done
  if ((${#kept[@]} > 0)); then
    active_groups=("${kept[@]}")
  else
    active_groups=()
  fi
  reap_finished_cmin_watchdogs
  if ((${#active_groups[@]} > 0)); then
    groups=("${active_groups[@]}")
  else
    groups=()
  fi
}

# Blocks until fewer than `max_active` (default `lanes`) background worker
# process groups are active.
wait_for_pool_slot() {
  local max_active=${1:-$lanes} finished_pid running_jobs pid rc
  while ((${#active_groups[@]} >= max_active)); do
    finished_pid=""
    if ((BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1))); then
      rc=0
      wait -n -p finished_pid "${active_groups[@]}" || rc=$?
      if [[ -n $finished_pid ]]; then
        record_fuzz_worker_exit "$finished_pid" "$rc"
      fi
    elif ((BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 3))); then
      wait -n || true
    else
      sleep 0.05
      running_jobs=$(jobs -rp)
      running_jobs=" ${running_jobs//$'\n'/ } "
      for pid in "${active_groups[@]}"; do
        if [[ $running_jobs != *" $pid "* ]]; then
          rc=0
          wait "$pid" 2>/dev/null || rc=$?
          record_fuzz_worker_exit "$pid" "$rc"
          finished_pid=$pid
          break
        fi
      done
    fi
    prune_active_groups "$finished_pid"
  done
}

echo "== $(date -u +%FT%TZ) fuzzing ($fuzz_mode)"
active_groups=()
fuzz_worker_pairs=()
worker_rc=()
for ((i = 0; i < count; i++)); do
  worker_rc[i]=0
done
for ((i = 0; i < count; i++)); do
  if [[ $built != *" ${crates[$i]} "* ]]; then
    continue
  fi
  wait_for_pool_slot
  run_target "$i" &
  worker_pid=$!
  fuzz_worker_pairs+=("$worker_pid:$i")
  active_groups+=("$worker_pid")
  groups=("${active_groups[@]}")
done
for group in ${active_groups[@]+"${active_groups[@]}"}; do
  rc=0
  wait "$group" || rc=$?
  record_fuzz_worker_exit "$group" "$rc"
done
active_groups=()
groups=()
fuzz_worker_pairs=()

# Parses `<night>/status/<key>` strictly as three non-negative integers
# (`before status before_bytes`). Sets `parsed_before`, `parsed_status`, and
# `parsed_before_bytes`. Returns non-zero if missing, symlinked, unreadable, or
# malformed.
read_status_receipt() {
  local file=$1 extra=""
  parsed_before=""
  parsed_status=""
  parsed_before_bytes=""
  [[ -f $file && ! -L $file && -r $file ]] || return 1
  IFS=' ' read -r parsed_before parsed_status parsed_before_bytes extra <"$file" || return 1
  [[ -z $extra ]] || return 1
  [[ $parsed_before =~ ^[0-9]+$ && $parsed_status =~ ^[0-9]+$ && $parsed_before_bytes =~ ^[0-9]+$ ]] || return 1
}

# What each target left: a crash (`crash-`, `leak-`, `timeout-` or `oom-`
# artifact), a run that failed without one, a missing/malformed status receipt,
# a corpus that grew, and any `slow-unit-*` artifacts (kept separately under
# `$logs/slow-units/` without marking the target crashed).
crashed=()
grew=0
expected_receipts=0
valid_receipts=0
# Structured non-crash failure records: `<idx>|<class>|<exit_status>`
failure_records=()
for ((i = 0; i < count; i++)); do
  key=${keys[$i]}
  if [[ $built != *" ${crates[$i]} "* ]]; then
    if [[ $fuzz_stage == run ]]; then
      failed+=("${names[$i]} (unbuilt crate)")
      failure_records+=("$i|missing-receipt|1")
    fi
    continue
  fi
  expected_receipts=$((expected_receipts + 1))
  if ! read_status_receipt "$night/status/$key"; then
    failed+=("${names[$i]} (missing receipt)")
    failure_records+=("$i|missing-receipt|${worker_rc[$i]}")
    continue
  fi
  if ((worker_rc[i] != 0)); then
    failed+=("${names[$i]} (worker exit ${worker_rc[$i]})")
    failure_records+=("$i|missing-receipt|${worker_rc[$i]}")
    continue
  fi
  valid_receipts=$((valid_receipts + 1))
  before=$parsed_before
  status=$parsed_status
  artifact=$(find "$night/artifacts/$key" -type f \( -name 'crash-*' -o -name 'leak-*' \
    -o -name 'timeout-*' -o -name 'oom-*' \) 2>/dev/null | sort | awk 'NR == 1 { first = $0 } END { if (first != "") print first }')
  if [[ -n $artifact ]]; then
    crashed+=("$i:$artifact")
  elif ((status != 0)); then
    failed+=("${names[$i]}")
    failure_records+=("$i|fail|$status")
  fi
  while IFS= read -r slow_unit; do
    [[ -n $slow_unit ]] || continue
    mkdir -p "$logs/slow-units/$key"
    cp "$slow_unit" "$logs/slow-units/$key/$day-$(basename "$slow_unit")"
  done < <(find "$night/artifacts/$key" -type f -name 'slow-unit-*' 2>/dev/null | sort)
  if (($(files "$logs/corpus/$key") > before)); then grew=$((grew + 1)); fi
done
if ((valid_receipts != expected_receipts)) && ((${#failed[@]} == 0)); then
  failed+=("receipt count mismatch ($valid_receipts/$expected_receipts)")
fi

if [[ $fuzz_mode == deep ]]; then
  echo "== $(date -u +%FT%TZ) pruning the corpora ($lanes at once, ${cmin_target_seconds}s watchdog per target)"
  active_groups=()
  cmin_wd_pairs=()
  watchdogs=()
  reject_symlink_path "$cmin_done_dir"
  rm -rf "$cmin_done_dir"
  mkdir -m 0700 "$cmin_done_dir"
  if [[ -n $fuzz_user ]]; then
    setfacl -b "$cmin_done_dir"
  fi
  chmod 0700 "$cmin_done_dir"
  for ((i = 0; i < count; i++)); do
    key=${keys[$i]} crate=${crates[$i]}
    [[ $built == *" $crate "* && $(files "$logs/corpus/$key") -gt 0 ]] || continue
    wait_for_pool_slot "$lanes"
    done_file="$cmin_done_dir/$i"
    rm -f "$done_file" "$done_file.fired"
    cmin_target "$i" "$done_file" &
    cmin_pid=$!
    active_groups+=("$cmin_pid")
    groups=("${active_groups[@]}")
    cmin_watchdog "$cmin_pid" "$key" "$cmin_target_seconds" "$done_file" &
    wd_pid=$!
    watchdogs+=("$wd_pid")
    cmin_wd_pairs+=("$cmin_pid:$wd_pid:$done_file")
  done
  wait_for_pool_slot 1
  active_groups=()
  reap_finished_cmin_watchdogs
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
  ' -- "$logs/corpus" "$corpus_max_mb"
fi

# N-16 (#4494): Emit a concise per-target corpus delta summary to both
# `$logs/$day.log` and the caller's original stdout (fd 3, i.e. `fuzz-run.log`)
# so T3 logs are self-contained without consulting external corpus logs.
emit_corpus_delta_line() {
  printf '%s\n' "$1"
  if { : >&3; } 2>/dev/null; then
    printf '%s\n' "$1" >&3
  fi
}
emit_corpus_delta_line "== corpus delta summary (units, bytes)"
for ((i = 0; i < count; i++)); do
  key=${keys[$i]}
  if ! read_status_receipt "$night/status/$key"; then
    emit_corpus_delta_line "corpus_delta target=$key status=missing-receipt"
    continue
  fi
  before=$parsed_before
  status=$parsed_status
  before_bytes=$parsed_before_bytes
  after=$(files "$logs/corpus/$key")
  after_bytes=$(corpus_bytes "$logs/corpus/$key")
  delta_units=$((after - before))
  delta_bytes=$((after_bytes - before_bytes))
  if ((delta_units >= 0)); then delta_units="+$delta_units"; fi
  if ((delta_bytes >= 0)); then delta_bytes="+$delta_bytes"; fi
  emit_corpus_delta_line "corpus_delta target=$key units=${before}->${after} (${delta_units}) bytes=${before_bytes}->${after_bytes} (${delta_bytes}) status=$status"
done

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

# X-39 & X-40: Emit self-contained failure diagnostics to both `$logs/$day.log`
# and caller stdout (fd 3, i.e. `fuzz-run.log`) plus a structured per-run JSON
# receipt consumable by `xtask triage-from-junit`.
receipt_tsv=$(mktemp "$night/receipt-rows.XXXXXX")
emit_fuzz_failure_summary() {
  local idx=$1 fclass=$2 fexit=$3 fart=$4
  local fkey=${keys[$idx]} fname=${names[$idx]} fcrate=${crates[$idx]}
  local fdir flog freplay tail_line
  fdir=$(dirname "$fcrate")
  flog="$night/logs/$fkey.log"
  if [[ -n $fart ]]; then
    freplay="(cd $fdir && cargo +$toolchain fuzz run --fuzz-dir fuzz $fname $fart)"
  else
    freplay="(cd $fdir && cargo +$toolchain fuzz run --fuzz-dir fuzz $fname)"
  fi
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
    "$fkey" "$fdir" "$fname" "$fclass" "$fexit" "$fart" "$freplay" "$flog" >>"$receipt_tsv"
  emit_corpus_delta_line "== fuzz failure summary target=$fkey class=$fclass exit=${fexit:-unknown}"
  emit_corpus_delta_line "fuzz_failure target=$fkey class=$fclass artifact=${fart:-none} log=$flog"
  emit_corpus_delta_line "fuzz_replay target=$fkey cmd=$freplay"
  emit_corpus_delta_line "--- log tail (last 60 lines): $flog ---"
  if [[ -f $flog && -r $flog ]]; then
    while IFS= read -r tail_line; do
      emit_corpus_delta_line "$tail_line"
    done < <(tail -n 60 "$flog")
  else
    emit_corpus_delta_line "(target log not found)"
  fi
  emit_corpus_delta_line "--- end log tail: $fkey ---"
}
for entry in ${kept[@]+"${kept[@]}"}; do
  i=${entry%%:*} input=${entry#*:}
  key=${keys[$i]}
  crash_exit=1
  if read_status_receipt "$night/status/$key"; then
    crash_exit=$parsed_status
  fi
  emit_fuzz_failure_summary "$i" "crash" "$crash_exit" "$input"
done
for rec in ${failure_records[@]+"${failure_records[@]}"}; do
  IFS='|' read -r i fclass fexit <<<"$rec"
  emit_fuzz_failure_summary "$i" "$fclass" "$fexit" ""
done

receipt_status="pass"
if ((${#kept[@]} > 0 || ${#failed[@]} > 0)); then
  receipt_status="fail"
fi
render_fuzz_receipt_json() {
  perl -e '
    use strict;
    use warnings;
    my ($commit, $mode, $stage, $status, $expected, $valid, $tsv_path) = @ARGV;
    sub jstr {
      my ($s) = @_;
      $s =~ s/\\/\\\\/g;
      $s =~ s/"/\\"/g;
      $s =~ s/\t/\\t/g;
      $s =~ s/\r/\\r/g;
      $s =~ s/\n/\\n/g;
      $s =~ s/([\x00-\x1f])/sprintf("\\u%04x", ord($1))/ge;
      return "\"$s\"";
    }
    my @rows;
    if (open my $fh, "<", $tsv_path) {
      while (my $line = <$fh>) {
        chomp $line;
        next if $line eq "";
        my ($key, $dir, $name, $fclass, $fexit, $art, $replay, $log) = split /\t/, $line, 8;
        my $exit_json = (defined($fexit) && $fexit =~ /^[0-9]+$/) ? $fexit : "null";
        my $art_json = (defined($art) && $art ne "") ? jstr($art) : "null";
        push @rows, join("",
          "    {\n",
          "      \"target_key\": ", jstr($key), ",\n",
          "      \"crate_dir\": ", jstr($dir), ",\n",
          "      \"target_name\": ", jstr($name), ",\n",
          "      \"failure_class\": ", jstr($fclass), ",\n",
          "      \"exit_status\": ", $exit_json, ",\n",
          "      \"artifact_path\": ", $art_json, ",\n",
          "      \"replay_command\": ", jstr($replay), ",\n",
          "      \"log_path\": ", jstr($log), "\n",
          "    }"
        );
      }
      close $fh;
    }
    print "{\n";
    print "  \"schema_version\": 1,\n";
    print "  \"commit\": ", jstr($commit), ",\n";
    print "  \"mode\": ", jstr($mode), ",\n";
    print "  \"stage\": ", jstr($stage), ",\n";
    print "  \"status\": ", jstr($status), ",\n";
    print "  \"targets_expected\": ", int($expected), ",\n";
    print "  \"targets_with_receipt\": ", int($valid), ",\n";
    if (@rows) {
      print "  \"failures\": [\n", join(",\n", @rows), "\n  ]\n";
    } else {
      print "  \"failures\": []\n";
    }
    print "}\n";
  ' -- "$commit" "$fuzz_mode" "$fuzz_stage" "$receipt_status" "$expected_receipts" "$valid_receipts" "$receipt_tsv"
}
render_fuzz_receipt_json | atomic_write_file "$night/fuzz-receipt.json"
if [[ -n ${GOODFETCH_FUZZ_RECEIPT_PATH:-} ]]; then
  render_fuzz_receipt_json | atomic_write_file "$GOODFETCH_FUZZ_RECEIPT_PATH"
fi
rm -f "$receipt_tsv"

# From here on the job holds the user's environment: it files and pushes. A
# stop asked now waits for the filing, so no private issue is left without
# its ticket and the line says what was filed; each network call is bounded,
# so that wait is too. Under T3 (`GOODFETCH_FUZZ_IN_T3=1`), remote corpus push
# and GitHub issue creation/commenting are skipped unless explicitly opted in
# with `GOODFETCH_FUZZ_PUBLISH=1`.
publish_enabled=true
if $in_t3 && [[ ${GOODFETCH_FUZZ_PUBLISH:-0} != 1 ]]; then
  publish_enabled=false
fi
stop_asked=""
trap 'stop_asked=yes' TERM HUP INT
bounded=()
if command -v timeout >/dev/null; then bounded=(timeout 300); fi
clone=${GOODFETCH_FUZZ_REPOSITORY:-$HOME/goodfetch-fuzzing}
have_clone=""
if [[ -e $clone/.git ]]; then have_clone=yes; fi

# The clone's `corpus/`, `crashes/`, and `slow-units/` become the volume's, in
# one commit. Called as a condition, where `set -e` stops nothing: each step
# says so.
push_corpora() {
  local folder
  ${bounded[@]+"${bounded[@]}"} git -C "$clone" pull --quiet --ff-only || return 1
  for folder in corpus crashes slow-units; do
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
elif ! $publish_enabled; then
  corpora="local (t3 no-publish)"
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
  if ! $publish_enabled; then
    crashes+=("$name: not filed (t3 no-publish)")
    continue
  fi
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
