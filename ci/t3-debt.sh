#!/usr/bin/env bash
# Persistent `T3` merge-debt tracker helper (`ci/merge-pr.sh`, `ci/t3-run.sh`;
# ADR 0135, spec #4188 / #4213, D1).
#
# Stores state beside `goodfetch-gate-runs/` (`<records>/t3-state.json`).
# Uses prebuilt `xtask gate t3` when available and falls back to portable
# shell/perl/git so minimal test environments (`PATH=/usr/bin:/bin`) stay
# self-contained. Keeps to bash 3.2, which stock macOS runs.
#
# Usage:
#   ci/t3-debt.sh status [--xtask <path>] [--ref origin/main] [--records <dir>] [--threshold 10]
#   ci/t3-debt.sh record-merge [--xtask <path>] [--records <dir>] [--threshold 10]
#   ci/t3-debt.sh record-green <commit> [--xtask <path>] [--mode quiet-window|disjoint-cores] [--fuzz-mode off|replay|quick|deep] [--records <dir>] [--threshold 10]
#   ci/t3-debt.sh record-fuzz-green <commit> --fuzz-mode quick|deep [--xtask <path>] [--records <dir>] [--threshold 10]
#   ci/t3-debt.sh last-green [--xtask <path>] [--records <dir>]
set -euo pipefail

cmd=${1:-status}
shift || true

here=$(cd "$(dirname "$0")" && pwd)
records=""
git_ref=""
threshold=10
mode="quiet-window"
fuzz_mode=""
fuzz_mode_set=false
commit=""
explicit_xtask=""

if [[ $cmd == record-green || $cmd == record-fuzz-green ]]; then
  commit=${1:?$cmd requires <commit>}
  shift
fi

while [[ $# -gt 0 ]]; do
  case "$1" in
    --xtask) explicit_xtask=${2:?--xtask requires a path}; shift 2 ;;
    --records) records=${2:?--records requires a path}; shift 2 ;;
    --ref) git_ref=${2:?--ref requires a git ref}; shift 2 ;;
    --threshold) threshold=${2:?--threshold requires a number}; shift 2 ;;
    --mode) mode=${2:?--mode requires a mode}; shift 2 ;;
    --fuzz-mode) fuzz_mode=${2:?--fuzz-mode requires a mode}; fuzz_mode_set=true; shift 2 ;;
    --fuzz-mode=*) fuzz_mode=${1#--fuzz-mode=}; fuzz_mode_set=true; shift ;;
    *) echo "error: unknown option for ci/t3-debt.sh: $1" >&2; exit 2 ;;
  esac
done

if $fuzz_mode_set; then
  case "$fuzz_mode" in
    off | replay | quick | deep) ;;
    *)
      echo "error: --fuzz-mode must be \`off\`, \`replay\`, \`quick\`, or \`deep\`, not \`$fuzz_mode\`" >&2
      exit 2
      ;;
  esac
fi

if [[ -z $records ]]; then
  if [[ -n ${GOODFETCH_T3_STATE:-} ]]; then
    records=$(dirname "$GOODFETCH_T3_STATE")
  else
    records=$("$here/gate-records.sh")
  fi
fi

xtask_bin=${explicit_xtask:-${GOODFETCH_XTASK_BIN:-${CARGO_TARGET_DIR:-target}/debug/xtask}}
if [[ -x $xtask_bin && -z ${GOODFETCH_T3_SHELL_ONLY:-} ]]; then
  case "$cmd" in
    status)
      args=(gate t3 debt --records "$records" --threshold "$threshold")
      [[ -z $git_ref ]] || args+=(--ref "$git_ref")
      exec "$xtask_bin" "${args[@]}"
      ;;
    record-merge)
      exec "$xtask_bin" gate t3 record-merge --records "$records" --threshold "$threshold"
      ;;
    record-green)
      args=(gate t3 record-green --records "$records" --commit "$commit" --mode "$mode" --threshold "$threshold")
      [[ -z $fuzz_mode ]] || args+=(--fuzz-mode "$fuzz_mode")
      exec "$xtask_bin" "${args[@]}"
      ;;
    record-fuzz-green)
      args=(gate t3 record-fuzz-green --records "$records" --commit "$commit" --threshold "$threshold")
      [[ -z $fuzz_mode ]] || args+=(--fuzz-mode "$fuzz_mode")
      exec "$xtask_bin" "${args[@]}"
      ;;
    last-green)
      exec "$xtask_bin" gate t3 last-green --records "$records"
      ;;
    *)
      echo "error: unknown ci/t3-debt.sh command: $cmd" >&2
      exit 2
      ;;
  esac
fi

state_file="$records/t3-state.json"
state_lock="$state_file.lock"

acquire_state_lock() {
  mkdir -p "$records"
  exec 7>>"$state_lock"
  perl -MFcntl=:flock -e 'open(my $fh, ">>&=", 7) or die "error: opening t3-state.json.lock: $!\n"; flock($fh, LOCK_EX) or die "error: acquiring t3-state.json.lock: $!\n";'
}

release_state_lock() {
  exec 7>&- 2>/dev/null || true
}

# Distinguishes missing vs unreadable/corrupt `t3-state.json` (N-04a):
# missing returns 0; an existing unreadable or malformed JSON file fails loudly.
validate_state_file() {
  local file=$1
  if [[ ! -e $file ]]; then
    return 0
  fi
  if [[ ! -f $file || ! -r $file ]]; then
    echo "error: T3 state file is unreadable: $file" >&2
    return 1
  fi
  if ! perl -MJSON::PP -0777 -e '
    my $path = shift @ARGV;
    open(my $fh, "<", $path) or die "reading $path: $!\n";
    local $/;
    my $raw = <$fh>;
    my $data = JSON::PP::decode_json($raw);
    die "expected JSON object in $path\n" unless ref($data) eq "HASH";
  ' "$file"; then
    echo "error: corrupt T3 state JSON: $file" >&2
    return 1
  fi
}

read_field() {
  local key=$1 file=$2
  [[ -e $file ]] || return 0
  perl -MJSON::PP -0777 -e '
    my ($key, $path) = @ARGV;
    open(my $fh, "<", $path) or die "reading $path: $!\n";
    local $/;
    my $raw = <$fh>;
    my $data = JSON::PP::decode_json($raw);
    die "expected JSON object in $path\n" unless ref($data) eq "HASH";
    my $val = $data->{$key};
    if (defined $val && !ref($val)) {
      print $val;
    }
  ' "$key" "$file"
}

write_state() {
  local last_commit=$1 last_at=$2 merges=$3 last_mode=$4
  local fuzz_commit=$5 fuzz_at=$6 fuzz_tier=$7 fuzz_merges=$8 tmp
  if [[ -n $last_commit && ! $last_commit =~ ^[0-9a-fA-F]{7,40}$ ]]; then
    echo "error: invalid commit SHA for T3 state: $last_commit" >&2
    exit 2
  fi
  if [[ -n $fuzz_commit && ! $fuzz_commit =~ ^[0-9a-fA-F]{7,40}$ ]]; then
    echo "error: invalid fuzz commit SHA for T3 state: $fuzz_commit" >&2
    exit 2
  fi
  if [[ -n $last_mode ]]; then
    case "$last_mode" in
      quiet-window | disjoint-cores) ;;
      *)
        echo "error: invalid mode for T3 state: $last_mode" >&2
        exit 2
        ;;
    esac
  fi
  if [[ -n $fuzz_tier ]]; then
    case "$fuzz_tier" in
      quick | deep) ;;
      *)
        echo "error: invalid fuzz tier for T3 state: $fuzz_tier" >&2
        exit 2
        ;;
    esac
  fi
  mkdir -p "$records"
  tmp="$state_file.tmp.$$"
  local commit_json="null" at_json="null" mode_json="null"
  local fuzz_commit_json="null" fuzz_at_json="null" fuzz_tier_json="null"
  [[ -z $last_commit ]] || commit_json="\"$last_commit\""
  [[ -z $last_at ]] || at_json="\"$last_at\""
  [[ -z $last_mode ]] || mode_json="\"$last_mode\""
  [[ -z $fuzz_commit ]] || fuzz_commit_json="\"$fuzz_commit\""
  [[ -z $fuzz_at ]] || fuzz_at_json="\"$fuzz_at\""
  [[ -z $fuzz_tier ]] || fuzz_tier_json="\"$fuzz_tier\""
  printf '{\n  "last_green_commit": %s,\n  "last_green_at": %s,\n  "merges_since_last_green": %s,\n  "last_mode": %s,\n  "last_green_fuzz_commit": %s,\n  "last_green_fuzz_at": %s,\n  "last_green_fuzz_tier": %s,\n  "merges_since_last_green_fuzz": %s\n}\n' \
    "$commit_json" "$at_json" "$merges" "$mode_json" \
    "$fuzz_commit_json" "$fuzz_at_json" "$fuzz_tier_json" "$fuzz_merges" >"$tmp"
  mv "$tmp" "$state_file"
}

print_debt() {
  local count=$1 fuzz_count=$2 fuzz_tier=${3:-none}
  [[ -n $fuzz_tier ]] || fuzz_tier="none"
  if ((count >= threshold)); then
    echo "$count/$threshold merges since last green T3 (fuzz: $fuzz_count merges since last green fuzz, tier=$fuzz_tier) — ALERT: T3 safety net due (run \`just t3-run\`)"
  else
    echo "$count/$threshold merges since last green T3 (fuzz: $fuzz_count merges since last green fuzz, tier=$fuzz_tier)"
  fi
}

# Enforces clean worktree (ignoring `rnd/`, matching `resolve_clean_head_and_tree`)
# and confirms worktree `HEAD` matches the commit being recorded (`X-05`).
require_clean_worktree_at_commit() {
  local action=$1 expected_commit=$2
  local dirty_status live_head resolved_commit
  if ! dirty_status=$(git status --porcelain -- . ':(exclude)rnd'); then
    echo "error: refusing $action for commit $expected_commit: unable to inspect git worktree status" >&2
    exit 1
  fi
  if [[ -n $dirty_status ]]; then
    echo "error: refusing $action for commit $expected_commit: worktree has uncommitted changes outside rnd/" >&2
    exit 1
  fi
  if ! live_head=$(git rev-parse --verify HEAD 2>/dev/null); then
    echo "error: refusing $action for commit $expected_commit: unable to resolve worktree HEAD" >&2
    exit 1
  fi
  if ! resolved_commit=$(git rev-parse --verify "${expected_commit}^{commit}" 2>/dev/null); then
    echo "error: refusing $action for commit $expected_commit: commit does not resolve in this repository (worktree HEAD is $live_head)" >&2
    exit 1
  fi
  if [[ $resolved_commit != "$live_head" ]]; then
    echo "error: refusing $action for commit $expected_commit: worktree HEAD is $live_head" >&2
    exit 1
  fi
}

case "$cmd" in
  status)
    validate_state_file "$state_file"
    last_commit=$(read_field last_green_commit "$state_file")
    merges=$(read_field merges_since_last_green "$state_file")
    [[ $merges =~ ^[0-9]+$ ]] || merges=0
    if [[ -n $last_commit && -n $git_ref ]] && git merge-base --is-ancestor "$last_commit" "$git_ref" 2>/dev/null; then
      merges=$(git rev-list --count --first-parent "$last_commit..$git_ref" 2>/dev/null || echo "$merges")
    fi
    fuzz_commit=$(read_field last_green_fuzz_commit "$state_file")
    fuzz_tier=$(read_field last_green_fuzz_tier "$state_file")
    fuzz_merges=$(read_field merges_since_last_green_fuzz "$state_file")
    [[ $fuzz_merges =~ ^[0-9]+$ ]] || fuzz_merges=0
    if [[ -n $fuzz_commit && -n $git_ref ]] && git merge-base --is-ancestor "$fuzz_commit" "$git_ref" 2>/dev/null; then
      fuzz_merges=$(git rev-list --count --first-parent "$fuzz_commit..$git_ref" 2>/dev/null || echo "$fuzz_merges")
    fi
    print_debt "$merges" "$fuzz_merges" "$fuzz_tier"
    if [[ -z $last_commit ]]; then
      echo "note: last_green_commit is null in $state_file — automated bisect reports BisectUnavailable until a canonical green \`quiet-window\` \`just t3-run\` anchors it (or pass \`--good <sha>\` to \`just t3-triage\`)"
    fi
    ;;
  record-merge)
    acquire_state_lock
    trap release_state_lock EXIT
    validate_state_file "$state_file"
    last_commit=$(read_field last_green_commit "$state_file")
    last_at=$(read_field last_green_at "$state_file")
    last_mode=$(read_field last_mode "$state_file")
    merges=$(read_field merges_since_last_green "$state_file")
    [[ $merges =~ ^[0-9]+$ ]] || merges=0
    merges=$((merges + 1))
    fuzz_commit=$(read_field last_green_fuzz_commit "$state_file")
    fuzz_at=$(read_field last_green_fuzz_at "$state_file")
    fuzz_tier=$(read_field last_green_fuzz_tier "$state_file")
    fuzz_merges=$(read_field merges_since_last_green_fuzz "$state_file")
    [[ $fuzz_merges =~ ^[0-9]+$ ]] || fuzz_merges=0
    fuzz_merges=$((fuzz_merges + 1))
    write_state "$last_commit" "$last_at" "$merges" "$last_mode" "$fuzz_commit" "$fuzz_at" "$fuzz_tier" "$fuzz_merges"
    release_state_lock
    print_debt "$merges" "$fuzz_merges" "$fuzz_tier"
    ;;
  record-green)
    require_clean_worktree_at_commit "record-green" "$commit"
    acquire_state_lock
    trap release_state_lock EXIT
    validate_state_file "$state_file"
    now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    last_commit=$(read_field last_green_commit "$state_file")
    last_at=$(read_field last_green_at "$state_file")
    last_mode=$(read_field last_mode "$state_file")
    merges=$(read_field merges_since_last_green "$state_file")
    [[ $merges =~ ^[0-9]+$ ]] || merges=0
    if [[ $mode == quiet-window ]]; then
      last_commit="$commit"
      last_at="$now"
      merges=0
      last_mode="$mode"
    fi
    fuzz_commit=$(read_field last_green_fuzz_commit "$state_file")
    fuzz_at=$(read_field last_green_fuzz_at "$state_file")
    fuzz_tier=$(read_field last_green_fuzz_tier "$state_file")
    fuzz_merges=$(read_field merges_since_last_green_fuzz "$state_file")
    [[ $fuzz_merges =~ ^[0-9]+$ ]] || fuzz_merges=0
    if [[ $fuzz_mode == quick || $fuzz_mode == deep ]]; then
      fuzz_commit="$commit"
      fuzz_at="$now"
      fuzz_tier="$fuzz_mode"
      fuzz_merges=0
    fi
    write_state "$last_commit" "$last_at" "$merges" "$last_mode" "$fuzz_commit" "$fuzz_at" "$fuzz_tier" "$fuzz_merges"
    release_state_lock
    print_debt "$merges" "$fuzz_merges" "$fuzz_tier"
    ;;
  record-fuzz-green)
    if [[ $fuzz_mode != quick && $fuzz_mode != deep ]]; then
      echo "error: record-fuzz-green requires --fuzz-mode \`quick\` or \`deep\`" >&2
      exit 2
    fi
    require_clean_worktree_at_commit "record-fuzz-green" "$commit"
    acquire_state_lock
    trap release_state_lock EXIT
    validate_state_file "$state_file"
    now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    last_commit=$(read_field last_green_commit "$state_file")
    last_at=$(read_field last_green_at "$state_file")
    last_mode=$(read_field last_mode "$state_file")
    merges=$(read_field merges_since_last_green "$state_file")
    [[ $merges =~ ^[0-9]+$ ]] || merges=0
    fuzz_commit="$commit"
    fuzz_at="$now"
    fuzz_tier="$fuzz_mode"
    fuzz_merges=0
    write_state "$last_commit" "$last_at" "$merges" "$last_mode" "$fuzz_commit" "$fuzz_at" "$fuzz_tier" "$fuzz_merges"
    release_state_lock
    print_debt "$merges" "$fuzz_merges" "$fuzz_tier"
    ;;
  last-green)
    validate_state_file "$state_file"
    read_field last_green_commit "$state_file"
    ;;
  *)
    echo "error: unknown ci/t3-debt.sh command: $cmd" >&2
    exit 2
    ;;
esac
