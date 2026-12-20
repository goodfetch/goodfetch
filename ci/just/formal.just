# Formal verification recipes: TLC, Miri, Loom, and deterministic simulation (`R4`, #4347).

# Keeps each tool of test-support/models/tools.toml in target/tla-tools/,
# downloading only a file that lacks its pinned SHA-256; a download whose
# SHA-256 differs fails (ADR 0060).
# The tools are a release asset of this repository, read with GITHUB_TOKEN
# or the GitHub CLI's token while the repository is private.
# Downloads the pinned pair of TLA+ tools, before the outbound-traffic deny.
tlc-fetch:
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      {{ _xtask }} tlc fetch

# Each model of test-support/models/ runs with its small.cfg; `--config
# large` takes the nightly job's constants, and `--config <variant>` a
# model's own variant (ADR 0060). Needs Java 11 or later.
# Model-checks TLA+ models with TLC: `just tlc <model>…` or `just tlc --all`.
tlc *arguments:
    {{ quote(just_executable()) }} {{ _just_xtask }} tlc-fetch
    {{ _xtask }} tlc run {{ arguments }}

# Each model's trace spec (`trace_spec` in its model.toml) checks the
# committed traces of real runs it names, built on the template of
# test-support/models/trace-validation/ (ADR 0060); a model with no trace
# spec is skipped. `--trace <file>` validates one other trace, and
# `--expect unmatched` expects it to fail. Needs Java 11 or later.
# Validates traces of real runs against TLA+ models: `just tlc-validate <model>…` or `--all`.
tlc-validate *arguments:
    {{ quote(just_executable()) }} {{ _just_xtask }} tlc-fetch
    {{ _xtask }} tlc validate {{ arguments }}

# A job that passes the models is so shown able to fail, run fencing's
# model to reach the zombie copy its destinations fence (`zombie.cfg`), and
# each trace validation to refuse a trace altered by hand.
# The TLC job's self-test: the sample's broken variant and run fencing's zombie variant must fail their invariants, and a slices trace with a Slice past the Limit and a lease trace with a late commit counted must fail their validation.
tlc-self-test:
    {{ quote(just_executable()) }} {{ _just_xtask }} tlc-fetch
    {{ _xtask }} tlc run sample --config broken --expect invariant-violated
    {{ _xtask }} tlc run run-fencing --config zombie --expect invariant-violated
    {{ _xtask }} tlc validate slices --trace test-support/models/slices/slice-past-the-limit.ndjson --expect unmatched
    {{ _xtask }} tlc validate run-fencing --trace test-support/models/run-fencing/commit-after-expiry.ndjson --expect unmatched
    {{ _xtask }} tlc validate lead-epoch --trace test-support/models/lead-epoch/ack-without-raise.ndjson --expect unmatched
    {{ _xtask }} tlc validate partition-handoff --trace test-support/models/partition-handoff/admit-before-ack.ndjson --expect unmatched
    {{ _xtask }} tlc validate degraded-shares --trace test-support/models/degraded-shares/admit-after-degraded-max.ndjson --expect unmatched

# Miri over the pure-Rust `unsafe` modules that opt in through ci/miri.toml
# (STYLE.md, `unsafe`). Honors gate budget grants under
# `GOODFETCH_GATE_RUNTIME_GRANT_MIRI_{JOBS,THREADS}` with bounded local defaults.
miri:
    #!/usr/bin/env bash
    set -euo pipefail
    read_list() { uv run --frozen --quiet python -c "import tomllib; miri = tomllib.load(open('ci/miri.toml', 'rb')); $1"; }
    modules=$(read_list 'print("\n".join(m["crate"] + "\t" + m["filter"] for m in miri["module"]))')
    if [[ -z "$modules" ]]; then
      echo "Miri: no module opts in yet (ci/miri.toml)"
      exit 0
    fi
    toolchain=$(read_list 'print(miri["toolchain"])')
    miri_jobs="${GOODFETCH_GATE_RUNTIME_GRANT_MIRI_JOBS:-4}"
    [[ "$miri_jobs" =~ ^[1-9][0-9]*$ ]] || miri_jobs=4
    miri_threads="${GOODFETCH_GATE_RUNTIME_GRANT_MIRI_THREADS:-4}"
    [[ "$miri_threads" =~ ^[1-9][0-9]*$ ]] || miri_threads=4
    # Guard preserved `target/miri` with an external-input stamp (`X-30`, `#4530`).
    # shellcheck source=ci/target-stamp.sh
    source ci/target-stamp.sh
    miri_target_dir="${CARGO_TARGET_DIR:-$PWD/target}/miri"
    miri_rustc_vv=$(rustc "+$toolchain" -vV 2>/dev/null | tr '\n' '|' || true)
    miri_ver=$(cargo "+$toolchain" miri -V 2>/dev/null | tr '\n' '|' || true)
    miri_stamp=$(printf 'toolchain=%s\nrustc=%s\nmiri=%s\nrustflags=%s\nencoded_rustflags=%s\nmiriflags=%s' \
      "$toolchain" "$miri_rustc_vv" "$miri_ver" "${RUSTFLAGS:-}" "${CARGO_ENCODED_RUSTFLAGS:-}" "${MIRIFLAGS:-}")
    target_stamp_ensure "$miri_target_dir" "$miri_stamp"
    # Each module runs once; a `for` loop with no `break` retries nothing
    # (xtask no-retry).
    set -f
    IFS=$'\n'
    for module in $modules; do
      cargo "+$toolchain" miri test --jobs "$miri_jobs" --package "${module%%$'\t'*}" --lib -- "${module#*$'\t'}" --test-threads="$miri_threads"
    done

# loom over the modules that opt in through ci/loom.toml (ADR 0060): each
# crate's unit tests built with `--cfg goodfetch_loom`, under which its
# `sync` module maps its locks to loom's, in a build folder of their own,
# `target/loom/`, which no other step reads. Honors gate budget grants under
# `GOODFETCH_GATE_RUNTIME_GRANT_LOOM_{JOBS,THREADS}` with bounded local defaults.
loom:
    #!/usr/bin/env bash
    set -euo pipefail
    read_list() { uv run --frozen --quiet python -c "import tomllib; loom = tomllib.load(open('ci/loom.toml', 'rb')); $1"; }
    modules=$(read_list 'print("\n".join(m["crate"] + "\t" + m["filter"] for m in loom["module"]))')
    preemptions=$(read_list 'print(loom["preemptions"])')
    loom_jobs="${GOODFETCH_GATE_RUNTIME_GRANT_LOOM_JOBS:-4}"
    [[ "$loom_jobs" =~ ^[1-9][0-9]*$ ]] || loom_jobs=4
    loom_threads="${GOODFETCH_GATE_RUNTIME_GRANT_LOOM_THREADS:-4}"
    [[ "$loom_threads" =~ ^[1-9][0-9]*$ ]] || loom_threads=4
    # Guard preserved `target/loom` with an external-input stamp (`X-30`, `#4530`).
    # shellcheck source=ci/target-stamp.sh
    source ci/target-stamp.sh
    loom_target_dir="${CARGO_TARGET_DIR:-$PWD/target}/loom"
    loom_rustc_vv=$(rustc -vV 2>/dev/null | tr '\n' '|' || true)
    loom_rustflags="${RUSTFLAGS:-} --cfg goodfetch_loom"
    loom_stamp=$(printf 'rustc=%s\nrustflags=%s\nencoded_rustflags=%s\npreemptions=%s' \
      "$loom_rustc_vv" "$loom_rustflags" "${CARGO_ENCODED_RUSTFLAGS:-}" "$preemptions")
    target_stamp_ensure "$loom_target_dir" "$loom_stamp"
    # Each module runs once; a `for` loop with no `break` retries nothing
    # (xtask no-retry).
    set -f
    IFS=$'\n'
    for module in $modules; do
      RUSTFLAGS="$loom_rustflags" CARGO_TARGET_DIR="$loom_target_dir" \
        LOOM_MAX_PREEMPTIONS="$preemptions" \
        cargo test --locked --jobs "$loom_jobs" --package "${module%%$'\t'*}" --lib -- "${module#*$'\t'}" --test-threads="$loom_threads"
    done

# The gate's Simulation step (ADR 0060, issue 359): every scenario of every
# crate's `tests/it/simulation/`, built with `--cfg tokio_unstable` in
# `target/simulation/`, which no other step reads, run at the Pre-merge
# suite's case count from each of 16 fixed seeds (GOODFETCH_TEST_SEED 1 to
# 16). Each scenario's generator runs its committed Fault plans
# (`fixtures/fault_plans/<scenario>/`) before its generated ones, and its
# determinism check reruns 4 seeds drawn from the test's. A red seed names
# itself and the command that runs it again. The scenarios run no test tool,
# so the step builds none beside the host's suites. A scenario of a module a
# TLA+ model describes writes each seed's model trace into
# `target/simulation/model-traces/seed-<seed>/<model>/`
# (`GOODFETCH_MODEL_TRACES`), and TLC then validates each one against the
# model's trace spec (issue 360); without Java that part is listed as skipped.
# The test binaries are compiled once via `cargo nextest list --list-type
# binaries-only` and the 16 seeds run through a continuous bounded worker pool
# (4-8 concurrent seeds, `GOODFETCH_SIMULATION_JOBS`) with disjoint per-seed
# trace subdirectories.
simulation:
    #!/usr/bin/env bash
    set -euo pipefail
    sim_target_dir="${CARGO_TARGET_DIR:-$PWD/target}/simulation"
    traces="$sim_target_dir/model-traces"
    sim_meta_dir="$sim_target_dir/nextest-metadata"
    sim_logs_dir="$sim_target_dir/seed-logs"
    rm -rf "$traces" "$sim_meta_dir" "$sim_logs_dir"
    mkdir -p "$traces" "$sim_meta_dir" "$sim_logs_dir"
    metadata=$(cargo metadata --no-deps --format-version 1)
    packages=()
    while IFS= read -r folder; do
      packages+=(-p "$(jq -r --arg manifest "$PWD/${folder%/tests/it/simulation}/Cargo.toml" \
        '.packages[] | select(.manifest_path == $manifest) | .name' <<<"$metadata")")
    done < <(find crates -type d -path '*/tests/it/simulation' -not -path '*/target/*' | LC_ALL=C sort)
    if [[ ${#packages[@]} -eq 0 ]]; then
      echo "No crate has a Simulation scenario."
      exit 0
    fi
    # Build simulation test binaries once and reuse metadata across all 16 seeds.
    sim_cargo_meta="$sim_meta_dir/cargo-metadata.json"
    sim_bin_meta="$sim_meta_dir/binaries-metadata.json"
    cargo metadata --format-version 1 > "$sim_cargo_meta"
    RUSTFLAGS="${RUSTFLAGS:-} --cfg tokio_unstable" CARGO_TARGET_DIR="$sim_target_dir" \
      cargo nextest list --locked --list-type binaries-only --message-format json \
      "${packages[@]}" --test it --cargo-profile {{ test_profile }} \
      > "$sim_bin_meta"
    # Each seed runs once; a `for` loop with no `break` retries nothing
    # (xtask no-retry). In T3 (`GOODFETCH_SWARM_T3=1`), seeds rotate from a
    # fresh base seed (printed for replay) with Swarm Testing active; T1/T2
    # stay on fixed deterministic seeds 1..=16.
    red=()
    sim_filter='test(/^simulation::/)'
    if [[ ${GOODFETCH_SWARM_T3:-0} == 1 ]]; then
      sim_filter='test(/^simulation::.*fault_plans$/)'
      if [[ -n ${GOODFETCH_SWARM_BASE_SEED:-} ]]; then
        base_seed=$GOODFETCH_SWARM_BASE_SEED
      else
        raw_hex=$(od -An -tx1 -N7 /dev/urandom 2>/dev/null | tr -d '[:space:]' || printf '%x' "$(date +%s)")
        base_seed=$((0x${raw_hex} & 0x1fffffffffffff))
        ((base_seed > 0)) || base_seed=1
      fi
      echo "T3 Swarm DST mode: rotating 16 seeds starting at base_seed=$base_seed"
      seeds=()
      for offset in $(seq 0 15); do
        seeds+=($((base_seed + offset)))
      done
    else
      seeds=(1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16)
    fi
    total_threads="${NEXTEST_TEST_THREADS:-$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)}"
    [[ "$total_threads" =~ ^[1-9][0-9]*$ ]] || total_threads=4
    if [[ -n ${GOODFETCH_SIMULATION_JOBS:-} && ${GOODFETCH_SIMULATION_JOBS} =~ ^[1-9][0-9]*$ ]]; then
      sim_jobs="$GOODFETCH_SIMULATION_JOBS"
    else
      sim_jobs=$((total_threads / 3))
      ((sim_jobs >= 4)) || sim_jobs=4
      ((sim_jobs <= 8)) || sim_jobs=8
    fi
    ((sim_jobs <= ${#seeds[@]})) || sim_jobs=${#seeds[@]}
    per_seed_threads=$((total_threads / sim_jobs))
    ((per_seed_threads >= 1)) || per_seed_threads=1
    nextest_bin="${GOODFETCH_REAL_CARGO_NEXTEST:-cargo-nextest}"
    skip_nextest=()
    if [[ -n "${GOODFETCH_TEST_QUARANTINE_FILE:-}" && -s "$GOODFETCH_TEST_QUARANTINE_FILE" ]]; then
      exclusions=$(cat "$GOODFETCH_TEST_QUARANTINE_FILE")
    else
      exclusions=$({{ _xtask }} quarantine exclude)
    fi
    if [[ -n "$exclusions" ]]; then
      skips=$(ci/nextest-skips.sh "$exclusions")
      while IFS= read -r argument; do
        [[ -z "$argument" ]] || skip_nextest+=("$argument")
      done <<< "$skips"
    fi
    echo "Running ${#seeds[@]} simulation seeds (${sim_jobs} concurrent, ${per_seed_threads} test threads/seed)"
    total=${#seeds[@]}
    sim_queue_dir="$sim_meta_dir/queue"
    sim_rc_dir="$sim_meta_dir/rc"
    rm -rf "$sim_queue_dir" "$sim_rc_dir"
    mkdir -p "$sim_queue_dir" "$sim_rc_dir"
    worker_pids=()
    cleanup_sim() {
      local pid
      if (( ${#worker_pids[@]} > 0 )); then
        for pid in "${worker_pids[@]}"; do
          kill "$pid" 2>/dev/null || true
        done
        for pid in "${worker_pids[@]}"; do
          wait "$pid" 2>/dev/null || true
        done
      fi
      rm -rf "$sim_queue_dir" "$sim_rc_dir"
    }
    trap 'cleanup_sim; exit 130' INT
    trap 'cleanup_sim; exit 143' TERM
    trap 'rm -rf "$sim_queue_dir" "$sim_rc_dir"' EXIT
    for ((worker = 0; worker < sim_jobs; worker++)); do
      (
        trap 'exit 130' INT
        trap 'exit 143' TERM
        for ((slot = 0; slot < total; slot++)); do
          if mkdir "$sim_queue_dir/$slot" 2>/dev/null; then
            idx=$((slot + 1))
            seed="${seeds[$slot]}"
            seed_traces="$traces/seed-$seed"
            seed_log="$sim_logs_dir/seed-$seed.log"
            seed_nextest_cfg="$sim_meta_dir/nextest-seed-$seed.toml"
            mkdir -p "$seed_traces"
            cp .config/nextest.toml "$seed_nextest_cfg"
            printf '\n[profile.simulation-seed-%s.junit]\npath = "junit.xml"\n' "$seed" >> "$seed_nextest_cfg"
            rc=0
            (
              echo "The Simulation from seed $seed ($idx of $total):"
              GOODFETCH_TEST_SEED="$seed" \
                GOODFETCH_TEST_SUITE=pre-merge \
                GOODFETCH_MODEL_TRACES="$seed_traces" \
                NEXTEST_TEST_THREADS="$per_seed_threads" \
                "$nextest_bin" nextest run \
                  --config-file "$seed_nextest_cfg" \
                  --profile "simulation-seed-$seed" \
                  --binaries-metadata "$sim_bin_meta" \
                  --cargo-metadata "$sim_cargo_meta" \
                  -E "$sim_filter" \
                  ${skip_nextest[@]+"${skip_nextest[@]}"}
            ) >"$seed_log" 2>&1 || rc=$?
            printf '%s\n' "$rc" > "$sim_rc_dir/$slot.tmp.$$" && mv -f "$sim_rc_dir/$slot.tmp.$$" "$sim_rc_dir/$slot"
          fi
        done
      ) &
      worker_pids+=("$!")
    done
    for pid in "${worker_pids[@]}"; do
      wait "$pid" || true
    done
    for ((slot = 0; slot < total; slot++)); do
      seed="${seeds[$slot]}"
      seed_log="$sim_logs_dir/seed-$seed.log"
      if [[ -f "$seed_log" ]]; then
        cat "$seed_log"
      fi
      rc=1
      if [[ -s "$sim_rc_dir/$slot" ]]; then
        rc=$(cat "$sim_rc_dir/$slot")
        [[ $rc =~ ^[0-9]+$ ]] || rc=1
      fi
      if ((rc != 0)); then
        red+=("$seed")
      fi
    done
    # Each trace is validated once, whatever the others' verdicts.
    unmatched=()
    if compgen -G "$traces/seed-*/*/*.ndjson" >/dev/null; then
      ci/tool.sh java {{ quote(just_executable()) }} {{ _just_xtask }} tlc-fetch
      for trace in "$traces"/seed-*/*/*.ndjson; do
        model=$(basename "$(dirname "$trace")")
        ci/tool.sh java {{ _xtask }} tlc validate "$model" --trace "$trace" \
          || unmatched+=("$trace")
      done
    fi
    if [[ ${#red[@]} -gt 0 ]]; then
      echo "error: the Simulation fails from the seeds ${red[*]}; run one again with: GOODFETCH_TEST_SEED=<seed> GOODFETCH_TEST_SUITE=pre-merge just simulate <scenario>" >&2
    fi
    if [[ ${#unmatched[@]} -gt 0 ]]; then
      echo "error: no behaviour of its model matches the model traces ${unmatched[*]}; validate one again with: just tlc-validate <model> --trace <file>" >&2
    fi
    if [[ ${#red[@]} -gt 0 || ${#unmatched[@]} -gt 0 ]]; then
      exit 1
    fi

# The Simulation's scenario `scenario` (ADR 0060): the tests of each
# crate's `tests/it/simulation/<scenario>.rs`, built with `--cfg
# tokio_unstable` in a folder of their own, `target/simulation/`, in the
# suite GOODFETCH_TEST_SUITE names (Quick unless it names another).
# `--plan <file>`, the command a failing scenario prints, runs only the
# scenario's Fault plan tests, those named `…fault_plans`, each replaying
# that plan alone (GOODFETCH_FAULT_PLAN).
# Runs a Simulation scenario: `just simulate <scenario> [--plan <file>]`.
[positional-arguments]
simulate scenario *plan:
    #!/usr/bin/env bash
    set -euo pipefail
    shift
    filter="test(/^simulation::{{ scenario }}::/)"
    if [[ $# -gt 0 ]]; then
      if [[ $# -ne 2 || "$1" != --plan ]]; then
        echo "usage: just simulate <scenario> [--plan <file>]" >&2
        exit 2
      fi
      GOODFETCH_FAULT_PLAN=$(realpath -- "$2")
      export GOODFETCH_FAULT_PLAN
      filter="test(/^simulation::{{ scenario }}::.*fault_plans$/)"
    fi
    packages=()
    while IFS= read -r file; do
      manifest="$PWD/${file%/tests/it/simulation/*}/Cargo.toml"
      packages+=(-p "$(cargo metadata --no-deps --format-version 1 --manifest-path "$manifest" \
        | jq -r --arg manifest "$manifest" '.packages[] | select(.manifest_path == $manifest) | .name')")
    done < <(find crates -path '*/tests/it/simulation/{{ scenario }}.rs' -not -path '*/target/*')
    if [[ ${#packages[@]} -eq 0 ]]; then
      echo "error: no crate has the Simulation scenario {{ scenario }} (tests/it/simulation/{{ scenario }}.rs)" >&2
      exit 2
    fi
    {{ quote(just_executable()) }} _test-tools
    GOODFETCH_TEST_SUITE="${GOODFETCH_TEST_SUITE:-quick}" GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json" \
      RUSTFLAGS="${RUSTFLAGS:-} --cfg tokio_unstable" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}/simulation" \
      cargo nextest run --locked "${packages[@]}" --test it --cargo-profile {{ test_profile }} -E "$filter"

# Builds Miri's sysroot, which fetches the standard library's dependencies,
# so CI runs it before the egress deny; nothing while no module opts in.
miri-setup:
    #!/usr/bin/env bash
    set -euo pipefail
    opted_in=$(uv run --frozen --quiet python -c "import tomllib; miri = tomllib.load(open('ci/miri.toml', 'rb')); print(miri['toolchain'] if miri['module'] else '')")
    if [[ -n "$opted_in" ]]; then
      cargo "+$opted_in" miri setup
    fi

# TLC on the models the change reaches (`all`: every model), their trace
# validation, then the job's self-test, as CI's `tlc` job runs them; listed
# as skipped without Java.
_tlc all="":
    #!/usr/bin/env bash
    set -euo pipefail
    just="{{ just_executable() }}"
    case "{{ all }}" in
      all) models=(--all) ;;
      "")
        selection=$({{ _xtask }} affected --local)
        source ci/output-value.sh
        selected=$(output_value models "$selection")
        read -ra models <<< "$selected"
        if [[ ${#models[@]} -eq 0 ]]; then
          echo "The change reaches no TLA+ model."
          exit 0
        fi
        ;;
      *) echo "error: the only argument is \`all\`, not {{ all }}" >&2; exit 2 ;;
    esac
    ci/tool.sh java "$just" tlc "${models[@]}"
    ci/tool.sh java "$just" tlc-validate "${models[@]}"
    ci/tool.sh java "$just" tlc-self-test
