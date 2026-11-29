#!/usr/bin/env bash
# Untrusted build, run and corpus-minimization entry point for the private
# fuzzing repository (`goodfetch/goodfetch-fuzzing`, spec #130, issue 320;
# ADR 0067).
#
# Modes:
#   fetch                                             Pre-fetch locked fuzz crates before deny
#   run --mode <code-change|batch> --budget-seconds N --out <dir>
#   minimize --out <dir>
#
# Runs with zero secrets and zero GitHub permissions under `--network=none`
# (ADR 0043). Crash summaries are written as JSON under `<out>/crashes/` for a
# separate reporting job to file via `xtask release fuzz-report`.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

pinned() { sed -n "s/^$1 = \"\(.*\)\"\$/\1/p" ci/sanitizer-toolchain.toml; }

file_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

discover_fuzz_crates() {
  local manifest
  while IFS= read -r manifest; do
    if grep -q '^cargo-fuzz = true' "$manifest"; then
      dirname "$manifest"
    fi
  done < <(git ls-files -- 'fuzz/Cargo.toml' '*/fuzz/Cargo.toml')
}

discover_targets() {
  local crate=$1
  sed -n 's/^name = "\(.*\)"$/\1/p' "$crate/Cargo.toml" | tail -n +2
}

cmd=${1:-}
shift || true

case "$cmd" in
  fetch)
    exec ci/fuzz-check.sh fetch
    ;;
  run)
    mode="batch"
    budget_seconds=3600
    out_dir="target/fuzz-out"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --mode)
          mode=${2:?--mode requires code-change or batch}
          shift 2
          ;;
        --budget-seconds)
          budget_seconds=${2:?--budget-seconds requires a positive integer}
          shift 2
          ;;
        --out)
          out_dir=${2:?--out requires a directory path}
          shift 2
          ;;
        *)
          echo "usage: ci/private-fuzz/run.sh run --mode <code-change|batch> --budget-seconds <n> --out <dir>" >&2
          exit 2
          ;;
      esac
    done
    case "$mode" in
      code-change | batch) ;;
      *)
        echo "error: unsupported fuzz mode '${mode}' (expected code-change or batch)" >&2
        exit 2
        ;;
    esac
    toolchain=$(pinned toolchain)
    mkdir -p "$out_dir/crashes" "$out_dir/corpus"
    mapfile -t crates < <(discover_fuzz_crates)
    if [[ ${#crates[@]} -eq 0 ]]; then
      echo "No fuzz targets found; nothing to run."
      exit 0
    fi

    targets=()
    for crate in "${crates[@]}"; do
      while IFS= read -r target; do
        [[ -n "$target" ]] || continue
        targets+=("${crate}:${target}")
      done < <(discover_targets "$crate")
    done
    total=${#targets[@]}
    if [[ "$total" -eq 0 ]]; then
      echo "No fuzz targets declared; nothing to run."
      exit 0
    fi
    per_target=$((budget_seconds / total))
    if [[ "$per_target" -lt 1 ]]; then
      per_target=1
    fi

    for entry in "${targets[@]}"; do
      crate=${entry%%:*}
      target=${entry#*:}
      corpus_dir="$out_dir/corpus/$crate/$target"
      crash_dir="$out_dir/crashes/$crate/$target"
      log_file="$out_dir/${crate//\//_}_${target}.log"
      mkdir -p "$corpus_dir"
      CARGO_TARGET_DIR="$root/target/fuzz/$crate" \
        cargo "+$toolchain" fuzz build --fuzz-dir "$crate" "$target"
      set +e
      CARGO_TARGET_DIR="$root/target/fuzz/$crate" \
        cargo "+$toolchain" fuzz run --fuzz-dir "$crate" "$target" "$corpus_dir" \
        -- -max_total_time="$per_target" >"$log_file" 2>&1
      status=$?
      set -e
      if [[ "$status" -ne 0 ]]; then
        mkdir -p "$crash_dir"
        cp "$log_file" "$crash_dir/output.log"
        sig=$(file_sha256 "$log_file" | cut -c1-16)
        summary=$(tail -n 30 "$log_file")
        jq -n \
          --arg target "$target" \
          --arg signature "$sig" \
          --arg summary "$summary" \
          --arg mode "$mode" \
          '{target: $target, signature: $signature, summary: $summary, mode: $mode}' \
          >"$crash_dir/crash.json"
      fi
    done
    ;;
  minimize)
    out_dir="target/fuzz-out"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --out)
          out_dir=${2:?--out requires a directory path}
          shift 2
          ;;
        *)
          echo "usage: ci/private-fuzz/run.sh minimize --out <dir>" >&2
          exit 2
          ;;
      esac
    done
    toolchain=$(pinned toolchain)
    mkdir -p "$out_dir/corpus" "$out_dir/coverage"
    mapfile -t crates < <(discover_fuzz_crates)
    for crate in "${crates[@]}"; do
      while IFS= read -r target; do
        [[ -n "$target" ]] || continue
        corpus_dir="$out_dir/corpus/$crate/$target"
        mkdir -p "$corpus_dir"
        CARGO_TARGET_DIR="$root/target/fuzz/$crate" \
          cargo "+$toolchain" fuzz cmin --fuzz-dir "$crate" "$target" "$corpus_dir"
      done < <(discover_targets "$crate")
    done
    ;;
  *)
    echo "usage: ci/private-fuzz/run.sh <fetch|run|minimize> [options]" >&2
    exit 2
    ;;
esac
