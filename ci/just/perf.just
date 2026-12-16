# Performance, counted work, RSS, PGO, and benchmark release-gate recipes (`R4`, #4347).

# The resident-memory check (ADRs 0071, 0094, 0134, and 2026-12-09 decision D3):
# builds both Products' executables with the `ci` profile the Release suite's
# cells build, for the Rust target they ship for here (the static musl one on
# Linux, ADR 0024), measures multi-process rootless `cgroup v2` `sum(PSS)` and
# working set on Linux (with cross-platform process-tree accounting on macOS
# and Windows) across every scenario (idle-attached-engine, idle-daemon, and
# Foxhound's crawl of 100, 1,000 and 10,000 pages against a Proving ground it
# serves, each size with `governor.huge_pages` off and, on Linux alone, on:
# crawl-100, crawl-1000, crawl-10000 and each with -huge-pages) once each
# executable is dropped from the page cache, then holds each peak to its
# ceiling in ci/rss-ceilings.toml and shows it against its Performance target.
# Enforced strictly on demand, at milestone #1933, and in Release-suite
# checkpoints per D3 (never invoked in fast PR merge gates). With no ceilings
# file it reports and gates nothing until owner ceiling approval lands (#440,
# #1932). The JUnit file and figures go to target/junit/.
# Runs the resident-memory check on demand: `just rss [scenario…]`.
rss *scenarios:
    {{ if os() == "linux" { "ci/musl/install.sh" } else { "true" } }}
    {{ _xtask }} test-tools build --cargo-profile ci --shipped-target --out "$PWD/target/rss/test-tools.json"
    rm -f target/rss/peaks.jsonl
    {{ _xtask }} rss measure {{ scenarios }} --tools target/rss/test-tools.json --out target/rss/peaks.jsonl
    {{ _xtask }} rss check --peaks target/rss/peaks.jsonl

# Evaluates measured resident-memory peaks against committed or candidate
# ceilings strictly on demand, at milestone #1933, or in Release-suite
# checkpoints per decision D3 (never in fast PR merge gates). Preserves #440
# and #1932 owner ceiling approval when ci/rss-ceilings.toml is absent.
rss-check peaks="target/rss/peaks.jsonl" ceilings="ci/rss-ceilings.toml":
    {{ _xtask }} rss check --peaks {{ quote(peaks) }} --ceilings {{ quote(ceilings) }}

# Proposes the resident-memory ceilings of this platform from 20 runs of each
# scenario on each executable it runs on, built as `just rss` builds them:
# 1.5 times the highest peak, rounded up to a whole MiB, as
# ci/rss-ceilings.toml writes them. Only the owner
# commits a ceiling (ADR 0071), measured on the build after M1's optimization
# pass (ADR 0134).
# Proposes this platform's resident-memory ceilings from 20 runs.
rss-propose *scenarios:
    {{ if os() == "linux" { "ci/musl/install.sh" } else { "true" } }}
    {{ _xtask }} test-tools build --cargo-profile ci --shipped-target --out "$PWD/target/rss/test-tools.json"
    rm -f target/rss/propose.jsonl
    {{ _xtask }} rss measure {{ scenarios }} --runs 20 --tools target/rss/test-tools.json --out target/rss/propose.jsonl
    {{ _xtask }} rss propose --peaks target/rss/propose.jsonl

# The Performance targets report (ADR 0134), on the owner's machine before
# each owner test: each Product's release build for the Rust target it ships
# for here (the static musl one on Linux, ADR 0024), its startup to `hello`
# with hyperfine (10 warm-up runs, then 100; median), and its idle Attached
# engine's, idle Daemon's and (Foxhound's) 100-, 1,000- and 10,000-page
# crawls' peaks (median of 5 runs each; on Linux, beside each, how much is
# the executable's own file-backed pages), each crawl's against Spider's
# peak at its size in the latest `just bench compare --json target/bench/compare-report.json`
# report (the bar of spec #2165), with the pages per second of that report's
# scenario 1. Writes target/targets/report.md: each target, its figure, met or
# missed with its gap and the optimization pass's write-up from
# ci/performance-target-gaps.toml. Labelled `local-controlled`, never
# published (ADR 0076); it fails on no miss.
# Writes the Performance targets report on this machine.
targets:
    {{ if os() == "linux" { "ci/musl/install.sh" } else { "true" } }}
    {{ _xtask }} test-tools build --cargo-profile release --shipped-target --out "$PWD/target/targets/test-tools.json"
    {{ _xtask }} pgo check --tools target/targets/test-tools.json
    rm -f target/targets/peaks.jsonl target/targets/startup-*.json
    {{ _xtask }} targets startup --tools target/targets/test-tools.json --out target/targets
    {{ _xtask }} rss measure idle-attached-engine idle-daemon crawl-100 crawl-1000 crawl-10000 --runs 5 --tools target/targets/test-tools.json --out target/targets/peaks.jsonl
    {{ _xtask }} targets report --measured target/targets --spider target/bench/compare-report.json

# The profile-guided release build of the Linux musl executables (ADR
# 0057's note of 2026-11-14): trains the profile on both Products' training
# workloads with an instrumented build, then rewrites the committed
# ci/pgo/<target>/merged.profdata.zst and order.txt.zst, the order widened by
# the pages the training crawls touch (`sudo -n` sets the kernel's
# fault-around to one page for them). Run it when the Products' code has
# moved enough that `just targets` or a comparison reads slower, and commit
# both files. `--order-only` maps the pages again and writes the order file on
# the guided build the last refresh recorded and kept in
# target/pgo/guided-target: run it in a quiet window, since the map's order
# depends on timing.
# Retrains the release build's committed profile and order file.
pgo-refresh *arguments:
    ci/musl/install.sh
    {{ _xtask }} pgo refresh {{ arguments }}

# Times a plain release build against the profile-guided one on scenario 1
# and each Product's held-out workload (ADR 0057's note of 2026-11-14),
# trial by trial in turn: the plain one built into target/pgo/plain-target.
# Run it in a quiet window; `trials` is per build and workload.
# Times the profile-guided release build against a plain one.
pgo-validate trials="9":
    ci/musl/install.sh
    {{ _xtask }} test-tools build --cargo-profile release --shipped-target --out "$PWD/target/pgo/guided-tools.json" --tool collie --tool foxhound --tool proving_ground
    GOODFETCH_PGO=off CARGO_TARGET_DIR="$PWD/target/pgo/plain-target" {{ _xtask }} test-tools build --cargo-profile release --shipped-target --out "$PWD/target/pgo/plain-tools.json" --tool collie --tool foxhound
    {{ _xtask }} pgo validate --plain target/pgo/plain-tools.json --guided target/pgo/guided-tools.json --proving-ground target/pgo/guided-tools.json --trials {{ trials }}

# The Counted work of each row of the Quality register on its benchmark,
# against its limit (ADR 0140; TESTING.md, Quality register): `--fast` runs
# deterministic in-memory `CountedWork` + `CountingVfs` invariants natively
# across OSes with zero Valgrind/`strace`/`--prove`; `--deep` runs Callgrind,
# DHAT (`bench` profile including B4 median-of-3), `E1.handled_page_wire_share`
# and Linux `strace`; `--prove` (or `--prove-if-changed <rev>`) plants one
# extra unit of each row's work and fails on a counter that misses it.
counts *args:
    {{ _xtask }} counts {{ args }}

# The counted performance figures of what changed, against `base` (the merge
# base with `origin/main` by default), with CI's thresholds (ADR 0071), or
# `just perf drift-scan` / `just perf checkpoint` for the local E-Divisive
# checkpoint series (amended ADR 0071); the Quality register's counted rows
# are `just counted-rows`'. Natively on Linux, in the pinned CI image through
# Docker or Podman elsewhere, and listed as skipped without either (ci/perf.sh).
perf *args:
    {{ if xtask_bin != "" { "GOODFETCH_XTASK_BIN=" + quote(xtask_bin) + " " } else { "" } }}ci/perf.sh {{ args }}

# The Quality register's counted rows alone, as the gate runs them, a step
# of their own beside perf's: `counts --fast`, then `counts --deep`, and
# conditional `--prove-if-changed` when counter-infrastructure inputs changed
# (ADR 0140; ci/perf.sh), where perf runs and is skipped where it is.
counted-rows:
    {{ if xtask_bin != "" { "GOODFETCH_XTASK_BIN=" + quote(xtask_bin) + " " } else { "" } }}ci/perf.sh --counted-rows

# Unified cross-platform benchmarking harness (ADRs 0025, 0071, 0087; specs #4140-#4145).
# Dispatches Layer 1 atomic microbenchmarks, Layer 2 ablation/open-loop/extraction,
# and Layer 3 competitive benchmarks/validation/release-gate without affecting
# `just quick` or `just merge`:
#   just bench micro <family>[/<case>] [--mode counted|wall|both] [--allow-dev-slot] [--page-cache cold|warm] [--require-valgrind] [--profile] [--json <path>]
#   just bench extraction [--pages <n>] [--seed <seed>] [--local-corpus <dir>] [--json <path>]
#   just bench open-loop [--target daemon-rpc|goodfetch-mcp|live-view|collie-pool|politeness-jitter] [--schedule constant-rate|poisson] [--rate <rps>] [--requests <n>] [--trials <n>] [--json <path>]
#   just bench ablation --product foxhound|collie [--feature <name>] [--mode wall|counted|both] [--allow-dev-slot] [--dry-run] [--json <path>]
#   just bench validate <competitor-or-dir>
#   just bench compare [--tier core|full] [--competitor <name>...] [--scenario <name>...] [--blocks <n>] [--network-profile none|rtt-0|rtt-20|rtt-100|rtt-300] [--netem] [--json <path>]
#   just bench calibrate-aa [--blocks <n>] [--alpha <f>] [--probe-brick <family/case>] [--compare-binary <path>...] [--dry-run] [--write-config <path>] [--json <path>]
#   just bench baseline-0 [--calibration-config <path>] [--foxhound-base-bin <path>] [--foxhound-peak-bin <path>] [--collie-base-bin <path>] [--collie-peak-bin <path>] [--lifecycle cold|warm] [--dry-run] [--allow-dev-slot] [--allow-userspace-shaper] [--archive-dir <dir>] [--checkpoint-out <path>] [--brief-out <path>] [--json <path>]
#   just bench release-gate <input.json> [--mode release|patch-correctness-only]
bench *args:
    cargo run --release -p goodfetch-bench --bin goodfetch-bench -- {{ args }}

# Runs the benchmark release-gate decision in patch correctness-only mode
# (ADRs 0025, 0030, 0032, 0094; spec #4144). Exits 0 on pass, 1 on block/failed,
# 75 on insufficient_data (e.g. host-gate refusal or missing inputs).
bench-release-gate-patch input:
    cargo run --release -p goodfetch-bench --bin goodfetch-bench -- release-gate "{{ input }}" --mode patch-correctness-only
