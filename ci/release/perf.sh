#!/usr/bin/env bash
# `xtask perf` in a Linux gnu perf shard of the Release suite (ADR 0071: the
# merge queue adds Linux arm64), on the runner's own system, after
# .github/actions/host-tools and ci/host/perf-tools.sh. The base is the
# tested commit's first parent: `main` before the commit, as the group's
# base is in the merge queue.
#   build         before the deny: the base's and the commit's bench targets
#                 that `xtask affected` selects, partitioned across shards at
#                 crate level (LPT) so `resolve_base_targets` never splits a
#                 crate across shards;
#   pull-request  before the deny: the "Performance change" section of the
#                 pull request that merged the commit, if one did;
#   run           under the deny (ci/egress/under-deny.sh): measures and
#                 compares, writing the table to the job's summary page and
#                 the figures beside the JUnit files, which the results store
#                 keeps for the drift check. Keeps the working tree clean during
#                 `xtask perf run` so commit-cache persistence works. Non-aux
#                 shards (`perf_shard != aux_shard`, where `aux_shard=2` for
#                 `PERF_SHARDS >= 2` and `1` otherwise) set
#                 `GOODFETCH_PERF_SKIP_AUX=1` so shard 2 (1 target:
#                 `goodfetch-collie/startup`) remains sole owner of
#                 `size-limit` (`brotli`) and `protocol` (`wire-bytes`)
#                 preparation and measurement.
set -euo pipefail

part=${1:?usage: ci/release/perf.sh build|pull-request|run}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
# shellcheck source=ci/output-value.sh
source "$root/ci/output-value.sh"

perf_shard=${PERF_SHARD:-1}
perf_shards=${PERF_SHARDS:-1}
if ! [[ "$perf_shard" =~ ^[1-9][0-9]*$ && "$perf_shards" =~ ^[1-9][0-9]*$ ]] || ((perf_shard > perf_shards)); then
  echo "error: invalid PERF_SHARD=$perf_shard PERF_SHARDS=$perf_shards (expected 1 <= PERF_SHARD <= PERF_SHARDS)" >&2
  exit 2
fi

# Shard 2 (1 target: `goodfetch-collie/startup`) owns size-limit (`brotli`)
# and protocol (`wire-bytes`) preparation and reporting when `PERF_SHARDS >= 2`
# (shard 1 when `PERF_SHARDS == 1`), keeping heavy multi-crate shards (`1`,
# `3`–`5`) focused on gungraun builds. Non-aux shards set
# `GOODFETCH_PERF_SKIP_AUX=1`.
if ((perf_shards >= 2)); then
  aux_shard=2
else
  aux_shard=1
fi
if ((perf_shard != aux_shard)); then
  export GOODFETCH_PERF_SKIP_AUX="${GOODFETCH_PERF_SKIP_AUX:-1}"
fi

empty_shard_marker="target/perf/empty-shard"

xtask() {
  cargo run --quiet --locked --bin xtask -- "$@"
}

# Partition `<crate>/<bench>` targets at crate level using Longest Processing
# Time (LPT) scheduling. Keeping every target of a crate on the same shard is
# required because `xtask/src/perf/measure.rs`'s `resolve_base_targets` selects
# all bench targets of every crate present in `head_targets`, and splitting one
# crate across shards would trigger fatal `performance-removed` findings.
select_shard_targets() {
  local raw_targets=$1
  jq -nr \
    --arg targets "$raw_targets" \
    --argjson shard "$perf_shard" \
    --argjson shards "$perf_shards" '
      def target_weight:
        if endswith("/heap") then 20 else 10 end;
      def crate_weight($crate; $ts):
        if $crate == "goodfetch-foxhound" then 400
        elif $crate == "goodfetch-collie" then 300
        elif $crate == "goodfetch-frontier" then 101
        else ($ts | map(target_weight) | add // 0)
        end;
      ($targets | split(" ") | map(select(length > 0))) as $list
      | if ($list | length) == 0 then
          ""
        elif $shards == 1 then
          ($list | join(" "))
        else
          (
            $list
            | group_by(split("/")[0])
            | map(
                (.[0] | split("/")[0]) as $crate
                | (sort) as $ts
                | {
                    crate: $crate,
                    targets: $ts,
                    weight: crate_weight($crate; $ts)
                  }
              )
            | sort_by([-(.weight), .crate])
          ) as $crates
          | reduce $crates[] as $c (
              [range(0; $shards) | {load: 0, targets: []}];
              (
                to_entries
                | min_by([.value.load, .key])
                | .key
              ) as $idx
              | .[$idx].load += $c.weight
              | .[$idx].targets += $c.targets
            )
          | .[$shard - 1].targets
          | join(" ")
        end
    '
}

case "$part" in
  build)
    # Cap parallel rustc jobs during thin-LTO `[profile.bench]` compilation to 3
    # (matching `ci/release/cell.sh` on 4-vCPU / 16 GiB hosted runners).
    export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-3}"
    rm -f "$empty_shard_marker"
    selection=$(xtask affected --base HEAD^1 --head HEAD)
    all_targets=$(output_value bench-targets "$selection")
    shard_targets=$(select_shard_targets "$all_targets")
    if ((perf_shard != aux_shard)) && [[ -z "$shard_targets" ]]; then
      mkdir -p target/perf
      echo "shard ${perf_shard}/${perf_shards} has no assigned bench targets" >"$empty_shard_marker"
      echo "perf shard ${perf_shard}/${perf_shards}: no assigned bench targets; skipping build."
      exit 0
    fi
    echo "perf shard ${perf_shard}/${perf_shards}: targets=$shard_targets"
    xtask perf build --base HEAD^1 --bench-targets "$shard_targets"
    ;;
  pull-request)
    if [[ -f "$empty_shard_marker" ]]; then
      echo "perf shard ${perf_shard}/${perf_shards}: empty shard; skipping pull-request fetch."
      exit 0
    fi
    xtask perf pull-request --commit "$(git rev-parse HEAD)" \
      --repository "${GITHUB_REPOSITORY:?the job sets GITHUB_REPOSITORY}" \
      --save target/perf-pull-request.json
    ;;
  run)
    if [[ -f "$empty_shard_marker" ]]; then
      mkdir -p target/junit
      printf '{"figures":[]}\n' >target/junit/perf-figures.json
      echo "perf shard ${perf_shard}/${perf_shards}: empty shard; emitted empty perf-figures.json."
      exit 0
    fi
    status=0
    xtask perf run --pull-request target/perf-pull-request.json \
      --summary "${GITHUB_STEP_SUMMARY:?the job sets GITHUB_STEP_SUMMARY}" || status=$?
    # Keep the checkout 100% clean during `xtask perf run` so `clean_head_commit`
    # persists HEAD commit cache entries, then strip duplicate size-limit
    # (`brotli`) and protocol (`wire-bytes`) outputs on non-aux shards so
    # `aux_shard` remains authoritative in uploaded JUnit artifacts.
    if ((perf_shard != aux_shard)); then
      if [[ -f target/junit/perf-figures.json ]]; then
        tmp_figures=$(mktemp target/junit/perf-figures.XXXXXX)
        jq '.figures |= map(select(.figure != "brotli" and .figure != "wire-bytes"))' \
          target/junit/perf-figures.json >"$tmp_figures"
        mv "$tmp_figures" target/junit/perf-figures.json
      fi
      rm -f target/junit/perf/size-*.json target/junit/perf/protocol-*.json
    fi
    exit "$status"
    ;;
  *)
    echo "error: the part is build, pull-request or run, not $part" >&2
    exit 2
    ;;
esac
