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
#   ci/t3-debt.sh record-green <commit> [--xtask <path>] [--mode quiet-window|disjoint-cores] [--records <dir>] [--threshold 10]
#   ci/t3-debt.sh last-green [--xtask <path>] [--records <dir>]
set -euo pipefail

cmd=${1:-status}
shift || true

here=$(cd "$(dirname "$0")" && pwd)
records=""
git_ref=""
threshold=10
mode="quiet-window"
commit=""
explicit_xtask=""

if [[ $cmd == record-green ]]; then
  commit=${1:?record-green requires <commit>}
  shift
fi

while [[ $# -gt 0 ]]; do
  case "$1" in
    --xtask) explicit_xtask=${2:?--xtask requires a path}; shift 2 ;;
    --records) records=${2:?--records requires a path}; shift 2 ;;
    --ref) git_ref=${2:?--ref requires a git ref}; shift 2 ;;
    --threshold) threshold=${2:?--threshold requires a number}; shift 2 ;;
    --mode) mode=${2:?--mode requires a mode}; shift 2 ;;
    *) echo "error: unknown option for ci/t3-debt.sh: $1" >&2; exit 2 ;;
  esac
done

if [[ -z $records ]]; then
  if [[ -n ${GOODFETCH_T3_STATE:-} ]]; then
    records=$(dirname "$GOODFETCH_T3_STATE")
  else
    records=$("$here/gate-records.sh")
  fi
fi

xtask_bin=${explicit_xtask:-${CARGO_TARGET_DIR:-target}/debug/xtask}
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
      exec "$xtask_bin" gate t3 record-green --records "$records" --commit "$commit" --mode "$mode" --threshold "$threshold"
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

read_field() {
  local key=$1 file=$2
  [[ -f $file ]] || return 0
  perl -ne "if (/\"$key\"\\s*:\\s*\"([^\"]*)\"/) { print \$1; exit } elsif (/\"$key\"\\s*:\\s*([0-9]+)/) { print \$1; exit }" "$file" 2>/dev/null || true
}

write_state() {
  local last_commit=$1 last_at=$2 merges=$3 last_mode=$4 tmp
  if [[ -n $last_commit && ! $last_commit =~ ^[0-9a-fA-F]{7,40}$ ]]; then
    echo "error: invalid commit SHA for T3 state: $last_commit" >&2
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
  mkdir -p "$records"
  tmp="$state_file.tmp.$$"
  local commit_json="null" at_json="null" mode_json="null"
  [[ -z $last_commit ]] || commit_json="\"$last_commit\""
  [[ -z $last_at ]] || at_json="\"$last_at\""
  [[ -z $last_mode ]] || mode_json="\"$last_mode\""
  printf '{\n  "last_green_commit": %s,\n  "last_green_at": %s,\n  "merges_since_last_green": %s,\n  "last_mode": %s\n}\n' \
    "$commit_json" "$at_json" "$merges" "$mode_json" >"$tmp"
  mv "$tmp" "$state_file"
}

print_debt() {
  local count=$1
  if ((count >= threshold)); then
    echo "$count/$threshold merges since last green T3 — ALERT: T3 safety net due (run \`just t3-run\`)"
  else
    echo "$count/$threshold merges since last green T3"
  fi
}

case "$cmd" in
  status)
    last_commit=$(read_field last_green_commit "$state_file")
    merges=$(read_field merges_since_last_green "$state_file")
    [[ $merges =~ ^[0-9]+$ ]] || merges=0
    if [[ -n $last_commit && -n $git_ref ]] && git merge-base --is-ancestor "$last_commit" "$git_ref" 2>/dev/null; then
      merges=$(git rev-list --count --first-parent "$last_commit..$git_ref" 2>/dev/null || echo "$merges")
    fi
    print_debt "$merges"
    ;;
  record-merge)
    last_commit=$(read_field last_green_commit "$state_file")
    last_at=$(read_field last_green_at "$state_file")
    last_mode=$(read_field last_mode "$state_file")
    merges=$(read_field merges_since_last_green "$state_file")
    [[ $merges =~ ^[0-9]+$ ]] || merges=0
    merges=$((merges + 1))
    write_state "$last_commit" "$last_at" "$merges" "$last_mode"
    print_debt "$merges"
    ;;
  record-green)
    now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    write_state "$commit" "$now" 0 "$mode"
    print_debt 0
    ;;
  last-green)
    read_field last_green_commit "$state_file"
    ;;
  *)
    echo "error: unknown ci/t3-debt.sh command: $cmd" >&2
    exit 2
    ;;
esac
