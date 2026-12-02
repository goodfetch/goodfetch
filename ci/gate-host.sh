#!/usr/bin/env bash
# Shared host resource-budget, cgroup v2 isolation, free-disk guard, and
# `quiet share` mutual-exclusion helpers for `ci/pre-merge.sh` and
# `ci/merge-pr.sh` (spec #4186, #4201; ADR 0135).
# Sourced, never run. Keeps to bash 3.2, which stock macOS runs.

# Default gate resource floors (spec #4186, #4201).
GATE_DEFAULT_CORES=12
GATE_DEFAULT_MIN_FREE_GB=65
GATE_QUIET_SHARE_LOCK_FILE="goodfetch-bench-host.lock"

# Detects host OS, logical CPU count, and physical memory (GiB).
gate_detect_host_capacity() {
  gate_host_os=$(uname -s)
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
}

# Computes dynamic CPU, RAM, and thread/job budgets from the host capacity and
# explicit overrides (`GOODFETCH_GATE_CORES`, `GOODFETCH_GATE_CPUS`,
# `GOODFETCH_GATE_MEMORY_HIGH_GB`), exporting `NEXTEST_TEST_THREADS` and
# `CARGO_BUILD_JOBS` while preserving `.config/nextest.toml` concurrency groups.
# Calls an explicitly passed prebuilt `xtask` binary (`gate_compute_budget
# [xtask_bin]`) when provided and falls back to the equivalent shell math when
# omitted (never reading an unverified ambient binary path; Spec #4301 / #4311).
gate_compute_budget() {
  local xtask_bin=${1:-} hc_out="" hc_args=()
  gate_detect_host_capacity

  if [[ -n ${GOODFETCH_GATE_CORES:-} ]] && { ! [[ $GOODFETCH_GATE_CORES =~ ^[0-9]+$ ]] || ((GOODFETCH_GATE_CORES < 1)); }; then
    echo "error: GOODFETCH_GATE_CORES must be a positive integer, not '$GOODFETCH_GATE_CORES'" >&2
    exit 2
  fi
  if [[ -n ${GOODFETCH_GATE_MEMORY_HIGH_GB:-} ]] && { ! [[ $GOODFETCH_GATE_MEMORY_HIGH_GB =~ ^[0-9]+$ ]] || ((GOODFETCH_GATE_MEMORY_HIGH_GB < 1)); }; then
    echo "error: GOODFETCH_GATE_MEMORY_HIGH_GB must be a positive integer, not '$GOODFETCH_GATE_MEMORY_HIGH_GB'" >&2
    exit 2
  fi

  if [[ -n $xtask_bin && -x $xtask_bin && -z ${GOODFETCH_GATE_HOST_SHELL_ONLY:-} ]]; then
    hc_args=(gate host-check --lock-held)
    [[ -z ${GOODFETCH_GATE_CORES:-} ]] || hc_args+=(--cores "$GOODFETCH_GATE_CORES")
    [[ -z ${GOODFETCH_GATE_CPUS:-} ]] || hc_args+=(--cpus "$GOODFETCH_GATE_CPUS")
    [[ -z ${GOODFETCH_GATE_MEMORY_HIGH_GB:-} ]] || hc_args+=(--memory-high-gb "$GOODFETCH_GATE_MEMORY_HIGH_GB")
    if hc_out=$("$xtask_bin" "${hc_args[@]}" 2>/dev/null); then
      local key val
      gate_cores="" gate_cpus="" gate_memory_high_gb="" gate_nextest_threads="" gate_cargo_jobs=""
      while IFS='=' read -r key val; do
        case "$key" in
          allocated_cpus) gate_cores=$val ;;
          allowed_cpus) gate_cpus=$val ;;
          memory_high_gib) gate_memory_high_gb=$val ;;
          nextest_test_threads) gate_nextest_threads=$val ;;
          cargo_build_jobs) gate_cargo_jobs=$val ;;
        esac
      done <<<"$hc_out"
      if [[ -n $gate_cores && -n $gate_cpus && -n $gate_memory_high_gb && -n $gate_nextest_threads && -n $gate_cargo_jobs ]]; then
        export NEXTEST_TEST_THREADS="$gate_nextest_threads"
        export CARGO_BUILD_JOBS="$gate_cargo_jobs"
        return 0
      fi
    fi
  fi

  gate_cores=${GOODFETCH_GATE_CORES:-$GATE_DEFAULT_CORES}
  if ((gate_cores > gate_total_cpus)); then
    gate_cores=$gate_total_cpus
  fi

  if [[ -n ${GOODFETCH_GATE_CPUS:-} ]]; then
    gate_cpus=$GOODFETCH_GATE_CPUS
  elif ((gate_cores == 1)); then
    gate_cpus="0"
  else
    gate_cpus="0-$((gate_cores - 1))"
  fi

  if [[ -n ${GOODFETCH_GATE_MEMORY_HIGH_GB:-} ]]; then
    gate_memory_high_gb=$GOODFETCH_GATE_MEMORY_HIGH_GB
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

  export NEXTEST_TEST_THREADS="$gate_nextest_threads"
  export CARGO_BUILD_JOBS="$gate_cargo_jobs"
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
# FD 8, failing closed with holder metadata if another benchmark or gate holds
# it. No-op when the parent launcher already holds it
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
  if ! perl -MFcntl=:flock -e '
    open(my $fh, ">>&=", 8) or die "error: quiet-share lock fd: $!\n";
    exit(flock($fh, LOCK_EX | LOCK_NB) ? 0 : 1);
  '; then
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
        -- env GOODFETCH_GATE_IN_CGROUP=1 "$BASH" "$script_path" "$@"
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
