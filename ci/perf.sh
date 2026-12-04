#!/usr/bin/env bash
# `just perf [base]` (ADR 0071): `xtask perf` over the bench targets
# `xtask affected` selects, against `base` (the merge base with
# `origin/main` by default), with CI's thresholds. `just counted-rows`
# (`--counted-rows`): the Quality register's counted rows instead (ADR 0140),
# which read neither the bench build nor its figures, a step of their own in
# the gate, so `just preflight` runs them alone and the full gate on its tree
# reuses them.
#
#   - On Linux it runs natively, and needs Valgrind and gungraun-runner.
#   - Elsewhere it runs this script in the pinned Linux x86-64 CI image
#     (ci/image/Containerfile, built once under its hash tag) through Docker
#     or Podman, with the workspace mounted at its own path; Valgrind
#     supports Linux arm64, so an Apple-silicon machine runs it emulated.
#   - Without a container engine, or locally on Linux without the tools, it
#     lists itself as skipped with the reason (ADR 0061), as ci/tool.sh does;
#     in CI (`CI` set) a missing tool fails.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

# shellcheck source=ci/container.sh
source "$root/ci/container.sh"
# shellcheck source=ci/output-value.sh
source "$root/ci/output-value.sh"

requested=${1:-}
if [[ $requested == drift-scan ]]; then
  shift
  exec cargo run --quiet --bin xtask -- perf drift-scan "$@"
fi
if [[ $requested == checkpoint ]]; then
  shift
  exec cargo run --quiet --bin xtask -- perf checkpoint "$@"
fi
counting=no all_targets=no recipe="just perf"
forward_args=()
if [[ $requested == --counted-rows ]]; then
  counting=yes recipe="just counted-rows"
  forward_args=(--counted-rows)
elif [[ $requested == --all ]]; then
  all_targets=yes
  base=${2:-}
  forward_args=(--all)
  [[ -z "$base" ]] || forward_args+=("$base")
else
  base=$requested
  [[ -z "$base" ]] || forward_args=("$base")
fi
change=(--local)
if [[ $counting == yes ]]; then
  base=""
elif [[ -n "$base" ]]; then
  change=(--base "$base" --head HEAD)
else
  base=$(git merge-base origin/main HEAD)
fi

if [[ "$(uname -s)" != Linux ]]; then
  engine=$(container_engine)
  [[ -n "$engine" ]] || skip "$recipe" "it runs on Linux, and no container engine (Docker or Podman) is running on this host"
  # shellcheck source=ci/vm/common.sh
  source "$root/ci/vm/common.sh"
  if ! "$engine" image inspect "$CI_IMAGE" >/dev/null 2>&1; then
    echo "Building the CI image $CI_IMAGE once (ci/image/Containerfile)…" >&2
    "$engine" build --platform linux/amd64 --tag "$CI_IMAGE" --file ci/image/Containerfile ci/image
  fi
  # The workspace at its own path, so a worktree's `.git` file still points
  # at its repository; Linux build outputs and Cargo's registry in volumes of
  # their own, never in the host's target/.
  mounts=(--volume "$root:$root")
  common=$(git rev-parse --path-format=absolute --git-common-dir)
  [[ "$common" == "$root"/* ]] || mounts+=(--volume "$common:$common")
  # `--init`, so stopping this command (as `just pre-merge` does when the
  # gate is stopped) stops everything in the container.
  exec "$engine" run --rm --init --platform linux/amd64 "${mounts[@]}" --workdir "$root" \
    --volume goodfetch-perf-target:/var/tmp/target --env CARGO_TARGET_DIR=/var/tmp/target \
    --volume goodfetch-perf-cargo:/usr/local/cargo/registry \
    --env GIT_CONFIG_COUNT=1 --env GIT_CONFIG_KEY_0=safe.directory --env GIT_CONFIG_VALUE_0='*' \
    ${GOODFETCH_PERF_PULL_REQUEST:+--env GOODFETCH_PERF_PULL_REQUEST} \
    "$CI_IMAGE" ci/perf.sh ${forward_args[@]+"${forward_args[@]}"}
fi

# The rows of counted work (ADR 0140):
# 1. `xtask counts --fast`: cross-platform deterministic in-memory CountedWork
#    and CountingVfs invariants across B1-B4 (zero Valgrind, zero strace, zero
#    --prove).
# 2. `xtask counts --deep`: Callgrind/DHAT rows under the unified `bench`
#    profile (including B4 median-of-3), `E1.handled_page_wire_share`
#    (`GOODFETCH_CALLGRIND_NAMES`), and Linux `strace` cross-checks.
# 3. `--prove`: runs ONLY when explicitly requested (`GOODFETCH_COUNTS_PROVE=1`)
#    or when counter-infrastructure inputs changed since `prove_base`.
counted_rows_fast() {
  local prove_base=$1
  nice -n 10 cargo run --quiet --bin xtask -- counts --fast
  if [[ ${GOODFETCH_COUNTS_PROVE:-0} == 1 ]]; then
    nice -n 10 cargo run --quiet --bin xtask -- counts --fast --prove
  else
    nice -n 10 cargo run --quiet --bin xtask -- counts --fast --prove-if-changed "$prove_base"
  fi
}

counted_rows_deep() {
  local prove_base=$1
  nice -n 10 cargo run --quiet --bin xtask -- counts --deep
  if [[ ${GOODFETCH_COUNTS_PROVE:-0} == 1 ]]; then
    nice -n 10 cargo run --quiet --bin xtask -- counts --deep --prove
    nice -n 10 cargo run --quiet --bin xtask -- counts --strace --prove
  else
    nice -n 10 cargo run --quiet --bin xtask -- counts --deep --prove-if-changed "$prove_base"
    nice -n 10 cargo run --quiet --bin xtask -- counts --strace --prove-if-changed "$prove_base"
  fi
}

# `--counted-rows`: the rows alone, at `nice -n 10` (TESTING.md's priority
# for load beside other work), so they yield the CPU to the gate's other
# steps and take all of it on an idle host.
if [[ $counting == yes ]]; then
  prove_base=$(git merge-base origin/main HEAD 2>/dev/null || git rev-parse --verify --quiet HEAD~1 2>/dev/null || echo HEAD)
  counted_rows_fast "$prove_base"
  command -v valgrind >/dev/null 2>&1 ||
    skip "just counted-rows" "Valgrind is not installed on this host"
  command -v gungraun-runner >/dev/null 2>&1 ||
    skip "just counted-rows" "the rows read under Valgrind need gungraun-runner, which is not installed on this host"
  counted_rows_deep "$prove_base"
  exit 0
fi

command -v valgrind >/dev/null 2>&1 || skip "$recipe" "Valgrind is not installed on this host"
command -v gungraun-runner >/dev/null 2>&1 || skip "just perf" "gungraun-runner is not installed on this host"

if [[ $all_targets == yes ]]; then
  targets=$(cargo metadata --format-version 1 --no-deps \
    | jq -r '[.packages[] | .name as $p | .targets[] | select(.kind | index("bench")) | "\($p)/\(.name)"] | sort | join(" ")')
else
  selection=$(cargo run --quiet --bin xtask -- affected "${change[@]}")
  targets=$(output_value bench-targets "$selection")
fi
records_args=()
if [[ -z "$requested" && -x "$root/ci/gate-records.sh" ]]; then
  records_dir=$("$root/ci/gate-records.sh" 2>/dev/null || true)
  if [[ -n "$records_dir" && -d "$records_dir" ]]; then
    records_args=(--records "$records_dir")
  fi
fi
cargo run --quiet --bin xtask -- perf build --base "$base" --bench-targets "$targets" "${records_args[@]}"

# `just merge` saves the pull request's acceptance (ci/merge-pr.sh); without
# it, every figure past its threshold is reported. Until M1's optimization
# pass, each is a note that fails nothing, and only a broken measurement
# fails (`xtask perf`'s `GATING`, ADR 0134 as amended on 2026-10-22).
cargo run --quiet --bin xtask -- perf run \
  ${GOODFETCH_PERF_PULL_REQUEST:+--pull-request "$GOODFETCH_PERF_PULL_REQUEST"}
