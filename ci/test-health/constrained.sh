#!/usr/bin/env bash
# The constrained/shuffled test-health pass (ADR 0064; spec #4188 / #4214):
# - Default mode (hosted/scheduled test-health): runs `just test pre-merge`
#   under `sudo systemd-run --scope` at half host CPU and memory with the
#   caller's `GOODFETCH_ORDER_SEED`, OS services (`DBUS_SESSION_BUS_ADDRESS`,
#   `XDG_RUNTIME_DIR`), and `GOODFETCH_DETECT_ASYNC_LEAKS=1`.
# - `--t3 [--dry-run] [--slice <slice>] [--allowed-cpus <spec>] [--host-cpus <n>] [--cpus <n>] [--require-cgroup] [--allow-partial] [--partial-scope-file <path>]`
#   mode (local T3 safety net on CCX53): draws a fresh random 53-bit
#   `GOODFETCH_ORDER_SEED` (unless set), enables Vitest `detectAsyncLeaks`
#   (`GOODFETCH_DETECT_ASYNC_LEAKS=1`), and runs under a reduced rootless Linux
#   `cgroup v2` budget (`systemctl --user set-property` on the active T3 scope
#   or `systemd-run --user --scope --slice=<slice>` with `CPUQuota`,
#   `MemoryHigh`, and lane-pinned `AllowedCPUs` when set). Writes
#   `GOODFETCH_PHASE_ENV_PATH` only after determining effective cgroup
#   enforcement (`systemctl-set-property`, `systemd-run-scope`, or
#   `unenforced`). In Linux `quiet-window` T3 (or `--require-cgroup`), bare
#   fallback warns and fails closed unless `--allow-partial` is set (in which
#   case a partial-scope reason is recorded to block `record-green`).
#   Keeps to bash 3.2, which stock macOS runs.
set -euo pipefail

t3_mode=false
dry_run=false
require_cgroup=false
cli_require_cgroup=false
allow_partial=false
cli_allow_partial=false
partial_scope_file="${GOODFETCH_GATE_RUNTIME_T3_PARTIAL_SCOPE_FILE:-}"
slice="${GOODFETCH_GATE_RUNTIME_CONSTRAINED_SLICE:-goodfetch-gate.slice}"
allowed_cpus="${GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS:-${GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOWED_CPUS:-}}"
host_cpus="${GOODFETCH_GATE_RUNTIME_CONSTRAINED_HOST_CPUS:-${GOODFETCH_GATE_RUNTIME_LAUNCHER_TOTAL_CPUS:-}}"
explicit_cpus="${GOODFETCH_GATE_RUNTIME_CONSTRAINED_CPUS:-}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --t3)
      t3_mode=true
      shift
      ;;
    --dry-run)
      dry_run=true
      shift
      ;;
    --require-cgroup)
      require_cgroup=true
      cli_require_cgroup=true
      shift
      ;;
    --allow-partial)
      allow_partial=true
      cli_allow_partial=true
      shift
      ;;
    --partial-scope-file)
      partial_scope_file=${2:?error: --partial-scope-file requires a path}
      shift 2
      ;;
    --partial-scope-file=*)
      partial_scope_file=${1#--partial-scope-file=}
      shift
      ;;
    --slice)
      slice=${2:?error: --slice requires a systemd slice name}
      shift 2
      ;;
    --slice=*)
      slice=${1#--slice=}
      shift
      ;;
    --allowed-cpus)
      allowed_cpus=${2:?error: --allowed-cpus requires a cpuset specification}
      shift 2
      ;;
    --allowed-cpus=*)
      allowed_cpus=${1#--allowed-cpus=}
      shift
      ;;
    --host-cpus)
      host_cpus=${2:?error: --host-cpus requires a positive integer}
      shift 2
      ;;
    --host-cpus=*)
      host_cpus=${1#--host-cpus=}
      shift
      ;;
    --cpus)
      explicit_cpus=${2:?error: --cpus requires a positive integer}
      shift 2
      ;;
    --cpus=*)
      explicit_cpus=${1#--cpus=}
      shift
      ;;
    *)
      echo "error: unknown option for ci/test-health/constrained.sh: $1" >&2
      exit 2
      ;;
  esac
done

if [[ -n $host_cpus ]] && ! [[ $host_cpus =~ ^[1-9][0-9]*$ ]]; then
  echo "error: --host-cpus must be a positive integer, not '$host_cpus'" >&2
  exit 2
fi
if [[ -n $explicit_cpus ]] && ! [[ $explicit_cpus =~ ^[1-9][0-9]*$ ]]; then
  echo "error: --cpus must be a positive integer, not '$explicit_cpus'" >&2
  exit 2
fi
if [[ -z $slice ]]; then
  slice="goodfetch-gate.slice"
fi
if ! $cli_allow_partial; then
  case "${GOODFETCH_GATE_RUNTIME_T3_ALLOW_PARTIAL:-}" in
    "" | 0 | false | FALSE | no | NO) ;;
    *) allow_partial=true ;;
  esac
fi
if ! $cli_require_cgroup && $t3_mode && [[ $(uname -s) == Linux && ${GOODFETCH_T3_MODE:-} == quiet-window ]]; then
  require_cgroup=true
fi

write_t3_phase_env() {
  local enforcement=$1 eff_cpus=$2 eff_mem=$3 eff_quota=$4 eff_seed=$5 eff_leaks=$6
  [[ -n ${GOODFETCH_PHASE_ENV_PATH:-} ]] || return 0
  local env_dir env_tmp
  env_dir=$(dirname "$GOODFETCH_PHASE_ENV_PATH")
  mkdir -p "$env_dir"
  env_tmp="${GOODFETCH_PHASE_ENV_PATH}.tmp.$$"
  perl -e '
    use strict;
    use warnings;
    my ($enforcement, $cpus, $mem, $quota, $seed, $detect_leaks) = @ARGV;
    sub json_str {
      my ($s) = @_;
      $s =~ s/\\/\\\\/g;
      $s =~ s/"/\\"/g;
      $s =~ s/\n/\\n/g;
      $s =~ s/\r/\\r/g;
      $s =~ s/\t/\\t/g;
      return qq{"$s"};
    }
    my @parts;
    push @parts, "  \"allowed_cpus\": " . json_str($cpus) if defined $cpus && $cpus ne "";
    push @parts, "  \"memory_high\": " . json_str($mem) if defined $mem && $mem ne "";
    push @parts, "  \"cpu_quota\": " . json_str($quota) if defined $quota && $quota ne "";
    push @parts, "  \"cgroup_enforcement\": " . json_str($enforcement) if defined $enforcement && $enforcement ne "";
    push @parts, "  \"order_seed\": $seed" if defined $seed && $seed =~ /^[0-9]+$/;
    if (defined $detect_leaks && $detect_leaks eq "1") {
      push @parts, "  \"detect_async_leaks\": true";
    } elsif (defined $detect_leaks && $detect_leaks eq "0") {
      push @parts, "  \"detect_async_leaks\": false";
    }
    print "{\n" . join(",\n", @parts) . "\n}\n";
  ' "$enforcement" "$eff_cpus" "$eff_mem" "$eff_quota" "$eff_seed" "$eff_leaks" >"$env_tmp"
  mv -f "$env_tmp" "$GOODFETCH_PHASE_ENV_PATH"
}

cpus=$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)
if [[ -r /proc/meminfo ]]; then
  memory_kib=$(awk '/^MemTotal:/ { print $2 }' /proc/meminfo)
else
  memory_kib=8388608
fi

if $t3_mode; then
  if [[ -n ${GOODFETCH_ORDER_SEED:-} ]]; then
    seed=$GOODFETCH_ORDER_SEED
  else
    # Draw a fresh random 53-bit seed (Vitest JS Number shuffle safe, never
    # overflowing signed 64-bit bash arithmetic).
    raw_hex=$(od -An -tx1 -N7 /dev/urandom 2>/dev/null | tr -d '[:space:]' || printf '%x' "$(date +%s)")
    seed=$((0x${raw_hex} & 0x1fffffffffffff))
    ((seed > 0)) || seed=1
  fi

  # Guard against double-halving when spawned inside an `AllowedCPUs=0-7` lane
  # scope (`nproc` returns 8 inside the scope, which would silently halve 8->4):
  # compute `reduced_cpus` from host total CPUs (`min(8, max(2, base_cpus / 2))`)
  # unless an explicit `--cpus` / `GOODFETCH_GATE_RUNTIME_CONSTRAINED_CPUS`
  # override is given.
  if [[ -n $explicit_cpus ]]; then
    reduced_cpus=$explicit_cpus
  else
    if [[ -n $host_cpus ]]; then
      base_cpus=$host_cpus
    elif [[ -n $allowed_cpus ]] && host_all=$(nproc --all 2>/dev/null) && [[ $host_all =~ ^[1-9][0-9]*$ ]]; then
      base_cpus=$host_all
    else
      base_cpus=$cpus
    fi
    reduced_cpus=$((base_cpus / 2))
    ((reduced_cpus >= 2)) || reduced_cpus=2
    ((reduced_cpus <= 8)) || reduced_cpus=8
  fi
  reduced_mem_gb=$((memory_kib / 1048576 / 4))
  ((reduced_mem_gb >= 4)) || reduced_mem_gb=4
  ((reduced_mem_gb <= 32)) || reduced_mem_gb=32
  cpu_quota=$((reduced_cpus * 100))

  export GOODFETCH_ORDER_SEED="$seed"
  export GOODFETCH_DETECT_ASYNC_LEAKS=1
  export GOODFETCH_TEST_KEEP_GOING=1
  export NEXTEST_TEST_THREADS="$reduced_cpus"
  export CARGO_BUILD_JOBS="$reduced_cpus"
  export GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS="$reduced_cpus"
  export GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS="$reduced_cpus"
  export GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS="$reduced_cpus"
  export PYTEST_ADDOPTS="${PYTEST_ADDOPTS:+$PYTEST_ADDOPTS }-p no:cacheprovider"
  # `ts-python` already checks all 32 static Docusaurus `pages-axe` shards on
  # Chromium; skip duplicating them inside the 8-core constrained pass.
  export GOODFETCH_DOCS_AXE_SEPARATE=1
  if [[ -f target/docs-site/build/sitemap.xml ]]; then
    export GOODFETCH_DOCS_SITE_PREBUILT=1
  fi

  allowed_note=""
  if [[ -n $allowed_cpus ]]; then
    allowed_note=" AllowedCPUs=$allowed_cpus"
  fi
  echo "T3 constrained/shuffled pass: GOODFETCH_ORDER_SEED=$seed GOODFETCH_DETECT_ASYNC_LEAKS=1 slice=$slice${allowed_note} CPUQuota=${cpu_quota}% MemoryHigh=${reduced_mem_gb}G NEXTEST_TEST_THREADS=$reduced_cpus CARGO_BUILD_JOBS=$reduced_cpus"

  if $dry_run; then
    exit 0
  fi

  just_args=(test pre-merge)
  if [[ -n ${GOODFETCH_XTASK_BIN:-} ]]; then
    just_args=(xtask_bin="$GOODFETCH_XTASK_BIN" "${just_args[@]}")
  fi

  systemd_props=(
    "--slice=$slice"
    -p "CPUQuota=${cpu_quota}%"
    -p "MemoryAccounting=yes"
    -p "MemoryHigh=${reduced_mem_gb}G"
  )
  if [[ -n $allowed_cpus ]]; then
    systemd_props+=(-p "AllowedCPUs=$allowed_cpus")
  fi

  if [[ -n ${GOODFETCH_GATE_RUNTIME_T3_SCOPE_UNIT:-} && $(uname -s) == Linux ]] &&
    command -v systemctl >/dev/null 2>&1; then
    set_props=(
      "CPUQuota=${cpu_quota}%"
      "MemoryAccounting=yes"
      "MemoryHigh=${reduced_mem_gb}G"
    )
    if [[ -n $allowed_cpus ]]; then
      set_props+=("AllowedCPUs=$allowed_cpus")
    fi
    if systemctl --user set-property --runtime "$GOODFETCH_GATE_RUNTIME_T3_SCOPE_UNIT" "${set_props[@]}" 2>/dev/null; then
      write_t3_phase_env "systemctl-set-property" "$allowed_cpus" "${reduced_mem_gb}G" "${cpu_quota}%" "$seed" "${GOODFETCH_DETECT_ASYNC_LEAKS:-}"
      exec just "${just_args[@]}"
    fi
  fi

  if [[ $(uname -s) == Linux ]] && command -v systemd-run >/dev/null 2>&1 &&
    systemd-run --user --scope --quiet \
      "${systemd_props[@]}" \
      -- true 2>/dev/null; then
    write_t3_phase_env "systemd-run-scope" "$allowed_cpus" "${reduced_mem_gb}G" "${cpu_quota}%" "$seed" "${GOODFETCH_DETECT_ASYNC_LEAKS:-}"
    exec systemd-run --user --scope --quiet --same-dir \
      "${systemd_props[@]}" \
      -- just "${just_args[@]}"
  fi

  write_t3_phase_env "unenforced" "" "" "" "$seed" "${GOODFETCH_DETECT_ASYNC_LEAKS:-}"
  echo "warning: constrained cgroup enforcement unavailable (systemctl set-property and systemd-run --user --scope failed); requested CPUQuota=${cpu_quota}% MemoryHigh=${reduced_mem_gb}G${allowed_note} NOT enforced" >&2
  if $require_cgroup && ! $allow_partial; then
    echo "error: constrained cgroup enforcement is required in Linux quiet-window T3 mode (pass --allow-partial to run unconstrained; partial runs never update t3-state.json)" >&2
    exit 1
  fi
  if [[ -n $partial_scope_file ]]; then
    mkdir -p "$(dirname "$partial_scope_file")"
    printf '%s\n' "constrained-shuffled ran without cgroup enforcement (CPUQuota=${cpu_quota}%, MemoryHigh=${reduced_mem_gb}G unenforced)" >>"$partial_scope_file"
  fi
  exec just "${just_args[@]}"
fi

seed=${GOODFETCH_ORDER_SEED:?the workflow draws a fresh order seed}
# The suite's first step checks the OS services, after its build: without
# these it fails there, so the run stops here.
bus=${DBUS_SESSION_BUS_ADDRESS:?ci/os-services.sh setup names the session bus}
runtime=${XDG_RUNTIME_DIR:?ci/os-services.sh setup names the runtime folder}

# systemd-run --scope runs the suite as this user, in a transient scope whose
# limits are half the runner's. sudo resets the environment, so the suite gets
# only what is named here: the OS services' variables, and, when the caller
# set them, the DNS namespace's declared way (TESTING.md, `DnsNamespace`) and
# the temporary folder, since a test's files in a tmpfs count against the
# memory limit. Set empty, the first would fail every namespace's test.
exec sudo env "PATH=$PATH" "HOME=$HOME" \
  "DBUS_SESSION_BUS_ADDRESS=$bus" "XDG_RUNTIME_DIR=$runtime" \
  ${GOODFETCH_TEST_DNS_NAMESPACE:+"GOODFETCH_TEST_DNS_NAMESPACE=$GOODFETCH_TEST_DNS_NAMESPACE"} \
  ${TMPDIR:+"TMPDIR=$TMPDIR"} \
  "GOODFETCH_ORDER_SEED=$seed" GOODFETCH_DETECT_ASYNC_LEAKS=1 \
  "PYTEST_ADDOPTS=-p no:cacheprovider" CI=true \
  systemd-run --scope --quiet --same-dir \
  --uid="$(id -u)" --gid="$(id -g)" \
  --property="CPUQuota=$((cpus * 50))%" \
  --property="MemoryMax=$((memory_kib / 2))K" \
  -- just test pre-merge
