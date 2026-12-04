#!/usr/bin/env bash
# Runs the 20 independent asset-fetch scripts (`ci/*fetch*.sh`, `ci/*/fetch.sh`)
# in bounded parallel (GOODFETCH_FETCH_JOBS, default 6) with isolated logs,
# clean failure propagation, and a single SHA-256 stamp keyed on scripts, pin
# files, host/container environment, and fetch/download env vars (Spec #4378 /
# #4383 GE5). Set GOODFETCH_FETCH_FORCE=1 to bypass the stamp.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=ci/container.sh
source "$root/ci/container.sh"

sha256_stream() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 | awk '{print $1}'
  else
    echo "error: neither sha256sum nor shasum is installed" >&2
    exit 1
  fi
}

sha256_file() {
  local path="$1"
  if [[ ! -f "$path" ]]; then
    echo "error: missing fetch-assets input: $path" >&2
    exit 1
  fi
  sha256_stream < "$path"
}

scripts=(
  ci/lightpanda-fetch.sh
  ci/chrome-for-testing-fetch.sh
  ci/claude-code-fetch.sh
  ci/local-models-fetch.sh
  ci/toxiproxy-fetch.sh
  ci/lychee-fetch.sh
  ci/alpine/fetch.sh
  ci/integrations/fetch.sh
  ci/source-build/fetch.sh
  ci/valkey/fetch.sh
  ci/object-storage/fetch.sh
  ci/rustfs/fetch.sh
  ci/fake-gcs/fetch.sh
  ci/azurite/fetch.sh
  ci/postgres/fetch.sh
  ci/mariadb/fetch.sh
  ci/sftp/fetch.sh
  ci/ftp/fetch.sh
  ci/registry/fetch.sh
  ci/pypiserver/fetch.sh
)

pin_files=(
  crates/foxhound/goodfetch-fetch-tier/src/light_browser/pins.json
  crates/goodfetch-collie/src/pins.json
  test-support/claude-code/pins.toml
  test-support/local-models/pins.toml
  test-support/toxiproxy/pins.toml
  test-support/lychee/pins.toml
  ci/alpine/image.toml
  ci/integrations/images.toml
  ci/source-build/Containerfile
  ci/valkey/image.toml
  ci/object-storage/images.toml
  ci/rustfs/image.toml
  ci/fake-gcs/image.toml
  ci/azurite/image.toml
  ci/postgres/image.toml
  ci/mariadb/image.toml
  ci/sftp/image.toml
  ci/ftp/image.toml
  ci/registry/image.toml
  ci/pypiserver/image.toml
)

compute_stamp() {
  local rel digest engine var
  engine=$(container_engine || true)
  {
    printf 'os:%s\n' "$(uname -s)"
    printf 'arch:%s\n' "$(uname -m)"
    printf 'container_engine:%s\n' "$engine"
    printf 'CI:%s\n' "${CI:-}"
    printf 'HOME:%s\n' "${HOME:-}"

    while IFS= read -r var; do
      case "$var" in
        GOODFETCH_FETCH_FORCE|GOODFETCH_FETCH_JOBS|GOODFETCH_FETCH_STAMP_DIR)
          continue
          ;;
        GOODFETCH_FETCH_*|GOODFETCH_*_DOWNLOADS)
          printf 'env:%s=%s\n' "$var" "${!var-}"
          ;;
      esac
    done < <(compgen -e | LC_ALL=C sort)

    for rel in ci/fetch-assets.sh ci/container.sh "${scripts[@]}" "${pin_files[@]}"; do
      digest=$(sha256_file "$root/$rel")
      printf 'file:%s=%s\n' "$rel" "$digest"
    done
  } | sha256_stream
}

jobs="${GOODFETCH_FETCH_JOBS:-6}"
if [[ ! "$jobs" =~ ^[1-9][0-9]*$ ]]; then
  echo "error: GOODFETCH_FETCH_JOBS must be a positive integer, got '$jobs'" >&2
  exit 1
fi

stamp_dir="${GOODFETCH_FETCH_STAMP_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/goodfetch}"
stamp_file="${stamp_dir}/fetch-assets.stamp"
stamp_key=$(compute_stamp)

if [[ "${GOODFETCH_FETCH_FORCE:-0}" != "1" && -f "$stamp_file" ]]; then
  existing_stamp=$(<"$stamp_file")
  if [[ "$existing_stamp" == "$stamp_key" ]]; then
    echo "fetch-assets: up to date (${stamp_key:0:12}); set GOODFETCH_FETCH_FORCE=1 to re-run"
    exit 0
  fi
fi

log_dir=$(mktemp -d "${TMPDIR:-/tmp}/goodfetch-fetch-assets.XXXXXX")
cleanup() {
  rm -rf "$log_dir"
}
trap cleanup EXIT

has_wait_n=0
if (( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 3) )); then
  has_wait_n=1
fi

running=0
active_pids=()
for idx in "${!scripts[@]}"; do
  script="${scripts[$idx]}"
  while (( running >= jobs )); do
    if (( has_wait_n )); then
      wait -n || true
    else
      wait "${active_pids[0]}" || true
      active_pids=("${active_pids[@]:1}")
    fi
    running=$((running - 1))
  done

  log_file="$log_dir/${idx}.log"
  status_file="$log_dir/${idx}.status"
  (
    rc=0
    "$root/$script" >"$log_file" 2>&1 || rc=$?
    printf '%d\n' "$rc" >"$status_file"
    exit "$rc"
  ) &
  if (( ! has_wait_n )); then
    active_pids+=($!)
  fi
  running=$((running + 1))
done

wait || true

failed=0
failed_scripts=()
for idx in "${!scripts[@]}"; do
  script="${scripts[$idx]}"
  log_file="$log_dir/${idx}.log"
  status_file="$log_dir/${idx}.status"
  if [[ -f "$status_file" ]]; then
    rc=$(<"$status_file")
  else
    rc=1
  fi
  if [[ "$rc" != "0" ]]; then
    failed=$((failed + 1))
    failed_scripts+=("$script (exit $rc)")
    echo "=== FAILED: $script (exit $rc) ===" >&2
    if [[ -s "$log_file" ]]; then
      cat "$log_file" >&2
    fi
  elif [[ -s "$log_file" ]]; then
    cat "$log_file"
  fi
done

if (( failed > 0 )); then
  echo "error: fetch-assets failed ($failed/${#scripts[@]} scripts): ${failed_scripts[*]}" >&2
  exit 1
fi

mkdir -p "$stamp_dir"
stamp_tmp=$(mktemp "${stamp_dir}/fetch-assets.stamp.XXXXXX")
printf '%s\n' "$stamp_key" >"$stamp_tmp"
mv -f "$stamp_tmp" "$stamp_file"
