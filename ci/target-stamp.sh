# shellcheck shell=bash
# External-input stamp guard for preserved cross-target Cargo build directories
# (spec #4301 / #4303). Sourced, never run; keeps to bash 3.2.
#
# Records `.goodfetch-input-stamp` inside a preserved target directory. When
# the directory already exists and its stamp is missing or differs from the
# current external inputs, the directory is emptied before the next build so
# stale cross-target artifacts can never survive a toolchain, container image,
# or Windows SDK cache change.

target_stamp_ensure() {
  local dir=$1 expected=$2 stamp_file current
  stamp_file="$dir/.goodfetch-input-stamp"
  if [[ -d "$dir" ]]; then
    if [[ -f "$stamp_file" ]]; then
      current=$(cat "$stamp_file" 2>/dev/null || true)
    else
      current=""
    fi
    if [[ ! -f "$stamp_file" || "$current" != "$expected" ]]; then
      echo "target-stamp: invalidated $dir (external input stamp changed or missing)" >&2
      rm -rf "$dir"
    fi
  fi
  mkdir -p "$dir"
  printf '%s\n' "$expected" >"$stamp_file"
}
