# Goodfetch's one entry point (ADR 0061; TESTING.md, Suites, commands and time
# budgets). CI calls the same recipes. `quick` and `pre-merge` test what
# `xtask affected` selects from the working tree's changes since the merge base
# with `origin/main`, and the whole workspace with `all`.
#
# No global `set dotenv-load`: tests never read `.env` (ADR 0076).
#
# xtask runs as `cargo run --bin xtask`, never `-p xtask`: named alone, its
# package resolves its dependencies' features by itself, so the engine,
# Page and Collie it links compiled once more for it than for the test
# tools; without `-p` they resolve as the workspace's, as the test tools'
# build resolves them, and the two share those crates.

set shell := ["bash", "-euo", "pipefail", "-c"]

# On Windows, a bare `bash` resolves to WSL's `bash.exe` in System32, which
# Windows searches before PATH, so recipes run in Git for Windows' Bash, as
# GitHub's `shell: bash` steps do. Shebang recipes reach it through Git
# Bash's `cygpath` and `/usr/bin/env`.
set windows-shell := ["C:/Program Files/Git/bin/bash.exe", "-euo", "pipefail", "-c"]

# nextest starts each test straight from the runner, not through a stub copy
# of `cargo-nextest` that then executes the test (its double-spawn): on macOS
# under load, a test that starts no process at all kept its output pipes open
# past the leak timeout through the stub and failed as leaky (TESTING.md,
# Before merge). On Linux it makes no difference. The stub only guards
# against a hang on Ctrl-Z.
export NEXTEST_DOUBLE_SPAWN := "0"

# Where the build's Rust compiler wrapper is sccache, on Linux and macOS,
# recipes build through ci/compiler-cache/sccache, which runs that sccache,
# saved here, and hands it DuckDB's C++ compiles relative to their OUT_DIR, so
# every profile and target folder shares one compile of each source (issue
# 3231; TESTING.md, Compiler cache). A nested `just` keeps the sccache its
# parent saved. Elsewhere the wrapper stays the environment's, none when it
# sets none: a wrapper set only in Cargo's configuration (`build.rustc-wrapper`)
# is then overridden, so set it in RUSTC_WRAPPER.
_rustc_wrapper := env("RUSTC_WRAPPER", "")
export GOODFETCH_SCCACHE := if os_family() != "unix" { "" } else if _rustc_wrapper =~ '/ci/compiler-cache/sccache$' { env("GOODFETCH_SCCACHE", "sccache") } else if _rustc_wrapper =~ '(^|/)sccache$' { _rustc_wrapper } else { "" }
export RUSTC_WRAPPER := if GOODFETCH_SCCACHE != "" { justfile_directory() / "ci/compiler-cache/sccache" } else { _rustc_wrapper }

# In CI, test builds use the `ci-test` Cargo profile (ADR 0061).
test_profile := if env("CI", "") != "" { "ci-test" } else { "test" }

# Explicit prebuilt xtask binary path passed by the gate orchestrator
# (`just xtask_bin=/abs/path/to/xtask ...`) after building from the gated
# commit (Spec #4301 / #4311). Never read from an ambient environment variable:
# standalone developer invocations leave it empty and fall back to Cargo.
xtask_bin := ""
_xtask := if xtask_bin != "" { quote(xtask_bin) } else { "cargo run --quiet --bin xtask --" }
_xtask_build := if xtask_bin != "" { "test -x " + quote(xtask_bin) } else { "cargo build --quiet --bin xtask" }
_just_xtask := if xtask_bin != "" { "xtask_bin=" + quote(xtask_bin) } else { "" }

# The exercise audit's verdict in the Pre-merge and Release suites (ADR 0072):
# `gate`, so a declaring test that never reached its Feature fails them;
# `report` lists the findings and fails nothing, for a local look
# (`just features-audit ran report`).
exercise_audit := "gate"

# The recorded starting point of the Conventional Commits rule
# (CONTRIBUTING.md): this commit, the tip of spec #130's integration branch
# when the owner adopted the rule on 2026-10-19, and its ancestors keep their
# messages, since history is never rewritten.
conventional_commits_since := "9e62a6c527577f8dc08b119bdf2acb952fcc62b1"

# Lists the recipes.
default:
    @just --list

# Domain recipe files (`R4`, owner decision `P18`, spec #4342 / #4347):
# literal `import` directives only, verified by Guard v2 and static hygiene.
import 'ci/just/lint.just'
import 'ci/just/test.just'
import 'ci/just/formal.just'
import 'ci/just/perf.just'
import 'ci/just/release.just'
import 'ci/just/gate.just'
import 'ci/just/dev.just'
