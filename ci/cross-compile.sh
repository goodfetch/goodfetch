#!/usr/bin/env bash
# Early CrossCompile guard step for the T1 (quick) and full gate forms (ADR
# 0135; spec #4185, issue 4195; spec #4360, issues 4361-4362): builds and links
# every workspace library, binary, unit test, and `tests/it/` integration test
# binary without executing tests (`host-tests`), checks all benchmark and
# example targets (`host-benches-examples`), and runs `cargo check` for the
# Linux musl (`musl-check`) and Windows (`windows-check`) targets so
# cross-platform and integration-test compile errors can never merge silently
# onto `main`.
#
# When `CARGO_BUILD_JOBS >= 6` (or detected CPU count >= 6 when unset) and
# `GOODFETCH_CROSS_COMPILE_SERIAL` is not `1`, the three Cargo-lock-disjoint
# lanes (`host`, `linux-musl`, `windows`) run concurrently with budget-split
# `CARGO_BUILD_JOBS` (`floor(J/2)`, `floor(J/4)`, remainder) and deterministic
# buffered output replay. Otherwise lanes run strictly sequentially.
#
# Set GOODFETCH_CROSS_COMPILE_DIRECT=1 to invoke `cargo check --target ...`
# directly on the host without `ci/musl/cargo` or the `goodfetch-windows`
# container (used for pure-Rust fixture workspaces and hosts without containers).
#
# Optional fail-closed scoping flags (supplied only by planned `T1`/`T2` gate
# runs backed by a signed ancestor green record; standalone `just cross-compile`
# omits all flags and checks the full `--workspace`):
#   --packages <c1> [c2 ...]   scope Cargo invocations to `-p <c1> -p <c2> ...`
#   --features <csv>           pass unified Cargo `--features <csv>`
#   --skip-benches-examples    skip `host-benches-examples` when no scoped crate
#                              declares a bench or example target
set -euo pipefail

packages=()
features_csv=""
skip_benches_examples=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --packages)
      shift
      if [[ $# -eq 0 || $1 == --* ]]; then
        echo "error: --packages requires at least one crate name" >&2
        exit 2
      fi
      while [[ $# -gt 0 && $1 != --* ]]; do
        if [[ ! $1 =~ ^[A-Za-z0-9_.-]+$ ]]; then
          echo "error: invalid package name '$1'" >&2
          exit 2
        fi
        packages+=("$1")
        shift
      done
      ;;
    --features)
      if [[ $# -lt 2 || -z $2 || $2 == --* ]]; then
        echo "error: --features requires a non-empty comma-separated list" >&2
        exit 2
      fi
      if [[ ! $2 =~ ^[A-Za-z0-9_./,-]+$ ]]; then
        echo "error: invalid --features value '$2'" >&2
        exit 2
      fi
      features_csv=$2
      shift 2
      ;;
    --skip-benches-examples)
      skip_benches_examples=1
      shift
      ;;
    *)
      echo "error: unknown argument '$1'" >&2
      exit 2
      ;;
  esac
done

pkg_args=()
if [[ ${#packages[@]} -gt 0 ]]; then
  for pkg in "${packages[@]}"; do
    pkg_args+=(-p "$pkg")
  done
else
  pkg_args=(--workspace)
  skip_benches_examples=0
fi

feature_args=()
if [[ -n $features_csv ]]; then
  feature_args=(--features "$features_csv")
fi

here=$(cd "$(dirname "$0")" && pwd)
workspace=$PWD
target_root="${CARGO_TARGET_DIR:-$workspace/target}"

# shellcheck source=ci/target-stamp.sh
source "$here/target-stamp.sh"

locked=()
if [[ -f "$workspace/Cargo.lock" ]]; then
  locked=(--locked)
fi

status=0
failed=()
lane_timing_file=""
lane_failed_file=""

run_subcheck() {
  local name=$1 phase=$2 t0 t1 rc=0 elapsed timing_dest
  shift 2
  t0=$(date -u +%s)
  echo "== cross-compile[$name]: $*"
  "$@" || rc=$?
  t1=$(date -u +%s)
  elapsed=$((t1 - t0))
  timing_dest=${lane_timing_file:-${GOODFETCH_GATE_TIMING_FILE:-}}
  if [[ -n $timing_dest ]]; then
    printf 'phase\t%s\t%s\t%s\t%s\t%s\t%s\n' "$phase" "$elapsed" "$rc" "$t0" "$t1" "$name" >>"$timing_dest" || true
    if [[ ($name == linux-musl && ${use_musl_zig:-0} -eq 1) || ($name == windows && ${use_win_container:-0} -eq 1) ]]; then
      printf 'cargo_build\tcheck:%s\t%s\t%s\t%s\t%s\n' "$name" "$elapsed" "$rc" "$t0" "$t1" >>"$timing_dest" || true
    fi
  fi
  if [[ $rc -ne 0 ]]; then
    if [[ -n $lane_failed_file ]]; then
      printf '%s\n' "$name" >>"$lane_failed_file"
    else
      failed+=("$name")
      status=1
    fi
  fi
}

detect_budget_jobs() {
  if [[ -n "${CARGO_BUILD_JOBS:-}" && "${CARGO_BUILD_JOBS}" =~ ^[1-9][0-9]*$ ]]; then
    echo "$CARGO_BUILD_JOBS"
    return
  fi
  local detected=""
  if command -v nproc >/dev/null 2>&1; then
    detected=$(nproc 2>/dev/null || true)
  elif command -v getconf >/dev/null 2>&1; then
    detected=$(getconf _NPROCESSORS_ONLN 2>/dev/null || true)
  elif command -v sysctl >/dev/null 2>&1; then
    detected=$(sysctl -n hw.ncpu 2>/dev/null || true)
  fi
  if [[ "$detected" =~ ^[1-9][0-9]*$ ]]; then
    echo "$detected"
  else
    echo 1
  fi
}

# Match `justfile`'s `test_profile`: `ci-test` when `CI` is non-empty, default
# `test` profile (`target/debug/`) locally (spec #4360, #4361).
test_profile_args=()
if [[ -n "${GOODFETCH_TEST_PROFILE:-}" ]]; then
  if [[ "$GOODFETCH_TEST_PROFILE" != "test" ]]; then
    test_profile_args=(--profile "$GOODFETCH_TEST_PROFILE")
  fi
elif [[ -n "${CI:-}" ]]; then
  test_profile_args=(--profile ci-test)
fi

# Prepare Linux musl lane (`$target_root/musl-check`, Cargo-lock-disjoint from host).
musl_target=${GOODFETCH_CROSS_COMPILE_MUSL_TARGET:-x86_64-unknown-linux-musl}
musl_build="$target_root/musl-check"
use_musl_zig=0
if [[ -z "${GOODFETCH_CROSS_COMPILE_DIRECT:-}" && -x "$here/musl/cargo" && -f "$here/musl/toolchain.sh" ]]; then
  # shellcheck source=ci/musl/toolchain.sh
  source "$here/musl/toolchain.sh"
  if [[ -x "${musl_toolchain:-}/bin/cargo-zigbuild" && -x "${musl_toolchain:-}/zig/zig" ]]; then
    use_musl_zig=1
  fi
fi

rustc_vv=$(rustc -vV 2>/dev/null | tr '\n' '|' || true)
if [[ $use_musl_zig -eq 1 ]]; then
  zig_bin_ver=$("${musl_toolchain}/zig/zig" version 2>/dev/null || true)
  zigbuild_bin_ver=$("${musl_toolchain}/bin/cargo-zigbuild" --version 2>/dev/null || true)
  musl_stamp=$(printf 'mode=zig\ntarget=%s\nzig_pin=%s\nzig_sha_x86_64=%s\nzig_sha_aarch64=%s\nzig_bin=%s\nzigbuild_pin=%s\nzigbuild_bin=%s\nrustc=%s' \
    "$musl_target" "${ZIG_VERSION:-}" "${ZIG_SHA256_X86_64:-}" "${ZIG_SHA256_AARCH64:-}" "$zig_bin_ver" "${CARGO_ZIGBUILD_VERSION:-}" "$zigbuild_bin_ver" "$rustc_vv")
else
  musl_stamp=$(printf 'mode=direct\ntarget=%s\nrustc=%s' "$musl_target" "$rustc_vv")
fi
target_stamp_ensure "$musl_build" "$musl_stamp"

# Prepare Windows lane (`$target_root/windows-check`, Cargo-lock-disjoint from host & musl).
win_target=${GOODFETCH_CROSS_COMPILE_WINDOWS_TARGET:-x86_64-pc-windows-msvc}
use_win_container=0
engine=""
win_image=""
win_mounts=()
win_env_base=()
if [[ -z "${GOODFETCH_CROSS_COMPILE_DIRECT:-}" && "$(uname -s)" == Linux && -f "$here/windows/Containerfile" ]]; then
  # shellcheck source=ci/container.sh
  source "$here/container.sh"
  engine=$(container_engine || true)
  if [[ -n "$engine" ]]; then
    win_image="goodfetch-windows:$(shasum -a 256 "$here/windows/Containerfile" | cut -c1-16)"
    if "$engine" image inspect "$win_image" >/dev/null 2>&1 \
      || "$engine" image inspect "localhost/$win_image" >/dev/null 2>&1; then
      use_win_container=1
    fi
  fi
fi

if [[ $use_win_container -eq 1 ]]; then
  win_build="$target_root/windows-check"
  win_cache="${GOODFETCH_XWIN_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/goodfetch/xwin}"
  win_cache_real=$(readlink -f "$win_cache" 2>/dev/null || echo "$win_cache")
  win_image_digest=$("$engine" image inspect --format '{{.Id}}' "$win_image" 2>/dev/null \
    || "$engine" image inspect --format '{{.Id}}' "localhost/$win_image" 2>/dev/null \
    || echo "$win_image")
  win_sdk_stamp=$(
    # shellcheck source=ci/windows/xwin-env.sh
    source "$here/windows/xwin-env.sh"
    printf 'xwin=%s|%s|%s\n' "${XWIN_VERSION:-}" "${XWIN_CRT_VERSION:-}" "${XWIN_SDK_VERSION:-}"
    if [[ -d "$win_cache_real" ]]; then
      find "$win_cache_real" -maxdepth 3 -type f \
        \( -name 'DONE' -o -name '*.cmake' -o -name '*.json' -o -name '*.stamp' -o -name '*manifest*' -o -name 'VERSION*' \) 2>/dev/null \
        | LC_ALL=C sort \
        | while IFS= read -r f; do
            printf '%s:%s\n' "${f#"$win_cache_real"/}" "$(shasum -a 256 "$f" | awk '{print $1}')"
          done
    fi
  )
  win_sccache_pin=$(sed -n 's/^ARG SCCACHE_VERSION=//p' "$here/windows/Containerfile" | head -n1)
  win_stamp=$(printf 'mode=container\ntarget=%s\nimage=%s\ndigest=%s\nsccache_pin=%s\n%s' \
    "$win_target" "$win_image" "$win_image_digest" "$win_sccache_pin" "$win_sdk_stamp")
  target_stamp_ensure "$win_build" "$win_stamp"
  mkdir -p "$win_build" "$win_cache_real"
  win_mounts=(
    --volume "$workspace:$workspace"
    --volume "$win_build:/var/tmp/target"
    --volume "$win_cache_real:/root/.cache/cargo-xwin"
    --volume goodfetch-windows-cargo:/usr/local/cargo/registry
  )
  if [[ "$here" != "$workspace"/* ]]; then
    win_mounts+=(--volume "$here:$here:ro")
  fi
  if git -C "$workspace" rev-parse --git-common-dir >/dev/null 2>&1; then
    common=$(git -C "$workspace" rev-parse --path-format=absolute --git-common-dir)
    [[ "$common" == "$workspace"/* ]] || win_mounts+=(--volume "$common:$common")
  fi
  win_env_base=(
    --env GIT_CONFIG_COUNT=1
    --env GIT_CONFIG_KEY_0=safe.directory
    --env "GIT_CONFIG_VALUE_0=*"
    --env CARGO_TARGET_DIR=/var/tmp/target
    --env CARGO_INCREMENTAL=0
  )
  # shellcheck source=ci/windows/sccache-env.sh
  source "$here/windows/sccache-env.sh"
  while IFS= read -r -d '' sccache_arg; do
    win_env_base+=("$sccache_arg")
  done < <(windows_sccache_container_args "$workspace")
fi

run_host_lane() {
  # Build and link selected (or all workspace) libraries, binaries, unit tests,
  # and `tests/it/` binaries in one pass (link_seconds), then check benchmarks
  # and examples reusing those `.rlib`s (compile_seconds) unless skipped for a
  # scoped crate set declaring neither.
  run_subcheck host-tests link cargo test ${locked[@]+"${locked[@]}"} ${test_profile_args[@]+"${test_profile_args[@]}"} --no-run "${pkg_args[@]}" ${feature_args[@]+"${feature_args[@]}"}
  if [[ $skip_benches_examples -eq 0 ]]; then
    run_subcheck host-benches-examples compile cargo check ${locked[@]+"${locked[@]}"} "${pkg_args[@]}" ${feature_args[@]+"${feature_args[@]}"} --benches --examples
  fi
}

run_musl_lane() {
  if [[ $use_musl_zig -eq 1 ]]; then
    CARGO_TARGET_DIR="$musl_build" run_subcheck linux-musl compile "$here/musl/cargo" check ${locked[@]+"${locked[@]}"} \
      --target "$musl_target" "${pkg_args[@]}" ${feature_args[@]+"${feature_args[@]}"} --all-targets
  else
    CARGO_TARGET_DIR="$musl_build" run_subcheck linux-musl compile cargo check ${locked[@]+"${locked[@]}"} \
      --target "$musl_target" "${pkg_args[@]}" ${feature_args[@]+"${feature_args[@]}"} --all-targets
  fi
}

run_windows_lane() {
  if [[ $use_win_container -eq 1 ]]; then
    local win_env=(${win_env_base[@]+"${win_env_base[@]}"})
    [[ -z "${CARGO_BUILD_JOBS:-}" ]] || win_env+=(--env "CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS")
    local win_scope_args="${pkg_args[*]}"
    if [[ ${#feature_args[@]} -gt 0 ]]; then
      win_scope_args="$win_scope_args ${feature_args[*]}"
    fi
    local win_locked_args=""
    if [[ ${#locked[@]} -gt 0 ]]; then
      win_locked_args="${locked[*]} "
    fi
    run_subcheck windows compile "$engine" run --rm --init --platform linux/amd64 \
      ${win_mounts[@]+"${win_mounts[@]}"} --workdir "$workspace" ${win_env[@]+"${win_env[@]}"} "$win_image" \
      bash -euo pipefail -c \
      "trap 'sccache --stop-server >/dev/null 2>&1 || true' EXIT; source \"$here/windows/xwin-env.sh\"; eval \"\$(cargo xwin env --target $win_target)\"; cargo check ${win_locked_args}--target $win_target $win_scope_args --all-targets"
  else
    run_subcheck windows compile cargo check ${locked[@]+"${locked[@]}"} \
      --target "$win_target" "${pkg_args[@]}" ${feature_args[@]+"${feature_args[@]}"} --all-targets
  fi
}

budget_jobs=$(detect_budget_jobs)

if [[ ${GOODFETCH_CROSS_COMPILE_SERIAL:-0} != "1" && $budget_jobs -ge 6 ]]; then
  host_jobs=$((budget_jobs / 2))
  musl_jobs=$((budget_jobs / 4))
  win_jobs=$((budget_jobs - host_jobs - musl_jobs))
  ((host_jobs >= 1)) || host_jobs=1
  ((musl_jobs >= 1)) || musl_jobs=1
  ((win_jobs >= 1)) || win_jobs=1

  tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/goodfetch-cross-compile.XXXXXX")
  lane_pids=()
  lane_names=()

  kill_tree() {
    local sig=$1 pid=$2 child
    while IFS= read -r child; do
      [[ -n "$child" ]] || continue
      kill_tree "$sig" "$child"
    done < <(ps -eo pid=,ppid= 2>/dev/null | awk -v p="$pid" '$2 == p { print $1 }')
    kill "-$sig" "$pid" 2>/dev/null || true
  }

  cleanup_parallel() {
    local sig=$1 exit_code=$2 pid
    for pid in ${lane_pids[@]+"${lane_pids[@]}"}; do
      kill_tree "$sig" "$pid"
    done
    for pid in ${lane_pids[@]+"${lane_pids[@]}"}; do
      wait "$pid" 2>/dev/null || true
    done
    rm -rf "$tmp_dir"
    exit "$exit_code"
  }

  trap 'cleanup_parallel INT 130' INT
  trap 'cleanup_parallel TERM 143' TERM
  trap 'rm -rf "$tmp_dir"' EXIT

  spawn_lane() {
    local lane=$1 jobs=$2 fn=$3
    (
      lane_timing_file="$tmp_dir/$lane.tsv"
      lane_failed_file="$tmp_dir/$lane.failed"
      CARGO_BUILD_JOBS="$jobs" "$fn"
    ) </dev/null >"$tmp_dir/$lane.log" 2>&1 &
    lane_pids+=("$!")
    lane_names+=("$lane")
  }

  spawn_lane host "$host_jobs" run_host_lane
  spawn_lane musl "$musl_jobs" run_musl_lane
  spawn_lane windows "$win_jobs" run_windows_lane

  lane_rcs=()
  for ((i = 0; i < ${#lane_pids[@]}; i++)); do
    wait_rc=0
    wait "${lane_pids[$i]}" || wait_rc=$?
    lane_rcs+=("$wait_rc")
  done
  lane_pids=()

  for ((i = 0; i < ${#lane_names[@]}; i++)); do
    lane="${lane_names[$i]}"
    wait_rc="${lane_rcs[$i]}"
    if [[ -f "$tmp_dir/$lane.log" ]]; then
      cat "$tmp_dir/$lane.log"
    fi
    if [[ -n ${GOODFETCH_GATE_TIMING_FILE:-} && -f "$tmp_dir/$lane.tsv" ]]; then
      cat "$tmp_dir/$lane.tsv" >>"$GOODFETCH_GATE_TIMING_FILE" || true
    fi
    if [[ -s "$tmp_dir/$lane.failed" ]]; then
      while IFS= read -r failed_name; do
        [[ -z "$failed_name" ]] || failed+=("$failed_name")
      done <"$tmp_dir/$lane.failed"
      status=1
    elif [[ $wait_rc -ne 0 ]]; then
      failed+=("$lane (exit $wait_rc)")
      status=1
    fi
  done
else
  run_host_lane
  run_musl_lane
  run_windows_lane
fi

if [[ $status -ne 0 ]]; then
  if [[ ${#failed[@]} -gt 0 ]]; then
    echo "error: cross-compile failed in: ${failed[*]}" >&2
  else
    echo "error: cross-compile failed (exit $status)" >&2
  fi
  exit "$status"
fi
if [[ ${#packages[@]} -gt 0 ]]; then
  if [[ $skip_benches_examples -eq 1 ]]; then
    echo "cross-compile: host-tests, linux-musl ($musl_target), and windows ($win_target) passed (scoped: ${packages[*]})."
  else
    echo "cross-compile: host-tests, host-benches-examples, linux-musl ($musl_target), and windows ($win_target) passed (scoped: ${packages[*]})."
  fi
else
  echo "cross-compile: host-tests, host-benches-examples, linux-musl ($musl_target), and windows ($win_target) passed."
fi
