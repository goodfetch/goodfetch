#!/usr/bin/env bash
# The security advisories of each ecosystem's locked dependencies (STYLE.md,
# Dependencies: no open security advisory), in two modes (ADR 0064):
#
# - the gate's, by default (`just audit`): against the advisory snapshot
#   ci/advisories.toml pins, which `xtask advisories fetch` keeps in
#   target/advisories/ (downloading only what is missing or differs from its
#   pin, through GitHub's API with GITHUB_TOKEN or `gh auth token`), every
#   tool offline. Its verdict moves only with a commit: a fail is an
#   advisory in the snapshot against what the commit locks.
# - `live` (`just audit-live`, the Live check on `main`, run by hand): against each
#   ecosystem's newest public advisories, each tool fetching its own.
#
# All free; no paid scanner is used (ADR 0076).
#
#   ci/audit.sh rust [<workspace Cargo.toml>]   cargo-deny's advisories and cargo-audit, over RustSec's pinned commit
#   ci/audit.sh npm [<pnpm-lock.yaml>]           OSV-Scanner, over OSV's pinned npm database
#   ci/audit.sh python [<uv.lock>]               OSV-Scanner, over OSV's pinned PyPI database
#   ci/audit.sh each <ecosystem>[=<lockfile>]...  the above over several lockfiles at once
#   ci/audit.sh all [--fail-stale]               verifies `ci/deny/lockfiles.toml` + snapshot age + audits every listed lockfile (`just audit`)
#   ci/audit.sh live rust [<workspace Cargo.toml>]      cargo-deny's advisories and cargo-audit, over RustSec's newest
#   ci/audit.sh live npm [<pnpm workspace folder>]      pnpm audit (the npm registry's advisories)
#   ci/audit.sh live python [<requirements file>]       pip-audit (the PyPI and OSV advisories)
#
# Without a target, each audits the repository's own lockfile; the proofs
# (`just proofs` and ci/proofs/live.sh) give each a fixture that must fail.
set -euo pipefail

repository=$(cd "$(dirname "$0")/.." && pwd)
script="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
advisories="$repository/target/advisories"
# Where cargo-deny 0.20 looks for RustSec's database under its db-path
# (deny.toml reads GOODFETCH_ADVISORY_DBS), named after its default URL.
rustsec_folder=advisory-db-3157b0e258782691

run_xtask() {
  local -a xtask_cmd
  if [[ -n ${GOODFETCH_XTASK_BIN:-} && -x ${GOODFETCH_XTASK_BIN} ]]; then
    xtask_cmd=("$GOODFETCH_XTASK_BIN")
  else
    xtask_cmd=(cargo run --locked --quiet --bin xtask --)
  fi
  (cd "$repository" && "${xtask_cmd[@]}" "$@")
}

# Keeps the pinned snapshot; a no-op, offline, while it is kept as pinned,
# and skipped in the scans `each` starts, which it fetched for.
fetch() {
  [[ ${GOODFETCH_ADVISORIES_FETCHED:-} == 1 ]] && return 0
  GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
    run_xtask advisories fetch
}

# OSV-Scanner over one lockfile, offline, with OSV's pinned database of
# `ecosystem`, laid out where OSV-Scanner 2.7 reads its offline databases
# (`<cache folder>/osv-scalibr/<ecosystem>/all.zip`). It exits non-zero on
# any advisory, and on a database it cannot find. It reads an
# `osv-scanner.toml` beside the lockfile, where an external competitor
# adapter (e.g. `goodfetch-bench/competitors/scrapy`) keeps its own
# advisory exceptions.
osv() {
  local ecosystem=$1 lockfile=$2
  local cache="$advisories/osv-scanner"
  osv_database "$ecosystem"
  OSV_SCANNER_LOCAL_DB_CACHE_DIRECTORY="$cache" \
    osv-scanner scan source --offline --lockfile "$lockfile"
}

# Lays out OSV's pinned database of `ecosystem` where OSV-Scanner reads it,
# unless it is there already, so the scans `each` starts at once never
# replace the link under one another.
osv_database() {
  local ecosystem=$1
  local link="$advisories/osv-scanner/osv-scalibr/$ecosystem/all.zip"
  [[ -L "$link" && $(readlink "$link") == "$advisories/osv/$ecosystem.zip" ]] && return 0
  mkdir -p "$(dirname "$link")"
  ln -sfn "$advisories/osv/$ecosystem.zip" "$link"
}

# `each`: every listed lockfile's pinned audit at once, each through
# ci/tool.sh as a recipe line would run it, after one fetch of the snapshot.
# Every scan runs to its end; their reports print in the listed order, and
# the run fails when one did, naming each that did.
#
# To eliminate 300s cargo-deny advisory-db lock contention (`H12e`, Spec H-C),
# all `rust` items run sequentially inside one background subshell while
# `npm`/`python` scans run concurrently. OSV lockfiles without a sibling
# `osv-scanner.toml` are batched into one `osv-scanner scan source --offline
# -L ...` invocation; any lockfile with a sibling `osv-scanner.toml` (e.g.
# `goodfetch-bench/competitors/scrapy`) runs in its own invocation so its
# exceptions stay scoped to that lockfile.
each() {
  local item ecosystem target lockfile i idx status failures=()
  local r_pos r_idx r_target r_status b_status batch_printed=0
  local rust_subshell_status=0 osv_batch_subshell_status=0
  local items=() item_kinds=() rust_indices=() rust_targets=()
  local osv_batch_lockfiles=() osv_batch_args=()
  local pids=() pid_kinds=() pid_indices=()
  [[ $# -gt 0 ]] || { echo "error: each needs at least one ecosystem" >&2; return 2; }
  fetch
  osv_database npm
  osv_database PyPI
  # Global, not local: the EXIT trap runs after the function returns.
  each_scratch=$(mktemp -d)
  trap 'rm -rf "$each_scratch"' EXIT
  for item in "$@"; do
    idx=${#items[@]}
    ecosystem=${item%%=*}
    target=
    [[ $item == *=* ]] && target=${item#*=}
    items+=("$ecosystem${target:+ $target}")
    case "$ecosystem" in
      rust)
        item_kinds+=("rust")
        rust_indices+=("$idx")
        rust_targets+=("$target")
        ;;
      npm | python)
        if [[ -n $target ]]; then
          lockfile=$target
        elif [[ $ecosystem == npm ]]; then
          lockfile="$repository/pnpm-lock.yaml"
        else
          lockfile="$repository/uv.lock"
        fi
        if [[ -f "$(dirname "$lockfile")/osv-scanner.toml" ]]; then
          item_kinds+=("single")
          GOODFETCH_ADVISORIES_FETCHED=1 "$repository/ci/tool.sh" osv-scanner "$script" "$ecosystem" "$lockfile" \
            >"$each_scratch/$idx.log" 2>&1 &
          pids+=("$!")
          pid_kinds+=("single")
          pid_indices+=("$idx")
        else
          item_kinds+=("osv-batch")
          osv_batch_lockfiles+=("$lockfile")
        fi
        ;;
      *)
        item_kinds+=("single")
        GOODFETCH_ADVISORIES_FETCHED=1 "$repository/ci/tool.sh" osv-scanner "$script" "$ecosystem" ${target:+"$target"} \
          >"$each_scratch/$idx.log" 2>&1 &
        pids+=("$!")
        pid_kinds+=("single")
        pid_indices+=("$idx")
        ;;
    esac
  done

  if [[ ${#rust_indices[@]} -gt 0 ]]; then
    (
      for r_pos in "${!rust_indices[@]}"; do
        r_idx=${rust_indices[r_pos]}
        r_target=${rust_targets[r_pos]}
        r_status=0
        GOODFETCH_ADVISORIES_FETCHED=1 "$repository/ci/tool.sh" cargo-audit "$script" rust ${r_target:+"$r_target"} \
          >"$each_scratch/$r_idx.log" 2>&1 || r_status=$?
        printf '%s\n' "$r_status" >"$each_scratch/$r_idx.status"
      done
    ) &
    pids+=("$!")
    pid_kinds+=("rust-serial")
    pid_indices+=("")
  fi

  if [[ ${#osv_batch_lockfiles[@]} -gt 0 ]]; then
    for lockfile in "${osv_batch_lockfiles[@]}"; do
      osv_batch_args+=(-L "$lockfile")
    done
    (
      b_status=0
      OSV_SCANNER_LOCAL_DB_CACHE_DIRECTORY="$advisories/osv-scanner" \
        "$repository/ci/tool.sh" osv-scanner osv-scanner scan source --offline "${osv_batch_args[@]}" \
        >"$each_scratch/osv-batch.log" 2>&1 || b_status=$?
      printf '%s\n' "$b_status" >"$each_scratch/osv-batch.status"
    ) &
    pids+=("$!")
    pid_kinds+=("osv-batch")
    pid_indices+=("")
  fi

  for i in "${!pids[@]}"; do
    status=0
    wait "${pids[i]}" || status=$?
    case "${pid_kinds[i]}" in
      single)
        printf '%s\n' "$status" >"$each_scratch/${pid_indices[i]}.status"
        ;;
      rust-serial)
        rust_subshell_status=$status
        ;;
      osv-batch)
        osv_batch_subshell_status=$status
        ;;
    esac
  done

  for i in "${!items[@]}"; do
    case "${item_kinds[i]}" in
      single | rust)
        echo "== audit ${items[i]}"
        [[ ! -f "$each_scratch/$i.log" ]] || cat "$each_scratch/$i.log"
        if [[ -f "$each_scratch/$i.status" ]]; then
          status=$(cat "$each_scratch/$i.status")
        elif [[ ${item_kinds[i]} == rust && $rust_subshell_status -ne 0 ]]; then
          status=$rust_subshell_status
        else
          status=1
        fi
        [[ $status -eq 0 ]] || failures+=("${items[i]} (exit $status)")
        ;;
      osv-batch)
        if [[ $batch_printed -eq 0 && ${#osv_batch_lockfiles[@]} -gt 0 ]]; then
          batch_printed=1
          echo "== audit osv-batch (${#osv_batch_lockfiles[@]} lockfiles)"
          [[ ! -f "$each_scratch/osv-batch.log" ]] || cat "$each_scratch/osv-batch.log"
          if [[ -f "$each_scratch/osv-batch.status" ]]; then
            status=$(cat "$each_scratch/osv-batch.status")
          elif [[ $osv_batch_subshell_status -ne 0 ]]; then
            status=$osv_batch_subshell_status
          else
            status=1
          fi
          [[ $status -eq 0 ]] || failures+=("osv-batch (exit $status)")
        fi
        ;;
    esac
  done
  if [[ ${#failures[@]} -gt 0 ]]; then
    printf 'error: the audit of %s failed\n' "${failures[@]}" >&2
    return 1
  fi
}

# Declaratively expands external competitor lockfiles from
# `goodfetch-bench/competitors/*/competitor.toml` into `ecosystem=path` items.
discover_competitor_targets() {
  local dir
  for dir in "$repository"/goodfetch-bench/competitors/*; do
    [[ -f "$dir/competitor.toml" ]] || continue
    if [[ -f "$dir/Cargo.toml" && -f "$dir/Cargo.lock" ]]; then printf 'rust=%s\n' "$dir/Cargo.toml"; fi
    if [[ -f "$dir/pnpm-lock.yaml" ]]; then printf 'npm=%s\n' "$dir/pnpm-lock.yaml"; fi
    if [[ -f "$dir/uv.lock" ]]; then printf 'python=%s\n' "$dir/uv.lock"; fi
  done
}

# Audits every lockfile declared in `ci/deny/lockfiles.toml` after verifying the
# inventory against all tracked non-fixture lockfiles, `.cargo/audit.toml` sync,
# and the pinned snapshot age (failing on >30d age when `--fail-stale` or
# `GOODFETCH_ADVISORIES_FAIL_STALE=1` is set).
all_lockfiles() {
  local -a check_args=(advisories check)
  local fail_stale=${GOODFETCH_ADVISORIES_FAIL_STALE:-0}
  local arg
  for arg in "$@"; do
    case "$arg" in
      --fail-stale) fail_stale=1 ;;
      *)
        echo "error: unknown argument to ci/audit.sh all: $arg" >&2
        return 2
        ;;
    esac
  done
  if [[ $fail_stale == 1 || ${GOODFETCH_AUDIT_MODE:-} == release || ${GOODFETCH_AUDIT_MODE:-} == t3 ]]; then
    check_args+=(--fail-stale)
  fi
  cd "$repository"
  run_xtask "${check_args[@]}"
  local -a targets=()
  local targets_out target_line
  targets_out=$(run_xtask advisories targets)
  while IFS= read -r target_line; do
    [[ -n "$target_line" ]] && targets+=("$target_line")
  done <<<"$targets_out"
  each ${targets[@]+"${targets[@]}"}
}

mode=pinned
case ${1:-} in
  each)
    shift
    each "$@"
    exit
    ;;
  all)
    shift
    all_lockfiles "$@"
    exit
    ;;
  all-with-competitors)
    shift
    if [[ -f "$repository/ci/deny/lockfiles.toml" ]]; then
      all_lockfiles
    else
      comp_targets=()
      comp_targets_out=$(discover_competitor_targets)
      while IFS= read -r comp_line; do
        [[ -n "$comp_line" ]] && comp_targets+=("$comp_line")
      done <<<"$comp_targets_out"
      each "$@" ${comp_targets[@]+"${comp_targets[@]}"}
    fi
    exit
    ;;
  live)
    mode=live
    shift
    ;;
esac
ecosystem=${1:?the ecosystem: rust, npm or python}
target=${2:-}

case "$mode-$ecosystem" in
  pinned-rust | live-rust)
    manifest=${target:-$repository/Cargo.toml}
    folder=$(cd "$(dirname "$manifest")" && pwd)
    lockfile="$folder/Cargo.lock"
    # A lockfile outside the workspace, such as Spider's competitor adapter
    # (`goodfetch-bench/competitors/spider`), keeps its own advisory
    # exceptions beside it when it has any: a deny.toml of its own and a
    # .cargo/audit.toml, which cargo-audit reads from its working folder, so
    # they never reach the workspace's.
    config="$repository/deny.toml"
    audit_folder=$repository
    [[ -f "$folder/deny.toml" ]] && config="$folder/deny.toml"
    [[ -f "$folder/.cargo/audit.toml" ]] && audit_folder=$folder
    failed=0
    if [[ $mode == pinned ]]; then
      fetch
      # cargo-deny's --offline also keeps cargo metadata offline, and
      # cargo-audit's --stale accepts the pinned commit's age: the daily
      # live audit reads the newest.
      GOODFETCH_ADVISORY_DBS="$advisories/rustsec" cargo deny --offline --manifest-path "$manifest" \
        --config "$config" check advisories || failed=1
      # Unmaintained, unsound and yanked crates fail here as in cargo-deny.
      (cd "$audit_folder" && cargo audit --db "$advisories/rustsec/$rustsec_folder" --no-fetch --stale \
        --file "$lockfile" --deny warnings) || failed=1
    else
      GOODFETCH_ADVISORY_DBS="${CARGO_HOME:-$HOME/.cargo}/advisory-dbs" cargo deny --manifest-path "$manifest" \
        --config "$config" check advisories || failed=1
      (cd "$audit_folder" && cargo audit --file "$lockfile" --deny warnings) || failed=1
    fi
    exit "$failed"
    ;;
  pinned-npm)
    fetch
    osv npm "${target:-$repository/pnpm-lock.yaml}"
    ;;
  pinned-python)
    fetch
    osv PyPI "${target:-$repository/uv.lock}"
    ;;
  live-npm)
    pnpm audit --dir "${target:-$repository}" --audit-level low
    ;;
  live-python)
    requirements=$target
    if [[ -z "$requirements" ]]; then
      mkdir -p "$repository/target"
      requirements="$repository/target/requirements-audit.txt"
      (cd "$repository" && uv export --frozen --all-packages --no-emit-workspace \
        --format requirements-txt --quiet --output-file "$requirements")
    fi
    (cd "$repository" && uv run --frozen pip-audit --require-hashes --disable-pip \
      --progress-spinner off --requirement "$requirements")
    ;;
  *)
    echo "error: the ecosystem is rust, npm or python, not $ecosystem" >&2
    exit 2
    ;;
esac
