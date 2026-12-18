#!/usr/bin/env bash
# Pulls the install harness's pinned Alpine image (ci/alpine/image.toml) with
# the container engine that answers on this host, so the Release suite's
# wheel installs on Alpine run it under ADR 0043's deny with no download
# (goodfetch_test_support.install). Part of `just fetch`. Nothing is pulled
# on a host that is not Linux, where those installs do not run, when the
# image is already there, or when no engine answers: the installs then fail
# with the command that pulls it, never skip. It tests nothing, so it may
# retry (ADR 0064).
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)

[[ "$(uname -s)" == Linux ]] || exit 0
engines=()
for candidate in docker podman; do
  if command -v "$candidate" >/dev/null 2>&1 && "$candidate" info >/dev/null 2>&1; then
    engines+=("$candidate")
  fi
done
if [[ ${#engines[@]} -eq 0 ]]; then
  echo "No container engine answers: the Alpine image of ci/alpine/image.toml is not pulled"
  exit 0
fi

key() { sed -n "s/^$1 = \"\\(.*\\)\"\$/\\1/p" "$root/ci/alpine/image.toml"; }
image="$(key repository)@$(key digest)"
pull_with_engine() {
  local eng=$1
  "$eng" image inspect "$image" >/dev/null 2>&1 && return 0
  for attempt in 1 2 3; do
    "$eng" pull --quiet "$image" >/dev/null && return 0
    echo "pulling $image with $eng failed (attempt $attempt of 3)" >&2
    sleep $((attempt * 5))
  done
  return 1
}
for eng in "${engines[@]}"; do
  pull_with_engine "$eng"
done
