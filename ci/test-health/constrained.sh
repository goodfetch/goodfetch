#!/usr/bin/env bash
# The constrained/shuffled test-health pass (ADR 0064; spec #4188 / #4214):
# - Default mode (hosted/scheduled test-health): runs `just test pre-merge`
#   under `sudo systemd-run --scope` at half host CPU and memory with the
#   caller's `GOODFETCH_ORDER_SEED`, OS services (`DBUS_SESSION_BUS_ADDRESS`,
#   `XDG_RUNTIME_DIR`), and `GOODFETCH_DETECT_ASYNC_LEAKS=1`.
# - `--t3 [--dry-run]` mode (local T3 safety net on CCX53): draws a fresh
#   random 53-bit `GOODFETCH_ORDER_SEED` (unless set), enables Vitest
#   `detectAsyncLeaks` (`GOODFETCH_DETECT_ASYNC_LEAKS=1`), and runs under a
#   reduced rootless Linux `cgroup v2` budget (`systemd-run --user --scope`
#   CPUQuota + MemoryHigh, falling back to reduced explicit thread/job caps
#   when no user systemd bus is present — zero `sudo` required).
set -euo pipefail

t3_mode=false
dry_run=false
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
    *)
      echo "error: unknown option for ci/test-health/constrained.sh: $1" >&2
      exit 2
      ;;
  esac
done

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
  reduced_cpus=$((cpus / 2))
  ((reduced_cpus >= 2)) || reduced_cpus=2
  ((reduced_cpus <= 8)) || reduced_cpus=8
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
  if [[ -f target/docs-site/build/sitemap.xml ]]; then
    export GOODFETCH_DOCS_SITE_PREBUILT=1
  fi

  echo "T3 constrained/shuffled pass: GOODFETCH_ORDER_SEED=$seed GOODFETCH_DETECT_ASYNC_LEAKS=1 CPUQuota=${cpu_quota}% MemoryHigh=${reduced_mem_gb}G NEXTEST_TEST_THREADS=$reduced_cpus CARGO_BUILD_JOBS=$reduced_cpus"

  if $dry_run; then
    exit 0
  fi

  just_args=(test pre-merge)
  if [[ -n ${GOODFETCH_XTASK_BIN:-} ]]; then
    just_args=(xtask_bin="$GOODFETCH_XTASK_BIN" "${just_args[@]}")
  fi

  if [[ $(uname -s) == Linux ]] && command -v systemd-run >/dev/null 2>&1 &&
    systemd-run --user --scope --quiet \
      -p "CPUQuota=${cpu_quota}%" \
      -p "MemoryAccounting=yes" \
      -p "MemoryHigh=${reduced_mem_gb}G" \
      -- true 2>/dev/null; then
    exec systemd-run --user --scope --quiet --same-dir \
      -p "CPUQuota=${cpu_quota}%" \
      -p "MemoryAccounting=yes" \
      -p "MemoryHigh=${reduced_mem_gb}G" \
      -- just "${just_args[@]}"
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
