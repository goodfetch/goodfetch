#!/usr/bin/env bash
# Early CrossCompile guard step for the T1 (quick) and full gate forms (ADR
# 0135; spec #4185, issue 4195; spec #4360, issue 4361): builds and links every
# workspace library, binary, unit test, and `tests/it/` integration test binary
# without executing tests (`host-tests`), checks all benchmark and example
# targets (`host-benches-examples`), and runs `cargo check` for the Linux musl
# and Windows targets so cross-platform and integration-test compile errors can
# never merge silently onto `main`.
#
# Set GOODFETCH_CROSS_COMPILE_DIRECT=1 to invoke `cargo check --target ...`
# directly on the host without `ci/musl/cargo` or the `goodfetch-windows`
# container (used for pure-Rust fixture workspaces and hosts without containers).
set -euo pipefail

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

run_subcheck() {
  local name=$1 phase=$2 t0 t1 rc=0 elapsed
  shift 2
  t0=$(date -u +%s)
  echo "== cross-compile[$name]: $*"
  "$@" || rc=$?
  t1=$(date -u +%s)
  elapsed=$((t1 - t0))
  if [[ -n ${GOODFETCH_GATE_TIMING_FILE:-} ]]; then
    printf 'phase\t%s\t%s\t%s\t%s\t%s\t%s\n' "$phase" "$elapsed" "$rc" "$t0" "$t1" "$name" >>"$GOODFETCH_GATE_TIMING_FILE" || true
    if [[ ($name == linux-musl && ${use_musl_zig:-0} -eq 1) || ($name == windows && ${use_win_container:-0} -eq 1) ]]; then
      printf 'cargo_build\tcheck:%s\t%s\t%s\t%s\t%s\n' "$name" "$elapsed" "$rc" "$t0" "$t1" >>"$GOODFETCH_GATE_TIMING_FILE" || true
    fi
  fi
  if [[ $rc -ne 0 ]]; then
    failed+=("$name")
    status=1
  fi
}

# 1. Build and link all workspace libraries, binaries, unit tests, and
#    `tests/it/` integration test binaries in a single pass (attributed to
#    link_seconds), aligning the Cargo profile with `justfile`'s `test_profile`
#    (`ci-test` when `CI` is non-empty, default `test` locally). Then check
#    benchmark and example targets reusing those `.rlib`s (attributed to
#    compile_seconds).
test_profile_args=()
if [[ -n "${GOODFETCH_TEST_PROFILE:-}" ]]; then
  if [[ "$GOODFETCH_TEST_PROFILE" != "test" ]]; then
    test_profile_args=(--profile "$GOODFETCH_TEST_PROFILE")
  fi
elif [[ -n "${CI:-}" ]]; then
  test_profile_args=(--profile ci-test)
fi
run_subcheck host-tests link cargo test ${locked[@]+"${locked[@]}"} ${test_profile_args[@]+"${test_profile_args[@]}"} --no-run --workspace
run_subcheck host-benches-examples compile cargo check ${locked[@]+"${locked[@]}"} --workspace --benches --examples

# 3. Check Linux musl target (x86_64-unknown-linux-musl).
musl_target=${GOODFETCH_CROSS_COMPILE_MUSL_TARGET:-x86_64-unknown-linux-musl}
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
  target_stamp_ensure "$target_root/$musl_target" "$musl_stamp"
  run_subcheck linux-musl compile "$here/musl/cargo" check "${locked[@]}" \
    --target "$musl_target" --workspace --all-targets
else
  musl_stamp=$(printf 'mode=direct\ntarget=%s\nrustc=%s' "$musl_target" "$rustc_vv")
  target_stamp_ensure "$target_root/$musl_target" "$musl_stamp"
  run_subcheck linux-musl compile cargo check "${locked[@]}" \
    --target "$musl_target" --workspace --all-targets
fi

# 4. Check Windows target (x86_64-pc-windows-msvc, or x86_64-pc-windows-gnu).
win_target=${GOODFETCH_CROSS_COMPILE_WINDOWS_TARGET:-x86_64-pc-windows-msvc}
use_win_container=0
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
  win_stamp=$(printf 'mode=container\ntarget=%s\nimage=%s\ndigest=%s\n%s' \
    "$win_target" "$win_image" "$win_image_digest" "$win_sdk_stamp")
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
  win_env=(
    --env GIT_CONFIG_COUNT=1
    --env GIT_CONFIG_KEY_0=safe.directory
    --env "GIT_CONFIG_VALUE_0=*"
    --env CARGO_TARGET_DIR=/var/tmp/target
    --env CARGO_INCREMENTAL=0
  )
  [[ -z "${CARGO_BUILD_JOBS:-}" ]] || win_env+=(--env "CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS")
  run_subcheck windows compile "$engine" run --rm --init --platform linux/amd64 \
    "${win_mounts[@]}" --workdir "$workspace" "${win_env[@]}" "$win_image" \
    bash -euo pipefail -c \
    "source \"$here/windows/xwin-env.sh\"; eval \"\$(cargo xwin env --target $win_target)\"; cargo check ${locked[*]} --target $win_target --workspace --all-targets"
else
  run_subcheck windows compile cargo check "${locked[@]}" \
    --target "$win_target" --workspace --all-targets
fi

if [[ $status -ne 0 ]]; then
  echo "error: cross-compile failed in: ${failed[*]}" >&2
  exit "$status"
fi
echo "cross-compile: host-tests, host-benches-examples, linux-musl ($musl_target), and windows ($win_target) passed."
