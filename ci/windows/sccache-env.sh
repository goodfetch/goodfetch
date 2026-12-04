# Dedicated bounded sccache configuration shared by `ci/cross-compile.sh`
# (`just cross-compile`) and `ci/windows.sh` (`just windows`) for the
# `goodfetch-windows` container (spec #4360, issue 4363).
#
# Never mounts the host's `$HOME/.cache/sccache` directory or uses
# `--network=host`: each container runs its own isolated sccache daemon against
# a dedicated bounded directory (`GOODFETCH_WINDOWS_SCCACHE_DIR`, default
# `${XDG_CACHE_HOME:-$HOME/.cache}/goodfetch/sccache-windows`, cap `15G`) and
# stops it cleanly in an `EXIT` trap.
#
# Set `GOODFETCH_WINDOWS_SCCACHE=off` to omit the mount and `RUSTC_WRAPPER` for
# diagnostics.
# shellcheck shell=bash

# Prints the canonicalized dedicated Windows sccache cache directory (creating
# it if needed) when sccache is enabled, or nothing when
# `GOODFETCH_WINDOWS_SCCACHE=off`.
windows_sccache_cache_dir() {
  if [[ "${GOODFETCH_WINDOWS_SCCACHE:-on}" == "off" ]]; then
    return 0
  fi
  local cache_dir
  cache_dir="${GOODFETCH_WINDOWS_SCCACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/goodfetch/sccache-windows}"
  mkdir -p "$cache_dir"
  readlink -f "$cache_dir" 2>/dev/null || echo "$cache_dir"
}

# Prints NUL-separated `docker/podman run` flags (`--volume` and `--env`) for
# the dedicated Windows sccache cache rooted at `$1` (the workspace path).
# Emits nothing when `GOODFETCH_WINDOWS_SCCACHE=off`.
windows_sccache_container_args() {
  local workspace_dir=$1 cache_real cache_size
  cache_real=$(windows_sccache_cache_dir)
  [[ -n "$cache_real" ]] || return 0
  cache_size="${GOODFETCH_WINDOWS_SCCACHE_SIZE:-15G}"
  printf '%s\0' \
    --volume "$cache_real:/var/tmp/sccache" \
    --env RUSTC_WRAPPER=sccache \
    --env SCCACHE_DIR=/var/tmp/sccache \
    --env "SCCACHE_CACHE_SIZE=$cache_size" \
    --env "SCCACHE_BASEDIRS=$workspace_dir" \
    --env "SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS=CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH,OUT_DIR,MIME_TYPES_GENERATED_PATH"
}
