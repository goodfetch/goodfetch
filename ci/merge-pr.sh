#!/usr/bin/env bash
# Merges a pull request on the local gate (AGENTS.md, "Merging"). GitHub
# Actions runs only the Release suite, so no required check can block a
# merge: this command is the lock instead. In a clean checkout of the pull
# request's head, which it first makes the merge of that head and the base's
# tip when the head lacks it (ADR 0135's amendment of 2026-11-17), with what
# `just codegen` writes on that merge when a conflict only in codegen's
# folders was settled or both sides touched a codegen input (its notes of
# 2026-11-26 and 2026-12-01, P5), it runs one gate and merges only when it passes.
# Which gate (ADR 0135's notes of 2026-11-26 and 2026-11-30, D2):
#   - `just pre-merge all`, the full gate, which starts with `just quick
#     all`'s lint and runs the Quick suite's tests in its Pre-merge suite,
#     only when the owner passes `--full`, whatever the change;
#   - `just pre-merge quick`, the `T1` quick gate (skipping `t2-suite`, `20x`
#     stress, and smoke journeys), when the owner passes `--quick=<reason>`,
#     whatever the change (mutually exclusive with `--full` and `--observe-t2`);
#   - otherwise `just pre-merge docs` when `xtask affected` finds the change
#     is documents alone (`gate=docs`), `just pre-merge quick` (`T1`) when no
#     test reads the change (`gate=quick`), and `just pre-merge t2` (`T2`
#     no-new-red ratchet mode, D2; pass `--observe-t2` during the initial
#     3-5 merge observation window) when a test reads the change (`gate=full`).
#     No branch name and no count of merges or of a spec's open sub-issues
#     picks the full gate.
# Every gate runs all its units on the gate host: it reads no hosted run of
# the pull-request workflow (ADR 0135's note of 2026-11-25).
# The gate's log and the merge's message name the gate that ran and why, and
# a quick merge of a change a test reads says what it did not run. Before the
# gate, `ci/t3-debt.sh` prints `N/10 merges since last green T3` (spec #4188;
# `--past-cap` is an advisory compatibility note recorded in the merge commit,
# not an enforced merge cap). It refuses to start a gate while the file system of
# the gate's `target/` has less free space than a gate's builds take (#1822)
# or, on Linux, a full gate whose stress run could not run a LazyFS power cut;
# keeps a failing gate's log and test results where no cleanup reaches them
# (#2087); and, still holding the gate's lock, removes the build units no
# gate read since the day before this one started (`xtask sweep-target`).
#
# The gate outlives its caller. The command starts itself again in a session
# of its own, with its output in a log the common folder keeps for 30 days
# (`goodfetch-gate-logs/`), and only follows that log: it prints what the gate
# writes and ends with the gate's exit status. Whatever stops the caller, or
# closes its output, leaves the gate running to its merge (a session restart
# killed one 1 h 47 in, on 2026-11-08). SIGTERM to the gate itself, the
# process the caller names and the lock holds, stops its steps and releases
# the lock.
set -euo pipefail

usage="usage: ci/merge-pr.sh <pull request number> [--past-cap] [--full] [--quick=<reason>] [--observe-t2] [--no-resume]"
# Only the command itself passes this, to start the gate: what names the
# gate's files, `<run>.log` and `<run>.status`.
run=""
if [[ ${1:-} == --detached ]]; then
  run=$2
  shift 2
fi
number=${1:?$usage}
shift
# The options as given, which the gate started below takes too: `--past-cap`
# (advisory compatibility note recorded in the merge message; no hard cap is
# enforced), `--full` (owner-only), `--quick=<reason>` (owner-only T1
# quick-gate override with mandatory reason recorded in the merge body),
# `--observe-t2` (T2 observation window ramp, 3-5 merges before switching T2 to
# blocking default; D2), and `--no-resume` (bypass Level 1 sub-block cache &
# Level 2 per-test journal).
options=("$@")
cap=()
full=""
quick=""
quick_reason=""
observe_t2=""
no_resume=""
for option in ${options[@]+"${options[@]}"}; do
  case $option in
    --past-cap) cap=(--past-cap) ;;
    --full) full=1 ;;
    --quick=*)
      quick_reason=${option#--quick=}
      if [[ -z "${quick_reason//[[:space:]]/}" ]]; then
        echo "error: --quick requires a non-empty reason (--quick=<reason>); $usage" >&2
        exit 2
      fi
      quick=1
      ;;
    --quick)
      echo "error: --quick requires a non-empty reason (--quick=<reason>); $usage" >&2
      exit 2
      ;;
    --observe-t2) observe_t2=1 ;;
    --no-resume) no_resume=1 ;;
    *)
      echo "error: $usage" >&2
      exit 2
      ;;
  esac
done
if [[ -n $full && -n $quick ]]; then
  echo "error: --full and --quick are mutually exclusive; $usage" >&2
  exit 2
fi
if [[ -n $quick && -n $observe_t2 ]]; then
  echo "error: --quick and --observe-t2 are mutually exclusive; $usage" >&2
  exit 2
fi
common=$(git rev-parse --path-format=absolute --git-common-dir)

if [[ -z $run ]]; then
  logs="$common/goodfetch-gate-logs"
  mkdir -p "$logs"
  find "$logs" -mindepth 1 -maxdepth 1 -type f -mtime +30 -exec rm -f {} +
  run="$logs/$(date -u +%Y%m%dT%H%M%SZ)-pr$number-$$"
  : >"$run.log"
  # The command substitution's shell ends at once, so nothing the caller
  # started is the gate's parent, and it runs no job control, so the gate is
  # no process group's leader and can start a session. A background command
  # starts with SIGINT and SIGQUIT ignored, and the caller's own may ignore
  # more; the gate's steps get what a foreground command gets, since a test
  # may depend on a default, and the gate's SIGTERM trap on an unignored one.
  gate=$(
    perl -MPOSIX -e '
      $SIG{$_} = "DEFAULT" for qw(HUP INT QUIT TERM PIPE);
      defined POSIX::setsid() or die "setsid: $!\n";
      exec { $ARGV[0] } @ARGV or die "exec $ARGV[0]: $!\n";
    ' "$0" --detached "$run" "$number" ${options[@]+"${options[@]}"} </dev/null >>"$run.log" 2>&1 &
    echo "$!"
  )
  echo "The gate is process $gate, in a session of its own: it goes on if this command stops, and \`kill $gate\` stops it. Its output is in $run.log"
  exec 3<"$run.log"
  while [[ ! -s "$run.status" ]] && kill -0 "$gate" 2>/dev/null; do
    cat <&3 || true
    sleep 1
  done
  cat <&3 || true
  if [[ ! -s "$run.status" ]]; then
    echo "error: the gate (process $gate) ended without giving an exit status; its output is in $run.log" >&2
    exit 1
  fi
  exit "$(cat "$run.status")"
fi

# Gate builds always disable Cargo incremental compilation so stale incremental
# caches in merge-gate can never balloon to tens of gigabytes / ENOSPC, while
# keeping the host fingerprint aligned with ci/gate-build-env.sh's default
# `CARGO_INCREMENTAL=0`.
export CARGO_INCREMENTAL=0
unset SCCACHE_ALLOW_INCREMENTAL

# Structured per-gate timing telemetry (`T-A0`, `M1`, ADR 0135): records every
# invocation (passed, failed, pre-filter rejected, or stopped) into a shared
# JSON Lines log using additive schema v2 so `xtask budgets --timings` reports
# all-attempts and passed-only latency distributions and complete start/end
# offset attribution without survivor bias.
timings_file=${GOODFETCH_GATE_TIMINGS:-$common/goodfetch-gate-timings.jsonl}
timing_events="$run.timing.tsv"
export GOODFETCH_GATE_TIMING_FILE="$timing_events"
request_started_epoch=$(date -u +%s)
phase_cursor=$request_started_epoch
active_span_kind=""
active_span_name=""
active_span_started=""
pre_filter_seconds=0
lock_wait_seconds=0
lock_wait_started=""
head=""
gate="read-pr"
verdict_epoch=""
merged_pr=""
gate_target_pool_slot_key=""
gate_target_pool_outcome=""
gate_target_pool_slots_active=""
gate_target_pool_free_gb_before=""
gate_target_pool_mtimes_restored=""
recorded_target_pool_slot_key=""
recorded_target_pool_outcome=""
recorded_target_pool_slots_active=""
recorded_target_pool_free_gb_before=""
recorded_target_pool_mtimes_restored=""
gate_mode="standard"
if [[ -n $full ]]; then
  gate_mode="full"
elif [[ -n $quick ]]; then
  gate_mode="quick"
elif [[ -n $observe_t2 ]]; then
  gate_mode="observe-t2"
fi

cargo_wrap_dir=""
setup_cargo_timing_wrapper() {
  local real_cargo
  real_cargo=$(command -v cargo || true)
  [[ -n $real_cargo && -x $real_cargo ]] || return 0
  cargo_wrap_dir="$run.bin"
  mkdir -p "$cargo_wrap_dir"
  cat >"$cargo_wrap_dir/cargo" <<WRAPPER
#!/usr/bin/env bash
real_cargo=$(printf '%q' "$real_cargo")
if [[ -z \${GOODFETCH_GATE_TIMING_FILE:-} ]]; then
  exec "\$real_cargo" "\$@"
fi
label=""
for arg in "\$@"; do
  case \$arg in
    --version | -V)
      exec "\$real_cargo" "\$@"
      ;;
    +* | -*)
      continue
      ;;
    *)
      label=\$arg
      break
      ;;
  esac
done
if [[ \$label == run ]]; then
  prev=""
  for arg in "\$@"; do
    if [[ \$prev == --bin ]]; then
      label="run:\$arg"
      break
    fi
    prev=\$arg
  done
fi
[[ -n \$label ]] || label="cargo"
t0=\$(date -u +%s)
rc=0
"\$real_cargo" "\$@" || rc=\$?
t1=\$(date -u +%s)
dur=\$((t1 - t0))
((dur >= 0)) || dur=0
printf 'cargo_build\t%s\t%s\t%s\t%s\t%s\n' "\$label" "\$dur" "\$rc" "\$t0" "\$t1" >>"\$GOODFETCH_GATE_TIMING_FILE" || true
exit "\$rc"
WRAPPER
  chmod +x "$cargo_wrap_dir/cargo"
  export PATH="$cargo_wrap_dir:$PATH"
}
setup_cargo_timing_wrapper

record_timing_event() {
  if [[ -n ${GOODFETCH_GATE_TIMING_FILE:-} ]]; then
    if [[ $# -ge 7 && -n ${7:-} ]]; then
      printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$5" "$6" "$7" >>"$GOODFETCH_GATE_TIMING_FILE" || true
    else
      printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$5" "$6" >>"$GOODFETCH_GATE_TIMING_FILE" || true
    fi
  fi
}

span_begin() {
  active_span_kind=$1
  active_span_name=$2
  active_span_started=$phase_cursor
}

span_end() {
  local rc=${1:-0} ended dur
  [[ -n $active_span_name ]] || return 0
  ended=$(date -u +%s)
  dur=$((ended - active_span_started))
  ((dur >= 0)) || dur=0
  record_timing_event "$active_span_kind" "$active_span_name" "$dur" "$rc" "$active_span_started" "$ended"
  phase_cursor=$ended
  active_span_kind=""
  active_span_name=""
  active_span_started=""
}

capture_target_pool_telemetry() {
  if [[ -z $recorded_target_pool_slot_key && -n ${gate_target_pool_slot_key:-} ]]; then
    recorded_target_pool_slot_key=$gate_target_pool_slot_key
    recorded_target_pool_outcome=${gate_target_pool_outcome:-}
    recorded_target_pool_slots_active=${gate_target_pool_slots_active:-}
    recorded_target_pool_free_gb_before=${gate_target_pool_free_gb_before:-}
    recorded_target_pool_mtimes_restored=${gate_target_pool_mtimes_restored:-0}
  elif [[ -n ${gate_target_pool_mtimes_restored:-} && ${gate_target_pool_mtimes_restored:-} =~ ^[0-9]+$ ]]; then
    recorded_target_pool_mtimes_restored=$((${recorded_target_pool_mtimes_restored:-0} + gate_target_pool_mtimes_restored))
  fi
}

record_gate_timing() {
  local exit_status=$1 ended_epoch verdict_at request_to_verdict recorded_at gate_label head_label
  ended_epoch=$(date -u +%s)
  if [[ -n $lock_wait_started ]]; then
    lock_wait_seconds=$((lock_wait_seconds + ended_epoch - lock_wait_started))
    lock_wait_started=""
  fi
  verdict_at=${verdict_epoch:-$ended_epoch}
  request_to_verdict=$((verdict_at - request_started_epoch))
  ((request_to_verdict >= 0)) || request_to_verdict=0
  recorded_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  gate_label=${gate:-read-pr}
  head_label=${head:-unknown}
  mkdir -p "$(dirname "$timings_file")" 2>/dev/null || true
  perl -MFcntl=:flock -e '
    use strict;
    use warnings;
    my ($out, $events, $recorded_at, $pr, $head, $gate, $mode, $exit_status,
        $pre_filter, $lock_wait, $request_to_verdict, $req_start,
        $tp_key, $tp_outcome, $tp_mtimes, $tp_slots, $tp_free_gb) = @ARGV;
    sub jstr {
      my ($s) = @_;
      $s =~ s/\\/\\\\/g;
      $s =~ s/"/\\"/g;
      $s =~ s/\n/\\n/g;
      $s =~ s/\r/\\r/g;
      $s =~ s/\t/\\t/g;
      return qq{"$s"};
    }
    sub offset_fields {
      my ($start_epoch, $end_epoch, $req_start_epoch) = @_;
      return "" unless defined $start_epoch && defined $end_epoch
        && $start_epoch =~ /^\d+$/ && $end_epoch =~ /^\d+$/
        && $req_start_epoch =~ /^\d+$/;
      my $s = $start_epoch - $req_start_epoch;
      $s = 0 if $s < 0;
      my $e = $end_epoch - $req_start_epoch;
      $e = $s if $e < $s;
      return sprintf(qq{,"start_offset_seconds":%d,"end_offset_seconds":%d}, $s, $e);
    }
    sub span_json {
      my ($name, $cat, $dur, $rc, $start_epoch, $end_epoch, $req_start_epoch) = @_;
      my $cat_part = (defined $cat && $cat ne "") ? sprintf(qq{,"category":%s}, jstr($cat)) : "";
      my $off_part = offset_fields($start_epoch, $end_epoch, $req_start_epoch);
      return sprintf(
        qq{{"name":%s%s,"duration_seconds":%d,"exit_status":%d%s}},
        jstr($name), $cat_part, $dur + 0, $rc + 0, $off_part
      );
    }
    my ($compile, $link, $compat) = (0, 0, 0);
    my (@steps, @substeps, @phases, @lead_in, @tail, @cargo_builds);
    if (-f $events && open my $efh, "<", $events) {
      while (my $line = <$efh>) {
        chomp $line;
        my ($kind, $name, $dur, $rc, $t0, $t1, $extra) = split /\t/, $line, 7;
        next unless defined $rc && $dur =~ /^\d+$/ && $rc =~ /^-?\d+$/;
        if ($kind eq "step") {
          my $off = offset_fields($t0, $t1, $req_start);
          my $cg = (defined $extra && $extra =~ /^\{.*\}$/) ? $extra : "null";
          push @steps, sprintf(
            qq{{"name":%s,"duration_seconds":%d,"exit_status":%d%s,"cgroup":%s}},
            jstr($name), $dur, $rc, $off, $cg
          );
          if ($name =~ /^(?:msrv|fuzz-check|sdk-features)$/) {
            $compile += $dur;
          } elsif ($name eq "compat" || $name eq "compat-check") {
            $compat += $dur;
          }
        } elsif ($kind eq "substep") {
          push @substeps, span_json($name, undef, $dur, $rc, $t0, $t1, $req_start);
          if ($name eq "xtask-compat" || $name eq "compat-check") {
            $compat += $dur;
          } elsif ($name =~ /^(?:clippy|clippy-excluded|xtask|fuzz-check|msrv)$/) {
            $compile += $dur;
          }
        } elsif ($kind eq "phase") {
          my $phase_name = (defined $extra && $extra ne "") ? $extra : $name;
          push @phases, span_json($phase_name, $name, $dur, $rc, $t0, $t1, $req_start);
          if ($name eq "compile") {
            $compile += $dur;
          } elsif ($name eq "link") {
            $link += $dur;
          } elsif ($name eq "compat") {
            $compat += $dur;
          }
        } elsif ($kind eq "lead_in") {
          push @lead_in, span_json($name, undef, $dur, $rc, $t0, $t1, $req_start);
        } elsif ($kind eq "tail") {
          push @tail, span_json($name, undef, $dur, $rc, $t0, $t1, $req_start);
        } elsif ($kind eq "cargo_build") {
          push @cargo_builds, span_json($name, undef, $dur, $rc, $t0, $t1, $req_start);
        }
      }
      close $efh;
    }
    my $outcome = ($exit_status == 0) ? "pass" : "fail";
    my $steps_json = "[" . join(",", @steps) . "]";
    my $substeps_json = "[" . join(",", @substeps) . "]";
    my $phases_json = "[" . join(",", @phases) . "]";
    my $lead_in_json = "[" . join(",", @lead_in) . "]";
    my $tail_json = "[" . join(",", @tail) . "]";
    my $cargo_builds_json = "[" . join(",", @cargo_builds) . "]";
    my $target_pool_json = "null";
    if (defined $tp_key && $tp_key ne ""
        && defined $tp_outcome && $tp_outcome =~ /^(?:hit|seed-hit|miss|evicted|degraded-single)$/
        && defined $tp_slots && $tp_slots =~ /^\d+$/
        && defined $tp_free_gb && $tp_free_gb =~ /^\d+$/) {
      my $tp_mtimes_num = (defined $tp_mtimes && $tp_mtimes =~ /^\d+$/) ? ($tp_mtimes + 0) : 0;
      $target_pool_json = sprintf(
        qq{{"slot_key":%s,"outcome":%s,"mtimes_restored":%d,"slots_active":%d,"free_gb_before":%d}},
        jstr($tp_key), jstr($tp_outcome), $tp_mtimes_num, $tp_slots + 0, $tp_free_gb + 0
      );
    }
    my $json = sprintf(
      qq{{"schema_version":2,"recorded_at":%s,"pr":%d,"head":%s,"gate":%s,"mode":%s,"outcome":%s,"exit_status":%d,"pre_filter_seconds":%d,"lock_wait_seconds":%d,"compile_seconds":%d,"link_seconds":%d,"compat_check_seconds":%d,"request_to_verdict_seconds":%d,"steps":%s,"substeps":%s,"phases":%s,"lead_in":%s,"tail":%s,"cargo_builds":%s,"target_pool":%s}\n},
      jstr($recorded_at), $pr + 0, jstr($head), jstr($gate), jstr($mode), jstr($outcome),
      $exit_status + 0, $pre_filter + 0, $lock_wait + 0, $compile + 0,
      $link + 0, $compat + 0, $request_to_verdict + 0, $steps_json,
      $substeps_json, $phases_json, $lead_in_json, $tail_json, $cargo_builds_json,
      $target_pool_json
    );
    if (open my $fh, "+>>", $out) {
      flock($fh, LOCK_EX);
      seek($fh, 0, 0);
      my (@legacy_v1, @kept_v2);
      while (my $existing = <$fh>) {
        next if $existing =~ /^\s*$/;
        if ($existing =~ /"schema_version"\s*:\s*2\b/) {
          push @kept_v2, $existing;
        } else {
          push @legacy_v1, $existing;
        }
      }
      if (@legacy_v1) {
        my $archive = $out;
        if ($archive =~ /\.jsonl$/) {
          $archive =~ s/\.jsonl$/.v1.jsonl/;
        } else {
          $archive .= ".v1.jsonl";
        }
        my $archived = 0;
        if (open my $afh, ">>", $archive) {
          if (flock($afh, LOCK_EX) && print($afh @legacy_v1) && close($afh)) {
            $archived = 1;
          } else {
            close $afh;
          }
        }
        if ($archived) {
          truncate($fh, 0);
          seek($fh, 0, 0);
          print $fh @kept_v2;
        }
      }
      seek($fh, 0, 2);
      print $fh $json;
      close $fh;
    }
  ' "$timings_file" "$timing_events" "$recorded_at" "$number" "$head_label" \
    "$gate_label" "$gate_mode" "$exit_status" "$pre_filter_seconds" "$lock_wait_seconds" \
    "$request_to_verdict" "$request_started_epoch" \
    "${recorded_target_pool_slot_key:-}" "${recorded_target_pool_outcome:-}" \
    "${recorded_target_pool_mtimes_restored:-}" "${recorded_target_pool_slots_active:-}" \
    "${recorded_target_pool_free_gb_before:-}" 2>/dev/null || true
  rm -f "$timing_events"
}

# Compact structured failure summary written alongside `<run>.log` and
# `<run>.status` on any non-zero gate exit so callers (`merger` / fix workers)
# get failed step names, failing test names, and the last 40 lines of each
# failed step log without manual log diving.
write_failure_summary() {
  local exit_status=$1 summary="$run.summary.txt" wt="${worktree:-}"
  local failed_steps=() kind name _dur rc _rest step_log line entry step_name
  if [[ -f $timing_events ]]; then
    while IFS=$'\t' read -r kind name _dur rc _rest; do
      if [[ $kind == step && $rc =~ ^-?[0-9]+$ && $rc != 0 ]]; then
        failed_steps+=("$name (exit $rc)")
      fi
    done <"$timing_events"
  fi
  {
    echo "pr: #$number"
    echo "head: ${head:-unknown}"
    echo "gate: ${gate:-read-pr}"
    echo "exit_status: $exit_status"
    echo "log: $run.log"
    echo ""
    echo "failed_steps:"
    if ((${#failed_steps[@]} > 0)); then
      printf '  - %s\n' "${failed_steps[@]}"
    else
      echo "  (none recorded)"
    fi
    echo ""
    echo "failing_tests:"
    local test_names=""
    local log_sources=()
    if [[ -n $wt && -d $wt/target/steps ]]; then
      while IFS= read -r step_log; do
        log_sources+=("$step_log")
      done < <(find "$wt/target/steps" -maxdepth 2 -type f -name '*.log' 2>/dev/null | sort)
    fi
    [[ -f $run.log ]] && log_sources+=("$run.log")
    if ((${#log_sources[@]} > 0)); then
      test_names=$(
        perl -ne '
          if (/^\s*(?:TRY\s+\d+\s+)?(?:FAIL|TIMEOUT|LEAK|LEAK-FAIL|SIGKILL|ABORT|EXECFAIL)\s+\[[^\]]*\]\s+(?:\[\s*\d+\/\s*\d+\]\s+)?(?:\(\s*\d+\/\s*\d+\)\s+)*(\S+\s+\S+)/) { print "$1\n"; }
          elsif (/^\s*test\s+(\S+)\s+\.\.\.\s+FAILED\b/) { print "$1\n"; }
          elsif (/^\s*FAILED\s+(\S+::\S+)/) { print "$1\n"; }
          elsif (/^\s*FAIL\s+(\S+\.(?:test|spec)\.[jt]sx?)/) { print "$1\n"; }
        ' "${log_sources[@]}" 2>/dev/null | LC_ALL=C sort -u | head -n 50 || true
      )
    fi
    if [[ -n $test_names ]]; then
      while IFS= read -r line; do
        echo "  - $line"
      done <<<"$test_names"
    else
      echo "  (none detected)"
    fi
    local wrote_step_tail=0
    if ((${#failed_steps[@]} > 0)) && [[ -n $wt && -d $wt/target/steps ]]; then
      for entry in "${failed_steps[@]}"; do
        step_name=${entry%% *}
        step_log="$wt/target/steps/$step_name.log"
        if [[ -f $step_log ]]; then
          echo ""
          echo "=== step log: $step_name (last 40 lines) ==="
          tail -n 40 "$step_log" || true
          wrote_step_tail=1
        fi
      done
    fi
    if ((wrote_step_tail == 0)) && [[ -f $run.log ]]; then
      echo ""
      echo "=== gate log (last 40 lines) ==="
      tail -n 40 "$run.log" || true
    fi
  } >"$summary" 2>/dev/null || true
  if [[ -s $summary ]]; then
    echo "Structured failure summary: $summary" >&2
  fi
}

# The gate's end, however it comes: after a gate that ran, pass or fail, and
# before the lock is released, the build units no gate read since the day
# before this gate started go, which `relatime` keeps telling apart
# (xtask/src/sweep_target.rs). The sweep takes the start itself, so the gate's
# own reads stay however long it ran. A head from before the command only
# warns. The exit status comes last, as the caller ends on it.
started=""
locked=""
gate_xtask_bin=""
run_gate_xtask() {
  if [[ -n $gate_xtask_bin ]]; then
    (cd "$worktree" && "$gate_xtask_bin" "$@") 8>&-
  else
    (cd "$worktree" && cargo run --quiet --locked --bin xtask -- "$@") 8>&-
  fi
}
prune_stale_incremental() {
  local target_dir=""
  if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
    if [[ $CARGO_TARGET_DIR == /* ]]; then
      target_dir=$CARGO_TARGET_DIR
    elif [[ -n ${worktree:-} ]]; then
      target_dir="$worktree/$CARGO_TARGET_DIR"
    else
      target_dir=$CARGO_TARGET_DIR
    fi
  elif [[ -n ${worktree:-} ]]; then
    target_dir="$worktree/target"
  else
    return 0
  fi
  if [[ -d "$target_dir/debug/incremental" ]]; then
    rm -rf "$target_dir/debug/incremental"
  fi
}
on_exit() {
  local status=$?
  trap '' TERM HUP INT
  if [[ -n $active_span_name ]]; then
    span_end "$status"
  fi
  if ((status != 0)); then
    write_failure_summary "$status"
  fi
  if [[ -n $started ]]; then
    local sweep_t0 sweep_t1 sweep_rc=0 sweep_dur
    local on_merge_out="" on_merge_k="" on_merge_v="" seed_dir="" slots_remaining=""
    sweep_t0=$phase_cursor
    prune_stale_incremental || true
    run_gate_xtask sweep-target --read-since "$started" --leave competitors --leave miri --leave loom || {
      sweep_rc=$?
      echo "warning: the gate's target/ was not swept" >&2
    }
    local cache_gc_records=""
    if [[ -x $worktree/ci/gate-records.sh ]]; then
      cache_gc_records=$(cd "$worktree" && ci/gate-records.sh) || cache_gc_records=""
    else
      cache_gc_records="$common/goodfetch-gate-runs"
    fi
    if [[ -n $cache_gc_records ]]; then
      run_gate_xtask gate cache-gc --records "$cache_gc_records" --max-age-hours 48 --max-gib 2 >/dev/null ||
        echo "warning: the gate's sub-block cache was not garbage-collected" >&2
    fi
    if [[ -n $merged_pr && -n ${gate_target_slot_key:-} ]]; then
      if on_merge_out=$(gate_target_pool_run on-merge --worktree "$worktree" --key "$gate_target_slot_key"); then
        while IFS='=' read -r on_merge_k on_merge_v; do
          case "$on_merge_k" in
            seed_dir) seed_dir=$on_merge_v ;;
            slots_remaining) slots_remaining=$on_merge_v ;;
          esac
        done <<<"$on_merge_out"
        if [[ -n $seed_dir && -x "$seed_dir/debug/xtask" ]]; then
          gate_xtask_bin="$seed_dir/debug/xtask"
        fi
      else
        echo "warning: target-pool on-merge failed for $gate_target_slot_key" >&2
      fi
    fi
    if [[ -n ${gate_target_slot_key:-} && $slots_remaining != 0 ]]; then
      gate_target_pool_run sweep --worktree "$worktree" ||
        echo "warning: target-pool parked-slot sweep failed" >&2
      if [[ ${recorded_target_pool_outcome:-} == evicted || ${recorded_target_pool_outcome:-} == degraded-single ]]; then
        gate_target_pool_run prune-closed --worktree "$worktree" >/dev/null 2>&1 || true
      fi
    fi
    sweep_t1=$(date -u +%s)
    sweep_dur=$((sweep_t1 - sweep_t0))
    ((sweep_dur >= 0)) || sweep_dur=0
    record_timing_event tail sweep-target "$sweep_dur" "$sweep_rc" "$sweep_t0" "$sweep_t1"
    phase_cursor=$sweep_t1
  fi
  record_gate_timing "$status"
  [[ -z $cargo_wrap_dir ]] || rm -rf "$cargo_wrap_dir"
  if declare -F gate_release_quiet_share_lock >/dev/null 2>&1; then
    gate_release_quiet_share_lock
  fi
  [[ -z $locked ]] || gate_worktree_unlock
  echo "$status" >"$run.status"
  if ((status == 0)) && [[ -n $merged_pr && -n ${GOODFETCH_POST_MERGE_HOOK:-} && -x ${GOODFETCH_POST_MERGE_HOOK} ]]; then
    "${GOODFETCH_POST_MERGE_HOOK}" </dev/null >/dev/null 2>&1 8>&- &
  fi
}
trap on_exit EXIT

# Stops the gate's steps, waits for them, so the lock outlives them, and skips
# the sweep: the gate was asked to stop. `just pre-merge` stops the steps it
# runs beside, in process groups of their own, as it ends.
steps=""
stop() {
  trap '' TERM HUP INT
  started=""
  echo "The gate was told to stop: stopping its steps"
  if [[ -n $steps ]]; then kill -TERM -- "-$steps" 2>/dev/null || true; fi
  wait || true
  exit 143
}
trap stop TERM HUP INT

# The issues of a list, one number a line, as `#<n> #<m>`, or `none`.
issues() {
  local issue listed=()
  for issue in $1; do listed+=("#$issue"); done
  echo "${listed[*]:-none}"
}

# Refuses a pull request whose merge would close other issues than its
# body's `Closes #<n>` lines name (ADR 0135's note of 2026-11-22): GitHub
# closes every issue a closing keyword of the body names, prose included, or
# that someone linked by hand, and its list holds none that a commit's closing
# keyword names (#2241 closed an unbuilt ticket that a sentence named; the
# `Fixes` lines of #2223's commits closed nothing, for a reason not
# established). It compares three lists: what GitHub says
# the merge closes, read whole, page after page; the body's lines that hold
# `Closes #<n>` alone, after an optional list marker, so a batch's `Part of
# #<n>` lines name nothing; and the issues a closing keyword names in the
# messages of the commits the head holds and the base does not. On a base
# that is not the default branch GitHub closes nothing, and it checks
# nothing.
said_off_default=""
check_closing_lines() {
  local query filter answer kind value closes="" named="" commits="" faults="" issue
  local closing_line='^[[:space:]]*(([-*+]|[0-9]+[.)])[[:space:]]+)?Closes #([0-9]+)[[:space:]]*$'
  read -r -d '' query <<'GRAPHQL' || true
query($owner: String!, $name: String!, $pr: Int!, $endCursor: String) {
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name }
    pullRequest(number: $pr) {
      body
      closingIssuesReferences(first: 100, after: $endCursor) { pageInfo { hasNextPage endCursor } nodes { number } }
    }
  }
}
GRAPHQL
  # Each page repeats the default branch and the body, which only add to
  # lists of their own.
  read -r -d '' filter <<'JQ' || true
.data.repository
| "default\t\(.defaultBranchRef.name)",
  (.pullRequest.closingIssuesReferences.nodes[] | "closes\t\(.number)"),
  (.pullRequest.body | split("\n")[] | "body\t\(.)")
JQ
  if ! answer=$(gh api graphql --paginate -F owner='{owner}' -F name='{repo}' -F pr="$number" -f query="$query" --jq "$filter"); then
    echo "error: what pull request #$number's merge closes could not be read from GitHub, so nothing says whether its \`Closes\` lines name it; run the command again" >&2
    exit 1
  fi
  local default=""
  while IFS=$'\t' read -r kind value; do
    value=${value%$'\r'}
    case $kind in
      default) default=$value ;;
      closes) closes+="$value"$'\n' ;;
      body) if [[ $value =~ $closing_line ]]; then named+="${BASH_REMATCH[3]}"$'\n'; fi ;;
    esac
  done <<<"$answer"
  if [[ -z $default ]]; then
    echo "error: the repository's default branch could not be read from GitHub, so nothing says whether pull request #$number's merge closes any issue; run the command again" >&2
    exit 1
  fi
  if [[ $base != "$default" ]]; then
    # Said once, though a gate that waited reads its pull request twice.
    if [[ $said_off_default != "$base" ]]; then
      echo "Pull request #$number's base, $base, is not the repository's default branch, $default: GitHub closes no issue on a merge there, so the gate checks no \`Closes\` line"
      said_off_default=$base
    fi
    return
  fi
  local messages
  messages=$(git log --format=%B "origin/$base..$head")
  commits=$(grep -oiE '(^|[^[:alnum:]_])(close[sd]?|fix(e[sd])?|resolve[sd]?)(:[[:space:]]*|[[:space:]]+)#[0-9]+' <<<"$messages" |
    grep -oE '[0-9]+$' || true)
  closes=$(sort -nu <<<"$closes" | sed '/^$/d')
  named=$(sort -nu <<<"$named" | sed '/^$/d')
  commits=$(sort -nu <<<"$commits" | sed '/^$/d')
  for issue in $closes; do
    grep -qx "$issue" <<<"$named" ||
      faults+="  #$issue: GitHub closes it, but no \`Closes #$issue\` line names it (a closing keyword in prose, or a link made by hand; only a line \`Closes #$issue\` alone, after an optional list marker, names it): reword or unlink it, or add the line"$'\n'
  done
  for issue in $named; do
    grep -qx "$issue" <<<"$closes" ||
      faults+="  #$issue: a \`Closes #$issue\` line names it, but GitHub does not close it: mend the line, or remove it"$'\n'
  done
  for issue in $commits; do
    grep -qx "$issue" <<<"$named" ||
      faults+="  #$issue: a closing keyword of a commit message names it, but no \`Closes #$issue\` line does (as in #2223, whose commits' \`Fixes\` lines closed nothing): add the line, or reword the commit"$'\n'
  done
  if [[ -n $faults ]]; then
    {
      echo "error: the issues pull request #$number's merge closes are not those its \`Closes\` lines name, so the gate merges nothing (ADR 0135's note of 2026-11-22):"
      echo "  GitHub closes on merge: $(issues "$closes")"
      echo "  \`Closes\` lines of the body: $(issues "$named")"
      echo "  Closing keywords of its commits: $(issues "$commits")"
      printf '%s' "$faults"
    } >&2
    exit 1
  fi
}

# Builds the xtask binary for the given checkout folder so pre-lock filter
# checks, codegen-input detection, and base-merge codegen do not repeatedly
# invoke `cargo run --bin xtask` (`H11`, Spec H-C). Never reads ambient
# `GOODFETCH_XTASK_BIN` (Spec #4301 / #4311) and returns 1 immediately when the
# checkout has no `xtask/Cargo.toml` (e.g. synthetic test fixtures).
build_xtask_in() {
  local dir=$1
  [[ -f "$dir/xtask/Cargo.toml" ]] || return 1
  local target_dir="${CARGO_TARGET_DIR:-$dir/target}"
  (cd "$dir" && cargo build --quiet --locked --bin xtask) 8>&- || return 1
  local candidate="$target_dir/debug/xtask"
  if [[ ! -x $candidate && -x "$candidate.exe" ]]; then
    candidate="$candidate.exe"
  fi
  if [[ -x $candidate ]]; then
    printf '%s\n' "$candidate"
    return 0
  fi
  return 1
}

# Prints the folders `xtask codegen` owns, one a line, as the checkout in the
# current folder's xtask names them: codegen writes every file in them and
# removes any other, so they hold its output alone.
codegen_folders() {
  local bin="${1:-}"
  if [[ -n $bin && -x $bin ]]; then
    "$bin" codegen --folders 8>&-
  elif bin=$(build_xtask_in "$PWD" 2>/dev/null); then
    "$bin" codegen --folders 8>&-
  else
    cargo run --quiet --locked --bin xtask -- codegen --folders 8>&-
  fi
}

# Prints each repository-relative path on stdin that is an input of
# `xtask codegen`, one a line, as the checkout in the current folder's xtask
# names them (ADR 0135's note of 2026-11-29).
codegen_matching_inputs() {
  local bin="${1:-}"
  if [[ -n $bin && -x $bin ]]; then
    "$bin" codegen --matching-inputs 8>&-
  elif bin=$(build_xtask_in "$PWD" 2>/dev/null); then
    "$bin" codegen --matching-inputs 8>&-
  else
    cargo run --quiet --locked --bin xtask -- codegen --matching-inputs 8>&-
  fi
}

# Prints each of the paths `$1` gives, one a line, that lies in none of the
# folders `$2` gives, one a line.
outside_folders() {
  local path folder inside
  while IFS= read -r path; do
    [[ -n $path ]] || continue
    inside=""
    while IFS= read -r folder; do
      if [[ -n $folder && $path == "$folder"/* ]]; then
        inside=1
        break
      fi
    done <<<"$2"
    [[ -n $inside ]] || echo "$path"
  done <<<"$1"
}

# Prints the tree `$1` with each path `$2` gives, one a line, as the base's
# tip has it, or without it when the tip has none; fails on a path the tip
# holds as anything but a file or a link. Settles conflicts in codegen's
# folders, which `just codegen` then writes again (merge_the_bases_tip).
take_the_bases_side() (
  index=$(mktemp -d) || exit 1
  trap 'rm -rf "$index"' EXIT
  export GIT_INDEX_FILE=$index/index
  git read-tree "$1" || exit 1
  while IFS= read -r path; do
    [[ -n $path ]] || continue
    entry=$(git ls-tree "origin/$base" -- "$path") || exit 1
    if [[ -z $entry ]]; then
      git update-index --force-remove -- "$path" || exit 1
      continue
    fi
    read -r mode type object _ <<<"$entry"
    [[ $type == blob ]] || exit 1
    git update-index --add --cacheinfo "$mode,$object,$path" || exit 1
  done <<<"$2"
  git write-tree
)

# Reads the pull request, its state, head, base, head branch and title, and
# refuses one the gate cannot merge: closed, a draft,
# moved while it was read, whose merge would close other issues than its
# `Closes` lines name, or in conflict with its base's tip outside the
# folders `xtask codegen` owns. A head without that tip leaves in
# `with_base` the tree of its merge with it, which the gate commits,
# regenerates and gates (merge_the_bases_tip), and in `settled` the paths
# in codegen's folders whose conflict it settled with the base's side; one
# that holds it leaves both empty.
read_pull_request() {
  IFS=$'\t' read -r state draft head base branch title < <(
    gh pr view "$number" --json state,isDraft,headRefOid,baseRefName,headRefName,title \
      --jq '[.state, (.isDraft | tostring), .headRefOid, .baseRefName, .headRefName, .title] | @tsv'
  )
  if [[ $state != OPEN ]]; then
    echo "error: pull request #$number is $state, not open" >&2
    exit 1
  fi
  if [[ $draft != false ]]; then
    echo "error: pull request #$number is a draft; mark it ready first" >&2
    exit 1
  fi

  git fetch --quiet origin "$base"
  git fetch --quiet origin main
  "$(dirname "$0")/t3-debt.sh" status --ref origin/main || true
  git fetch --quiet origin "pull/$number/head"
  if [[ $(git rev-parse FETCH_HEAD) != "$head" ]]; then
    echo "error: pull request #$number moved while it was read; run the command again" >&2
    exit 1
  fi
  check_closing_lines
  # The gate tests what lands on the base: the head itself when it holds the
  # base's tip, else the merge of the two, so its verdict holds either way
  # (the owner's decision of 2026-11-17, ADR 0135).
  # A conflict only in what `xtask codegen` writes is settled with the base's
  # side, which the gate's `just codegen` then writes again; any other
  # conflict is the author's to resolve (ADR 0135's note of 2026-11-26).
  with_base=""
  settled=""
  if ! git merge-base --is-ancestor "origin/$base" "$head"; then
    local merged status=0 folders outside
    merged=$(git -c core.quotePath=false merge-tree --write-tree --name-only --no-messages "$head" "origin/$base") || status=$?
    case $status in
      0) with_base=${merged%%$'\n'*} ;;
      1)
        settled=${merged#*$'\n'}
        if ! folders=$(codegen_folders); then
          echo "error: \`xtask codegen --folders\` failed, so the gate cannot tell whether pull request #$number's conflict with the tip of $base is only in what codegen writes" >&2
          exit 1
        fi
        outside=$(outside_folders "$settled" "$folders")
        if [[ -n $outside ]] || ! with_base=$(take_the_bases_side "${merged%%$'\n'*}" "$settled"); then
          echo "error: pull request #$number conflicts with the tip of $base; merge $base into it and resolve the conflict" >&2
          [[ -z $outside ]] || echo "  ${outside//$'\n'/$'\n'  }" >&2
          exit 1
        fi
        echo "Pull request #$number conflicts with the tip of $base only in what \`xtask codegen\` writes; the gate takes the tip's side there and writes it again:"
        echo "  ${settled//$'\n'/$'\n'  }"
        ;;
      *)
        echo "error: git could not merge pull request #$number with the tip of $base" >&2
        exit 1
        ;;
    esac
  fi
}
# Pre-lock pre-filter (spec #4185, issue 4196): verifies sign-offs, commit
# messages, floor-guard, and commit secret scans against the pull request head
# before acquiring the exclusive merge worktree lock, so pushes that bypassed
# local hooks fail immediately without stalling the merge queue. When the pull
# request modifies floor-guard or ratchet checker sources
# (`xtask/src/floor_guard.rs`, `xtask/src/floor_guard/`, `xtask/src/register.rs`,
# `xtask/src/register/`, `xtask/src/known_failures.rs`, or
# `xtask/src/quarantine.rs`), `floor-guard` is deferred from `origin/main`'s
# pre-lock check to the merged gate worktree (where it still runs
# unconditionally with the PR's updated rules).
pre_lock_filter() {
  local check failed=() started_filter defer_floor_guard=false pre_lock_xtask=""
  local -a just_args=()
  gate="pre-filter"
  started_filter=$(date -u +%s)
  pre_lock_xtask=$(build_xtask_in "$PWD" 2>/dev/null || true)
  if [[ -n $pre_lock_xtask ]]; then
    just_args=(xtask_bin="$pre_lock_xtask")
  fi
  if [[ -n $(git diff --name-only "origin/$base...$head" -- \
    xtask/src/floor_guard.rs \
    xtask/src/floor_guard/ \
    xtask/src/register.rs \
    xtask/src/register/ \
    xtask/src/known_failures.rs \
    xtask/src/quarantine.rs) ]]; then
    defer_floor_guard=true
    echo "Pre-lock pre-filter: deferring \`floor-guard\` to the merged gate worktree because pull request #$number modifies floor-guard source"
  fi
  for check in dco commit-messages floor-guard commit-leaks; do
    if [[ $check == floor-guard && $defer_floor_guard == true ]]; then
      continue
    fi
    if ! just ${just_args[@]+"${just_args[@]}"} "$check" "origin/$base" "$head" 8>&-; then
      failed+=("$check")
    fi
  done
  pre_filter_seconds=$((pre_filter_seconds + $(date -u +%s) - started_filter))
  if [[ ${#failed[@]} -gt 0 ]]; then
    echo "error: pull request #$number failed pre-lock pre-filter (${failed[*]}), before acquiring the merge lock" >&2
    exit 1
  fi
}

# Non-blocking stale-checkout warning (spec #4542 / #4546): alerts when the
# invoking checkout lags behind `origin/$base` on commits touching `ci/` or
# `justfile`, without aborting the merge or failing synthetic fixtures lacking
# `origin/$base`.
warn_stale_checkout() {
  local stale_count=""
  if ! git rev-parse --verify --quiet "origin/$base" >/dev/null 2>&1; then
    return 0
  fi
  if ! git rev-parse --verify --quiet HEAD >/dev/null 2>&1; then
    return 0
  fi
  stale_count=$(git rev-list --count "HEAD..origin/$base" -- ci/ justfile 2>/dev/null || true)
  if [[ $stale_count =~ ^[0-9]+$ ]] && ((stale_count > 0)); then
    echo "warning: invoking checkout lags origin/$base by $stale_count commit(s) touching ci/ or justfile; consider updating this checkout (continuing merge)" >&2
  fi
}

# Before the lock and any wait, so a pull request the gate refuses is refused
# at once and holds nothing.
gate="read-pr"
span_begin lead_in read-pr
read_pull_request
span_end 0
warn_stale_checkout
span_begin lead_in pre-filter
pre_lock_filter
span_end 0
gate="prepare"

# One worktree for every gate, locked and held by one gate at a time, reset
# to the head it gates (ci/gate-worktree.sh).
# shellcheck source=ci/gate-worktree.sh
source "$(dirname "$0")/gate-worktree.sh"
gate_target_slot_key="pr-$number"
# shellcheck source=ci/output-value.sh
source "$(dirname "$0")/output-value.sh"
# shellcheck source=ci/gate-host.sh
source "$(dirname "$0")/gate-host.sh"
span_begin lead_in lock-wait
lock_wait_started=$phase_cursor
gate_worktree_lock
locked=1
gate_acquire_quiet_share_lock "merge-pr:#$number" "$common"

# The nightly fuzzing gives way to a gate (ci/fuzz-nightly.sh): it takes its
# lock before it reads this one, as the gate has taken this one before it reads
# the fuzzing's, so of the two starting together at least one sees the other.
# The gate stops a night it sees and waits for that stop alone: the job ends
# what it started and writes its line before its lock goes.
fuzzing=$(fuzz_nightly_holder)
if [[ -n $fuzzing ]]; then
  echo "Stopping the nightly fuzzing, process $fuzzing, before the gate starts"
  kill -TERM "$fuzzing" 2>/dev/null || true
  while [[ -n $(fuzz_nightly_holder) ]]; do sleep 1; done
fi

# A run in the backstop's worktree, a test-health run or the backstop's own
# full run, shares the host's cores with whatever runs beside it, and on
# 2026-11-08 a test-health run's load failed a gate on a leak timeout. The gate
# waits, holding its lock so no later run starts, until that run ends: within
# its minutes, or at once if it died. A test-health run sees this lock once it
# has marked its own, and skips. The backstop takes its lock before it reads
# this one, as the gate has taken this one before it reads the backstop's, so
# of a backstop and a gate starting together at least one sees the other: a
# backstop that sees this gate lets it end first and says so in its lock, and
# the gate then goes on (ci/gate-worktree.sh). Behind a backstop the wait can
# last hours, so a gate that waited reads its pull request again: it judges
# the head and the base as they are once it starts.
waiting_for=""
while ahead=$(run_in_the_backstops_worktree "$$") && [[ -n $ahead ]]; do
  if [[ $ahead != "$waiting_for" ]]; then
    echo "Waiting for $ahead, to end before the gate starts"
    waiting_for=$ahead
  fi
  sleep 1
done
if [[ -n $lock_wait_started ]]; then
  span_end 0
  lock_wait_seconds=$((lock_wait_seconds + phase_cursor - lock_wait_started))
  lock_wait_started=""
fi
# Called as a command of its own, so `set -e` holds in its body.
if [[ -n $waiting_for ]]; then
  gate="read-pr"
  span_begin lead_in read-pr
  read_pull_request
  span_end 0
  span_begin lead_in pre-filter
  pre_lock_filter
  span_end 0
  gate="prepare"
fi

here=$(cd "$(dirname "$0")" && pwd)
# This checkout's compiler cache check, which the gate runs in its own.
compiler_cache=$here/compiler-cache.sh

# A failing gate's log and test results are kept in the repository's common
# folder, which no checkout's clean, no worktree removal and no sweep of the
# temporary folder reaches, for 30 days: a flaky-candidate issue links them.
# `red-steps` holds what each red step's runners had written when it ended
# (ci/pre-merge.sh), since the gate goes on and later steps clear those files.
# `steps` holds each red step's own log, which the gate's summary names
# (ci/keep-going.sh): the next gate's checkout of the worktree removes them
# there.
failures="$common/goodfetch-gate-failures"
keep_failed_gate() {
  local kept entry
  kept="$failures/$(date -u +%Y%m%dT%H%M%SZ)-pr$number-${head:0:12}"
  mkdir -p "$kept"
  cp "$run.log" "$kept/gate.log"
  for entry in nextest junit skipped.txt stress-selection.tsv red-steps steps gate-evidence; do
    [[ ! -e $worktree/target/$entry ]] || cp -R "$worktree/target/$entry" "$kept/"
  done
  find "$failures" -mindepth 1 -maxdepth 1 -type d -mtime +30 -exec rm -rf {} +
  echo "The failing gate's log and test results are kept in $kept: link that folder in the flaky-candidate issue" >&2
}

# A gate's builds, a dependency change's included, take up to this much on
# the file system of its `target/`, which can be another than the
# checkout's (a mount of its own); default 65 GB (spec #4186, #4201).
prune_stale_incremental
gate_disk_probe=${GOODFETCH_GATE_TARGET_CACHE_DIR:-$worktree/target}
gate_check_free_disk "$gate_disk_probe" "The gate's target/"

# A head without its base's tip becomes the merge of the two, pushed to the
# pull request's branch so the pull request's head is the commit the gate
# tests and merges. Before the push, `just codegen` writes again on the merge
# what `xtask codegen` writes whenever the merge settled a conflict in
# codegen's folders or both sides of the merge touched an input of
# `xtask codegen` (ADR 0135's notes of 2026-11-26 and 2026-12-01, P5); a clean
# merge where neither side or only one side touched a codegen input skips
# `just codegen` (`xtask codegen --check` in `gate lint` still enforces the
# invariant), and any uncertainty runs it. A merge whose regeneration fails, or
# that settled a path its own codegen does not own, is refused. The push only
# moves the branch forward: one that moved since it was read refuses it. The
# pre-push hook's checks are the gate's own first steps, so the push skips them.
merge_the_bases_tip() {
  local merge signed folders outside tree regenerated="" run_codegen=1 codegen_reason="" skip_reason=""
  local merge_base changed_pr changed_main matching_pr="" matching_main="" detect_ok merge_xtask_bin=""
  signed="Signed-off-by: $(git config user.name) <$(git config user.email)>"
  merge=$(git commit-tree "$with_base" -p "$head" -p "origin/$base" \
    -m "Merge branch '$base' into $branch" -m "$signed")
  gate_worktree_checkout "$merge"
  merge_xtask_bin=$(build_xtask_in "$worktree" 2>/dev/null || true)
  capture_target_pool_telemetry
  if [[ -n $settled ]]; then
    if ! folders=$(cd "$worktree" && codegen_folders "$merge_xtask_bin"); then
      echo "error: the merge's \`xtask codegen --folders\` failed, so the gate cannot tell whether pull request #$number's conflict with the tip of $base is only in what codegen writes" >&2
      exit 1
    fi
    outside=$(outside_folders "$settled" "$folders")
    if [[ -n $outside ]]; then
      echo "error: pull request #$number conflicts with the tip of $base outside the folders the merge's \`xtask codegen\` owns; merge $base into it and resolve the conflict" >&2
      echo "  ${outside//$'\n'/$'\n'  }" >&2
      exit 1
    fi
    codegen_reason="settled"
  else
    if merge_base=$(git merge-base "$head" "origin/$base") &&
      changed_pr=$(git -c core.quotePath=false diff --name-only --no-renames "$merge_base..$head") &&
      changed_main=$(git -c core.quotePath=false diff --name-only --no-renames "$merge_base..origin/$base"); then
      detect_ok=1
      if [[ -n $changed_pr ]]; then
        if ! matching_pr=$(cd "$worktree" && codegen_matching_inputs "$merge_xtask_bin" <<<"$changed_pr"); then
          detect_ok=""
        fi
      fi
      if [[ -n $detect_ok && -n $changed_main ]]; then
        if ! matching_main=$(cd "$worktree" && codegen_matching_inputs "$merge_xtask_bin" <<<"$changed_main"); then
          detect_ok=""
        fi
      fi
      if [[ -z $detect_ok ]]; then
        codegen_reason="fallback"
      elif [[ -n $matching_pr && -n $matching_main ]]; then
        codegen_reason="matched"
      else
        run_codegen=""
        if [[ -n $matching_pr ]]; then
          skip_reason="pr-only"
        elif [[ -n $matching_main ]]; then
          skip_reason="base-only"
        else
          skip_reason="neither"
        fi
      fi
    else
      codegen_reason="fallback"
    fi
  fi
  if [[ -n $run_codegen ]]; then
    local cg_t0 cg_t1 cg_rc=0
    local -a codegen_just_args=()
    cg_t0=$(date -u +%s)
    if [[ $codegen_reason == fallback ]]; then
      echo "Could not determine whether the merge touched an input of \`xtask codegen\`: running \`just codegen\` to be safe"
    fi
    if [[ -n $merge_xtask_bin ]]; then
      codegen_just_args=(xtask_bin="$merge_xtask_bin")
    fi
    if ! (cd "$worktree" && just ${codegen_just_args[@]+"${codegen_just_args[@]}"} codegen) 8>&-; then
      cg_rc=1
      cg_t1=$(date -u +%s)
      record_timing_event lead_in codegen "$((cg_t1 - cg_t0))" "$cg_rc" "$cg_t0" "$cg_t1"
      echo "error: \`just codegen\` failed on the merge of pull request #$number and the tip of $base, so the gate merges nothing; merge $base into it and run \`just codegen\` there" >&2
      exit 1
    fi
    cg_t1=$(date -u +%s)
    record_timing_event lead_in codegen "$((cg_t1 - cg_t0))" 0 "$cg_t0" "$cg_t1"
    # The recipe's cargo runs without `--locked`: a lock it rewrote is the
    # author's to settle, never the gate's to commit.
    if [[ -n $(cd "$worktree" && git status --porcelain -- Cargo.lock) ]]; then
      echo "error: \`just codegen\` changed Cargo.lock on the merge of pull request #$number and the tip of $base, so the gate merges nothing; merge $base into it and update Cargo.lock there" >&2
      exit 1
    fi
    tree=$(cd "$worktree" && git add --all && git write-tree)
    if [[ $tree != "$with_base" ]]; then
      merge=$(git commit-tree "$tree" -p "$head" -p "origin/$base" \
        -m "Merge branch '$base' into $branch" \
        -m "The gate wrote again what \`xtask codegen\` writes on this merge (ADR 0135's note of 2026-11-26)." \
        -m "$signed")
      regenerated=1
    fi
  fi
  if ! git push --quiet --no-verify origin "$merge:refs/heads/$branch"; then
    echo "error: pull request #$number moved while it was read; run the command again" >&2
    exit 1
  fi
  echo "The head $head lacks the tip of $base: the gate merged it in as $merge and pushed that to $branch"
  if [[ -n $regenerated ]]; then
    echo "The merge holds what \`just codegen\` wrote again on it"
  elif [[ -z $run_codegen ]]; then
    case $skip_reason in
      pr-only)
        echo "Only the pull request side of the merge touched an input of \`xtask codegen\` ($base did not): skipped \`just codegen\` (\`xtask codegen --check\` in \`gate lint\` still enforces the invariant)"
        ;;
      base-only)
        echo "Only $base's side of the merge touched an input of \`xtask codegen\` (the pull request did not): skipped \`just codegen\` (\`xtask codegen --check\` in \`gate lint\` still enforces the invariant)"
        ;;
      *)
        echo "Neither side of the merge touched an input of \`xtask codegen\`: skipped \`just codegen\` (\`xtask codegen --check\` in \`gate lint\` still enforces the invariant)"
        ;;
    esac
  else
    case $codegen_reason in
      settled)
        echo "Ran \`just codegen\` after settling a conflict in codegen's folders; no files changed"
        ;;
      matched)
        echo "Ran \`just codegen\` because both sides of the merge touched an input of \`xtask codegen\`; no files changed"
        ;;
      *)
        echo "Ran \`just codegen\` after codegen-input detection failed; no files changed"
        ;;
    esac
  fi
  head=$merge
}
# Called as a command of its own, so `set -e` holds in its body.
if [[ -n $with_base ]]; then
  span_begin lead_in base-merge
  merge_the_bases_tip
  span_end 0
fi

span_begin lead_in worktree-checkout
gate_worktree_checkout "$head"
prune_stale_incremental
capture_target_pool_telemetry
span_end 0

# Build xtask once from the gated commit after merge settlement and codegen,
# and pass its resolved path explicitly across all downstream gate commands so
# a stale binary from an earlier commit can never run (Spec #4301 / #4311).
build_gate_xtask() {
  (cd "$worktree" && cargo build --quiet --locked --bin xtask) 8>&-
  local target_dir="${CARGO_TARGET_DIR:-$worktree/target}"
  local candidate="$target_dir/debug/xtask"
  if [[ ! -x $candidate && -x "$candidate.exe" ]]; then
    candidate="$candidate.exe"
  fi
  if [[ -x $candidate ]]; then
    gate_xtask_bin=$candidate
  fi
}
build_gate_xtask

# The head's own `xtask affected` says what the change is; a selection
# without a `gate=` line or with a gate this script does not know fails
# before any step.
span_begin lead_in affected
selection=$(run_gate_xtask affected --base "origin/$base" --head "$head")
span_end 0
affected=$(output_value gate "$selection")
case $affected in
  quick | docs | full) ;;
  *)
    echo "error: \`xtask affected\` gave the gate $affected, which is quick, docs or full" >&2
    exit 1
    ;;
esac
# Which gate runs, and why, as the log and the merge's message say it. The
# full gate runs only when the owner passes `--full`; every other change a
# test reads merges on the quick gate, a spec's last pull request included
# (the owner's rule of 2026-11-26, « full gates seulement sur ma demande »,
# which ended the full gate of the pull request that finishes a spec, ADR
# 0135). A full gate's reason names `--full`, so a full gate nobody asked
# for shows in its log.
#
# How a merge's message opens: `xtask gate compare` and the test-health run
# find a full gate's merge by these words followed by `just pre-merge all`.
merged_on="Merged on the local gate: "
if [[ -n $full ]]; then
  gate=all
  ran="\`just pre-merge all\` (the owner asked for it with \`--full\`), which starts with \`just quick all\`'s lint and runs the Quick suite's tests in its Pre-merge suite,"
  # `just stress`, after the whole Pre-merge suite, refuses a selected
  # `lazyfs::` test without a LazyFS build (xtask's `repeat`). Which tests it
  # selects takes a build to find, so every full gate on Linux, the one system
  # LazyFS runs on, asks for one before any step.
  if [[ "$(uname -s)" == Linux && ! (-f ${GOODFETCH_LAZYFS:-} && -x ${GOODFETCH_LAZYFS:-}) ]]; then
    echo "error: a full gate's \`just stress\` needs GOODFETCH_LAZYFS to name an executable LazyFS build, and it is ${GOODFETCH_LAZYFS:-not set}; build one with \`just lazyfs-build\` and name the executable that \`cargo run --bin xtask -- lazyfs build\` prints, or a copy of it, since a gate clears its worktree's target/lazyfs/" >&2
    exit 1
  fi
elif [[ -n $quick ]]; then
  gate=quick
  ran="\`just pre-merge quick\` (the owner asked for it with \`--quick\`, reason: $quick_reason; running T1 quick checks without T2 integration suites, 20x stress or smoke journeys)"
elif [[ $affected == docs ]]; then
  gate=docs
  ran="\`just pre-merge docs\` (the change is documents alone)"
elif [[ $affected == quick ]]; then
  gate=quick
  ran="\`just pre-merge quick\` (no test, benchmark, model, container or Evaluation reads the change)"
else
  gate=t2
  if [[ -n $observe_t2 ]]; then
    ran="\`just pre-merge t2\` (a test reads the change; T2 no-new-red ratchet mode with \`--observe-t2\` observation window, D2; full-gate-only steps such as perf, visual, Linux-only and heavy tests run only when the owner asks for \`--full\`)"
  else
    ran="\`just pre-merge t2\` (a test reads the change; T2 no-new-red ratchet mode, D2; full-gate-only steps such as perf, visual, Linux-only and heavy tests run only when the owner asks for \`--full\`)"
  fi
fi
echo "The gate is ${ran%,}"
# The gate runs every unit itself: it neither waits for, nor reads, nor
# cancels the pull-request workflow's hosted runs (ADR 0135's note of
# 2026-11-25, the owner's « Fais-les en local, arrête le truc GitHub »).
echo "Running the local gate ($gate) on #$number at $head in $worktree"
started=$phase_cursor
status=0
# In the background, since a shell runs a trap only once its foreground
# command has ended and the gate's stop must not wait hours for that, and in a
# process group of its own that it leads (job control, `set -m`, for that one
# command, as ci/pre-merge.sh starts a step beside), since without job control
# a background command ignores SIGINT and SIGQUIT, and the tests would too. Told
# to stop, it ends once its running step has ended, and starts no other.
set -m
(
  trap 'exit 143' TERM
  cd "$worktree"
  export GOODFETCH_GATE_FAIL_ON_SKIP=1
  sub_cursor=$phase_cursor
  # Before any build: whether the gate's checkout reuses the C and C++
  # objects other checkouts compiled (TESTING.md, Compiler cache); a gap
  # fails the gate.
  sub_rc=0
  COMPILER_CACHE_REQUIRED=1 "$compiler_cache" || sub_rc=$?
  sub_now=$(date -u +%s)
  record_timing_event lead_in compiler-cache "$((sub_now - sub_cursor))" "$sub_rc" "$sub_cursor" "$sub_now"
  ((sub_rc == 0)) || exit "$sub_rc"
  sub_cursor=$sub_now

  just fetch || sub_rc=$?
  sub_now=$(date -u +%s)
  record_timing_event lead_in fetch "$((sub_now - sub_cursor))" "$sub_rc" "$sub_cursor" "$sub_now"
  ((sub_rc == 0)) || exit "$sub_rc"
  sub_cursor=$sub_now

  pre_merge_just_args=()
  [[ -z $gate_xtask_bin ]] || pre_merge_just_args+=(xtask_bin="$gate_xtask_bin")
  if [[ -n $no_resume ]]; then
    export GOODFETCH_GATE_NO_RESUME=1
  fi
  if [[ $gate == quick || $gate == docs || $gate == t2 ]]; then
    if [[ $gate == t2 && -n $observe_t2 ]]; then
      GOODFETCH_OBSERVE_T2=1 just ${pre_merge_just_args[@]+"${pre_merge_just_args[@]}"} pre-merge "$gate"
    else
      just ${pre_merge_just_args[@]+"${pre_merge_just_args[@]}"} pre-merge "$gate"
    fi
  else
    # What the pull request's "Performance change" section and its owner's
    # acceptance comment accept, read at this head for `just perf` (ADR 0134).
    # Until M1's optimization pass it only marks figures accepted in the
    # table: no figure past its threshold fails (ADR 0134, as amended on
    # 2026-10-22). So a read that fails, GitHub's API being down, is said and
    # leaves the verdict to the gate's steps.
    perf_rc=0
    if GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token)}" run_gate_xtask \
      perf pull-request --number "$number" --save target/perf-pull-request.json; then
      export GOODFETCH_PERF_PULL_REQUEST="$worktree/target/perf-pull-request.json"
    else
      perf_rc=1
      echo "warning: the pull request's acceptance could not be read; the gate's steps decide" >&2
    fi
    sub_now=$(date -u +%s)
    record_timing_event lead_in perf-pull-request "$((sub_now - sub_cursor))" "$perf_rc" "$sub_cursor" "$sub_now"
    just ${pre_merge_just_args[@]+"${pre_merge_just_args[@]}"} pre-merge all
  fi
) 8>&- &
steps=$!
set +m
wait "$steps" || status=$?
steps=""
phase_cursor=$(date -u +%s)
if ((status != 0)); then
  verdict_epoch=$phase_cursor
  span_begin tail keep-failed-gate
  keep_failed_gate
  span_end 0
  exit "$status"
fi
if [[ -s "$worktree/target/skipped.txt" ]]; then
  verdict_epoch=$phase_cursor
  echo "error: refusing to merge #$number because target/skipped.txt is non-empty (BUG-11):" >&2
  sed 's/^/  - /' "$worktree/target/skipped.txt" >&2
  span_begin tail keep-failed-gate
  keep_failed_gate
  span_end 0
  exit 1
fi
# Before merging, verify the signed verdict of `head` (ADR 0135): every unit
# of every required step holds a signed green result on `head` or reused from
# an earlier signed run on an ancestor with that ancestor's tree. The merge
# commit names every earlier run it reused, not only the nearest.
verify_just_args=()
[[ -z $gate_xtask_bin ]] || verify_just_args+=(xtask_bin="$gate_xtask_bin")
resume_audit=""
if [[ $gate == all || $gate == quick || $gate == t2 || $gate == docs ]]; then
  span_begin tail verify
  if ! verdict=$(cd "$worktree" && if [[ $gate == t2 && -n $observe_t2 ]]; then just ${verify_just_args[@]+"${verify_just_args[@]}"} _gate-verify "$gate" "$head" --allow-observe-t2-waived 8>&-; else just ${verify_just_args[@]+"${verify_just_args[@]}"} _gate-verify "$gate" "$head" 8>&-; fi); then
    span_end 1
    verdict_epoch=$phase_cursor
    echo "error: the gate's verdict of $head did not hold; refusing to merge" >&2
    span_begin tail keep-failed-gate
    keep_failed_gate
    span_end 0
    exit 1
  fi
  span_end 0
  origins=$(awk -F'\t' '$1 == "origin" { print $2 }' <<<"$verdict" | paste -sd, - | sed 's/,/, /g')
  if [[ -n $origins ]]; then
    ran+=" reusing the green results of the gate runs on $origins for the steps the change since did not reach (ADR 0135),"
  fi
  resume_audit=$(awk -F'\t' '$1 == "resume-audit" { sub(/^resume-audit\t/, ""); print }' <<<"$verdict" | paste -sd' ' -)
fi
verdict_epoch=$phase_cursor

span_begin tail merge-push
past=""
[[ ${#cap[@]} -eq 0 ]] || past=" Merged past the merge cap: the owner passed --past-cap."
audit_note=""
[[ -z $resume_audit ]] || audit_note=$'\n\n'"$resume_audit"
gh pr merge "$number" --merge --match-head-commit "$head" \
  --subject "$title (#$number)" \
  --body "$merged_on$ran passed at $head.$past$audit_note

Signed-off-by: $(git config user.name) <$(git config user.email)>"
merged_pr=1
echo "Merged #$number at $head"
t3_debt_args=()
[[ -z $gate_xtask_bin ]] || t3_debt_args+=(--xtask "$gate_xtask_bin")
if ! "$here/t3-debt.sh" record-merge ${t3_debt_args[@]+"${t3_debt_args[@]}"} 8>&-; then
  echo "error: t3-debt.sh record-merge failed after merging #$number (t3-state.json may be stale or corrupt)" >&2
fi
span_end 0

# Resolve the exact GitHub merge commit (H1-A), verify its parents and tree
# against `$base_tip` and `$head`, file the merge's stress listings, and
# CAS-advance the `merge-gate` worktree's detached HEAD under the gate lock so
# subsequent `just t3-run` invocations inspect the canonical `origin/main`
# merge commit rather than the PR's reversed-parent head.
span_begin tail stress-listings
base_tip=$(git rev-parse "origin/$base")
merge_commit=$(gh pr view "$number" --json mergeCommit --jq '.mergeCommit.oid // empty' 2>/dev/null || true)
if [[ ! $merge_commit =~ ^[0-9a-fA-F]{40}$ ]]; then
  merge_commit=""
fi
git fetch --quiet origin "$base" || true
if [[ -n $merge_commit ]] && ! git cat-file -e "${merge_commit}^{commit}" 2>/dev/null; then
  git fetch --quiet origin "$merge_commit" || true
fi
if [[ -n $merge_commit ]] && git cat-file -e "${merge_commit}^{commit}" 2>/dev/null; then
  merged=$merge_commit
else
  merged=$(git rev-parse "origin/$base")
fi
merged_verified=false
if [[ -n $merged ]] && git cat-file -e "${merged}^{commit}" 2>/dev/null; then
  read -r _mc _p1 _p2 _p_extra <<<"$(git rev-list --parents -n 1 "$merged" 2>/dev/null || true)"
  if [[ -n ${_p1:-} && -n ${_p2:-} && -z ${_p_extra:-} && $_p1 == "$base_tip" && $_p2 == "$head" ]] &&
    [[ $(git rev-parse "$merged^{tree}") == $(git rev-parse "$head^{tree}") ]]; then
    merged_verified=true
  fi
fi
prune_stress_listings() {
  local dir=$1 keep_merged=$2 keep_base=${3:-} max_extra=${4:-5}
  [[ -d $dir ]] || return 0
  perl -MFile::Path=remove_tree -e '
    use strict;
    use warnings;
    my ($dir, $keep_merged, $keep_base, $max_extra) = @ARGV;
    opendir(my $dh, $dir) or exit 0;
    my @others;
    while (defined(my $name = readdir($dh))) {
      next if $name eq "." || $name eq "..";
      next if $name eq $keep_merged || ($keep_base ne "" && $name eq $keep_base);
      my $path = "$dir/$name";
      next unless -d $path && !-l $path;
      my @st = lstat($path);
      my $mtime = @st ? $st[9] : 0;
      push @others, [$mtime, $name, $path];
    }
    closedir($dh);
    @others = sort { $b->[0] <=> $a->[0] || $b->[1] cmp $a->[1] } @others;
    for my $i ($max_extra .. $#others) {
      remove_tree($others[$i][2]);
    }
  ' -- "$dir" "$keep_merged" "$keep_base" "$max_extra"
}

copy_stress_listings() {
  local dir=$1 src_commit=$2 dst_commit=$3
  local src="${dir:?}/${src_commit:?}"
  local dst="${dir:?}/${dst_commit:?}"
  [[ -d $src ]] || return 1
  local stage
  stage=$(mktemp -d "${dir:?}/.stage-${dst_commit}.XXXXXX") || return 1
  if cp -R "$src/." "$stage/" &&
    rm -rf "$dst" &&
    mv "$stage" "$dst"; then
    return 0
  fi
  rm -rf "$stage"
  return 1
}

if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
  if [[ $CARGO_TARGET_DIR == /* ]]; then
    listings="$CARGO_TARGET_DIR/stress-listings"
  else
    listings="$worktree/$CARGO_TARGET_DIR/stress-listings"
  fi
else
  listings="$worktree/target/stress-listings"
fi
if [[ $gate == quick && $affected == full ]]; then
  # A quick merge of a change a test reads may have added, renamed or removed
  # tests, and built no test binary to list: the base's listings are not the
  # merge's, so none is kept for `$merged` (preserving `$base_tip` and older commits).
  rm -rf "${listings:?}/${merged:?}"
  echo "warning: a test reads the change the quick gate merged, so no stress listings of $merged were saved; the next stress run lists its base from a checkout" >&2
elif [[ $gate == quick || $gate == docs ]]; then
  # No test reads this change, so the base's listings, when saved, are the
  # merge's too, and no test binary was built to list. Copy via staged
  # write-and-rename (plain `cp -R`, never `cp -al` hard links) so `$base_tip`
  # and historical commits survive intact.
  if $merged_verified &&
    [[ -d "$listings/$base_tip" ]] &&
    copy_stress_listings "$listings" "$base_tip" "$merged" &&
    prune_stress_listings "$listings" "$merged" "${base_tip:-}" 5; then
    echo "Kept the stress listings of $base_tip for $merged"
  else
    rm -rf "${listings:?}/${merged:?}"
    echo "warning: no stress listings of $merged were saved; the next stress run lists its base from a checkout" >&2
  fi
elif $merged_verified &&
  (cd "$worktree" && mkdir -p "$listings" &&
    rm -rf "${listings:?}/${head:?}" "${listings:?}/${merged:?}" &&
    run_gate_xtask stress listings --cargo-profile test --out "$listings" &&
    mv "${listings:?}/${head:?}" "${listings:?}/${merged:?}" &&
    prune_stress_listings "$listings" "$merged" "${base_tip:-}" 5); then
  echo "Saved the stress listings of $merged for the next gate"
else
  rm -rf "${listings:?}/${merged:?}"
  if [[ -n ${head:-} && $head != "${base_tip:-}" ]]; then
    rm -rf "${listings:?}/${head:?}"
  fi
  echo "warning: the stress listings of $merged were not saved; the next stress run lists its base from a checkout" >&2
fi
if $merged_verified; then
  if git -C "$worktree" update-ref --no-deref \
    -m "merge-pr #$number: advance merge-gate to $merged" \
    HEAD "$merged" "$head"; then
    echo "Advanced merge-gate HEAD from $head to $merged"
  else
    echo "warning: could not CAS-advance merge-gate HEAD from $head to $merged" >&2
  fi
elif [[ -n $merge_commit ]]; then
  echo "warning: merge commit $merged failed parent/tree verification against $base_tip and $head; merge-gate HEAD left at $head" >&2
fi
span_end 0
