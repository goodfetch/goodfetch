#!/usr/bin/env bash
# Prints the run's variables that can change what the gate's steps and
# `just quick`'s run or how, as sorted `NAME=value` lines: they join the host
# fingerprint (`xtask gate`'s `host`), so a result counts only for a run in
# the same environment. `xtask gate` leaves out the launchers' own
# (GOODFETCH_GATE_MIN_FREE_GB, GOODFETCH_GATE_RECORDS, GOODFETCH_GATE_LAYER,
# GOODFETCH_QUICK_BASE, GOODFETCH_PERF_PULL_REQUEST, …) and the thread and
# job caps the gate sizes dynamically before its steps, and reads a path inside the
# worktree relative to it, as the justfile's RUSTC_WRAPPER (issue 3791).
set -euo pipefail

env |
  grep -E '^(CI|GOODFETCH_[A-Z0-9_]+|NEXTEST_[A-Z0-9_]+|CARGO_[A-Z0-9_]+|RUST[A-Z0-9_]*|UV_[A-Z0-9_]+|NODE_[A-Z0-9_]+|PROPTEST_CASES)=' |
  grep -Ev '^(GOODFETCH_GATE_RUNTIME_[A-Z0-9_]+|GOODFETCH_GATE_TARGET_[A-Z0-9_]+|GOODFETCH_WINDOWS_SCCACHE(_[A-Z0-9_]+)?|GOODFETCH_GATE_NO_RESUME|NEXTEST_NO_PAGER|GOODFETCH_DOCS_SAMPLES_EXTRACTED|GOODFETCH_RELAY_PUSH)=' |
  LC_ALL=C sort || true
