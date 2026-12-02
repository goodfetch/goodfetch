#!/usr/bin/env bash
# Tracked portable gate build environment defaults (spec #4334, #4338; owner
# decision P13, 2026-12-01).
# Sourced by `ci/gate-host.sh` (inheriting into `just pre-merge`, `just merge`,
# and `just t3-run`) and sourceable by developer shells.
# Keeps to bash 3.2, which stock macOS runs.
#
# Non-destructive: every variable preserves an explicit caller-supplied value
# and never hardcodes host-specific filesystem paths (such as `/g` or `/mnt`).

# Disable incremental compilation for gate builds so Cargo artifacts stay
# reproducible and avoid incremental-cache bloat.
if [[ -z ${CARGO_INCREMENTAL+x} ]]; then
  export CARGO_INCREMENTAL=0
fi

# Keep line-tables-only debuginfo for dev and test profiles to cut link time
# and disk usage while preserving readable stack traces.
if [[ -z ${CARGO_PROFILE_DEV_DEBUG+x} ]]; then
  export CARGO_PROFILE_DEV_DEBUG=line-tables-only
fi
if [[ -z ${CARGO_PROFILE_TEST_DEBUG+x} ]]; then
  export CARGO_PROFILE_TEST_DEBUG=line-tables-only
fi

# On Linux x86_64, use `mold` when available on PATH without clobbering an
# explicit caller-provided linker flag. On macOS, Windows, or hosts without
# `mold`, fall back cleanly to the platform default linker with zero errors.
if [[ -z ${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS+x} ]]; then
  _gf_build_os=$(uname -s 2>/dev/null || true)
  _gf_build_arch=$(uname -m 2>/dev/null || true)
  if [[ $_gf_build_os == Linux && $_gf_build_arch == x86_64 ]] && command -v mold >/dev/null 2>&1; then
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"
  fi
  unset _gf_build_os _gf_build_arch
fi

# Portable compiler-cache accuracy defaults when sccache is active (without
# forcing sccache where unavailable).
if [[ -z ${SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS+x} ]]; then
  case "${RUSTC_WRAPPER:-}${GOODFETCH_SCCACHE:-}" in
    *sccache*)
      export SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS="CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH,OUT_DIR,MIME_TYPES_GENERATED_PATH"
      ;;
  esac
fi

# Respect caller TMPDIR without hardcoding host-specific temporary paths.
if [[ -n ${TMPDIR:-} ]]; then
  export TMPDIR
fi
