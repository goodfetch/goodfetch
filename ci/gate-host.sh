#!/usr/bin/env bash
# Shared host resource-budget, cgroup v2 isolation, free-disk guard, and
# `quiet share` mutual-exclusion helpers for `ci/pre-merge.sh` and
# `ci/merge-pr.sh` (spec #4186, #4201; ADR 0135).
# Sourced, never run. Keeps to bash 3.2, which stock macOS runs.

# Load git-tracked portable gate build environment defaults (spec #4334, #4338).
_gate_host_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
if [[ -f "$_gate_host_dir/gate-build-env.sh" ]]; then
  # shellcheck source=ci/gate-build-env.sh
  source "$_gate_host_dir/gate-build-env.sh"
fi
unset _gate_host_dir

# Portable default gate elastic fractions and floors (`S6`, spec #4312 / #4330; #4201).
GATE_DEFAULT_RESERVE_PCT=12
GATE_DEFAULT_FLOOR_PCT=38
GATE_DEFAULT_CEILING_PCT=88
GATE_DEFAULT_CO_TENANT_SLOT_PCT=12
GATE_DEFAULT_MIN_FREE_GB=65
GATE_QUIET_SHARE_LOCK_FILE="goodfetch-bench-host.lock"
GATE_SLOT_JOB_BUDGET_FILE="job-budget-gate"

# Expands a Linux cpuset list (e.g. "0-1,4,8-9") into sorted, unique,
# space-separated CPU IDs. Fails with non-zero on empty or malformed input.
gate_expand_cpuset() {
  awk '
    function trim(s) { gsub(/^[[:space:]]+|[[:space:]]+$/, "", s); return s }
    {
      raw = trim($0)
      if (raw == "") exit 1
      n = split(raw, parts, ",")
      count = 0
      for (i = 1; i <= n; i++) {
        tok = trim(parts[i])
        if (tok == "") exit 1
        if (tok ~ /^[0-9]+-[0-9]+$/) {
          split(tok, r, "-")
          s = r[1] + 0; e = r[2] + 0
          if (s > e) exit 1
          for (c = s; c <= e; c++) seen[c] = 1
        } else if (tok ~ /^[0-9]+$/) {
          seen[tok + 0] = 1
        } else {
          exit 1
        }
      }
      for (c in seen) keys[++count] = c + 0
      if (count == 0) exit 1
      for (i = 1; i <= count; i++) {
        for (j = i + 1; j <= count; j++) {
          if (keys[j] < keys[i]) {
            tmp = keys[i]; keys[i] = keys[j]; keys[j] = tmp
          }
        }
      }
      out = ""
      for (i = 1; i <= count; i++) out = (i == 1 ? keys[i] : out " " keys[i])
      print out
    }
  ' <<<"$1"
}

# Formats the first `$2` space-separated sorted CPU IDs from `$1` as a compact
# Linux cpuset list (e.g. "2-5,10-11").
gate_slice_cpuset() {
  local list=$1 take=$2
  awk -v take="$take" '
    {
      n = NF
      if (take < n) n = take
      if (n <= 0) { print "0"; exit 0 }
      start = $1 + 0; prev = $1 + 0; out = ""
      for (i = 2; i <= n; i++) {
        cur = $i + 0
        if (cur == prev + 1) {
          prev = cur
        } else {
          seg = (start == prev ? start : start "-" prev)
          out = (out == "" ? seg : out "," seg)
          start = cur; prev = cur
        }
      }
      seg = (start == prev ? start : start "-" prev)
      out = (out == "" ? seg : out "," seg)
      print out
    }
  ' <<<"$list"
}

# Detects host OS, effective CPU list/count, and effective memory (GiB),
# honoring Linux cgroup v2 `cpuset.cpus.effective`, fractional `cpu.max`, and
# ancestor `memory.max` / `memory.high` ceilings (parity with `xtask::gate::budget`).
gate_detect_host_capacity() {
  gate_host_os=$(uname -s)
  gate_effective_cpu_list=""
  case "$gate_host_os" in
    Linux)
      gate_total_cpus=$(nproc 2>/dev/null || echo 4)
      gate_total_mem_gb=$(awk '/^MemTotal:/ { gb = int($2 / 1048576); if (gb < 1) gb = 1; print gb }' /proc/meminfo 2>/dev/null || echo 8)
      ;;
    Darwin)
      gate_total_cpus=$(sysctl -n hw.ncpu 2>/dev/null || echo 4)
      gate_total_mem_gb=$(sysctl -n hw.memsize 2>/dev/null | awk '{ gb = int($1 / 1073741824); if (gb < 1) gb = 1; print gb }' || echo 8)
      ;;
    *)
      gate_total_cpus=$(nproc 2>/dev/null || echo 4)
      gate_total_mem_gb=8
      ;;
  esac
  [[ $gate_total_cpus =~ ^[0-9]+$ ]] && ((gate_total_cpus >= 1)) || gate_total_cpus=4
  [[ $gate_total_mem_gb =~ ^[0-9]+$ ]] && ((gate_total_mem_gb >= 1)) || gate_total_mem_gb=8

  if [[ $gate_host_os == Linux || (-n ${GATE_CGROUP_ROOT:-} && -n ${GATE_PROC_CGROUP:-}) ]]; then
    local cg_root=${GATE_CGROUP_ROOT:-/sys/fs/cgroup}
    [[ $cg_root == "/" ]] || cg_root=${cg_root%/}
    local proc_cg=${GATE_PROC_CGROUP:-/proc/self/cgroup}
    if [[ -r $proc_cg && -d $cg_root ]]; then
      local rel
      rel=$(awk '/^0::/ { print substr($0, 4); exit }' "$proc_cg" 2>/dev/null || true)
      if [[ -n $rel ]]; then
        local dir
        if [[ $rel == "/" ]]; then
          dir=$cg_root
        else
          dir="${cg_root}${rel%/}"
        fi
        local cpuset_expanded="" quota_min="" mem_bytes_min=""
        while :; do
          if [[ -z $cpuset_expanded && -r "$dir/cpuset.cpus.effective" ]]; then
            local raw_cpuset
            raw_cpuset=$(cat "$dir/cpuset.cpus.effective" 2>/dev/null || true)
            if cpuset_expanded=$(gate_expand_cpuset "$raw_cpuset" 2>/dev/null); then
              :
            else
              cpuset_expanded=""
            fi
          fi
          if [[ -r "$dir/cpu.max" ]]; then
            local q
            q=$(awk 'NF == 2 && $1 ~ /^[0-9]+$/ && $2 ~ /^[0-9]+$/ && ($2 + 0) > 0 { c = int(($1 + 0) / ($2 + 0)); if (c < 1) c = 1; print c; exit }' "$dir/cpu.max" 2>/dev/null || true)
            if [[ -n $q ]] && { [[ -z $quota_min ]] || ((q < quota_min)); }; then
              quota_min=$q
            fi
          fi
          local mf val
          for mf in memory.max memory.high; do
            if [[ -r "$dir/$mf" ]]; then
              val=$(awk 'NF == 1 && $1 ~ /^[0-9]+$/ { print $1; exit }' "$dir/$mf" 2>/dev/null || true)
              if [[ -n $val ]]; then
                if [[ -z $mem_bytes_min ]]; then
                  mem_bytes_min=$val
                else
                  mem_bytes_min=$(awk -v a="$mem_bytes_min" -v b="$val" 'BEGIN { print (b + 0 < a + 0) ? b : a }')
                fi
              fi
            fi
          done
          [[ $dir == "$cg_root" || $dir == "/" ]] && break
          dir=$(dirname "$dir")
        done

        if [[ -n $cpuset_expanded ]]; then
          gate_effective_cpu_list=$cpuset_expanded
          gate_total_cpus=$(awk '{ print NF }' <<<"$cpuset_expanded")
        fi
        if [[ -n $quota_min ]] && ((quota_min < gate_total_cpus)); then
          gate_total_cpus=$quota_min
        fi
        if [[ -n $mem_bytes_min ]]; then
          local mem_cg_gb
          mem_cg_gb=$(awk -v b="$mem_bytes_min" 'BEGIN { gb = int((b + 0) / 1073741824); if (gb < 1) gb = 1; print gb }')
          if ((mem_cg_gb < gate_total_mem_gb)); then
            gate_total_mem_gb=$mem_cg_gb
          fi
        fi
      fi
    fi
  fi

  if [[ -z $gate_effective_cpu_list ]]; then
    gate_effective_cpu_list=$(awk -v n="$gate_total_cpus" 'BEGIN { out = "0"; for (i = 1; i < n; i++) out = out " " i; print out }')
  fi
}

# Raises the soft open-file-descriptor limit (`ulimit -Sn`) to `min(65536, hard)`
# (guarding macOS `ulimit -Hn == unlimited`) and warns if the resulting soft
# limit remains below 8192, preventing `EMFILE` under concurrent runners (`H13`).
gate_raise_nofile_limit() {
  local soft hard target
  soft=$(ulimit -Sn 2>/dev/null || true)
  hard=$(ulimit -Hn 2>/dev/null || true)
  if [[ -z $hard ]]; then
    return 0
  fi
  if [[ $hard == unlimited ]] || { [[ $hard =~ ^[0-9]+$ ]] && ((hard >= 65536)); }; then
    target=65536
  elif [[ $hard =~ ^[0-9]+$ ]]; then
    target=$hard
  else
    return 0
  fi
  if [[ $soft != unlimited ]] && { ! [[ $soft =~ ^[0-9]+$ ]] || ((soft < target)); }; then
    ulimit -Sn "$target" 2>/dev/null || true
  fi
  soft=$(ulimit -Sn 2>/dev/null || true)
  if [[ $soft != unlimited && $soft =~ ^[0-9]+$ ]] && ((soft < 8192)); then
    echo "warning: open file descriptor soft limit (ulimit -Sn=$soft, hard=$hard) is below 8192; concurrent test runners may hit EMFILE" >&2
  fi
}

# Exports explicit budget-derived runner grants under the reserved
# fingerprint-invariant `GOODFETCH_GATE_RUNTIME_GRANT_*` prefix (`S2`, #4329).
gate_export_runner_grants() {
  export NEXTEST_TEST_THREADS="$gate_nextest_threads"
  export CARGO_BUILD_JOBS="$gate_cargo_jobs"
  export GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS="$gate_playwright_workers"
  export GOODFETCH_GATE_RUNTIME_GRANT_DOCS_PAGE_CONCURRENCY="$gate_docs_page_concurrency"
  export GOODFETCH_GATE_RUNTIME_GRANT_DOCS_AXE_CONCURRENCY="$gate_docs_axe_concurrency"
  export GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS="$gate_vitest_workers"
  export GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS="$gate_pytest_workers"
  export GOODFETCH_GATE_RUNTIME_GRANT_TLC_WORKERS="$gate_tlc_workers"
  export GOODFETCH_GATE_RUNTIME_GRANT_TLC_HEAP_MB="$gate_tlc_heap_mb"
  export GOODFETCH_GATE_RUNTIME_GRANT_MIRI_JOBS="$gate_miri_jobs"
  export GOODFETCH_GATE_RUNTIME_GRANT_MIRI_THREADS="$gate_miri_threads"
  export GOODFETCH_GATE_RUNTIME_GRANT_LOOM_JOBS="$gate_loom_jobs"
  export GOODFETCH_GATE_RUNTIME_GRANT_LOOM_THREADS="$gate_loom_threads"
}

# Derives runner grants in pure bash 3.2 integer math with exact parity to
# `xtask::gate::budget::derive_runner_grants`.
gate_derive_runner_grants() {
  local cores=$1 mem_gib=$2
  ((cores >= 1)) || cores=1
  ((mem_gib >= 1)) || mem_gib=1

  local pw=$((cores / 2))
  ((pw >= 2)) || pw=2
  ((pw <= 16)) || pw=16
  gate_playwright_workers=$pw

  local page_from_grant=$(((pw * 2) / 3))
  ((page_from_grant >= 2)) || page_from_grant=2
  ((page_from_grant <= 6)) || page_from_grant=6
  local page_mem_cap=$((mem_gib / pw))
  ((page_mem_cap >= 1)) || page_mem_cap=1
  ((page_mem_cap <= 6)) || page_mem_cap=6
  gate_docs_page_concurrency=$page_from_grant
  ((page_mem_cap < gate_docs_page_concurrency)) && gate_docs_page_concurrency=$page_mem_cap
  ((gate_docs_page_concurrency >= 1)) || gate_docs_page_concurrency=1

  local axe_from_pages=$((gate_docs_page_concurrency / 2))
  ((axe_from_pages >= 1)) || axe_from_pages=1
  ((axe_from_pages <= 3)) || axe_from_pages=3
  local axe_mem_cap=$((mem_gib / (pw * 2)))
  ((axe_mem_cap >= 1)) || axe_mem_cap=1
  ((axe_mem_cap <= 3)) || axe_mem_cap=3
  gate_docs_axe_concurrency=$axe_from_pages
  ((axe_mem_cap < gate_docs_axe_concurrency)) && gate_docs_axe_concurrency=$axe_mem_cap
  ((gate_docs_axe_concurrency >= 1)) || gate_docs_axe_concurrency=1

  local vp=$(((cores * 65 + 50) / 100))
  ((vp >= 2)) || vp=2
  ((vp <= 12)) || vp=12
  gate_vitest_workers=$vp
  gate_pytest_workers=$vp

  local tlc_w=$((cores / 2))
  ((tlc_w >= 1)) || tlc_w=1
  ((tlc_w <= 12)) || tlc_w=12
  gate_tlc_workers=$tlc_w

  local tlc_h=$((mem_gib * 256))
  ((tlc_h >= 512)) || tlc_h=512
  ((tlc_h <= 16384)) || tlc_h=16384
  gate_tlc_heap_mb=$tlc_h

  local ram_cap=$((mem_gib / 2))
  ((ram_cap >= 1)) || ram_cap=1
  local formal=$((cores / 4))
  ((formal >= 1)) || formal=1
  ((formal <= 8)) || formal=8
  ((ram_cap < formal)) && formal=$ram_cap
  ((formal >= 1)) || formal=1
  gate_miri_jobs=$formal
  gate_miri_threads=$formal
  gate_loom_jobs=$formal
  gate_loom_threads=$formal
}

# Prints disallowed narrowing environment variables currently exported,
# permitting the reserved `GOODFETCH_GATE_RUNTIME_GRANT_*` prefix and display/
# thread `NEXTEST_*` knobs while refusing all narrowing variables (`#4329`).
gate_find_narrowing_variables() {
  compgen -e |
    grep -E '^(GOODFETCH_TEST_SELECTION|GOODFETCH_TEST_ENGINE|GOODFETCH_ORDER_SEED|GOODFETCH_T2_SMOKE_EVIDENCE|GOODFETCH_INVENTORY_LISTING_DIR|GOODFETCH_VITEST_T2_TAGS_FILTER|GOODFETCH_T2_SKIP_PLAYWRIGHT|GOODFETCH_T2_SKIP_PYTEST_ATTACHED|GOODFETCH_T2_SKIP_MCP_CONFORMANCE|GOODFETCH_T2_EXCLUDE_JOURNEYS_AND_DOCS|GOODFETCH_EXCLUDE_DOCS_SITE|GOODFETCH_DOCS_SITE_PREBUILT|GOODFETCH_DOCS_AXE_SEPARATE|GOODFETCH_DOCS_LINKS_SEPARATE|GOODFETCH_DOCS_AXE_SEED|GOODFETCH_DOCS_AXE_PAGES_FILE|GOODFETCH_DOCS_SAMPLES_FILTER|PYTEST_ADDOPTS|PYTEST_PLUGINS|PYTEST_DISABLE_PLUGIN_AUTOLOAD|INSTA_.*|VITEST_.*|NEXTEST_.*|PWTEST_.*|PW_TEST_.*)$' |
    grep -Ev '^(GOODFETCH_GATE_RUNTIME_GRANT_[A-Z0-9_]+|NEXTEST_(DOUBLE_SPAWN|TEST_THREADS|STATUS_LEVEL|FINAL_STATUS_LEVEL|FAILURE_OUTPUT|SUCCESS_OUTPUT|HIDE_PROGRESS_BAR|SHOW_PROGRESS|MAX_PROGRESS_BAR_WIDTH|NO_INPUT_HANDLER|NO_PAGER|COLOR))$' || true
}

# Executes `"$@"` with every launcher-internal `GOODFETCH_GATE_RUNTIME_LAUNCHER_*`
# variable stripped from the child environment so older commits' planners hash
# to the exact same host fingerprint as a matching head (`#4329`). Shell
# functions run in-process (their own child invocations call this helper).
gate_exec_without_launcher_vars() {
  if declare -F "$1" >/dev/null 2>&1; then
    "$@"
    return
  fi
  local unset_args=() name
  while IFS= read -r name; do
    [[ -z $name ]] || unset_args+=(-u "$name")
  done < <(compgen -e | grep -E '^GOODFETCH_GATE_RUNTIME_LAUNCHER_[A-Z0-9_]+$' || true)
  if [[ ${#unset_args[@]} -gt 0 ]]; then
    env "${unset_args[@]}" "$@"
  else
    "$@"
  fi
}

# Executes `"$@"` with the entire `GOODFETCH_GATE_RUNTIME_*` prefix (both
# `LAUNCHER_*` and `GRANT_*`) stripped from the child environment. Used for
# non-runner planner invocations (`just _gate-plan`) so older commits'
# `ci/gate-variables.sh` hash to the exact same host fingerprint (#4312).
gate_exec_without_runtime_vars() {
  if declare -F "$1" >/dev/null 2>&1; then
    "$@"
    return
  fi
  local unset_args=() name
  while IFS= read -r name; do
    [[ -z $name ]] || unset_args+=(-u "$name")
  done < <(compgen -e | grep -E '^GOODFETCH_GATE_RUNTIME_[A-Z0-9_]+$' || true)
  if [[ ${#unset_args[@]} -gt 0 ]]; then
    env "${unset_args[@]}" "$@"
  else
    "$@"
  fi
}

# Half-up integer percentage scaling matching `xtask::gate::budget::scale_pct_*`.
gate_scale_pct() {
  printf '%s\n' $((($1 * $2 + 50) / 100))
}

# Resolves the host slot coordination directory when present (`S6`, #4330):
# `GOODFETCH_GATE_SLOT_RUN_DIR`, else `GF_RUN_DIR`, else
# `<git-common-dir>/../.claude/handoff/run` if that directory already exists.
gate_resolve_slot_run_dir() {
  if [[ -n ${GOODFETCH_GATE_SLOT_RUN_DIR:-} ]]; then
    [[ -d $GOODFETCH_GATE_SLOT_RUN_DIR ]] && printf '%s\n' "$GOODFETCH_GATE_SLOT_RUN_DIR"
    return 0
  fi
  if [[ -n ${GF_RUN_DIR:-} ]]; then
    [[ -d $GF_RUN_DIR ]] && printf '%s\n' "$GF_RUN_DIR"
    return 0
  fi
  local common parent candidate
  if common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null) && [[ -n $common ]]; then
    parent=$(dirname "$common")
    candidate="$parent/.claude/handoff/run"
    if [[ -d $candidate ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  fi
  if [[ -d ".claude/handoff/run" ]]; then
    printf '%s\n' ".claude/handoff/run"
  fi
}

# Counts occupied concurrent implementer slots in `<run_dir>/slots/slot-*/owner`
# (parity with `xtask::gate::budget::detect_co_tenant_slots`).
gate_detect_co_tenant_slots() {
  local run_dir=${1:-}
  if [[ -z $run_dir || ! -d "$run_dir/slots" ]]; then
    printf '0\n'
    return 0
  fi
  local count=0 slot_dir owner_file trimmed prefix
  for slot_dir in "$run_dir"/slots/slot-*; do
    [[ -d $slot_dir ]] || continue
    owner_file="$slot_dir/owner"
    [[ -r $owner_file ]] || continue
    trimmed=$(awk 'NF { sub(/^[[:space:]]+/, ""); sub(/[[:space:]]+$/, ""); print; exit }' "$owner_file" 2>/dev/null || true)
    [[ -n $trimmed ]] || continue
    prefix=$(printf '%s' "$trimmed" | cut -c1-4 | tr '[:upper:]' '[:lower:]')
    [[ $prefix != free ]] || continue
    count=$((count + 1))
  done
  printf '%s\n' "$count"
}

# Computes dynamic CPU, RAM, elastic co-tenant headroom, and thread/job budgets
# from host capacity, profile (`standard`, `t3-quiet-window`, `t3-disjoint-cores`),
# portable elastic fractions (`GOODFETCH_GATE_RESERVE_PCT`,
# `GOODFETCH_GATE_FLOOR_PCT`, `GOODFETCH_GATE_CEILING_PCT`,
# `GOODFETCH_GATE_CO_TENANT_SLOT_PCT`), co-tenant occupancy, and explicit
# overrides (`GOODFETCH_GATE_CORES`, `GOODFETCH_GATE_CPUS`,
# `GOODFETCH_GATE_MEMORY_HIGH_GB`), exporting `NEXTEST_TEST_THREADS`,
# `CARGO_BUILD_JOBS`, and `GOODFETCH_GATE_RUNTIME_GRANT_*` while preserving
# `.config/nextest.toml` concurrency groups.
# Calls an explicitly passed prebuilt `xtask` binary (`gate_compute_budget
# [profile] [xtask_bin]` or `gate_compute_budget <xtask_bin>`) when provided
# and falls back to the equivalent shell math when omitted (never reading an
# unverified ambient binary path; Spec #4301 / #4311).
gate_compute_budget() {
  local profile="standard" xtask_bin="" hc_out="" hc_args=()
  case "${1:-}" in
    "" | standard | t3-quiet-window | t3-disjoint-cores)
      profile=${1:-standard}
      xtask_bin=${2:-}
      ;;
    *)
      if [[ -z ${2:-} && (-x $1 || $1 == */*) ]]; then
        xtask_bin=$1
      else
        echo "error: gate budget profile must be standard, t3-quiet-window, or t3-disjoint-cores, not '$1'" >&2
        exit 2
      fi
      ;;
  esac

  gate_raise_nofile_limit

  # Inside a re-exec'd cgroup scope, reuse the outer launch-time elastic budget
  # verbatim so host reserve and co-tenant demand are never subtracted twice.
  if [[ -n ${GOODFETCH_GATE_IN_CGROUP:-} &&
    -n ${GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOCATED_CORES:-} &&
    -n ${GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOWED_CPUS:-} &&
    -n ${GOODFETCH_GATE_RUNTIME_LAUNCHER_MEMORY_HIGH_GB:-} &&
    -n ${GOODFETCH_GATE_RUNTIME_LAUNCHER_SLOT_JOB_BUDGET:-} ]]; then
    gate_host_os=$(uname -s)
    gate_total_cpus=${GOODFETCH_GATE_RUNTIME_LAUNCHER_TOTAL_CPUS:-$GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOCATED_CORES}
    gate_total_mem_gb=${GOODFETCH_GATE_RUNTIME_LAUNCHER_TOTAL_MEM_GB:-$GOODFETCH_GATE_RUNTIME_LAUNCHER_MEMORY_HIGH_GB}
    gate_cores=$GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOCATED_CORES
    gate_cpus=$GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOWED_CPUS
    gate_memory_high_gb=$GOODFETCH_GATE_RUNTIME_LAUNCHER_MEMORY_HIGH_GB
    gate_reserve_cpus=${GOODFETCH_GATE_RUNTIME_LAUNCHER_RESERVE_CPUS:-0}
    gate_co_tenant_slots=${GOODFETCH_GATE_RUNTIME_LAUNCHER_CO_TENANT_SLOTS:-0}
    gate_co_tenant_cpus=${GOODFETCH_GATE_RUNTIME_LAUNCHER_CO_TENANT_CPUS:-0}
    gate_remaining_slot_cpus=${GOODFETCH_GATE_RUNTIME_LAUNCHER_REMAINING_SLOT_CPUS:-0}
    gate_slot_job_budget=$GOODFETCH_GATE_RUNTIME_LAUNCHER_SLOT_JOB_BUDGET
    local ram_cap=$((gate_memory_high_gb / 2))
    ((ram_cap >= 1)) || ram_cap=1
    gate_cargo_jobs=$gate_cores
    ((ram_cap < gate_cargo_jobs)) && gate_cargo_jobs=$ram_cap
    gate_nextest_threads=$gate_cores
    ((ram_cap < gate_nextest_threads)) && gate_nextest_threads=$ram_cap
    gate_derive_runner_grants "$gate_cores" "$gate_memory_high_gb"
    gate_export_runner_grants
    return 0
  fi

  gate_detect_host_capacity

  if [[ -n ${GOODFETCH_GATE_CORES:-} ]] && { ! [[ $GOODFETCH_GATE_CORES =~ ^[0-9]+$ ]] || ((GOODFETCH_GATE_CORES < 1)); }; then
    echo "error: GOODFETCH_GATE_CORES must be a positive integer, not '$GOODFETCH_GATE_CORES'" >&2
    exit 2
  fi
  if [[ -n ${GOODFETCH_GATE_CPUS:-} ]] && ! gate_expand_cpuset "$GOODFETCH_GATE_CPUS" >/dev/null 2>&1; then
    echo "error: GOODFETCH_GATE_CPUS must be a valid cpuset list, not '$GOODFETCH_GATE_CPUS'" >&2
    exit 2
  fi
  if [[ -n ${GOODFETCH_GATE_MEMORY_HIGH_GB:-} ]] && { ! [[ $GOODFETCH_GATE_MEMORY_HIGH_GB =~ ^[0-9]+$ ]] || ((GOODFETCH_GATE_MEMORY_HIGH_GB < 1)); }; then
    echo "error: GOODFETCH_GATE_MEMORY_HIGH_GB must be a positive integer, not '$GOODFETCH_GATE_MEMORY_HIGH_GB'" >&2
    exit 2
  fi

  local reserve_pct=${GOODFETCH_GATE_RESERVE_PCT:-$GATE_DEFAULT_RESERVE_PCT}
  local floor_pct=${GOODFETCH_GATE_FLOOR_PCT:-$GATE_DEFAULT_FLOOR_PCT}
  local ceiling_pct=${GOODFETCH_GATE_CEILING_PCT:-$GATE_DEFAULT_CEILING_PCT}
  local slot_pct=${GOODFETCH_GATE_CO_TENANT_SLOT_PCT:-$GATE_DEFAULT_CO_TENANT_SLOT_PCT}

  if ! [[ $reserve_pct =~ ^[0-9]+$ ]] || ((reserve_pct > 100)); then
    echo "error: GOODFETCH_GATE_RESERVE_PCT must be within 0..=100, not '$reserve_pct'" >&2
    exit 2
  fi
  if ! [[ $floor_pct =~ ^[0-9]+$ ]] || ((floor_pct < 1 || floor_pct > 100)); then
    echo "error: GOODFETCH_GATE_FLOOR_PCT must be within 1..=100, not '$floor_pct'" >&2
    exit 2
  fi
  if ! [[ $ceiling_pct =~ ^[0-9]+$ ]] || ((ceiling_pct < 1 || ceiling_pct > 100)); then
    echo "error: GOODFETCH_GATE_CEILING_PCT must be within 1..=100, not '$ceiling_pct'" >&2
    exit 2
  fi
  if ((floor_pct > ceiling_pct)); then
    echo "error: GOODFETCH_GATE_FLOOR_PCT ($floor_pct) must not exceed GOODFETCH_GATE_CEILING_PCT ($ceiling_pct)" >&2
    exit 2
  fi
  if ! [[ $slot_pct =~ ^[0-9]+$ ]] || ((slot_pct > 100)); then
    echo "error: GOODFETCH_GATE_CO_TENANT_SLOT_PCT must be within 0..=100, not '$slot_pct'" >&2
    exit 2
  fi
  if [[ -n ${GOODFETCH_GATE_CO_TENANT_SLOTS:-} ]] && ! [[ $GOODFETCH_GATE_CO_TENANT_SLOTS =~ ^[0-9]+$ ]]; then
    echo "error: GOODFETCH_GATE_CO_TENANT_SLOTS must be a non-negative integer, not '$GOODFETCH_GATE_CO_TENANT_SLOTS'" >&2
    exit 2
  fi
  if [[ -n ${GOODFETCH_GATE_CO_TENANT_CORES:-} ]] && ! [[ $GOODFETCH_GATE_CO_TENANT_CORES =~ ^[0-9]+$ ]]; then
    echo "error: GOODFETCH_GATE_CO_TENANT_CORES must be a non-negative integer, not '$GOODFETCH_GATE_CO_TENANT_CORES'" >&2
    exit 2
  fi

  local slot_run_dir
  slot_run_dir=$(gate_resolve_slot_run_dir)
  local active_slots
  if [[ -n ${GOODFETCH_GATE_CO_TENANT_SLOTS:-} ]]; then
    active_slots=$GOODFETCH_GATE_CO_TENANT_SLOTS
  else
    active_slots=$(gate_detect_co_tenant_slots "$slot_run_dir")
  fi

  if [[ -n $xtask_bin && -x $xtask_bin && -z ${GOODFETCH_GATE_HOST_SHELL_ONLY:-} ]]; then
    hc_args=(
      gate host-check --lock-held --profile "$profile"
      --reserve-pct "$reserve_pct"
      --floor-pct "$floor_pct"
      --ceiling-pct "$ceiling_pct"
      --co-tenant-slot-pct "$slot_pct"
      --co-tenant-slots "$active_slots"
    )
    [[ -z ${GOODFETCH_GATE_CORES:-} ]] || hc_args+=(--cores "$GOODFETCH_GATE_CORES")
    [[ -z ${GOODFETCH_GATE_CPUS:-} ]] || hc_args+=(--cpus "$GOODFETCH_GATE_CPUS")
    [[ -z ${GOODFETCH_GATE_MEMORY_HIGH_GB:-} ]] || hc_args+=(--memory-high-gib "$GOODFETCH_GATE_MEMORY_HIGH_GB")
    [[ -z ${GOODFETCH_GATE_CO_TENANT_CORES:-} ]] || hc_args+=(--co-tenant-cores "$GOODFETCH_GATE_CO_TENANT_CORES")
    [[ -z $slot_run_dir ]] || hc_args+=(--slot-run-dir "$slot_run_dir")
    [[ -z ${GATE_CGROUP_ROOT:-} ]] || hc_args+=(--cgroup-root "$GATE_CGROUP_ROOT")
    [[ -z ${GATE_PROC_CGROUP:-} ]] || hc_args+=(--proc-cgroup "$GATE_PROC_CGROUP")
    if hc_out=$("$xtask_bin" "${hc_args[@]}" 2>/dev/null); then
      local key val
      gate_cores="" gate_cpus="" gate_memory_high_gb="" gate_nextest_threads="" gate_cargo_jobs=""
      gate_reserve_cpus="" gate_co_tenant_slots="" gate_co_tenant_cpus=""
      gate_remaining_slot_cpus="" gate_slot_job_budget=""
      gate_playwright_workers="" gate_docs_page_concurrency="" gate_docs_axe_concurrency=""
      gate_vitest_workers="" gate_pytest_workers="" gate_tlc_workers="" gate_tlc_heap_mb=""
      gate_miri_jobs="" gate_miri_threads="" gate_loom_jobs="" gate_loom_threads=""
      while IFS='=' read -r key val; do
        case "$key" in
          effective_cpus) gate_total_cpus=$val ;;
          effective_memory_gib) gate_total_mem_gb=$val ;;
          reserve_cpus) gate_reserve_cpus=$val ;;
          co_tenant_slots) gate_co_tenant_slots=$val ;;
          co_tenant_cpus) gate_co_tenant_cpus=$val ;;
          allocated_cpus) gate_cores=$val ;;
          allowed_cpus) gate_cpus=$val ;;
          memory_high_gib) gate_memory_high_gb=$val ;;
          remaining_slot_cpus) gate_remaining_slot_cpus=$val ;;
          slot_job_budget) gate_slot_job_budget=$val ;;
          nextest_test_threads) gate_nextest_threads=$val ;;
          cargo_build_jobs) gate_cargo_jobs=$val ;;
          playwright_workers) gate_playwright_workers=$val ;;
          docs_page_concurrency) gate_docs_page_concurrency=$val ;;
          docs_axe_concurrency) gate_docs_axe_concurrency=$val ;;
          vitest_workers) gate_vitest_workers=$val ;;
          pytest_workers) gate_pytest_workers=$val ;;
          tlc_workers) gate_tlc_workers=$val ;;
          tlc_heap_mb) gate_tlc_heap_mb=$val ;;
          miri_jobs) gate_miri_jobs=$val ;;
          miri_threads) gate_miri_threads=$val ;;
          loom_jobs) gate_loom_jobs=$val ;;
          loom_threads) gate_loom_threads=$val ;;
        esac
      done <<<"$hc_out"
      if [[ -n $gate_cores && -n $gate_cpus && -n $gate_memory_high_gb && -n $gate_slot_job_budget &&
        -n $gate_nextest_threads && -n $gate_cargo_jobs &&
        -n $gate_playwright_workers && -n $gate_docs_page_concurrency && -n $gate_docs_axe_concurrency &&
        -n $gate_vitest_workers && -n $gate_pytest_workers && -n $gate_tlc_workers && -n $gate_tlc_heap_mb &&
        -n $gate_miri_jobs && -n $gate_miri_threads && -n $gate_loom_jobs && -n $gate_loom_threads ]]; then
        gate_export_runner_grants
        return 0
      fi
    fi
  fi

  gate_reserve_cpus=$(gate_scale_pct "$gate_total_cpus" "$reserve_pct")
  local elastic_floor elastic_ceiling per_slot_cpus elastic_cores
  elastic_floor=$(gate_scale_pct "$gate_total_cpus" "$floor_pct")
  ((elastic_floor >= 1)) || elastic_floor=1
  ((elastic_floor <= gate_total_cpus)) || elastic_floor=$gate_total_cpus
  elastic_ceiling=$(gate_scale_pct "$gate_total_cpus" "$ceiling_pct")
  ((elastic_ceiling >= elastic_floor)) || elastic_ceiling=$elastic_floor
  ((elastic_ceiling <= gate_total_cpus)) || elastic_ceiling=$gate_total_cpus

  per_slot_cpus=$(gate_scale_pct "$gate_total_cpus" "$slot_pct")
  ((per_slot_cpus >= 1)) || per_slot_cpus=1
  gate_co_tenant_slots=$active_slots
  if [[ -n ${GOODFETCH_GATE_CO_TENANT_CORES:-} ]]; then
    gate_co_tenant_cpus=$GOODFETCH_GATE_CO_TENANT_CORES
  else
    gate_co_tenant_cpus=$((active_slots * per_slot_cpus))
  fi

  elastic_cores=$((gate_total_cpus - gate_reserve_cpus - gate_co_tenant_cpus))
  ((elastic_cores >= elastic_floor)) || elastic_cores=$elastic_floor
  ((elastic_cores <= elastic_ceiling)) || elastic_cores=$elastic_ceiling

  local default_cores
  case "$profile" in
    standard) default_cores=$elastic_cores ;;
    t3-quiet-window) default_cores=$gate_total_cpus ;;
    t3-disjoint-cores)
      default_cores=$((gate_total_cpus / 2))
      ((default_cores >= 1)) || default_cores=1
      ;;
  esac

  local has_cpu_override=0
  if [[ -n ${GOODFETCH_GATE_CORES:-} ]]; then
    has_cpu_override=1
    gate_cores=$GOODFETCH_GATE_CORES
  elif [[ -n ${GOODFETCH_GATE_CPUS:-} ]]; then
    has_cpu_override=1
    gate_cores=$(gate_expand_cpuset "$GOODFETCH_GATE_CPUS" | awk '{ print NF }')
  else
    gate_cores=$default_cores
  fi
  ((gate_cores >= 1)) || gate_cores=1
  if ((gate_cores > gate_total_cpus)); then
    gate_cores=$gate_total_cpus
  fi

  if [[ -n ${GOODFETCH_GATE_CPUS:-} ]]; then
    gate_cpus=$GOODFETCH_GATE_CPUS
  else
    gate_cpus=$(gate_slice_cpuset "$gate_effective_cpu_list" "$gate_cores")
  fi

  if [[ -n ${GOODFETCH_GATE_MEMORY_HIGH_GB:-} ]]; then
    gate_memory_high_gb=$GOODFETCH_GATE_MEMORY_HIGH_GB
  elif [[ $profile == standard && $has_cpu_override -eq 0 ]]; then
    local reserve_mem min_mem floor_mem ceiling_mem co_tenant_mem
    reserve_mem=$(gate_scale_pct "$gate_total_mem_gb" "$reserve_pct")
    min_mem=1
    ((gate_total_mem_gb >= 4)) && min_mem=4
    floor_mem=$(gate_scale_pct "$gate_total_mem_gb" "$floor_pct")
    ((floor_mem >= min_mem)) || floor_mem=$min_mem
    ((floor_mem <= gate_total_mem_gb)) || floor_mem=$gate_total_mem_gb
    ceiling_mem=$(gate_scale_pct "$gate_total_mem_gb" "$ceiling_pct")
    ((ceiling_mem >= floor_mem)) || ceiling_mem=$floor_mem
    ((ceiling_mem <= gate_total_mem_gb)) || ceiling_mem=$gate_total_mem_gb
    co_tenant_mem=$((gate_total_mem_gb * gate_co_tenant_cpus / gate_total_cpus))
    gate_memory_high_gb=$((gate_total_mem_gb - reserve_mem - co_tenant_mem))
    ((gate_memory_high_gb >= floor_mem)) || gate_memory_high_gb=$floor_mem
    ((gate_memory_high_gb <= ceiling_mem)) || gate_memory_high_gb=$ceiling_mem
  else
    gate_memory_high_gb=$((gate_total_mem_gb * gate_cores / gate_total_cpus))
    if ((gate_total_mem_gb >= 4 && gate_memory_high_gb < 4)); then
      gate_memory_high_gb=4
    elif ((gate_memory_high_gb < 1)); then
      gate_memory_high_gb=1
    fi
    if ((gate_memory_high_gb > gate_total_mem_gb)); then
      gate_memory_high_gb=$gate_total_mem_gb
    fi
  fi

  gate_remaining_slot_cpus=$((gate_total_cpus - gate_cores - gate_reserve_cpus))
  ((gate_remaining_slot_cpus >= 0)) || gate_remaining_slot_cpus=0
  gate_slot_job_budget=$gate_remaining_slot_cpus
  ((gate_slot_job_budget >= 1)) || gate_slot_job_budget=1

  local ram_cap=$((gate_memory_high_gb / 2))
  ((ram_cap >= 1)) || ram_cap=1

  gate_cargo_jobs=$gate_cores
  if ((ram_cap < gate_cargo_jobs)); then
    gate_cargo_jobs=$ram_cap
  fi

  gate_nextest_threads=$gate_cores
  if ((ram_cap < gate_nextest_threads)); then
    gate_nextest_threads=$ram_cap
  fi

  gate_derive_runner_grants "$gate_cores" "$gate_memory_high_gb"
  gate_export_runner_grants
}

gate_slot_budget_mirror_path=""
gate_slot_budget_mirror_had_prev=0
gate_slot_budget_mirror_prev=""

# Atomically mirrors the remaining non-gate slot job budget (`gate_slot_job_budget`,
# always >= 1) to `<slot_run_dir>/job-budget-gate` so concurrent implementer builds
# stay within unreserved headroom without stopping any running slot (`S6`, #4330).
gate_mirror_slot_job_budget() {
  local run_dir target budget tmp
  run_dir=$(gate_resolve_slot_run_dir)
  if [[ -z $run_dir || ! -d $run_dir ]]; then
    return 0
  fi
  budget=${gate_slot_job_budget:-1}
  ((budget >= 1)) || budget=1
  target="$run_dir/$GATE_SLOT_JOB_BUDGET_FILE"
  if [[ -f $target ]]; then
    gate_slot_budget_mirror_had_prev=1
    gate_slot_budget_mirror_prev=$(cat "$target" 2>/dev/null || true)
  else
    gate_slot_budget_mirror_had_prev=0
    gate_slot_budget_mirror_prev=""
  fi
  tmp="$run_dir/.${GATE_SLOT_JOB_BUDGET_FILE}.tmp.$$"
  printf '%s\n' "$budget" >"$tmp"
  mv -f "$tmp" "$target"
  gate_slot_budget_mirror_path="$target"
}

# Restores `<slot_run_dir>/job-budget-gate` to its state prior to gate launch.
gate_restore_slot_job_budget() {
  if [[ -z ${gate_slot_budget_mirror_path:-} ]]; then
    return 0
  fi
  local target=$gate_slot_budget_mirror_path
  local run_dir
  run_dir=$(dirname "$target")
  if [[ ${gate_slot_budget_mirror_had_prev:-0} -eq 1 ]]; then
    local tmp="$run_dir/.${GATE_SLOT_JOB_BUDGET_FILE}.restore.$$"
    printf '%s\n' "$gate_slot_budget_mirror_prev" >"$tmp" && mv -f "$tmp" "$target" || true
  else
    rm -f "$target" 2>/dev/null || true
  fi
  gate_slot_budget_mirror_path=""
  gate_slot_budget_mirror_had_prev=0
  gate_slot_budget_mirror_prev=""
}

# Resolves the nearest existing ancestor directory for disk-space checks.
gate_existing_path() {
  local probe=$1
  while [[ ! -e $probe && $probe != "/" && $probe != "." ]]; do
    probe=$(dirname "$probe")
  done
  [[ -e $probe ]] || probe=.
  printf '%s\n' "$probe"
}

# Fails closed when free disk space on `$1`'s filesystem is below
# `${GOODFETCH_GATE_MIN_FREE_GB:-65}` GB.
gate_check_free_disk() {
  local target_path=$1 label=${2:-"the gate's target/"} min_free_gb on free_gb mount
  min_free_gb=${GOODFETCH_GATE_MIN_FREE_GB:-$GATE_DEFAULT_MIN_FREE_GB}
  on=$(gate_existing_path "$target_path")
  read -r free_gb mount < <(df -Pk "$on" | awk 'NR == 2 { print int($4 / 1048576), $6 }')
  if ((free_gb < min_free_gb)); then
    echo "error: $label is on $mount, which has $free_gb GB free, under the $min_free_gb GB a gate's builds need (GOODFETCH_GATE_MIN_FREE_GB); free space there first, for example with \`cargo run --bin xtask -- sweep-target --target $target_path --unused-hours 25\`" >&2
    exit 1
  fi
  echo "$label is on $mount, with $free_gb GB free (at least $min_free_gb GB needed)"
}

# Prints the canonical path of the shared `quiet share` host lock (#4152).
gate_quiet_share_lock_path() {
  local fallback_dir=${1:-target} common
  if [[ -n ${GOODFETCH_QUIET_SHARE_LOCK:-} ]]; then
    printf '%s\n' "$GOODFETCH_QUIET_SHARE_LOCK"
    return 0
  fi
  if common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null) && [[ -n $common ]]; then
    printf '%s/%s\n' "$common" "$GATE_QUIET_SHARE_LOCK_FILE"
  else
    printf '%s/%s\n' "$fallback_dir" "$GATE_QUIET_SHARE_LOCK_FILE"
  fi
}

quiet_share_locked=0
quiet_share_holder_file=""

# Acquires the OS-enforced non-blocking exclusive `quiet share` host lock
# (`goodfetch-bench-host.lock`, matching `goodfetch-bench::HostLockManager`) on
# FD 8, retrying with bounded backoff up to 5 s (20 x 250 ms) when `.holder`
# is absent (transient `LOCK_SH` housekeeping; #4527 X-42) and failing closed
# immediately with holder metadata when another benchmark or gate holds it.
# No-op when the parent launcher already holds it
# (`GOODFETCH_QUIET_SHARE_LOCK_HELD=1`).
gate_acquire_quiet_share_lock() {
  local owner_label=$1 fallback_dir=${2:-target} lock_path holder_path holder
  if [[ -n ${GOODFETCH_QUIET_SHARE_LOCK_HELD:-} ]]; then
    return 0
  fi
  lock_path=$(gate_quiet_share_lock_path "$fallback_dir")
  holder_path="${lock_path}.holder"
  mkdir -p "$(dirname "$lock_path")"
  exec 8>>"$lock_path"
  if ! perl -MFcntl=:flock -MTime::HiRes=usleep -e '
    my ($holder_path) = @ARGV;
    open(my $fh, ">>&=", 8) or die "error: quiet-share lock fd: $!\n";
    my $has_holder = sub {
      return 0 unless defined($holder_path) && -f $holder_path;
      open(my $h, "<", $holder_path) or return 0;
      local $/;
      my $text = <$h>;
      close($h);
      return defined($text) && $text =~ /\S/;
    };
    for my $attempt (0 .. 20) {
      exit 0 if flock($fh, LOCK_EX | LOCK_NB);
      exit 1 if $has_holder->() || $attempt == 20;
      usleep(250_000);
    }
    exit 1;
  ' -- "$holder_path"; then
    exec 8>&-
    holder=$(cat "$holder_path" 2>/dev/null | tr '\n' ' ' | sed 's/[[:space:]]*$//' || true)
    [[ -n $holder ]] || holder="unknown holder"
    echo "error: the shared quiet-share host lock ($lock_path) is held ($holder); run the gate again when it ends" >&2
    exit 1
  fi
  printf 'pid=%s owner=%s\n' "$$" "$owner_label" >"$holder_path"
  quiet_share_holder_file="$holder_path"
  quiet_share_locked=1
  export GOODFETCH_QUIET_SHARE_LOCK_HELD=1
}

# Releases the `quiet share` host lock acquired by `gate_acquire_quiet_share_lock`.
gate_release_quiet_share_lock() {
  if [[ ${quiet_share_locked:-0} -eq 1 ]]; then
    [[ -z $quiet_share_holder_file ]] || rm -f "$quiet_share_holder_file"
    exec 8>&- 2>/dev/null || true
    quiet_share_locked=0
    quiet_share_holder_file=""
  fi
}

# Enters a rootless Linux `cgroup v2` transient scope via
# `systemd-run --user --scope` reserving `gate_cpus` and `gate_memory_high_gb`,
# or falls back cleanly to explicit thread/job caps on macOS, Windows, or
# container environments without a user systemd bus.
gate_maybe_enter_cgroup() {
  local script_path=$1
  shift
  local mode=${GOODFETCH_GATE_CGROUP:-auto}

  if [[ -n ${GOODFETCH_GATE_IN_CGROUP:-} ]]; then
    return 0
  fi
  if [[ $mode == off ]]; then
    echo "Gate isolation: explicit caps (NEXTEST_TEST_THREADS=$gate_nextest_threads, CARGO_BUILD_JOBS=$gate_cargo_jobs; cgroup disabled)"
    return 0
  fi
  if [[ $gate_host_os == Linux ]]; then
    if command -v systemd-run >/dev/null 2>&1 &&
      systemd-run --user --scope --quiet --slice=goodfetch-gate.slice \
        -p "AllowedCPUs=$gate_cpus" \
        -p "MemoryAccounting=yes" \
        -p "MemoryHigh=${gate_memory_high_gb}G" \
        -- true 2>/dev/null; then
      echo "Gate isolation: Linux cgroup v2 scope (slice=goodfetch-gate.slice, AllowedCPUs=$gate_cpus, MemoryAccounting=yes, MemoryHigh=${gate_memory_high_gb}G, NEXTEST_TEST_THREADS=$gate_nextest_threads, CARGO_BUILD_JOBS=$gate_cargo_jobs)"
      exec systemd-run --user --scope --quiet --same-dir --slice=goodfetch-gate.slice \
        -p "AllowedCPUs=$gate_cpus" \
        -p "MemoryAccounting=yes" \
        -p "MemoryHigh=${gate_memory_high_gb}G" \
        -- env \
        GOODFETCH_GATE_IN_CGROUP=1 \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_TOTAL_CPUS=${gate_total_cpus:-$gate_cores}" \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_TOTAL_MEM_GB=${gate_total_mem_gb:-$gate_memory_high_gb}" \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOCATED_CORES=$gate_cores" \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOWED_CPUS=$gate_cpus" \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_MEMORY_HIGH_GB=$gate_memory_high_gb" \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_RESERVE_CPUS=${gate_reserve_cpus:-0}" \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_CO_TENANT_SLOTS=${gate_co_tenant_slots:-0}" \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_CO_TENANT_CPUS=${gate_co_tenant_cpus:-0}" \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_REMAINING_SLOT_CPUS=${gate_remaining_slot_cpus:-0}" \
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_SLOT_JOB_BUDGET=${gate_slot_job_budget:-1}" \
        "$BASH" "$script_path" "$@"
    fi
    if [[ $mode == required ]]; then
      echo "error: Linux cgroup v2 isolation (systemd-run --user --scope) is required (GOODFETCH_GATE_CGROUP=required) but unavailable on this host" >&2
      exit 1
    fi
    echo "Gate isolation: Linux explicit cap fallback (systemd-run --user --scope unavailable; NEXTEST_TEST_THREADS=$gate_nextest_threads, CARGO_BUILD_JOBS=$gate_cargo_jobs)"
    return 0
  fi
  echo "Gate isolation: $gate_host_os explicit cap fallback (NEXTEST_TEST_THREADS=$gate_nextest_threads, CARGO_BUILD_JOBS=$gate_cargo_jobs)"
}

# Resolves the gate's Linux cgroup v2 directory for observational step-boundary
# telemetry (`M2`, #4317). When `GOODFETCH_GATE_CGROUP_DIR` is set (even empty
# or non-existent), honors it exclusively without falling back to `/proc`.
gate_resolve_cgroup_dir() {
  if [[ ${GOODFETCH_GATE_CGROUP_DIR+x} ]]; then
    if [[ -n $GOODFETCH_GATE_CGROUP_DIR && -d $GOODFETCH_GATE_CGROUP_DIR ]]; then
      printf '%s\n' "$GOODFETCH_GATE_CGROUP_DIR"
    fi
    return 0
  fi
  if [[ -r /proc/self/cgroup ]]; then
    local cg_rel=""
    cg_rel=$(awk -F: '$1 == "0" && $2 == "" { print $3; exit }' /proc/self/cgroup 2>/dev/null || true)
    if [[ -n $cg_rel && -d "/sys/fs/cgroup${cg_rel}" ]]; then
      printf '%s\n' "/sys/fs/cgroup${cg_rel}"
    fi
  fi
}

# Samples a single point-in-time snapshot of Linux cgroup v2 counters from `$1`
# as 13 space-separated tokens (`-` when an individual file/field is absent).
# Outputs nothing when `$1` is absent or exposes none of the six counter files.
gate_sample_cgroup_snapshot() {
  local dir=${1:-}
  [[ -n $dir && -d $dir ]] || return 0
  perl -e '
    use strict;
    use warnings;
    my ($dir) = @ARGV;
    my $any = 0;
    my @vals = ("-") x 13;
    if (open my $fh, "<", "$dir/cpu.stat") {
      $any = 1;
      my %k;
      while (<$fh>) {
        $k{$1} = $2 if /^(\S+)\s+(\d+)/;
      }
      close $fh;
      $vals[0] = $k{usage_usec}     if defined $k{usage_usec};
      $vals[1] = $k{user_usec}      if defined $k{user_usec};
      $vals[2] = $k{system_usec}    if defined $k{system_usec};
      $vals[3] = $k{nr_throttled}   if defined $k{nr_throttled};
      $vals[4] = $k{throttled_usec} if defined $k{throttled_usec};
    }
    my @pfiles = (["cpu.pressure", 5, 6], ["memory.pressure", 7, 8], ["io.pressure", 9, 10]);
    for my $pf (@pfiles) {
      my ($name, $si, $fi) = @$pf;
      if (open my $fh, "<", "$dir/$name") {
        $any = 1;
        while (<$fh>) {
          $vals[$si] = $1 if /^some\b.*\btotal=(\d+)/;
          $vals[$fi] = $1 if /^full\b.*\btotal=(\d+)/;
        }
        close $fh;
      }
    }
    if (open my $fh, "<", "$dir/memory.current") {
      $any = 1;
      my $line = <$fh>;
      close $fh;
      $vals[11] = $1 if defined $line && $line =~ /^\s*(\d+)/;
    }
    if (open my $fh, "<", "$dir/memory.peak") {
      $any = 1;
      my $line = <$fh>;
      close $fh;
      $vals[12] = $1 if defined $line && $line =~ /^\s*(\d+)/;
    }
    print join(" ", @vals), "\n" if $any;
  ' "$dir" 2>/dev/null || true
}

# Formats before/after snapshots from `gate_sample_cgroup_snapshot` into one
# compact JSON object matching `StepCgroupCounters`, or literal `null` when
# both snapshots are empty. Strictly observational; never fails.
gate_format_step_cgroup() {
  local before=${1:-} after=${2:-}
  if [[ -z $before && -z $after ]]; then
    printf 'null\n'
    return 0
  fi
  perl -e '
    use strict;
    use warnings;
    my ($before_str, $after_str) = @ARGV;
    sub num_or_null {
      my ($v) = @_;
      return (defined $v && $v =~ /^\d+$/) ? $v : "null";
    }
    sub snap_json {
      my ($s) = @_;
      return "null" unless defined $s && $s ne "";
      my @v = split /\s+/, $s;
      return "null" unless @v == 13;
      my $cpu = (grep { $_ =~ /^\d+$/ } @v[0..4])
        ? sprintf(
            qq{{"usage_usec":%s,"user_usec":%s,"system_usec":%s,"nr_throttled":%s,"throttled_usec":%s}},
            map { num_or_null($_) } @v[0..4]
          )
        : "null";
      my $cp = ($v[5] =~ /^\d+$/ || $v[6] =~ /^\d+$/)
        ? sprintf(qq{{"some_total_usec":%s,"full_total_usec":%s}}, num_or_null($v[5]), num_or_null($v[6]))
        : "null";
      my $mp = ($v[7] =~ /^\d+$/ || $v[8] =~ /^\d+$/)
        ? sprintf(qq{{"some_total_usec":%s,"full_total_usec":%s}}, num_or_null($v[7]), num_or_null($v[8]))
        : "null";
      my $ip = ($v[9] =~ /^\d+$/ || $v[10] =~ /^\d+$/)
        ? sprintf(qq{{"some_total_usec":%s,"full_total_usec":%s}}, num_or_null($v[9]), num_or_null($v[10]))
        : "null";
      return sprintf(
        qq{{"cpu":%s,"cpu_pressure":%s,"memory_pressure":%s,"io_pressure":%s,"memory_current_bytes":%s,"memory_peak_bytes":%s}},
        $cpu, $cp, $mp, $ip, num_or_null($v[11]), num_or_null($v[12])
      );
    }
    my @b = ($before_str ne "") ? split(/\s+/, $before_str) : ();
    my @a = ($after_str ne "") ? split(/\s+/, $after_str) : ();
    sub delta_at {
      my ($idx) = @_;
      return "null" unless @b == 13 && @a == 13;
      return "null" unless $b[$idx] =~ /^\d+$/ && $a[$idx] =~ /^\d+$/;
      my $d = $a[$idx] - $b[$idx];
      $d = 0 if $d < 0;
      return "$d";
    }
    my $peak = "null";
    if (@a == 13 && $a[12] =~ /^\d+$/) {
      $peak = $a[12];
    } elsif (@b == 13 && $b[12] =~ /^\d+$/) {
      $peak = $b[12];
    }
    printf(
      qq{{"before":%s,"after":%s,"cpu_usage_delta_usec":%s,"cpu_user_delta_usec":%s,"cpu_system_delta_usec":%s,"cpu_throttled_delta_usec":%s,"cpu_pressure_some_delta_usec":%s,"cpu_pressure_full_delta_usec":%s,"memory_pressure_some_delta_usec":%s,"memory_pressure_full_delta_usec":%s,"io_pressure_some_delta_usec":%s,"io_pressure_full_delta_usec":%s,"memory_peak_bytes":%s}\n},
      snap_json($before_str), snap_json($after_str),
      delta_at(0), delta_at(1), delta_at(2), delta_at(4),
      delta_at(5), delta_at(6), delta_at(7), delta_at(8),
      delta_at(9), delta_at(10), $peak
    );
  ' "$before" "$after" 2>/dev/null || printf 'null\n'
}
