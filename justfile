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

# Lists the recipes.
default:
    @just --list

# Formats Rust, TypeScript and Python.
fmt:
    cargo fmt --all
    cd kennel && cargo fmt
    pnpm exec oxfmt .
    uv run ruff format .

# Checks formatting only (the pre-commit hook). Delegates to the declarative
# `xtask lint --profile fmt` table via `ci/lint.sh` (spec #4334, #4335).
fmt-check:
    ci/lint.sh fmt

# The checks of `just lint` that read documents: formatting, typos, the
# Quality register, the Feature and Journey checks, the wording, the docs
# samples' extraction/names/count check and the repository's policy files.
# The docs gate runs them alone for a change of documents (`xtask affected`'s
# `gate=docs`, ADR 0135). Delegates to `xtask lint --profile documents` via
# `ci/lint.sh` (falling back to formatting and non-Cargo checks if `xtask`
# fails to compile).
lint-documents:
    ci/lint.sh documents

# Builds the deterministic Docusaurus docs site into `target/docs-site/build/`,
# extracts docs samples, and verifies language-check parity (`N3`, #4340;
# ADR 0135): runs in its own gate step before Playwright so gate runs pass
# `GOODFETCH_DOCS_SITE_PREBUILT=1` instead of rebuilding inside Playwright setup.
docs-site-build:
    #!/usr/bin/env bash
    set -euo pipefail
    pnpm --filter @goodfetch/website run build
    {{ _xtask }} docs-samples extract
    {{ _xtask }} docs-samples check --language-check target/docs-site/language-check.json

# Runs the offline internal link and `#fragment` check (`lychee`) over the
# prebuilt docs site (`N5`, #4344; ADR 0135), decoupled from unrelated browser
# suites so `docs` and `quick` gates verify links directly.
docs-site-links:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/junit
    GOODFETCH_DOCS_SITE_PREBUILT=1 \
      PLAYWRIGHT_JUNIT_OUTPUT_FILE=target/junit/playwright-docs-links.xml \
      pnpm exec playwright test \
        --project=docs-site \
        website/tests/links.spec.ts

# Runs the docs-site Playwright `axe` WCAG 2.2 AA accessibility shards
# (16 light + 16 dark, or the targeted incremental subset named in
# `GOODFETCH_DOCS_AXE_PAGES_FILE`, `N4` #4341) over the prebuilt docs site
# with a content-key-derived shuffle seed (`N3` #4340; ADR 0135, ADR 0073).
docs-site-axe:
    #!/usr/bin/env bash
    set -euo pipefail
    seed=${GOODFETCH_DOCS_AXE_SEED:-}
    if [[ -z $seed ]]; then
      source ci/output-value.sh
      key_out=$({{ _xtask }} gate docs-axe key)
      seed=$(output_value seed "$key_out")
    fi
    skip_playwright=()
    exclusions=$({{ _xtask }} quarantine exclude)
    while IFS= read -r argument; do
      [[ -z "$argument" ]] || skip_playwright+=("$argument")
    done < <(jq -r '.playwright[]' <<<"$exclusions")
    mkdir -p target/junit
    GOODFETCH_DOCS_SITE_PREBUILT=1 \
      PLAYWRIGHT_JUNIT_OUTPUT_FILE=target/junit/playwright-docs-axe.xml \
      pnpm exec playwright test \
        --project=docs-site \
        --grep="every page of next passes axe" \
        "--shuffle=$seed" \
        ${skip_playwright[@]+"${skip_playwright[@]}"}

# Compares extracted runnable docs code samples against the change base and
# executes only newly added or modified runnable samples through their
# respective language runners (`N5`, #4344; ADR 0135), invoking zero sample
# runners when a docs edit alters only prose or non-runnable blocks.
docs-samples-changed base="" head="":
    #!/usr/bin/env bash
    set -euo pipefail
    source ci/output-value.sh
    mkdir -p target/docs-samples
    filter_file="$PWD/target/docs-samples/changed-filter.json"
    diff_args=(--write-filter "$filter_file")
    [[ -z "{{ base }}" ]] || diff_args+=(--base "{{ base }}")
    [[ -z "{{ head }}" ]] || diff_args+=(--head "{{ head }}")
    summary=$({{ _xtask }} docs-samples changed "${diff_args[@]}")
    count=$(output_value count "$summary")
    if [[ "$count" == "0" ]]; then
      echo "docs-samples-changed: zero newly added or modified runnable samples; skipping sample runners."
      exit 0
    fi
    runners=$(output_value runners "$summary")
    vitest_collie=$(output_value vitest_collie "$summary")
    vitest_foxhound=$(output_value vitest_foxhound "$summary")
    pytest_collie=$(output_value pytest_collie "$summary")
    pytest_foxhound=$(output_value pytest_foxhound "$summary")
    trycmd_collie=$(output_value trycmd_collie "$summary")
    trycmd_foxhound=$(output_value trycmd_foxhound "$summary")
    rmcp_collie=$(output_value rmcp_collie "$summary")
    rmcp_foxhound=$(output_value rmcp_foxhound "$summary")
    rustdoc_collie=$(output_value rustdoc_collie "$summary")
    rustdoc_foxhound=$(output_value rustdoc_foxhound "$summary")
    echo "docs-samples-changed: executing $count changed runnable sample(s) via [$runners]"
    {{ _xtask }} docs-samples extract
    tools=(--tool proving_ground --tool test_env)
    if (( vitest_collie + pytest_collie + trycmd_collie + rmcp_collie > 0 )) || [[ -n "$rustdoc_collie" ]]; then
      tools+=(--tool collie)
    fi
    if (( vitest_foxhound + pytest_foxhound + trycmd_foxhound + rmcp_foxhound > 0 )) || [[ -n "$rustdoc_foxhound" ]]; then
      tools+=(--tool foxhound)
    fi
    export GOODFETCH_TEST_SUITE=pre-merge
    {{ just_executable() }} {{ _just_xtask }} _test-tools "${tools[@]}"
    export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    export GOODFETCH_DOCS_SAMPLES_FILTER="$filter_file"
    export GOODFETCH_DOCS_SAMPLES_DIR="$PWD/target/docs-samples"
    if (( vitest_collie > 0 )); then
      pnpm exec vitest run sdks/typescript/collie/tests/docs-samples.test.ts
    fi
    if (( vitest_foxhound > 0 )); then
      pnpm exec vitest run sdks/typescript/foxhound/tests/docs-samples.test.ts
    fi
    if (( pytest_collie > 0 )); then
      uv run pytest sdks/python/collie/tests/integration/test_collie_docs_samples.py -k "test_collie_python_docs_sample and not fixture"
    fi
    if (( pytest_foxhound > 0 )); then
      uv run pytest sdks/python/foxhound/tests/integration/test_foxhound_docs_samples.py -k "test_foxhound_python_docs_sample"
    fi
    if (( trycmd_collie > 0 )); then
      cargo nextest run --cargo-profile {{ test_profile }} -p goodfetch-collie --test it -E 'test(=docs_samples::trycmd_docs_samples_run_against_local_proving_ground)'
    fi
    if (( trycmd_foxhound > 0 )); then
      cargo nextest run --cargo-profile {{ test_profile }} -p goodfetch-foxhound --test it -E 'test(=docs_samples::trycmd_docs_samples_run_against_local_proving_ground)'
    fi
    if (( rmcp_collie > 0 )); then
      cargo nextest run --cargo-profile {{ test_profile }} -p goodfetch-collie --test it -E 'test(=docs_samples::rmcp_docs_samples_run_against_local_proving_ground)'
    fi
    if (( rmcp_foxhound > 0 )); then
      cargo nextest run --cargo-profile {{ test_profile }} -p goodfetch-foxhound --test it -E 'test(=docs_samples::rmcp_docs_samples_run_against_local_proving_ground)'
    fi
    if [[ -n "$rustdoc_collie" || -n "$rustdoc_foxhound" ]]; then
      ci/doctest-env.sh bash -euo pipefail -c '
        profile=$1; collie=$2; foxhound=$3
        for ident in $collie; do
          cargo test -p goodfetch-collie --doc --profile "$profile" "docs_samples::${ident}"
        done
        for ident in $foxhound; do
          cargo test -p goodfetch-foxhound --doc --profile "$profile" "docs_samples::${ident}"
        done
      ' _ "{{ test_profile }}" "$rustdoc_collie" "$rustdoc_foxhound"
    fi

# Extracts every docs and published-package README sample (enforcing ADR 0097's
# cross-Product names check) and compares the manifest against `language-check`
# (issue 150).
docs-samples:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ _xtask }} docs-samples extract
    check_args=()
    if [[ -f "target/docs-site/language-check.json" ]]; then
      check_args+=(--language-check target/docs-site/language-check.json)
    fi
    counts_dir="${GOODFETCH_DOCS_SAMPLES_COUNTS_DIR:-target/docs-samples-counts}"
    for count_file in "$counts_dir"/*.json; do
      if [[ -f "$count_file" ]]; then
        check_args+=(--runner-counts "$count_file")
      fi
    done
    {{ _xtask }} docs-samples check ${check_args[@]+"${check_args[@]}"}

# The checks of `just lint` that a combination of changes can fail though
# each change passed them alone: the lockfiles and the workspace-hack match
# the manifests, and the files generated from the workspace match it (the
# module list, the protocol's generated code, the clients, the SDK
# manifests and what the SDKs export, the compatibility tables). Delegates to
# `xtask lint --profile drift` via `ci/lint.sh`.
lint-drift:
    ci/lint.sh drift

# The type checks of the TypeScript and Python code, over the workspace: the
# root's scripts, each pnpm package's `typecheck`, pyright and mypy. Delegates
# to `xtask lint --profile types` via `ci/lint.sh`.
lint-types:
    ci/lint.sh types

# Formatting checks and the checks that read documents, then every linter and
# the repository's own static checks. Delegates to `xtask lint --profile all`
# via `ci/lint.sh`, running read-only checks concurrently up to the gate CPU
# budget while serializing Cargo/target-mutating checks and isolating GitHub
# token access strictly to `xtask-quarantine` (spec #4334, #4335).
lint:
    ci/lint.sh all {{ test_profile }}

# Regenerates every file generated from goodfetch-protocol's types: the JSON
# Schema bundle and catalog, each Product's projection, the names only
# Foxhound carries, deny.toml's wrappers list and each SDK's generated/ layer
# (ADR 0038). Commit what it writes.
codegen:
    pnpm install --frozen-lockfile
    uv sync --frozen
    cargo run --quiet --bin xtask -- codegen

# Writes the Proving ground's task list of each seed the Journey catalog uses
# to journeys/tasks/, from the commit's Proving ground, and removes the list of
# a seed no Journey uses (ADR 0063). Commit what it writes. `--check` writes
# nothing and fails on a list that differs: the Pre-merge suite's drift check.
journeys-tasks *check:
    {{ just_executable() }} {{ _just_xtask }} _test-tools
    proving_ground=$({{ _xtask }} test-tools path proving_ground --manifest target/test-tools.json); {{ _xtask }} journeys tasks --proving-ground "$proving_ground" {{ check }}

# ADR 0063's rule on the tests of each Journey variant, in the Pre-merge
# suite: lists the four runners' tests into target/journey-listings/ (nextest
# builds them with the tests' profile), then runs the catalog check with them.
# It fails on a test of an unknown or retired Journey or of an unlisted
# surface, on two tests of one variant, and notes each untested variant.
journeys-tests:
    {{ _xtask }} journeys listings --out target/journey-listings --cargo-profile {{ test_profile }}
    {{ _xtask }} journeys check --listings target/journey-listings

# ADR 0072's Feature check over every runner's declarations, in the Pre-merge
# suite: after `journeys-tests`, it reads the same listings, so the Vitest
# tags, Playwright annotations and pytest markers count beside the Rust
# `Covers:` lines and the Journeys' and conformance cases' `covers` lists. A
# generated Feature none of them declares fails it; the Quick suite's check,
# which reads no listing, only notes one.
features-tests: journeys-tests
    {{ _xtask }} features check --listings target/journey-listings

# ADR 0069's Client conformance case-list check with the runners' listings,
# in the Pre-merge suite: after `journeys-tests`, it reads Vitest's and
# pytest's listings, so a case listing `sdk-typescript` fails without a
# Vitest test of the TypeScript SDK packages tagged `client_case/<id>` in
# each of its modes, and one listing `sdk-python` without a pytest test of
# the Python SDK packages marked `client_case(id=..., mode=...)`; the Quick
# suite's `xtask clients check`, which reads no listing, only notes them.
clients-tests: journeys-tests
    {{ _xtask }} clients check --listings target/journey-listings

# ADR 0072's exercise audit, after `just test pre-merge` or `release`: each
# Rust test that declares an `operation:`, `error:`, `event:`, `command:` or
# `exit:` Feature must have reached it, as the exercise record test support
# wrote for it shows. It reads the tests the run's JUnit file shows ran,
# which both suites run (the Release suite runs every test but the
# quarantined ones and those its host cannot run), or, for a local look,
# every declaring test with `all`, where a test that did not run is
# `record-missing`. The suites run it with the verdict `exercise_audit`
# gives; `gate` fails on a finding, `report` lists the findings and passes.
# Runs the exercise audit: `just features-audit [ran|all] [gate|report]`.
features-audit scope="ran" verdict=exercise_audit:
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{ verdict }}" in
      gate | report) ;;
      *) echo "error: the verdict is gate or report, not {{ verdict }}" >&2; exit 2 ;;
    esac
    case "{{ scope }}" in
      ran)
        # nextest writes its JUnit file under the workspace's own
        # target/nextest/, even when CARGO_TARGET_DIR (CI's VM) puts the
        # build elsewhere.
        junit=target/nextest/ci/junit.xml
        if [[ ! -f "$junit" ]]; then
          if [[ -n "$(ls -A target/test-records 2>/dev/null)" ]]; then
            echo "error: target/test-records holds exercise records, so tests ran, but no $junit names them: the audit cannot tell which tests to judge" >&2
            exit 1
          fi
          echo "The exercise audit has nothing to read: no nextest run of the suite left $junit."
          exit 0
        fi
        audit=(--junit "$junit")
        ;;
      all) audit=() ;;
      *) echo "error: the scope is ran or all, not {{ scope }}" >&2; exit 2 ;;
    esac
    status=0
    {{ _xtask }} features audit ${audit[@]+"${audit[@]}"} || status=$?
    if [[ $status -eq 1 && "{{ verdict }}" == report ]]; then
      echo "The exercise audit reports its findings above and fails nothing: the verdict is report, not the suites' gate."
      exit 0
    fi
    exit "$status"

# Multi-axis test slicing across cargo nextest, Vitest, pytest, and Playwright
# by `--product`, `--surface`, `--cost`, `--module`/`--area`, `--milestone`, or
# `--test` (spec #4187, #4208). Pass `--dry-run` to print resolved runner
# commands without running them. Direct runner invocations stay unchanged.
[positional-arguments]
test-slice *arguments:
    cargo run --quiet --bin xtask -- test-slice "$@"

# Conformance test slice with the same aligned `--product`, `--surface`,
# `--cost`, `--module`/`--area`, `--milestone`, `--test`, and `--dry-run` flags
# as `just test-slice` and `just journeys` (spec #4187, #4208).
[positional-arguments]
conformance *arguments:
    cargo run --quiet --bin xtask -- test-slice --conformance "$@"

# Runs chosen Journey variants through `just test pre-merge` (ADRs 0063 and
# 0066): `--id J-001`, `--surface cli`, `--milestone M1`, `--area 3`,
# `--product collie`, `--test J-001@cli`, and `--smoke` (the 8 Smoke journeys),
# each repeatable where applicable; values of one flag add variants,
# different flags intersect. `--exclude J-001@cli`, repeatable, removes one.
# `--engine <path>` runs them against that executable, for both Products.
# `--tag <tag>` (with `--engine`) runs the tag's own Journey tests and helpers,
# checked out in a temporary worktree that is removed afterwards.
# `--junit <folder>` moves each runner's JUnit file there as `<runner>.xml`,
# pass or fail, from the tree the tests ran in.
[positional-arguments]
journeys *arguments:
    #!/usr/bin/env bash
    set -euo pipefail
    just="{{ just_executable() }}"
    select=() engine="" tag="" junit="" t2_evidence="" smoke=false
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --junit) junit="${2:?--junit takes a folder}"; shift 2 ;;
        --junit=*) junit="${1#--junit=}"; shift ;;
        --engine) engine="${2:?--engine takes a path}"; shift 2 ;;
        --engine=*) engine="${1#--engine=}"; shift ;;
        --tag) tag="${2:?--tag takes a tag}"; select+=(--tag "$tag"); shift 2 ;;
        --tag=*) tag="${1#--tag=}"; select+=(--tag "$tag"); shift ;;
        --t2-evidence) t2_evidence="${2:?--t2-evidence takes a folder}"; shift 2 ;;
        --t2-evidence=*) t2_evidence="${1#--t2-evidence=}"; shift ;;
        --smoke) smoke=true; select+=("$1"); shift ;;
        *) select+=("$1"); shift ;;
      esac
    done
    if $smoke && [[ -z "$t2_evidence" && -n "${GOODFETCH_T2_SMOKE_EVIDENCE:-}" ]]; then
      t2_evidence="$GOODFETCH_T2_SMOKE_EVIDENCE"
    fi
    if [[ -n "$t2_evidence" ]]; then
      select+=(--t2-evidence "$t2_evidence")
    fi
    if [[ -n "$tag" && -z "$engine" ]]; then
      echo "error: --tag runs an old tag's Journeys against a current executable: give --engine <path>" >&2
      exit 2
    fi
    scratch=$(mktemp -d)
    tree="$scratch/tree"
    cleanup() {
      if [[ -d "$tree" ]]; then git worktree remove --force "$tree"; fi
      rm -rf "$scratch"
    }
    trap cleanup EXIT
    # The working tree's listings name each chosen variant no test carries,
    # and fail a choice none of whose variants has one; a tag's tests are
    # its own, so a `--tag` run lists none.
    listings=()
    if [[ -z "$tag" ]]; then
      {{ _xtask }} journeys listings --out "$scratch/listings" \
        --cargo-profile {{ test_profile }}
      listings=(--listings "$scratch/listings")
    fi
    {{ _xtask }} journeys select ${select[@]+"${select[@]}"} \
      ${listings[@]+"${listings[@]}"} > "$scratch/selection"
    if [[ ! -s "$scratch/selection" ]]; then
      echo "No chosen variant has a runner yet."
      exit 0
    fi
    echo "Filters (<runner>, <argument>):"
    cat "$scratch/selection"
    export GOODFETCH_TEST_SELECTION="$scratch/selection"
    if [[ -n "$engine" ]]; then
      GOODFETCH_TEST_ENGINE=$(cd "$(dirname "$engine")" && pwd)/$(basename "$engine")
      [[ -x "$GOODFETCH_TEST_ENGINE" ]] || { echo "error: $engine is not an executable" >&2; exit 2; }
      export GOODFETCH_TEST_ENGINE
    fi
    reports=(nextest/ci/junit.xml junit/{vitest,playwright,pytest}.xml)
    if [[ -n "$junit" ]]; then
      mkdir -p "$junit"
      junit=$(cd "$junit" && pwd)
    fi
    if [[ -n "${GOODFETCH_EVIDENCE_DIR:-}" ]]; then
      mkdir -p "$GOODFETCH_EVIDENCE_DIR"
      GOODFETCH_EVIDENCE_DIR=$(cd "$GOODFETCH_EVIDENCE_DIR" && pwd)
      export GOODFETCH_EVIDENCE_DIR
      cp "$scratch/selection" "$GOODFETCH_EVIDENCE_DIR/selection.tsv"
    fi
    if [[ -n "$tag" ]]; then
      git worktree add --quiet --detach "$tree" "$tag^{commit}"
      cd "$tree"
      pnpm install --frozen-lockfile
      uv sync --frozen --all-extras
    elif [[ -n "$junit" && -z "${GOODFETCH_EVIDENCE_DIR:-}" ]]; then
      rm -f "${reports[@]/#/target/}"
    fi
    status=0
    if [[ -n "${GOODFETCH_EVIDENCE_DIR:-}" ]]; then
      GOODFETCH_EVIDENCE_STEP="${GOODFETCH_EVIDENCE_STEP:-smoke-journeys}" "$just" {{ _just_xtask }} test pre-merge || status=$?
      if [[ -n "$junit" ]]; then
        for xml in "$GOODFETCH_EVIDENCE_DIR"/*.xml; do
          [[ ! -f "$xml" ]] || cp "$xml" "$junit/$(basename "$xml")"
        done
      fi
    else
      "$just" {{ _just_xtask }} test pre-merge || status=$?
      if [[ -n "$junit" ]]; then
        for report in "${reports[@]}"; do
          runner=$(basename "$report" .xml)
          [[ "$runner" != junit ]] || runner=nextest
          if [[ -f "target/$report" ]]; then mv "target/$report" "$junit/$runner.xml"; fi
        done
      fi
    fi
    exit "$status"

# Runs the older-engine checks of `product`, `collie` or `foxhound`, through
# `just test pre-merge` (ADRs 0066, 0094 and 0098): the tree's tests that
# drive that Product's older executable on what the current Foxhound wrote.
# `--engine <path>` is the older executable, a released minor's, which they
# read from GOODFETCH_TEST_OLDER_ENGINE; without it the commit's own
# executable of the Product stands for it. `--junit <folder>` moves nextest's
# JUnit file there as `nextest.xml`, pass or fail.
[positional-arguments]
older-engine product *arguments:
    #!/usr/bin/env bash
    set -euo pipefail
    case "$1" in
      collie | foxhound) product=$1 ;;
      *) echo "error: the Product is collie or foxhound, not $1" >&2; exit 2 ;;
    esac
    shift
    engine="" junit=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --junit) junit="${2:?--junit takes a folder}"; shift 2 ;;
        --junit=*) junit="${1#--junit=}"; shift ;;
        --engine) engine="${2:?--engine takes a path}"; shift 2 ;;
        --engine=*) engine="${1#--engine=}"; shift ;;
        *) echo "error: unknown argument $1" >&2; exit 2 ;;
      esac
    done
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    printf 'nextest\t-E\nnextest\ttest(/^older_engine::/) & test(/older_%s/)\n' "$product" \
      > "$scratch/selection"
    export GOODFETCH_TEST_SELECTION="$scratch/selection"
    if [[ -n "$engine" ]]; then
      GOODFETCH_TEST_OLDER_ENGINE=$(cd "$(dirname "$engine")" && pwd)/$(basename "$engine")
      [[ -x "$GOODFETCH_TEST_OLDER_ENGINE" ]] || { echo "error: $engine is not an executable" >&2; exit 2; }
      export GOODFETCH_TEST_OLDER_ENGINE
      echo "Older $product: $GOODFETCH_TEST_OLDER_ENGINE"
    fi
    report=target/nextest/ci/junit.xml
    if [[ -n "$junit" ]]; then
      mkdir -p "$junit"
      rm -f "$report"
    fi
    status=0
    {{ just_executable() }} test pre-merge goodfetch-foxhound || status=$?
    if [[ -n "$junit" && -f "$report" ]]; then mv "$report" "$junit/nextest.xml"; fi
    exit "$status"

# Runs a Browser host skew check (`older_engine` or `older_host`, ADR 0096;
# ticket #755) through `just test pre-merge goodfetch-conformance`: drives the
# Browser host conformance round-trip with either the engine or the Browser
# host substituted by `--older <path>` (or the current build when omitted).
[positional-arguments]
browser-host-skew direction *arguments:
    #!/usr/bin/env bash
    set -euo pipefail
    case "$1" in
      older_engine | older_host) direction=$1 ;;
      *) echo "error: direction is older_engine or older_host, not $1" >&2; exit 2 ;;
    esac
    shift
    older="" junit=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --junit) junit="${2:?--junit takes a folder}"; shift 2 ;;
        --junit=*) junit="${1#--junit=}"; shift ;;
        --older) older="${2:?--older takes a path}"; shift 2 ;;
        --older=*) older="${1#--older=}"; shift ;;
        *) echo "error: unknown argument $1" >&2; exit 2 ;;
      esac
    done
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    printf 'nextest\t-E\nnextest\ttest(/^browser_host::the_same_program_runs_locally_and_through_browser_host/)\n' \
      > "$scratch/selection"
    export GOODFETCH_TEST_SELECTION="$scratch/selection"
    if [[ -n "$older" ]]; then
      resolved=$(cd "$(dirname "$older")" && pwd)/$(basename "$older")
      [[ -x "$resolved" ]] || { echo "error: $older is not an executable" >&2; exit 2; }
      if [[ "$direction" == older_engine ]]; then
        export GOODFETCH_TEST_OLDER_ENGINE="$resolved"
      else
        export GOODFETCH_TEST_OLDER_BROWSER_HOST="$resolved"
      fi
    fi
    report=target/nextest/ci/junit.xml
    if [[ -n "$junit" ]]; then
      mkdir -p "$junit"
      rm -f "$report"
    fi
    status=0
    {{ just_executable() }} test pre-merge goodfetch-conformance || status=$?
    if [[ -n "$junit" && -f "$report" ]]; then mv "$report" "$junit/nextest.xml"; fi
    exit "$status"

# What the changed packages declare and miss (ADR 0072): the Features each
# crate, npm package and Python package `xtask affected` selects declares,
# one `<feature> <level> <source> <test>` line each, then the Feature check's
# findings for those packages: the Features their tests declare that the
# inventory lacks, and the generated Features their sources define with no
# test, exception or area, with any finding on the `features/` files. It
# reads no runner listing, so it notes rather than fails a generated Feature
# only a Vitest, Playwright or pytest test might declare; `just
# features-tests` reads those too. Takes `xtask affected`'s change, `--local`
# by default.
features *change:
    #!/usr/bin/env bash
    set -euo pipefail
    change=({{ change }})
    [[ ${#change[@]} -gt 0 ]] || change=(--local)
    selection=$(cargo run --quiet --bin xtask -- affected "${change[@]}")
    source ci/output-value.sh
    crates=$(output_value crates "$selection")
    vitest=$(output_value vitest-packages "$selection")
    pytest=$(output_value pytest-packages "$selection")
    read -ra packages <<< "$crates $vitest $pytest"
    if [[ ${#packages[@]} -eq 0 ]]; then
      echo "The change reaches no package."
      exit 0
    fi
    echo "Declared by ${packages[*]}:"
    cargo run --quiet --bin xtask -- features scan "${packages[@]/#/--package=}"
    echo "Missing:"
    status=0
    missing=$(cargo run --quiet --bin xtask -- features check "${packages[@]/#/--package=}") || status=$?
    if [[ -n "$missing" ]]; then echo "$missing"; else echo "nothing"; fi
    exit "$status"

# ADR 0072's code coverage, measured and never gated (ci/coverage.sh): the
# Pre-merge suite's tests of what changed, or of the whole workspace with
# `all`, with every Rust crate built for coverage (so each SDK and Journey
# run starts the instrumented executables), Vitest's `v8` provider
# and coverage.py with branches. Reports go to target/coverage/, written even
# when a test fails or a profile is unreadable. Takes `xtask affected`'s
# change, `--local` by default; listed as skipped without cargo-llvm-cov.
# Measures code coverage, never gated: `just coverage [all | <change>…]`.
coverage *change:
    JUST="{{ just_executable() }}" ci/tool.sh cargo-llvm-cov ci/coverage.sh {{ change }}

# ADR 0072's in-diff mutation testing (ci/mutants.sh): cargo-mutants with
# nextest over the Rust code changed since `base` (the merge base with
# `origin/main` by default), every mutant at once; CI's `mutants` job runs
# the same in 15-minute shards. The report goes to target/mutants/; a
# surviving mutant never fails it. Listed as skipped without cargo-mutants.
# Mutation-tests the Rust changes since `base`: `just mutants [base]`.
mutants base="":
    #!/usr/bin/env bash
    set -euo pipefail
    base="{{ base }}"
    [[ -n "$base" ]] || base=$(git merge-base origin/main HEAD)
    JUST="{{ just_executable() }}" ci/tool.sh cargo-mutants ci/mutants.sh run "$base"

# ADR 0072's in-diff mutation testing of the TypeScript SDK's hand-written
# runtime (ci/mutants-typescript.sh): StrykerJS mutates only the runtime
# lines the committed changes since `base` (the merge base with
# `origin/main` by default) touch, never a test or what `xtask codegen`
# writes. The report and its survivors' list, summary.md, go to
# target/mutants-typescript/; a surviving mutant never fails it.
# Mutation-tests the TypeScript changes since `base`: `just mutants-typescript [base]`.
mutants-typescript base="":
    #!/usr/bin/env bash
    set -euo pipefail
    base="{{ base }}"
    [[ -n "$base" ]] || base=$(git merge-base origin/main HEAD)
    JUST="{{ just_executable() }}" ci/mutants-typescript.sh "$base"

# ADR 0072's full mutation run of the SDKs' hand-written runtimes, weekly once
# the nightly tier is on (TESTING.md, Feature coverage): StrykerJS over the
# TypeScript SDK (ci/mutants-typescript.sh, sdks/typescript/stryker.config.mjs)
# and mutmut over each Python SDK package that has a `[tool.mutmut]` in its
# pyproject.toml, never over what `xtask codegen` writes (ADR 0099).
# StrykerJS's report and its survivors' list, summary.md, go to
# target/mutants-sdks/typescript/, mutmut's log to
# target/mutants-sdks/python/<package>.log and its results to the package's
# `mutants/` (`uv run mutmut results` there); a surviving mutant never fails
# it. mutmut forks each mutant's tests, so its half needs Linux or macOS.
# Each run reaches the programs a test starts, which run its mutant (test
# support's `mutation-children.ts` and `--mutation-children`), and skips the
# tests on the test quarantine list, as `just test` does.
# Mutation-tests the SDKs' runtimes: `just mutants-sdks [typescript | python | all]`.
mutants-sdks sdk="all":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{ sdk }}" in
      typescript | python | all) ;;
      *) echo "usage: just mutants-sdks [typescript | python | all]" >&2; exit 2 ;;
    esac
    if [[ "{{ sdk }}" != python ]]; then JUST="{{ just_executable() }}" ci/mutants-typescript.sh; fi
    if [[ "{{ sdk }}" != typescript ]]; then
      # The tests find the commit's executables as under `just test`.
      export GOODFETCH_TEST_SUITE=pre-merge
      {{ just_executable() }} _test-tools
      export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
      # The arguments that skip the quarantined tests (ADR 0064).
      exclusions=$(cargo run --quiet --bin xtask -- quarantine exclude)
      logs="$PWD/target/mutants-sdks/python"
      mkdir -p "$logs"
      for manifest in sdks/python/*/pyproject.toml; do
        grep -q '^\[tool\.mutmut\]$' "$manifest" || continue
        package=$(dirname "$manifest")
        log="$logs/$(basename "$package").log"
        # The package's quarantined tests, named from its `mutants/` copy,
        # where pytest runs.
        deselect=$(jq -r --arg prefix "--deselect=$package/" \
          '[.pytest[]? | select(startswith($prefix)) | "--deselect=" + ltrimstr($prefix)] | @sh' \
          <<< "$exclusions")
        status=0
        (cd "$package" && PYTEST_ADDOPTS="${PYTEST_ADDOPTS:+$PYTEST_ADDOPTS }$deselect" uv run --frozen mutmut run) 2>&1 | tee "$log" || status=$?
        # mutmut also stops with 1 when the tests pass but none reaches a
        # mutant, as when the runtime has no function to mutate (Foxhound's
        # today): that package is reported, not failed.
        if [[ $status -ne 0 ]] && grep -q "could not find any test case for any mutant" "$log"; then
          echo "$package: no test reaches a mutant"
          status=0
        fi
        [[ $status -eq 0 ]] || exit "$status"
      done
    fi

# Each job's VM runs this when it starts, before ADR 0043's outbound-traffic
# deny: the locked dependencies of each workspace and, as areas pin them, the
# Playwright browsers, the Clean-up rules' inputs and other pinned inputs.
# These may retry: they test nothing (ADR 0064).
# Makes every download the pull-request tier needs, before the egress deny.
fetch:
    cargo fetch --locked
    for d in goodfetch-bench/competitors/*; do \
      [[ -f "$d/competitor.toml" ]] || continue; \
      if [[ -f "$d/Cargo.toml" ]]; then cargo fetch --locked --manifest-path "$d/Cargo.toml"; fi; \
      if [[ -f "$d/pnpm-lock.yaml" ]]; then pnpm install --frozen-lockfile --dir "$d"; fi; \
      if [[ -f "$d/uv.lock" ]]; then uv sync --frozen --directory "$d"; fi; \
    done
    # The Rust advisories' proof (ci/proofs/run.sh) runs cargo-deny offline
    # over this fixture, which locks a crate no workspace takes.
    cargo fetch --locked --manifest-path ci/proofs/advisories/Cargo.toml
    cd kennel && cargo fetch --locked
    ci/fuzz-check.sh fetch
    pnpm install --frozen-lockfile
    uv sync --frozen --all-extras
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

# Builds Rust (with the given Cargo profile), TypeScript and Python.
build profile="dev":
    cargo build --workspace --all-targets --profile {{ profile }}
    pnpm -r --if-present run build
    uv build --all-packages --out-dir target/python-dist

# Runs one suite's tests without lints: `quick`, `pre-merge`, `t2` or `release`
# (`t2` runs nextest's `t2` profile under the `pre-merge` canonical suite,
# ADR 0061 and TESTING.md).
# Packages, when given, narrow the tests: a crate's name the Rust tests
# (`-p <crate>`), a pnpm package's folder Vitest's and Playwright's, a uv
# package's folder pytest's; a runner given none of its packages is skipped.
# `just journeys` narrows them further through two variables (ADRs 0063 and
# 0066): GOODFETCH_TEST_SELECTION names a file of `<runner>\t<argument>`
# lines, `xtask journeys select`'s filters, and only the runners it names run,
# each with its filter (`pre-merge` and `release` only); GOODFETCH_TEST_ENGINE
# names an executable that replaces each Product's in the test tool manifest.
test suite *packages:
    #!/usr/bin/env bash
    set -euo pipefail
    packages=() vitest=() pytest=() vitest_files=() playwright_files=()
    # `--shuffled-all` (the incremental gate, ADR 0135): Vitest, Playwright
    # and pytest run every test, as over the whole workspace, so their order
    # is the full run's; the crates given narrow nextest alone.
    # `--non-rust-only` (spec #4186, #4202): runs only Vitest, Playwright and
    # pytest once after chunked Rust crate batches finish.
    # `--vitest-only`, `--playwright-only`, `--pytest-only` (`S4`, spec #4312 /
    # #4333): isolate a single non-Rust runner so the xtask DAG scheduler can
    # overlap or serialize them under resource tokens without wiping Rust
    # exercise records or racing on `_test-tools` / `docs-samples check`.
    # Explicit `(runner, member)` prefixes (`nextest:`, `ts:`, `vitest:`,
    # `playwright:`, `pytest:`, `E5` #4324) preserve runner identity for
    # dual-manifest folders (such as `adapters/{collie,foxhound}/langchain`);
    # bare dual-manifest folders run both TypeScript and Python instead of
    # dropping Python behind `package.json`.
    shuffled_all=false
    non_rust_only=false
    rust_only=false
    vitest_only=false
    playwright_only=false
    pytest_only=false
    playwright_folders=()
    vitest_only_folders=()
    for package in {{ packages }}; do
      if [[ "$package" == --shuffled-all ]]; then shuffled_all=true
      elif [[ "$package" == --non-rust-only ]]; then non_rust_only=true
      elif [[ "$package" == --rust-only ]]; then rust_only=true
      elif [[ "$package" == --vitest-only ]]; then vitest_only=true
      elif [[ "$package" == --playwright-only ]]; then playwright_only=true
      elif [[ "$package" == --pytest-only ]]; then pytest_only=true
      elif [[ "$package" == nextest:* ]]; then packages+=(-p "${package#nextest:}")
      elif [[ "$package" == ts:* ]]; then
        folder="${package#ts:}"
        vitest+=("$folder/")
        playwright_folders+=("$folder/")
      elif [[ "$package" == vitest:* ]]; then
        folder="${package#vitest:}"
        vitest_only_folders+=("$folder/")
      elif [[ "$package" == playwright:* ]]; then
        target="${package#playwright:}"
        if [[ -d "$target" ]]; then playwright_folders+=("$target/"); else playwright_files+=("$target"); fi
      elif [[ "$package" == pytest:* ]]; then
        pytest+=("${package#pytest:}")
      elif [[ -d "$package" && ( -f "$package/package.json" || -f "$package/pyproject.toml" ) ]]; then
        if [[ -f "$package/package.json" ]]; then
          vitest+=("$package/")
          playwright_folders+=("$package/")
        fi
        if [[ -f "$package/pyproject.toml" ]]; then
          pytest+=("$package")
        fi
      # A test file that no package owns, as the incremental gate passes
      # them (ADR 0135), runs in its own runner only.
      elif [[ -f "$package" && "$package" == *.spec.ts ]]; then playwright_files+=("$package")
      elif [[ -f "$package" && "$package" == *.py ]]; then pytest+=("$package")
      elif [[ -f "$package" ]]; then vitest_files+=("$package")
      else packages+=(-p "$package"); fi
    done
    rust=true typescript=true python=true vitest_given=true playwright_given=true
    if [[ -n "{{ packages }}" ]]; then
      [[ ${#packages[@]} -gt 0 ]] || rust=false
      [[ ${#vitest[@]} -gt 0 || ${#vitest_only_folders[@]} -gt 0 || ${#vitest_files[@]} -gt 0 ]] || vitest_given=false
      [[ ${#playwright_folders[@]} -gt 0 || ${#playwright_files[@]} -gt 0 ]] || playwright_given=false
      $vitest_given || $playwright_given || typescript=false
      [[ ${#pytest[@]} -gt 0 ]] || python=false
    else
      packages=(--workspace)
    fi
    if $shuffled_all; then
      vitest=() pytest=() vitest_files=() playwright_files=() playwright_folders=() vitest_only_folders=()
      typescript=true python=true vitest_given=true playwright_given=true
    fi
    if $non_rust_only; then
      rust=false
    fi
    if $rust_only; then
      rust=true
      typescript=false
      vitest_given=false
      playwright_given=false
      python=false
      [[ ${#packages[@]} -gt 0 ]] || packages=(--workspace)
    fi
    if $vitest_only || $playwright_only || $pytest_only; then
      rust=false
      typescript=false
      vitest_given=false
      playwright_given=false
      python=false
      if $vitest_only; then typescript=true; vitest_given=true; fi
      if $playwright_only; then typescript=true; playwright_given=true; fi
      if $pytest_only; then python=true; fi
    fi
    # Vitest takes the package folders and its own files; Playwright its
    # folders and files.
    vitest_folders=(${playwright_folders[@]+"${playwright_folders[@]}"})
    vitest+=(${vitest_only_folders[@]+"${vitest_only_folders[@]}"} ${vitest_files[@]+"${vitest_files[@]}"})
    # Every runner's tests read the canonical suite (`quick`, `pre-merge`, or
    # `release`) from GOODFETCH_TEST_SUITE — operational tier `t2` maps to the
    # `pre-merge` canonical suite (ADR 0061 and TESTING.md) while selecting
    # nextest's `t2` profile below — and find
    # the commit's executables through the test tool manifest (ADRs 0062 and
    # 0094): those the workspace has, built here with the tests' profile. The
    # Quick suite builds none and leaves GOODFETCH_TEST_TOOLS unset, a stale
    # path from the shell included: its tests run in process (nextest's
    # `quick` profile, Vitest's unit project, pytest outside
    # tests/integration) and none runs a tool, while the build of the seven
    # tools rebuilt every crate above the touched one and linked about 1.3 GB
    # of executables on each run, most of a `just test quick`'s time (the
    # implementation audit of 2026-11-25, measure 1). A quick test that asks
    # for one fails at once, naming `just test` (`tools()`).
    # Each Rust Journey variant writes its result document, `<id>@<surface>.json`,
    # into target/result-documents/ (ADR 0063).
    case "{{ suite }}" in
      quick | pre-merge | release) export GOODFETCH_TEST_SUITE="{{ suite }}" ;;
      t2) export GOODFETCH_TEST_SUITE=pre-merge ;;
      *)
        echo "error: the suite is quick, pre-merge, t2 or release, not {{ suite }}" >&2
        exit 2
        ;;
    esac
    if [[ "{{ suite }}" == quick ]]; then
      unset GOODFETCH_TEST_TOOLS
    else
      # When narrowing a non-Quick run to explicit Collie-side packages (no
      # engine override, Journey selection or `--shuffled-all`), fail closed:
      # build only Collie's tools when every selected package is on the
      # Collie-only allowlist so Collie runs never rebuild and link
      # `goodfetch-foxhound` (ADR 0094's note of 2026-11-27).
      tool_args=()
      if [[ -z "${GOODFETCH_TEST_ENGINE:-}" && -z "${GOODFETCH_TEST_SELECTION:-}" ]] && ! $shuffled_all && [[ -n "{{ packages }}" ]]; then
        collie_only=true
        for package in {{ packages }}; do
          pkg=$package
          while [[ "$pkg" == ./* ]]; do pkg=${pkg#./}; done
          while [[ "$pkg" == */ ]]; do pkg=${pkg%/}; done
          case "$pkg" in
            goodfetch-conformance | goodfetch-stub-gateway | goodfetch-test-support)
              collie_only=false
              break
              ;;
            goodfetch-proving-ground \
            | sdks/typescript/collie | sdks/typescript/collie/* \
            | sdks/typescript/collie-client | sdks/typescript/collie-client/* \
            | sdks/typescript/smoke | sdks/typescript/smoke/* \
            | sdks/python/collie-client | sdks/python/collie-client/*)
              ;;
            goodfetch-*)
              if [[ "$pkg" == */* || ! -d "crates/$pkg" ]]; then
                collie_only=false
                break
              fi
              ;;
            *)
              collie_only=false
              break
              ;;
          esac
        done
        if $collie_only; then
          tool_args=(--tool collie --tool proving_ground --tool test_env --tool scripted_engine --tool scripted_plugin)
        fi
      fi
      if [[ "${GOODFETCH_TEST_TOOLS_PREPARED:-0}" == 1 && -f "${GOODFETCH_TEST_TOOLS:-}" ]]; then
        export GOODFETCH_TEST_TOOLS
      elif [[ "${GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY:-0}" == 1 && -f "$PWD/target/test-tools.json" ]]; then
        export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
      else
        {{ just_executable() }} {{ _just_xtask }} _test-tools ${GOODFETCH_TEST_ENGINE:+--engine "$GOODFETCH_TEST_ENGINE"} ${tool_args[@]+"${tool_args[@]}"}
        export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
      fi
      if [[ -n "${GOODFETCH_TEST_ENGINE:-}" ]]; then
        echo "Engine: $GOODFETCH_TEST_ENGINE, for both Products"
      fi
    fi
    export GOODFETCH_TEST_RESULT_DOCUMENTS="$PWD/target/result-documents"
    select_nextest=() select_vitest=() select_playwright=() select_pytest=()
    vitest_runs=$vitest_given playwright_runs=$playwright_given
    $typescript || vitest_runs=false playwright_runs=false
    if [[ -n "${GOODFETCH_TEST_SELECTION:-}" ]]; then
      if [[ "{{ suite }}" == quick ]]; then
        echo "error: a selection runs in the pre-merge or release suite, where Journey tests run" >&2
        exit 2
      fi
      while IFS=$'\t' read -r runner argument; do
        case "$runner" in
          nextest) select_nextest+=("$argument") ;;
          vitest) select_vitest+=("$argument") ;;
          playwright) select_playwright+=("$argument") ;;
          pytest) select_pytest+=("$argument") ;;
        esac
      done < "$GOODFETCH_TEST_SELECTION"
      [[ ${#select_nextest[@]} -gt 0 ]] || rust=false
      [[ ${#select_vitest[@]} -gt 0 ]] || vitest_runs=false
      [[ ${#select_playwright[@]} -gt 0 ]] || playwright_runs=false
      [[ ${#select_pytest[@]} -gt 0 ]] || python=false
    fi
    # Each Rust test that runs a Client conformance case appends its entry to
    # target/case-logs/nextest.jsonl (ADR 0069), emptied before nextest runs,
    # as Vitest's and pytest's writers rewrite theirs.
    export GOODFETCH_TEST_CASE_LOGS="$PWD/target/case-logs"
    if $rust; then
      mkdir -p target/case-logs
      : > target/case-logs/nextest.jsonl
    fi
    # Vitest, Playwright and pytest run their tests in an order seeded from
    # the tree under test (TESTING.md, Before merge); nextest runs each test
    # in its own process.
    GOODFETCH_ORDER_SEED=$(ci/order-seed.sh)
    export GOODFETCH_ORDER_SEED
    # The arguments that order each runner's tests by that seed, one source
    # for every recipe (ci/order-arguments.sh, which xtask's stress tests run).
    mapfile -t vitest_order < <(ci/order-arguments.sh vitest)
    mapfile -t playwright_order < <(ci/order-arguments.sh playwright)
    mapfile -t pytest_order < <(ci/order-arguments.sh pytest)
    vitest_seed="${vitest_order[2]#--sequence.seed=}"
    echo "Test order seed: $GOODFETCH_ORDER_SEED (Vitest seed: $vitest_seed; set GOODFETCH_ORDER_SEED to repeat an order)"
    # Each runner skips the tests on the test quarantine list through its own
    # filter (ADR 0064): `xtask quarantine exclude` prints each runner's
    # arguments as JSON. nextest's, which also skip the tests of an OS service
    # a local host lacks, come from ci/nextest-skips.sh, as for ci/mutants.sh
    # and ci/asan.sh.
    skip_nextest=() skip_vitest=() skip_playwright=() skip_pytest=()
    if [[ -n "${GOODFETCH_TEST_QUARANTINE_FILE:-}" && -s "$GOODFETCH_TEST_QUARANTINE_FILE" ]]; then
      exclusions=$(cat "$GOODFETCH_TEST_QUARANTINE_FILE")
    else
      exclusions=$({{ _xtask }} quarantine exclude)
    fi
    for runner in vitest playwright pytest; do
      arguments=$(jq -r --arg runner "$runner" '.[$runner][]' <<< "$exclusions")
      while IFS= read -r argument; do
        [[ -n "$argument" ]] || continue
        case "$runner" in
          vitest) skip_vitest+=("$argument") ;;
          playwright) skip_playwright+=("$argument") ;;
          pytest) skip_pytest+=("$argument") ;;
        esac
      done <<< "$arguments"
    done
    skips=$(ci/nextest-skips.sh "$exclusions")
    while IFS= read -r argument; do [[ -z "$argument" ]] || skip_nextest+=("$argument"); done <<< "$skips"
    # Bound pytest-xdist workers to explicit operator override
    # (`GOODFETCH_PYTEST_WORKERS`, including `0` for single-process mode), then
    # the gate budget grant (`GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS`,
    # derived as `clamp(round(cores * 0.65), 2, 12)`), and finally a bounded
    # local default (`CI ? 8 : 4`, or `NEXTEST_TEST_THREADS` capped at 8).
    pytest_workers=()
    if [[ -n "${GOODFETCH_PYTEST_WORKERS:-}" ]]; then
      pytest_workers=(-n "$GOODFETCH_PYTEST_WORKERS" --dist=loadgroup)
    elif [[ -n "${GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS:-}" && "${GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS}" =~ ^[1-9][0-9]*$ ]]; then
      pytest_workers=(-n "$((10#${GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS}))" --dist=loadgroup)
    else
      pw="${NEXTEST_TEST_THREADS:-}"
      if [[ "$pw" =~ ^[0-9]+$ ]]; then
        pw=$((10#$pw))
      else
        pw=0
      fi
      if (( pw < 1 )); then
        if [[ -n "${CI:-}" ]]; then pw=8; else pw=4; fi
      fi
      (( pw > 8 )) && pw=8
      pytest_workers=(-n "$pw" --dist=loadgroup)
    fi
    # Immutable per-invocation evidence directory (`E1`, #4320): when set by
    # `ci/pre-merge.sh`, copy each executed runner's fresh JUnit XML into
    # `$GOODFETCH_EVIDENCE_DIR` and write `manifest.json` before exiting so no
    # later step can overwrite or wipe earlier JUnit artifacts.
    evidence_dir="${GOODFETCH_EVIDENCE_DIR:-}"
    evidence_runners=()
    evidence_non_test=()
    evidence_capture_runner() {
      local rname=$1 rrc=$2 src_xml=${3:-} dest_name=""
      if [[ -n "$evidence_dir" ]]; then
        mkdir -p "$evidence_dir"
        if [[ -n "$src_xml" && -f "$src_xml" ]]; then
          dest_name="${rname}.xml"
          cp "$src_xml" "$evidence_dir/$dest_name"
        fi
        evidence_runners+=("${rname}:${rrc}:${dest_name}")
      fi
    }
    evidence_write_manifest() {
      local overall_rc=$1
      [[ -n "$evidence_dir" ]] || return 0
      local inv_id step_name chunk_name item
      inv_id=$(basename "$evidence_dir")
      step_name="${GOODFETCH_EVIDENCE_STEP:-{{ suite }}}"
      chunk_name="${GOODFETCH_EVIDENCE_CHUNK:-}"
      local margs=(--dir "$evidence_dir" --invocation-id "$inv_id" --step "$step_name" --exit-status "$overall_rc")
      [[ -z "$chunk_name" ]] || margs+=(--chunk "$chunk_name")
      for item in ${evidence_runners[@]+"${evidence_runners[@]}"}; do
        margs+=(--runner "$item")
      done
      for item in ${evidence_non_test[@]+"${evidence_non_test[@]}"}; do
        margs+=(--non-test-failure "$item")
      done
      ci/evidence-manifest.sh "${margs[@]}"
    }
    # Planned gate runs (`GOODFETCH_EVIDENCE_DIR` set) disable silent empty-pass
    # loopholes (`NEXTEST_NO_TESTS=fail`, Vitest `--passWithNoTests=false`,
    # Playwright without `--pass-with-no-tests`, pytest exit 5 failing closed)
    # on workspace-wide and explicitly selected scopes; narrowed member subsets
    # are additionally verified against runner listings by `xtask gate inventory`
    # (`E6`, #4308).
    case "{{ suite }}" in
      quick)
        # In-process tests only (nextest's quick profile); snapshots are
        # checked, never written. Unreferenced snapshots are judged only
        # when every test runs, in the Pre-merge suite. Only the targets
        # those tests are in are built (ci/quick-targets.sh), no `tests/`
        # binary or example, which the profile never runs, and those of
        # every workspace member: the
        # build then resolves features as the workspace's whatever changed,
        # as `xtask compat check`'s build does, and the two share their
        # crates. ci/quick-nextest.sh then runs the selected members' tests
        # alone, through a nextest filterset.
        if $rust; then
          [[ -z "$evidence_dir" ]] || rm -f target/nextest/quick/junit.xml
          names=()
          [[ ${packages[0]} == --workspace ]] || for ((i = 1; i < ${#packages[@]}; i += 2)); do names+=("${packages[i]}"); done
          nextest_no_tests=pass
          if [[ -n "$evidence_dir" && "${packages[0]:-}" == --workspace ]]; then
            nextest_no_tests=fail
          fi
          targets=$(ci/quick-targets.sh --workspace)
          mapfile -t quick_targets <<< "$targets"
          rc=0
          GOODFETCH_QUICK_PACKAGES="${names[*]-}" INSTA_CARGO_NEXTEST_BIN="$PWD/ci/quick-nextest.sh" \
            NEXTEST_NO_TESTS="$nextest_no_tests" INSTA_UPDATE=no cargo insta test --workspace "${quick_targets[@]}" --check \
            --test-runner nextest --nextest-profile quick --profile {{ test_profile }} \
            --disable-nextest-doctest ${skip_nextest[@]+"${skip_nextest[@]}"} || rc=$?
          evidence_capture_runner nextest "$rc" target/nextest/quick/junit.xml
          if [[ $rc -ne 0 ]]; then
            evidence_write_manifest "$rc"
            exit "$rc"
          fi
        fi
        if $vitest_runs; then
          [[ -z "$evidence_dir" ]] || rm -f target/junit/vitest.xml
          vitest_empty_guard=()
          if [[ -n "$evidence_dir" && ${#vitest[@]} -eq 0 ]]; then
            vitest_empty_guard=(--passWithNoTests=false)
          fi
          rc=0
          pnpm exec vitest run --project unit --slowTestThreshold=1000 "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest[@]+"${vitest[@]}"} ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
          evidence_capture_runner vitest "$rc" target/junit/vitest.xml
          if [[ $rc -ne 0 ]]; then
            evidence_write_manifest "$rc"
            exit "$rc"
          fi
        fi
        # pytest exits 5 when it collects no test; fail closed on workspace-wide
        # planned gate runs (`E6`, #4308).
        if $python; then
          [[ -z "$evidence_dir" ]] || rm -f target/junit/pytest.xml
          rc=0
          uv run pytest "${pytest_workers[@]}" --timeout=15 "${pytest_order[@]}" --ignore-glob='*/tests/integration/*' --ignore-glob='*/tests/journeys/*' ${pytest[@]+"${pytest[@]}"} ${skip_pytest[@]+"${skip_pytest[@]}"} || rc=$?
          if [[ $rc -eq 5 ]]; then
            if [[ -n "$evidence_dir" && ${#pytest[@]} -eq 0 ]]; then
              mkdir -p target
              echo "pytest-no-tests:5" >> target/non-junit-failure.txt
              evidence_non_test+=("pytest-no-tests:5")
            else
              rc=0
            fi
          fi
          evidence_capture_runner pytest "$rc" target/junit/pytest.xml
          if [[ $rc -ne 0 ]]; then
            evidence_write_manifest "$rc"
            exit "$rc"
          fi
        fi
        evidence_write_manifest 0
        ;;
      pre-merge|t2|release)
        # Each test nextest runs leaves its exercise record here, which
        # `just features-audit` reads (ADR 0072) with the run's JUnit file;
        # a Rust run starts with neither. Non-Rust-only runs leave Rust
        # records and JUnit files intact so concurrent runners never race.
        if $rust; then
          {{ just_executable() }} _clear-exercise-records
        fi
        export GOODFETCH_TEST_RECORDS="$PWD/target/test-records"
        nextest_profile=ci
        [[ "{{ suite }}" != t2 ]] || nextest_profile=t2
        # A quarantined test that owns an insta snapshot does not run, so its
        # snapshot looks unreferenced: while nextest skips any quarantined
        # test, unreferenced snapshots warn instead of failing (TESTING.md,
        # Snapshots). Under `t2` (partial `[profile.t2]` excluding non-hermetic
        # `tests/it/` modules that own committed snapshots), unreferenced
        # snapshots are ignored and judged only in full `pre-merge`/`release`.
        unreferenced=reject
        if [[ "{{ suite }}" == t2 || "${GOODFETCH_TEST_DEFER_UNREFERENCED:-0}" == 1 ]]; then
          unreferenced=ignore
        elif [[ ${#skip_nextest[@]} -gt 0 ]]; then
          unreferenced=warn
          echo "insta: unreferenced snapshots warn while the quarantine list skips a nextest test"
        fi
        # A red nextest run still runs the doctests: the suite then fails
        # with 100, nextest's status for failed tests, when they passed, so
        # the incremental gate can judge each crate by the run's JUnit file
        # (ADR 0135; the test-gate audit's option 4b). Vitest, Playwright and
        # pytest do not run after it, unless GOODFETCH_TEST_KEEP_GOING is set,
        # as `just coverage` sets it so one red test still leaves a figure
        # (ADR 0072): then a failed runner is named and the next one still
        # runs, and the suite fails with the first failure's status once all
        # have run. Without it, a failed doctest, Vitest, Playwright or pytest
        # run ends the suite with its own status.
        failed_runners=() first_failure=0
        runner_failed() {
          if [[ -z "${GOODFETCH_TEST_KEEP_GOING:-}" ]]; then
            evidence_write_manifest "$2"
            exit "$2"
          fi
          echo "$1 failed with status $2; the other runners still run (GOODFETCH_TEST_KEEP_GOING)" >&2
          failed_runners+=("$1")
          [[ $first_failure -ne 0 ]] || first_failure=$2
        }
        nextest=0
        insta_status=0
        nextest_raw=""
        used_insta=false
        nextest_no_tests=pass
        if [[ -n "$evidence_dir" ]] && { [[ ${#select_nextest[@]} -gt 0 ]] || [[ "${packages[0]:-}" == --workspace ]]; }; then
          nextest_no_tests=fail
        fi
        if $rust && [[ ${#select_nextest[@]} -gt 0 ]]; then
          [[ -z "$evidence_dir" ]] || rm -f "target/nextest/${nextest_profile}/junit.xml"
          # `cargo insta test` hands nextest no filterset, so a selection runs
          # nextest itself: the selected tests' snapshots are still checked,
          # never written, and unreferenced ones are judged when all run.
          NEXTEST_NO_TESTS="$nextest_no_tests" INSTA_UPDATE=no cargo nextest run "${packages[@]}" --profile "$nextest_profile" \
            --cargo-profile {{ test_profile }} "${select_nextest[@]}" ${skip_nextest[@]+"${skip_nextest[@]}"} || nextest=$?
          evidence_capture_runner nextest "$nextest" "target/nextest/${nextest_profile}/junit.xml"
        elif $rust; then
          [[ -z "$evidence_dir" ]] || rm -f "target/nextest/${nextest_profile}/junit.xml"
          used_insta=true
          use_unified_workspace=false
          unified_names=()
          if [[ "${packages[0]}" == -p ]]; then
            if [[ "${GOODFETCH_TEST_UNIFIED_WORKSPACE:-0}" == 1 || $(( ${#packages[@]} / 2 )) -gt 8 ]]; then
              use_unified_workspace=true
              for ((i = 1; i < ${#packages[@]}; i += 2)); do unified_names+=("${packages[i]}"); done
            fi
          fi
          nextest_exit_file=$(mktemp "${TMPDIR:-/tmp}/goodfetch-nextest-exit.XXXXXX")
          rm -f "$nextest_exit_file"
          if $use_unified_workspace; then
            if [[ "$unreferenced" != ignore ]]; then
              unified_ref_dir=$(mktemp -d "${TMPDIR:-/tmp}/goodfetch-insta-refs.XXXXXX")
              GOODFETCH_QUICK_PACKAGES="${unified_names[*]-}" INSTA_CARGO_NEXTEST_BIN="$PWD/ci/quick-nextest.sh" \
                GOODFETCH_NEXTEST_EXIT_FILE="$nextest_exit_file" \
                INSTA_SNAPSHOT_REFERENCES_FILE="$unified_ref_dir/refs.txt" \
                NEXTEST_NO_TESTS="$nextest_no_tests" INSTA_UPDATE=no cargo insta test --workspace --check --unreferenced ignore \
                --test-runner nextest --nextest-profile "$nextest_profile" --profile {{ test_profile }} \
                --disable-nextest-doctest ${skip_nextest[@]+"${skip_nextest[@]}"} || insta_status=$?
            else
              GOODFETCH_QUICK_PACKAGES="${unified_names[*]-}" INSTA_CARGO_NEXTEST_BIN="$PWD/ci/quick-nextest.sh" \
                GOODFETCH_NEXTEST_EXIT_FILE="$nextest_exit_file" \
                NEXTEST_NO_TESTS="$nextest_no_tests" INSTA_UPDATE=no cargo insta test --workspace --check --unreferenced ignore \
                --test-runner nextest --nextest-profile "$nextest_profile" --profile {{ test_profile }} \
                --disable-nextest-doctest ${skip_nextest[@]+"${skip_nextest[@]}"} || insta_status=$?
            fi
          else
            INSTA_CARGO_NEXTEST_BIN="$PWD/ci/insta-nextest-wrapper.sh" \
              GOODFETCH_NEXTEST_EXIT_FILE="$nextest_exit_file" \
              NEXTEST_NO_TESTS="$nextest_no_tests" INSTA_UPDATE=no cargo insta test "${packages[@]}" --check --unreferenced "$unreferenced" \
              --test-runner nextest --nextest-profile "$nextest_profile" --profile {{ test_profile }} \
              --disable-nextest-doctest ${skip_nextest[@]+"${skip_nextest[@]}"} || insta_status=$?
          fi
          if [[ -s "$nextest_exit_file" ]]; then
            nextest_raw=$(tr -d '[:space:]' <"$nextest_exit_file")
          fi
          rm -f "$nextest_exit_file"
          if [[ -n "$nextest_raw" ]]; then
            nextest=$nextest_raw
          else
            nextest=$insta_status
          fi
          evidence_capture_runner nextest "$nextest" "target/nextest/${nextest_profile}/junit.xml"
          if $use_unified_workspace && [[ "$unreferenced" != ignore ]]; then
            if [[ $nextest -eq 0 && $insta_status -eq 0 ]]; then
              unref_status=0
              {{ just_executable() }} {{ _just_xtask }} _test-unreferenced-snapshots "${GOODFETCH_TEST_QUARANTINE_FILE:-}" "$unified_ref_dir" "${unified_names[@]}" || unref_status=$?
              if [[ $unref_status -ne 0 ]]; then
                insta_status=$unref_status
                [[ -n "$nextest_raw" ]] || nextest_raw=0
              fi
            fi
            rm -rf "$unified_ref_dir"
          fi
          if [[ "${GOODFETCH_TEST_SKIP_DOCTESTS:-0}" != 1 ]]; then
            doc_args=()
            if [[ "${packages[0]}" == -p ]]; then
              for ((i = 1; i < ${#packages[@]}; i += 2)); do doc_args+=("${packages[i]}"); done
            fi
            doc_status=0
            {{ just_executable() }} {{ _just_xtask }} _test-doctests ${doc_args[@]+"${doc_args[@]}"} || doc_status=$?
            evidence_capture_runner doctests "$doc_status" ""
            if [[ $doc_status -ne 0 ]]; then
              mkdir -p target
              echo "doctests:$doc_status" >> target/non-junit-failure.txt
              evidence_non_test+=("doctests:$doc_status")
              runner_failed doctests "$doc_status"
            fi
          fi
        fi
        if [[ $nextest -ne 0 || $insta_status -ne 0 ]]; then
          # Separate `cargo-insta` snapshot failures (pending `*.snap.new`
          # mismatches and `--unreferenced reject` rejections) from
          # `cargo-nextest`'s true exit status (`100` for test failures vs
          # non-100 for compile/runner crashes, `E5` #4324).
          nextest_junit="target/nextest/${nextest_profile}/junit.xml"
          pending_snaps=$(find . -maxdepth 8 -path './target' -prune -o -path './node_modules' -prune -o -path './.git' -prune -o -name '*.snap.new' -print 2>/dev/null | head -n 1 || true)
          junit_insta_mismatch=false
          if [[ -f "$nextest_junit" ]] \
            && grep -qE "snapshot assertion (from glob )?for '.*' failed in line [0-9]+" "$nextest_junit"; then
            junit_insta_mismatch=true
          fi
          if $used_insta && { [[ -n "$pending_snaps" ]] || $junit_insta_mismatch; }; then
            mkdir -p target
            echo "insta-snapshot:${insta_status:-1}" >> target/non-junit-failure.txt
            evidence_non_test+=("insta-snapshot:${insta_status:-1}")
            evidence_capture_runner insta "${insta_status:-1}" ""
          elif $used_insta && [[ -n "$nextest_raw" && $nextest_raw -eq 0 && $insta_status -ne 0 ]]; then
            mkdir -p target
            echo "insta-unreferenced:$insta_status" >> target/non-junit-failure.txt
            evidence_non_test+=("insta-unreferenced:$insta_status")
            evidence_capture_runner insta "$insta_status" ""
          fi
          junit_recorded_failure=false
          if $used_insta && [[ -z "$nextest_raw" && $nextest -eq 1 && -f "$nextest_junit" ]] \
            && grep -qE '<(failure|error)([[:space:]>])' "$nextest_junit"; then
            junit_recorded_failure=true
          fi
          if [[ $nextest -ne 0 && $nextest -ne 100 ]] && ! $junit_recorded_failure; then
            mkdir -p target
            echo "nextest-crash:$nextest" >> target/non-junit-failure.txt
            evidence_non_test+=("nextest-crash:$nextest")
          fi
          if [[ -z "${GOODFETCH_TEST_KEEP_GOING:-}" ]]; then
            if [[ $nextest -eq 0 && $insta_status -ne 0 ]]; then
              echo "cargo-insta snapshot check failed with status $insta_status; Vitest, Playwright and pytest do not run after it" >&2
              evidence_write_manifest "$insta_status"
              exit "$insta_status"
            fi
            echo "nextest failed with status $nextest; Vitest, Playwright and pytest do not run after it" >&2
            evidence_write_manifest 100
            exit 100
          fi
          if [[ $nextest -ne 0 ]]; then
            runner_failed nextest "$nextest"
          else
            runner_failed insta "$insta_status"
          fi
        fi
        if $vitest_runs; then
          [[ -z "$evidence_dir" ]] || rm -f target/junit/vitest.xml
          vitest_empty_guard=()
          if [[ -n "$evidence_dir" ]] && { $shuffled_all || [[ ${#select_vitest[@]} -gt 0 ]] || [[ ${#vitest[@]} -eq 0 ]]; }; then
            vitest_empty_guard=(--passWithNoTests=false)
          fi
          vitest_tier=()
          if [[ "{{ suite }}" == t2 && ${#select_vitest[@]} -eq 0 && -n "${GOODFETCH_VITEST_T2_TAGS_FILTER:-}" ]]; then
            vitest_tier=("--tags-filter=${GOODFETCH_VITEST_T2_TAGS_FILTER}")
          fi
          rc=0
          pnpm exec vitest run "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest_tier[@]+"${vitest_tier[@]}"} ${vitest[@]+"${vitest[@]}"} ${select_vitest[@]+"${select_vitest[@]}"} ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
          evidence_capture_runner vitest "$rc" target/junit/vitest.xml
          [[ $rc -eq 0 ]] || runner_failed Vitest "$rc"
        fi
        if $playwright_runs; then
          [[ -z "$evidence_dir" ]] || rm -f target/junit/playwright.xml
          playwright_empty_flag=(--pass-with-no-tests)
          if [[ -n "$evidence_dir" ]] && { $shuffled_all || [[ ${#select_playwright[@]} -gt 0 ]] || [[ ${#vitest_folders[@]} -eq 0 && ${#playwright_files[@]} -eq 0 ]]; }; then
            playwright_empty_flag=()
          fi
          rc=0
          pnpm exec playwright test ${playwright_empty_flag[@]+"${playwright_empty_flag[@]}"} "${playwright_order[@]}" ${vitest_folders[@]+"${vitest_folders[@]}"} ${playwright_files[@]+"${playwright_files[@]}"} ${select_playwright[@]+"${select_playwright[@]}"} ${skip_playwright[@]+"${skip_playwright[@]}"} || rc=$?
          evidence_capture_runner playwright "$rc" target/junit/playwright.xml
          [[ $rc -eq 0 ]] || runner_failed Playwright "$rc"
        fi
        if $python; then
          [[ -z "$evidence_dir" ]] || rm -f target/junit/pytest.xml
          rc=0
          uv run pytest "${pytest_workers[@]}" "${pytest_order[@]}" ${pytest[@]+"${pytest[@]}"} ${select_pytest[@]+"${select_pytest[@]}"} ${skip_pytest[@]+"${skip_pytest[@]}"} || rc=$?
          if [[ $rc -eq 5 ]]; then
            if [[ -n "$evidence_dir" ]] && { $shuffled_all || [[ ${#select_pytest[@]} -gt 0 ]] || [[ ${#pytest[@]} -eq 0 ]]; }; then
              mkdir -p target
              echo "pytest-no-tests:5" >> target/non-junit-failure.txt
              evidence_non_test+=("pytest-no-tests:5")
            else
              rc=0
            fi
          fi
          evidence_capture_runner pytest "$rc" target/junit/pytest.xml
          [[ $rc -eq 0 ]] || runner_failed pytest "$rc"
        fi
        if [[ "${GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK:-0}" != 1 ]] \
          && [[ -z "${GOODFETCH_DOCS_SAMPLES_DEFER_CHECK:-}" ]] \
          && ! $vitest_only && ! $playwright_only && ! $pytest_only \
          && [[ -f "target/docs-samples/manifest.json" ]] \
          && ! printf '%s\n' "${failed_runners[@]-}" | grep -qxE 'doctests|Vitest'; then
          docs_check_args=()
          if [[ -f "target/docs-site/language-check.json" ]]; then
            docs_check_args+=(--language-check target/docs-site/language-check.json)
          fi
          counts_dir="${GOODFETCH_DOCS_SAMPLES_COUNTS_DIR:-target/docs-samples-counts}"
          for count_file in "$counts_dir"/*.json; do
            if [[ -f "$count_file" ]]; then
              docs_check_args+=(--runner-counts "$count_file")
            fi
          done
          if [[ -n "${GOODFETCH_DOCS_SAMPLES_RUN_ID:-}" ]]; then
            docs_check_args+=(--expected-run-id "$GOODFETCH_DOCS_SAMPLES_RUN_ID")
            if [[ -n "${GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS:-}" ]]; then
              for prod in $GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS; do
                docs_check_args+=(--expected-product "$prod")
              done
              if [[ "$GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS" != none ]]; then
                docs_check_args+=(--require-runner-counts)
              fi
            else
              docs_check_args+=(--require-runner-counts)
            fi
          fi
          if [[ ${#docs_check_args[@]} -gt 0 ]]; then
            {{ _xtask }} docs-samples check "${docs_check_args[@]}" \
              || { code=$?; mkdir -p target; echo "docs-samples-check:$code" >> target/non-junit-failure.txt; evidence_non_test+=("docs-samples-check:$code"); runner_failed docs-samples-check "$code"; }
          fi
        fi
        evidence_write_manifest "$first_failure"
        if [[ ${#failed_runners[@]} -gt 0 ]]; then
          printf -v named '%s, ' "${failed_runners[@]}"
          echo "Failed runners: ${named%, }" >&2
          exit "$first_failure"
        fi
        ;;
    esac

# Updates snapshots only through each tool's own command, never by hand
# (ADR 0062; TESTING.md, Snapshots): insta runs the tests and reviews what
# changed (`cargo insta test --review`, which ends in `cargo insta review`),
# Vitest updates the changed pnpm packages' snapshots (`-u`), and
# inline-snapshot reviews its own single-process (`-n0`), since under xdist
# it can neither create nor fix one. `accept` writes every change without
# review and deletes unreferenced insta snapshots; inline-snapshot still fails
# each test whose snapshot it changed, so run them again. Packages, when
# given, narrow it as `just test`'s do. CI never runs it.
snapshots *arguments:
    #!/usr/bin/env bash
    set -euo pipefail
    arguments=({{ arguments }})
    mode=review
    if [[ ${#arguments[@]} -gt 0 && "${arguments[0]}" == accept ]]; then
      mode=accept
      arguments=("${arguments[@]:1}")
    fi
    packages=() vitest=() pytest=()
    for package in ${arguments[@]+"${arguments[@]}"}; do
      if [[ -f "$package/package.json" ]]; then vitest+=("$package/")
      elif [[ -f "$package/pyproject.toml" ]]; then pytest+=("$package")
      else packages+=(-p "$package"); fi
    done
    rust=true typescript=true python=true
    if [[ ${#arguments[@]} -gt 0 ]]; then
      [[ ${#packages[@]} -gt 0 ]] || rust=false
      [[ ${#vitest[@]} -gt 0 ]] || typescript=false
      [[ ${#pytest[@]} -gt 0 ]] || python=false
    else
      packages=(--workspace)
      selection=$(cargo run --quiet --bin xtask -- affected --local)
      source ci/output-value.sh
      selected=$(output_value vitest-packages "$selection")
      read -ra vitest <<< "$selected"
      [[ ${#vitest[@]} -gt 0 ]] || typescript=false
    fi
    # The tests find the commit's executables as under `just test`.
    export GOODFETCH_TEST_SUITE=pre-merge
    {{ just_executable() }} _test-tools
    export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    case "$mode" in
      review) insta=(--review --unreferenced warn) inline=review ;;
      accept) insta=(--accept --unreferenced delete) inline=create,fix,trim,update ;;
    esac
    # Every tool runs even when another's tests failed; the exit code is the
    # last failure's.
    status=0
    if $rust; then
      cargo insta test "${packages[@]}" "${insta[@]}" --test-runner nextest --nextest-profile ci \
        --profile {{ test_profile }} --disable-nextest-doctest || status=$?
    fi
    if $typescript; then
      pnpm exec vitest run -u "${vitest[@]}" || status=$?
    fi
    if $python; then
      uv run pytest -n0 --inline-snapshot="$inline" ${pytest[@]+"${pytest[@]}"} || status=$?
    fi
    exit "$status"

# `--test <runner>=<test ID>`, repeatable, `--tests-file <file>` (one
# `<runner>=<test ID>` a line, as the stress run hands its selection), or
# `--quarantined <n>`, the quarantine list's n oldest entries. The diagnostic
# runs (20) and the daily test-health job (50) call it; quarantined tests run
# too, as they must there. A runner whose arguments would pass the operating
# system's limits runs in batches, each with the same counts and its part of
# the tests (`xtask repeat`); a batch's JUnit file then goes to
# `target/junit/<runner>.<batch>.xml` (nextest's `nextest-ci.<batch>.xml`), so
# none overwrites another. Every runner and batch runs even when another
# failed; the exit code is the last failure's.
# Runs chosen tests `count` times each, whatever each run's result (ADR 0064).
[positional-arguments]
repeat count *selection:
    {{ just_executable() }} _test-tools
    {{ just_executable() }} _repeat "$@"

# Fast diagnostic 5x isolated replay of one failing test across nextest,
# vitest, playwright, or pytest under locked `retries = 0` (ADR 0064;
# spec #4186, #4204): reports pass/fail split and exact seeds without ever
# altering a gate verdict or gate record.
[positional-arguments]
flake-check runner test_id *args:
    #!/usr/bin/env bash
    set -euo pipefail
    runner=$1
    test_id=$2
    shift 2
    {{ just_executable() }} _test-tools
    export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    exec cargo run --quiet --bin xtask -- flake-check \
      --runner "$runner" \
      --test "$test_id" \
      --cargo-profile "{{ test_profile }}" \
      "$@"

# Automated `T3` red-run triage (ADR 0064 & ADR 0135, spec #4188 / #4217):
# runs 5 isolated replays of only `<test_id>`; if flaky, files/updates a
# `flaky-test` issue for same-day `quarantine.toml` and skips bisect; if
# deterministic, runs single-test `git bisect --first-parent` from the last
# green `T3` commit to `HEAD` and emits a structured culprit report.
[positional-arguments]
t3-triage runner test_id *args:
    #!/usr/bin/env bash
    set -euo pipefail
    runner=$1
    test_id=$2
    shift 2
    exec cargo run --quiet --bin xtask -- t3-triage \
      --runner "$runner" \
      --test "$test_id" \
      "$@"

# Produces (or appends with `--write`) a validated `quarantine.toml` entry
# linked to an open `flaky-test` issue using captured flake evidence (#4204).
[positional-arguments]
quarantine-triage runner test_id issue *args:
    #!/usr/bin/env bash
    set -euo pipefail
    runner=$1
    test_id=$2
    issue=$3
    shift 3
    exec cargo run --quiet --bin xtask -- quarantine triage \
      --runner "$runner" \
      --id "$test_id" \
      --issue "$issue" \
      "$@"

# `just repeat` once the test tool manifest is built: the stress run builds
# it once for all its counts.
[positional-arguments]
_repeat count *selection:
    #!/usr/bin/env bash
    set -euo pipefail
    shift
    # The tests run as `just test` runs them: in their suite (the Pre-merge
    # suite's unless GOODFETCH_TEST_SUITE names another), with the test tool
    # manifest, and in the order seeded from the tree under test.
    export GOODFETCH_TEST_SUITE="${GOODFETCH_TEST_SUITE:-pre-merge}"
    # `--until-red`, first (the stress run's): the run stops at the end of
    # its first red iteration (ADR 0064's amendment of 2026-10-28). nextest
    # runs its iterations one a command, each of its batches once, and after
    # a red one no other iteration or runner runs. It lists each command that
    # goes red, `<runner>\t<status>`, which `xtask gate record` judges the run
    # by: nextest exits 100 for a failed test run, which a cancelled run also is,
    # so only a failing test in its files accounts for it.
    iterations=1
    until_red=false
    if [[ "${1:-}" == --until-red ]]; then iterations={{ count }} until_red=true; fi
    export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    GOODFETCH_ORDER_SEED=$(ci/order-seed.sh)
    export GOODFETCH_ORDER_SEED
    # The arguments that order each runner's tests by that seed, one source
    # for every recipe (ci/order-arguments.sh, which xtask's stress tests run).
    mapfile -t vitest_order < <(ci/order-arguments.sh vitest)
    mapfile -t playwright_order < <(ci/order-arguments.sh playwright)
    mapfile -t pytest_order < <(ci/order-arguments.sh pytest)
    vitest_seed="${vitest_order[2]#--sequence.seed=}"
    echo "Test order seed: $GOODFETCH_ORDER_SEED (Vitest seed: $vitest_seed; set GOODFETCH_ORDER_SEED to repeat an order)"
    # Each runner's commands, as JSON: `{"<runner>": [[<argument>, …], …]}`,
    # one list of arguments a command, a batch of its tests.
    batched=$({{ _xtask }} repeat --count "{{ count }}" "$@")
    status=0
    for runner in nextest vitest playwright pytest; do
      if $until_red && (( status != 0 )); then
        echo "Repeat run: $runner does not run after a red iteration"
        continue
      fi
      batches=$(jq --arg runner "$runner" '.[$runner] | length' <<< "$batched")
      commands=1
      [[ "$runner" != nextest ]] || commands=$iterations
      # Each iteration after the first runs only while the run is green.
      for (( iteration = 1; iteration <= commands && (iteration == 1 || status == 0); iteration++ )); do
        for (( batch = 1; batch <= batches; batch++ )); do
          selected=()
          arguments=$(jq -r --arg runner "$runner" --argjson batch "$batch" '.[$runner][$batch - 1][]' <<< "$batched")
          while IFS= read -r argument; do [[ -z "$argument" ]] || selected+=("$argument"); done <<< "$arguments"
          ended=0
          case "$runner" in
            nextest)
              cargo nextest run --workspace --profile ci --cargo-profile {{ test_profile }} "${selected[@]}" || ended=$?
              report=target/nextest/ci/junit.xml name=nextest-ci ;;
            vitest)
              pnpm exec vitest run "${vitest_order[@]}" "${selected[@]}" || ended=$?
              report=target/junit/vitest.xml name=vitest ;;
            playwright)
              pnpm exec playwright test "${playwright_order[@]}" "${selected[@]}" || ended=$?
              report=target/junit/playwright.xml name=playwright ;;
            pytest)
              uv run pytest "${pytest_order[@]}" "${selected[@]}" || ended=$?
              report=target/junit/pytest.xml name=pytest ;;
          esac
          if (( ended != 0 )); then
            status=$ended
            if $until_red; then
              mkdir -p target
              printf '%s\t%s\n' "$runner" "$ended" >> target/stress-red-commands.tsv
            fi
          fi
          if (( commands > 1 )) && [[ -f "$report" ]]; then
            mkdir -p target/junit
            mv "$report" "target/junit/$name.$batch.$iteration.xml"
          elif (( batches > 1 )) && [[ -f "$report" ]]; then
            mkdir -p target/junit
            mv "$report" "target/junit/$name.$batch.xml"
          fi
        done
      done
      if (( commands > 1 && status != 0 )); then
        echo "Repeat run: stopped at the end of red iteration $(( iteration - 1 )) of $commands"
      fi
    done
    exit "$status"

# The stress run before merge (ADR 0064): each lightweight test the change since
# `base` (the merge base with `origin/main` by default) adds or changes runs 20
# times in `T2` (heavy tests deferred to `T3`), and each test it takes off the
# quarantine list runs 200 times (lightweight) or 50 times (heavy), through
# `just repeat`, in the order the tree under test seeds. `xtask stress select`
# chooses them; the base's listings are those the cache-warming job saved,
# else listed from a checkout of the base. Each count's JUnit files go to
# target/junit/repeat-<count>/, which the results store's ingest reads as run
# that many times. Nothing skips it and no count is lowered; it counts
# against the Pre-merge budget. A red run stops at the end of its first red
# iteration (`just repeat --until-red`): one failure has failed it already.
#
# The incremental gate (ADR 0135) narrows it: with `within` workspace members (crates
# by name, pnpm and uv packages by folder), only their new and changed
# tests run, plus each test whose file changed `since` the earlier gate
# run's head; and a test with clean passes in the `earned` file, which `xtask
# gate plan` wrote, runs what its count still owes (#2233), so each count's
# folder and its `just repeat` hold the runs this run gives it. The backstop
# passes `merged`: every commit since `base` is on `main` already, each judged
# by its own gate, so a test or member gone since is noted, not refused.
#
# Tiered PR-scoped lightweight stress testing (ADR 0064, amended 2026-11-30;
# spec #4186, #4205): defaults to `--tier t2` (lightweight hermetic tests of
# the current PR diff against `git merge-base origin/main HEAD`, 20x
# `--until-red`), deferring heavy browser/container/E2E tests to asynchronous
# `T3` (`GOODFETCH_STRESS_TIER=t3`). Cumulative `stress.base` walkback is
# retired.
# Stresses new and changed tests: `just stress [base] [since] [earned] [merged] [within…]`.
[positional-arguments]
stress base="" since="" earned="" merged="" *within:
    #!/usr/bin/env bash
    set -euo pipefail
    shift 4
    base="{{ base }}"
    [[ -n "$base" ]] || base=$(git merge-base origin/main HEAD)
    tier="${GOODFETCH_STRESS_TIER:-t2}"
    narrowing=()
    for member in "$@"; do narrowing+=(--within "$member"); done
    [[ -z "{{ since }}" ]] || narrowing+=(--since "{{ since }}")
    [[ -z "{{ earned }}" ]] || narrowing+=(--earned "{{ earned }}")
    [[ -z "{{ merged }}" ]] || narrowing+=(--merged)
    target=$(cargo metadata --format-version 1 --no-deps | jq -r .target_directory)
    # Vitest lists a file's tests by loading it, as a run does, so the
    # listings get the variables `just repeat` runs the tests with.
    export GOODFETCH_TEST_SUITE="${GOODFETCH_TEST_SUITE:-pre-merge}"
    {{ just_executable() }} {{ _just_xtask }} _test-tools
    export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    selection=$({{ _xtask }} stress select --base "$base" \
      --tier "$tier" --saved "$target/stress-listings" --cargo-profile {{ test_profile }} \
      ${narrowing[@]+"${narrowing[@]}"})
    echo "Stressed tests (<count>, <runner>, <test ID>):"
    echo "$selection"
    # The JUnit files an earlier step of the job wrote stay where they are.
    mkdir -p target/junit
    # What a red run's crates are judged by in the gate's record (ADR 0135).
    printf '%s\n' "$selection" > target/stress-selection.tsv
    earlier=$(mktemp -d)
    find target/junit -maxdepth 1 -name '*.xml' -exec mv {} "$earlier/" \;
    status=0
    # Each count's tests go to `just repeat` in a file: a change's new and
    # changed tests can pass what one command line holds.
    tests=$(mktemp)
    # Each count `xtask stress select` gives a test, smallest first.
    counts=$(cut -f1 <<< "$selection" | sort -nu)
    for count in $counts; do
      # A red run stops at the end of its first red iteration: no later count runs.
      if (( status != 0 )); then
        echo "Stress run: the $count count does not run after a red iteration"
        continue
      fi
      while IFS=$'\t' read -r runs runner test; do
        if [[ "$runs" == "$count" ]]; then printf '%s=%s\n' "$runner" "$test"; fi
      done <<< "$selection" > "$tests"
      echo "Stress run: $(wc -l < "$tests" | tr -d ' ') test(s), $count times each"
      [[ -s "$tests" ]] || continue
      rm -f target/nextest/*/junit.xml
      {{ just_executable() }} {{ _just_xtask }} _repeat "$count" --until-red --tests-file "$tests" || status=$?
      folder="target/junit/repeat-$count"
      mkdir -p "$folder"
      find target/junit -maxdepth 1 -name '*.xml' -exec mv {} "$folder/" \;
      for report in target/nextest/*/junit.xml; do
        [[ -f "$report" ]] || continue
        mv "$report" "$folder/nextest-$(basename "$(dirname "$report")").xml"
      done
    done
    find "$earlier" -name '*.xml' -exec mv {} target/junit/ \;
    rmdir "$earlier"
    rm -f "$tests"
    exit "$status"

# Runs one suite's tests over what `xtask affected` selects (ADR 0061): the
# working tree, uncommitted and untracked files included, against the merge
# base with `origin/main`, or the change CI gives as `--base <rev> --head <rev>`.
test-affected suite *change:
    #!/usr/bin/env bash
    set -euo pipefail
    change=({{ change }})
    [[ ${#change[@]} -gt 0 ]] || change=(--local)
    selection=$({{ _xtask }} affected "${change[@]}")
    echo "$selection"
    source ci/output-value.sh
    crates=$(output_value crates "$selection")
    vitest=$(output_value vitest-packages "$selection")
    vitest_t2_filter=$(output_value vitest-t2-tags-filter "$selection")
    pytest=$(output_value pytest-packages "$selection")
    read -ra crate_list <<< "$crates"
    read -ra vitest_list <<< "$vitest"
    read -ra pytest_list <<< "$pytest"
    packages=()
    for crate in ${crate_list[@]+"${crate_list[@]}"}; do
      packages+=("nextest:$crate")
    done
    for pkg in ${vitest_list[@]+"${vitest_list[@]}"}; do
      packages+=("ts:$pkg")
    done
    for pkg in ${pytest_list[@]+"${pytest_list[@]}"}; do
      packages+=("pytest:$pkg")
    done
    if [[ ${#packages[@]} -eq 0 ]]; then
      echo "The change needs no {{ suite }} tests."
      # So `just features-audit` reads no earlier run's records.
      [[ "{{ suite }}" == quick ]] || {{ just_executable() }} _clear-exercise-records
      exit 0
    fi
    if [[ "{{ suite }}" == t2 && -n "$vitest_t2_filter" ]]; then
      GOODFETCH_VITEST_T2_TAGS_FILTER="$vitest_t2_filter" {{ just_executable() }} {{ _just_xtask }} test {{ suite }} "${packages[@]}"
    else
      {{ just_executable() }} {{ _just_xtask }} test {{ suite }} "${packages[@]}"
    fi

# xtask's codegen tests (xtask/tests/it/codegen.rs) when the change reaches
# what only they check (`xtask affected`'s `codegen-tests=true`, from
# `CODEGEN_TEST_INPUTS` in xtask/src/affected/selection.rs): the emitter and
# what it renders the tests' fixture from. They are `tests/` tests, which the Quick
# suite never runs, so `just quick` and the quick gate run them on their own
# and a change like that cannot merge with them red (issue 2892); the
# Pre-merge suite runs them with every test. They build with the
# workspace's features (`--workspace --test it`), as the Pre-merge suite
# and lint's quarantine listing build them: `-p xtask` alone gives some
# dependencies other features, which rebuilt them for this step alone.
# The change as `just test-affected` takes it, `--local` when none is given.
codegen-tests *change:
    #!/usr/bin/env bash
    set -euo pipefail
    change=({{ change }})
    [[ ${#change[@]} -gt 0 ]] || change=(--local)
    selection=$({{ _xtask }} affected "${change[@]}")
    source ci/output-value.sh
    reached=$(output_value codegen-tests "$selection")
    if [[ $reached != true ]]; then
      echo "The change reaches nothing that only xtask's codegen tests check."
      exit 0
    fi
    exclusions=$({{ _xtask }} quarantine exclude)
    skips=$(ci/nextest-skips.sh "$exclusions")
    skip_nextest=()
    while IFS= read -r argument; do [[ -z "$argument" ]] || skip_nextest+=("$argument"); done <<< "$skips"
    INSTA_UPDATE=no cargo nextest run --workspace --test it --cargo-profile {{ test_profile }} \
      -E 'binary_id(xtask::it) & test(/^codegen::/)' ${skip_nextest[@]+"${skip_nextest[@]}"}

# Each suite lists the parts it could not run on this host, with the reason,
# even when a part fails: the list is printed when the suite stops.

# The pre-push tier (T1): the checks of the change's commits (sign-offs,
# subjects, the floor guard, the scan for secrets), which take seconds, then
# the checks the change's own gate runs at merge (ci/quick.sh): for a change
# of documents alone (`xtask affected`'s `gate=docs`) the checks that read
# documents, else the licence allowlist, lints and in-process tests of what
# changed against the change's base (`all`: the allowlist, every lint and
# the whole workspace). The pre-push hook runs it, and not on a tree it
# already passed on.
quick *all:
    PATH="$(dirname "{{ just_executable() }}"):$PATH" ci/quick.sh {{ all }}

# Prints the commands `just quick` runs, in its order (ci/quick.sh), the
# lints read from their recipes, so an implementer can run by name the ones
# its change reaches before its one final `just quick` (TESTING.md, Commands).
quick-steps:
    #!/usr/bin/env bash
    set -euo pipefail
    just="{{ just_executable() }}"
    echo "# Every step runs even after one failed; the run ends with the list of those that failed (ci/keep-going.sh)."
    echo "# <base>: GOODFETCH_QUICK_BASE, else the branch's upstream off main when it is another branch (never its own remote copy), else origin/main."
    echo "# First, always:"
    echo "just compiler-cache"
    echo "just dco <base>"
    echo "just commit-messages <base>"
    echo "just floor-guard <base>"
    echo "just commit-leaks <base>"
    echo "# A run a green one on the same tree already holds (just _quick-held <head> <base> changed|all) runs nothing after them."
    echo "# The change's gate, its gate= line:"
    echo "cargo run --quiet --locked --bin xtask -- affected --local --since <base>"
    echo "# gate=docs: just lint-documents, and nothing after it."
    echo "# Any other gate: just notices, just lint, then the Quick suite, which runs after a red lint too."
    echo "just notices"
    for recipe in fmt-check lint-documents lint-drift lint-types lint; do
      echo "# just $recipe:"
      GOODFETCH_STEPS_LIST=1 "$just" "$recipe"
    done
    echo "# The Quick suite over what changed:"
    echo "just test-affected quick --local --since <base>"
    echo "# When xtask affected prints codegen-tests=true, xtask's codegen tests:"
    echo "just codegen-tests --local --since <base>"

# Before `just merge` of a batch branch (AGENTS.md, Merging), in its
# worktree: the batch's one `just quick` (ci/batch-check.sh). A run's tickets
# push to `spec/<n>` with no `just quick` of their own (TESTING.md, Checks by
# role, the owner's decision of 2026-11-23), so the batch runs it once on the
# combined tree, against `base`, after installing the locked JavaScript and
# Python dependencies its fresh worktree lacks. A failed install skips it.
batch-check base="origin/main":
    PATH="$(dirname "{{ just_executable() }}"):$PATH" ci/batch-check.sh {{ quote(base) }}

# The Pre-merge suite on this host: the tests of what changed, the Quick
# suite's among them, so `all` runs no Quick suite of its own (ADR 0135's
# amendment of 2026-11-22), the stress run of new and changed tests and the
# static checks' proofs (`all`: the whole workspace). The checks that need Linux run beside
# the other steps, each in its own container, with their lines marked:
# `perf`, `linux` (the tests only Linux decides) and `visual` (the visual
# projects in the pinned Playwright image, ADR 0073); TLC,
# Miri, loom and the Simulation run beside them too, on the host, in folders of their own. The suite waits for
# them and fails when one fails (ci/pre-merge.sh). `windows` (the workspace
# built for Windows and tested under Wine, in its own image) runs last,
# alone, once every other step has ended, since its tests' start deadlines
# miss under their load (issue 3780). A red step ends no form:
# every other step still runs, and the end names each red step. `quick` runs only the
# checks every change needs, for a change no test reads (ADR 0135), and
# `batch` those and the Pre-merge suite, the hosted tier's form for a
# batch's pull request, each member's Pre-merge unit covering its Quick unit
# (#3378). `all`
# on a head descending from a head whose gate ran reruns only the steps and
# members' tests the change since then reaches, with every whole-change
# check, and reuses the other green results (ADR 0135, `xtask gate`).
pre-merge *all:
    PATH="$(dirname "{{ just_executable() }}"):$PATH" ci/pre-merge.sh {{ if xtask_bin != "" { "--xtask " + quote(xtask_bin) + " " } else { "" } }}{{ all }}

# This host's cell of the Release suite. The other cells run in CI only:
# `just release-ci`.
release:
    #!/usr/bin/env bash
    set -euo pipefail
    just="{{ just_executable() }}"
    rm -f target/skipped.txt
    trap '"$just" _skips-report' EXIT
    "$just" lint
    "$just" semver-checks
    "$just" test quick
    "$just" test release
    "$just" features-audit
    "$just" _tlc all
    "$just" loom
    "$just" _kennel all
    "$just" proofs
    "$just" rss
    "$just" asan
    "$just" v8-corruption
    "$just" _visual-elsewhere
    echo "skipped: every other OS and runtime cell of the Release suite runs only in CI (just release-ci)"

# Dispatches the Release suite's workflow on the current branch and follows
# it; the exit code is the run's verdict (ADRs 0061 and 0108). `cells` is
# `all` or cell names separated by commas: linux-x64-gnu, linux-x64-musl,
# linux-arm64-gnu, linux-arm64-musl, windows-x64, macos-arm64, macos-x64. On
# `main`, `commit` is a commit of `main` to test, its head by default, and
# every cell runs on a standard hosted runner; off `main` the run tests the
# branch's pushed head without the macOS cells. The commit's verdict
# across all its dispatches follows the run's, naming each cell not green on
# it, the skipped ones included.
release-ci cells="all" commit="":
    #!/usr/bin/env bash
    set -euo pipefail
    workflow=release-suite.yml
    branch=$(git rev-parse --abbrev-ref HEAD)
    commit="{{ commit }}"
    if [[ "$branch" != main && -n "$commit" ]]; then
      echo "error: a commit can be chosen only on main; off main the run tests the branch's pushed head" >&2
      exit 2
    fi
    git fetch --quiet origin "$branch"
    if [[ "$(git rev-parse HEAD)" != "$(git rev-parse "origin/$branch")" ]]; then
      echo "error: HEAD is not origin/$branch's head; push it first, since the run tests the pushed head" >&2
      exit 2
    fi
    repository=$(gh repo view --json nameWithOwner --jq .nameWithOwner)
    before=$(gh run list --workflow "$workflow" --branch "$branch" --event workflow_dispatch --limit 1 --json databaseId --jq '.[0].databaseId // 0')
    gh workflow run "$workflow" --ref "$branch" -f cells="{{ cells }}" -f commit="$commit"
    run=$before
    for _ in $(seq 60); do
      sleep 2
      run=$(gh run list --workflow "$workflow" --branch "$branch" --event workflow_dispatch --limit 1 --json databaseId --jq '.[0].databaseId // 0')
      [[ "$run" != "$before" ]] && break
    done
    if [[ "$run" == "$before" ]]; then
      echo "error: the dispatched run did not appear within two minutes" >&2
      exit 2
    fi
    echo "Release run $run on $branch, cells {{ cells }}."
    if [[ "$branch" != main ]]; then
      echo "Off main, the macOS cells do not run (ADR 0108)."
    fi
    status=0
    gh run watch "$run" --exit-status || status=$?
    # A green run may hold skipped cells (the macOS ones off `main`, those not
    # asked for): the verdict names every cell not green on the commit, so
    # none passes unnoticed.
    [[ -n "$commit" ]] || commit=$(gh run view "$run" --json headSha --jq .headSha)
    echo "Commit $commit across its dispatches:"
    GITHUB_TOKEN=$(gh auth token) cargo run --quiet --bin xtask -- release-suite verdict \
      --repository "$repository" --commit "$commit" && echo "Every cell is green on $commit." || true
    exit "$status"

# The resident-memory check (ADRs 0071, 0094 and 0134): builds both Products'
# executables with the `ci` profile the Release suite's cells build, for the
# Rust target they ship for here (the static musl one on Linux, ADR 0024),
# runs the scenario (every scenario when none is named: idle-attached-engine,
# idle-daemon, and Foxhound's crawl of 100, 1,000 and 10,000 pages against a
# Proving ground it serves, each size with `governor.huge_pages` off and, on
# Linux alone, on: crawl-100, crawl-1000, crawl-10000 and each with
# -huge-pages) on each executable it runs on, each run once the executable
# is dropped from the page cache, then holds each peak to its ceiling in
# ci/rss-ceilings.toml and shows it against its Performance target. With no
# ceilings file it reports and gates nothing. The JUnit file and the figures
# the results store keeps go to target/junit/.
# Runs the resident-memory check: `just rss [scenario…]`.
rss *scenarios:
    {{ if os() == "linux" { "ci/musl/install.sh" } else { "true" } }}
    cargo run --quiet --bin xtask -- test-tools build --cargo-profile ci --shipped-target --out "$PWD/target/rss/test-tools.json"
    rm -f target/rss/peaks.jsonl
    cargo run --quiet --bin xtask -- rss measure {{ scenarios }} --tools target/rss/test-tools.json --out target/rss/peaks.jsonl
    cargo run --quiet --bin xtask -- rss check --peaks target/rss/peaks.jsonl

# Proposes the resident-memory ceilings of this platform from 20 runs of each
# scenario on each executable it runs on, built as `just rss` builds them:
# 1.5 times the highest peak, rounded up to a whole MiB, as
# ci/rss-ceilings.toml writes them. Only the owner
# commits a ceiling (ADR 0071), measured on the build after M1's optimization
# pass (ADR 0134).
# Proposes this platform's resident-memory ceilings from 20 runs.
rss-propose *scenarios:
    {{ if os() == "linux" { "ci/musl/install.sh" } else { "true" } }}
    cargo run --quiet --bin xtask -- test-tools build --cargo-profile ci --shipped-target --out "$PWD/target/rss/test-tools.json"
    rm -f target/rss/propose.jsonl
    cargo run --quiet --bin xtask -- rss measure {{ scenarios }} --runs 20 --tools target/rss/test-tools.json --out target/rss/propose.jsonl
    cargo run --quiet --bin xtask -- rss propose --peaks target/rss/propose.jsonl

# The Kennel (ADR 0141), from the repository. On macOS: its release
# executable in `Kennel.app`, signed ad hoc under the stable bundle
# identifier `dev.goodfetch.kennel` (a rebuild keeps the desktop-notice
# permission), installed by rename into ~/Applications and opened with
# `open`, through LaunchServices; a Kennel already running is quit first.
# On Linux and Windows, its executable runs (kennel/scripts/install.sh).
# Builds, installs and opens the Kennel.
kennel:
    kennel/scripts/install.sh

# The Kennel's checks (ADR 0141): its module check and its workspace's
# tests, the Client's against goodfetch-scripted-engine and the Run controls'
# against a real Daemon of goodfetch-collie, which the root workspace builds
# with the tests' profile. On macOS every crate; elsewhere the non-graphical
# crate (kennel/scripts/check.sh). Its Clippy is `just lint`'s
# (ci/clippy-excluded.sh), so no gate lints it twice.
# Runs the Kennel's module check and tests.
kennel-check:
    kennel/scripts/check.sh {{ test_profile }}

# The Kennel's part of a release (ADRs 0039, 0094 and 0141), on macOS, in
# `folder`: its `.app` built under its own version for this Mac, signed
# with Developer ID and notarized where the release environment's
# credentials are set and left ad hoc, the step inert, without them, then
# archived with the install script that installs it from this folder
# (kennel/scripts/release.sh build, sign and package). It publishes
# nothing; `bash <folder>/install-kennel.sh` installs this build.
# Builds and packages the Kennel's release files.
kennel-release folder="kennel/target/release-files":
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p "{{ folder }}"
    folder=$(cd "{{ folder }}" && pwd)
    rm -rf "$folder"/*-apple-darwin "$folder"/goodfetch-kennel-*.zip "$folder/install-kennel.sh"
    kennel/scripts/release.sh build "$folder"
    kennel/scripts/release.sh sign "$folder"
    kennel/scripts/release.sh package "$folder" "file://$folder"

# The static musl build's toolchain (ADR 0024's note of 2026-11-06): Zig and
# cargo-zigbuild at ci/musl/toolchain.sh's versions, Zig checked against its
# SHA-256, installed once outside the checkout (ci/musl/install.sh). Linux
# only; `just targets`, `just rss` and the Release suite's musl cells build
# through it (ci/musl/cargo).
# Installs the pinned static musl toolchain.
musl-toolchain:
    ci/musl/install.sh

# The Performance targets report (ADR 0134), on the owner's machine before
# each owner test: each Product's release build for the Rust target it ships
# for here (the static musl one on Linux, ADR 0024), its startup to `hello`
# with hyperfine (10 warm-up runs, then 100; median), and its idle Attached
# engine's, idle Daemon's and (Foxhound's) 100-, 1,000- and 10,000-page
# crawls' peaks (median of 5 runs each; on Linux, beside each, how much is
# the executable's own file-backed pages), each crawl's against Spider's
# peak at its size in the latest `just compare` report (the bar of spec
# #2165), with the pages per second of that report's scenario 1. Writes target/targets/report.md: each
# target, its figure, met or missed with its gap and the optimization
# pass's write-up from ci/performance-target-gaps.toml. Labelled
# `local-controlled`, never published (ADR 0076); it fails on no miss.
# Writes the Performance targets report on this machine.
targets:
    {{ if os() == "linux" { "ci/musl/install.sh" } else { "true" } }}
    cargo run --quiet --bin xtask -- test-tools build --cargo-profile release --shipped-target --out "$PWD/target/targets/test-tools.json"
    cargo run --quiet --bin xtask -- pgo check --tools target/targets/test-tools.json
    rm -f target/targets/peaks.jsonl target/targets/startup-*.json
    cargo run --quiet --bin xtask -- targets startup --tools target/targets/test-tools.json --out target/targets
    cargo run --quiet --bin xtask -- rss measure idle-attached-engine idle-daemon crawl-100 crawl-1000 crawl-10000 --runs 5 --tools target/targets/test-tools.json --out target/targets/peaks.jsonl
    cargo run --quiet --bin xtask -- targets report --measured target/targets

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
    cargo run --quiet --bin xtask -- pgo refresh {{ arguments }}

# Times a plain release build against the profile-guided one on scenario 1
# and each Product's held-out workload (ADR 0057's note of 2026-11-14),
# trial by trial in turn: the plain one built into target/pgo/plain-target.
# Run it in a quiet window; `trials` is per build and workload.
# Times the profile-guided release build against a plain one.
pgo-validate trials="9":
    ci/musl/install.sh
    cargo run --quiet --bin xtask -- test-tools build --cargo-profile release --shipped-target --out "$PWD/target/pgo/guided-tools.json" --tool collie --tool foxhound --tool proving_ground
    GOODFETCH_PGO=off CARGO_TARGET_DIR="$PWD/target/pgo/plain-target" cargo run --quiet --bin xtask -- test-tools build --cargo-profile release --shipped-target --out "$PWD/target/pgo/plain-tools.json" --tool collie --tool foxhound
    cargo run --quiet --bin xtask -- pgo validate --plain target/pgo/plain-tools.json --guided target/pgo/guided-tools.json --proving-ground target/pgo/guided-tools.json --trials {{ trials }}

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
    ci/perf.sh {{ args }}

# The Quality register's counted rows alone, as the gate runs them, a step
# of their own beside perf's: `counts --fast`, then `counts --deep`, and
# conditional `--prove-if-changed` when counter-infrastructure inputs changed
# (ADR 0140; ci/perf.sh), where perf runs and is skipped where it is.
counted-rows:
    ci/perf.sh --counted-rows

# The Pre-merge suite's tests that only Linux decides (`tc netem`, the
# Secret Service, the IPv6 Happy Eyeballs check, the extra loopback
# addresses): on a host that is not Linux, in the pinned CI image through
# Docker or Podman, with every Linux OS service; listed as skipped without
# either (ci/linux.sh).
linux:
    ci/linux.sh

# Early cross-compile guard (ADR 0135; spec #4185, issue 4195): compiles every
# workspace test binary (including all `tests/it/` binaries) without running
# tests, checks benchmark targets, and runs `cargo check` for Linux musl and
# Windows targets.
cross-compile:
    ci/cross-compile.sh

# The workspace built for Windows x64 (x86_64-pc-windows-msvc) with
# cargo-xwin, clippy over it, and the Pre-merge suite's Rust tests under
# Wine but those ci/windows/skips.toml lists, in the pinned image of
# ci/windows/Containerfile through Docker or Podman, in
# `target/windows/`; listed as skipped without either (ci/windows.sh,
# issue 2767). Named packages narrow it to theirs.
windows *packages:
    ci/windows.sh {{ packages }}

# The visual projects in the pinned Playwright image (ADR 0073), through
# Docker or Podman, comparing every Reference screenshot; a host with
# neither fails it (ci/visual/container.sh).
visual:
    ci/visual/container.sh test

# While GitHub Actions is off, stands in for the `update-screenshots`
# workflow (ADR 0073's note of 2026-10-20): rewrites the changed or missing
# Reference screenshots in the pinned Playwright image, through Docker or
# Podman, and copies them into the working tree. Look at each, then commit
# them in a commit of their own, with your own sign-off.
screenshots-update:
    ci/visual/container.sh update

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
    {{ just_executable() }} {{ _just_xtask }} tlc-fetch
    {{ _xtask }} tlc run {{ arguments }}

# Each model's trace spec (`trace_spec` in its model.toml) checks the
# committed traces of real runs it names, built on the template of
# test-support/models/trace-validation/ (ADR 0060); a model with no trace
# spec is skipped. `--trace <file>` validates one other trace, and
# `--expect unmatched` expects it to fail. Needs Java 11 or later.
# Validates traces of real runs against TLA+ models: `just tlc-validate <model>…` or `--all`.
tlc-validate *arguments:
    {{ just_executable() }} {{ _just_xtask }} tlc-fetch
    {{ _xtask }} tlc validate {{ arguments }}

# A job that passes the models is so shown able to fail, run fencing's
# model to reach the zombie copy its destinations fence (`zombie.cfg`), and
# each trace validation to refuse a trace altered by hand.
# The TLC job's self-test: the sample's broken variant and run fencing's zombie variant must fail their invariants, and a slices trace with a Slice past the Limit and a lease trace with a late commit counted must fail their validation.
tlc-self-test:
    {{ just_executable() }} {{ _just_xtask }} tlc-fetch
    {{ _xtask }} tlc run sample --config broken --expect invariant-violated
    {{ _xtask }} tlc run run-fencing --config zombie --expect invariant-violated
    {{ _xtask }} tlc validate slices --trace test-support/models/slices/slice-past-the-limit.ndjson --expect unmatched
    {{ _xtask }} tlc validate run-fencing --trace test-support/models/run-fencing/commit-after-expiry.ndjson --expect unmatched
    {{ _xtask }} tlc validate lead-epoch --trace test-support/models/lead-epoch/ack-without-raise.ndjson --expect unmatched
    {{ _xtask }} tlc validate partition-handoff --trace test-support/models/partition-handoff/admit-before-ack.ndjson --expect unmatched
    {{ _xtask }} tlc validate degraded-shares --trace test-support/models/degraded-shares/admit-after-degraded-max.ndjson --expect unmatched

# Keeps each archive of test-support/lazyfs/sources.toml in
# target/lazyfs/sources/, downloading only a file that lacks its pinned
# SHA-256; a download whose SHA-256 differs fails (ADR 0060).
# Downloads LazyFS's pinned source archives, before the outbound-traffic deny.
lazyfs-fetch:
    cargo run --quiet --bin xtask -- lazyfs fetch

# Keeps the released artifacts compat/releases.toml lists, both Products'
# files of each release with their attestation bundles, and Sigstore's
# trusted root in target/artifacts/<the list's SHA-256>/, each checked by
# its SHA-256 and by `gh attestation verify` offline, and prints the set's
# versions.json: the current build alone while nothing is released (ADR 0066).
# Downloads before the outbound-traffic deny; a second run uses the kept set.
artifacts:
    cargo run --quiet --bin xtask -- artifacts fetch

# Linux, with cmake, a C++17 compiler and libfuse3's headers
# (ci/host/lazyfs.sh installs them on a runner); it builds nothing again
# while target/lazyfs/bin/ holds a build of the same pins.
# Builds LazyFS from its pinned source archives into target/lazyfs/bin/.
lazyfs-build:
    {{ just_executable() }} lazyfs-fetch
    cargo run --quiet --bin xtask -- lazyfs build

# The Release suite runs them on Linux x64 (ADR 0060), and nextest's
# profiles leave them out of every other run; they need /dev/fuse and
# fusermount3, and fail, never skip, where a mount cannot be made.
# Runs the LazyFS power cuts (`lazyfs::` tests) on the LazyFS build.
lazyfs-test:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ just_executable() }} lazyfs-fetch
    GOODFETCH_LAZYFS=$(cargo run --quiet --bin xtask -- lazyfs build)
    export GOODFETCH_LAZYFS GOODFETCH_TEST_SUITE=release
    cargo nextest run -p goodfetch-test-support -p goodfetch-engine -p goodfetch-collie --profile ci \
      --cargo-profile {{ test_profile }} --ignore-default-filter \
      -E 'kind(test) & test(/^lazyfs::/)'

# The cache-warming job's build (ADRs 0061 and 0071): the pull-request tier's
# dependencies, tests and benchmark targets with its profiles, run by nothing:
# the Pre-merge job's own `just build ci` among them; the benchmark targets
# twice, the second time into the target folder's perf-base/, where `xtask
# perf build` builds the base. It also saves the four runners' listings of
# the commit into the target folder's stress-listings/, where `just stress`
# reads a change's base listings (ADR 0064).
warm:
    pnpm exec tsc -p tsconfig.json
    cargo clippy --workspace --all-targets --all-features
    cargo build --bin xtask
    cargo nextest run --workspace --profile ci --cargo-profile ci-test --no-run
    {{ just_executable() }} _test-tools
    GOODFETCH_TEST_SUITE=pre-merge GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json" \
      cargo run --quiet --bin xtask -- stress listings --cargo-profile ci-test \
      --out "$(cargo metadata --format-version 1 --no-deps | jq -r .target_directory)/stress-listings"
    {{ just_executable() }} build ci
    cargo bench --workspace --no-run
    CARGO_TARGET_DIR="$(cargo metadata --format-version 1 --no-deps | jq -r .target_directory)/perf-base" cargo bench --workspace --no-run
    ci/msrv.sh

# The measurements before a browser joins the `visual` projects (ADR 0073),
# through Docker or Podman, on a copy of HEAD: the host's emulation of the
# pinned image, its pixels against the committed References (CI's), then
# every Playwright visual case 20 times on each browser (chromium, firefox
# and webkit by default, or those named, separated by commas). Record what
# it prints in the shared visual config's REPEATABILITY.
# Measures screenshot repeatability per browser in the pinned image.
visual-repeatability browsers="chromium,firefox,webkit":
    ci/visual/repeatability.sh "{{ browsers }}"

# Applies the Reference screenshots of an `update-screenshots` run of this
# branch (ADR 0073), refusing a run made in another image than the pinned one
# or on another commit than the head. Commit them with your own sign-off,
# naming the run in the message.
screenshots-fetch run:
    #!/usr/bin/env bash
    set -euo pipefail
    folder=$(mktemp -d)
    trap 'rm -rf "$folder"' EXIT
    gh run download "{{ run }}" --name reference-screenshots --dir "$folder"
    cargo run --quiet --bin xtask -- screenshots fetch "$folder"

# The pull-request tier's supply-chain job (#133), each part also a recipe:
# the advisories of every lockfile, the MSRV build, cargo-hack over each
# Product's SDK crate, Miri and the notice inventory's license check, and the
# security parts it carries (ADR 0067): `gitleaks` over the change's commits
# and `cargo fuzz check`. The audit downloads its pinned advisory snapshot
# on its first run, so CI runs this before any egress deny. `pre-merge` runs
# the same parts, cheapest first.
supply-chain: audit commit-leaks fuzz-check msrv feature-combinations miri notices

# Scans paths a job uploads (its logs, test reports, snapshots and
# artifacts) for secrets with gitleaks' rules and the Secret canaries' rule
# (ADR 0067). CI runs `ci/leaks.sh` itself before each upload.
leaks +paths:
    ci/tool.sh gitleaks ci/leaks.sh {{ paths }}

# Scans every commit from `base` to `head` for secrets, while the repository
# is private (ADR 0067). Locally: since the merge base with `origin/main`.
commit-leaks base="" head="HEAD":
    #!/usr/bin/env bash
    set -euo pipefail
    base="{{ base }}"
    [[ -n "$base" ]] || base=$(git merge-base origin/main "{{ head }}")
    ci/tool.sh gitleaks ci/commit-leaks.sh "$base" "{{ head }}"

# `cargo fuzz check` of every fuzz target on the pinned nightly of
# ci/sanitizer-toolchain.toml (ADR 0067); no fuzzing runs. A no-op while no
# fuzz crate exists.
fuzz-check:
    ci/tool.sh cargo-fuzz ci/fuzz-check.sh check

# The fuzzing run, started by hand on the gate host since no cron or timer
# runs tests (TESTING.md, Fuzzing; ADR 0135's note of 2026-11-26): every
# fuzz target with `cargo fuzz run` on `main`'s
# head, for one hour in all on 4 cores, at the lowest priority, in a worktree
# of its own (ci/fuzz-nightly.sh). It skips while a gate, the backstop or a
# test-health run runs, and a gate started during one stops it. Logs, corpora
# and results go to ~/fuzz-nightly/ (GOODFETCH_FUZZ_LOG). Run from the main
# checkout.
fuzz-nightly ref="origin/main":
    ci/fuzz-nightly.sh {{ ref }}

# The Release suite's AddressSanitizer run of the tests of every crate that
# opts into `unsafe` (ADR 0067), on the pinned nightly; CI runs it on Linux
# glibc. `build` builds them (before the deny in CI), `test` builds and runs
# them with the test tool manifest.
asan phase="test":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{ phase }}" in
      build) ci/asan.sh build ;;
      test)
        export GOODFETCH_TEST_SUITE=release
        {{ just_executable() }} _test-tools
        export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
        ci/asan.sh test
        ;;
      *) echo "error: the phase is build or test, not {{ phase }}" >&2; exit 2 ;;
    esac

# The Release suite's V8 memory-corruption scripts on the test V8 build
# (ADR 0067), a slot until that build exists (#210): `fetch` or `test`.
v8-corruption phase="test":
    ci/v8-corruption.sh {{ phase }}

# The third-party notice inventory (ADRs 0018 and 0047): fails on a
# dependency of any ecosystem, or an input a `third-party.toml` declares, whose
# license ADR 0018's allowlist refuses for its use. `--out <file>` writes the
# inventory, and `--inputs <file>` adds a file of inputs.
notices *arguments:
    {{ _xtask }} notices {{ arguments }}

# The security advisories of the Cargo, pnpm and uv lockfiles (the workspace's
# and external competitor adapters discovered declaratively from
# `goodfetch-bench/competitors/*/competitor.toml`), against the advisory
# snapshot ci/advisories.toml pins (ADR 0064), offline.
audit:
    ci/audit.sh all-with-competitors rust rust=kennel/Cargo.toml npm python

# The live advisory audit, a Live check (ADR 0064) that runs daily on
# `main`'s head (from the server's cron while the hosted workflows are off):
# the same lockfiles against the newest RustSec, npm registry and PyPI
# advisories, through cargo-deny, cargo-audit, pnpm audit and pip-audit
# (ci/audit.sh live), then the proofs that pnpm audit and pip-audit still
# refuse a published advisory (ci/proofs/live.sh). A fail is answered by a
# pull request that fixes the dependency and refreshes the snapshot.
audit-live:
    ci/tool.sh cargo-audit ci/audit.sh live rust
    ci/audit.sh live npm
    ci/audit.sh live python
    ci/proofs/live.sh

# The daily Feature and Journey reports (ADRs 0063 and 0072), from the
# server's cron on `main`'s head while the hosted workflows are off (ADR
# 0135): every runner's listings on this build, then `xtask features report`
# at the gate of `milestone`, the milestone whose owner test comes next, and
# `xtask journeys report` with that owner test's "Journeys to try", both from
# `main`'s latest Release run in the results store checked out at `store`.
# Each day's reports are scanned for secrets, then committed into the store
# under `reports/<date>/` and pushed, so the reports keep a history (ADR
# 0072, Reports). The store's checkout keeps the credential that pushes.
reports store milestone="M1":
    #!/usr/bin/env bash
    set -euo pipefail
    store=$(cd "{{ store }}" && pwd)
    git -C "$store" pull --quiet --ff-only
    day=$(date -u +%F)
    out="$store/reports/$day"
    rm -rf "$out"
    mkdir -p "$out"
    cargo run --quiet --locked --bin xtask -- journeys listings --out target/journey-listings \
      --cargo-profile {{ test_profile }}
    cargo run --quiet --locked --bin xtask -- features report --milestone "{{ milestone }}" \
      --store "$store" --listings target/journey-listings --out "$out/features" >"$out/features.txt"
    cargo run --quiet --locked --bin xtask -- journeys report --store "$store" \
      --listings target/journey-listings --out "$out/journeys" >"$out/journeys.md"
    cargo run --quiet --locked --bin xtask -- journeys report --owner-test "{{ milestone }}" \
      >"$out/journeys/journeys-to-try.md"
    {{ just_executable() }} leaks "$out"
    cat "$out/features.txt"
    git -C "$store" add "reports/$day"
    if git -C "$store" diff --cached --quiet; then
      echo "The store already holds the reports of $day."
      exit 0
    fi
    git -C "$store" commit --quiet --message "Reports of $day"
    git -C "$store" push --quiet origin HEAD
    echo "Reports of $day written into $out and pushed."

# Builds the workspace with the toolchain of its `rust-version`, the MSRV of
# ADR 0030 (latest stable minus two).
msrv:
    ci/msrv.sh

# cargo-hack over every feature combination of each Product's SDK crate
# (ADR 0087), then the Rust SDK's test of a program without its
# `opentelemetry` feature (ADR 0132): every other build of the crate's tests
# takes the feature, so this one sets `--cfg goodfetch_without_opentelemetry`,
# in a target folder of its own so that the other builds' stay fresh.
feature-combinations:
    ci/tool.sh cargo-hack ci/feature-combinations.sh
    RUSTFLAGS="${RUSTFLAGS:-} --cfg goodfetch_without_opentelemetry" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}/without-opentelemetry" \
      cargo nextest run --locked --package goodfetch-collie --test it -E 'test(/^sdk::without_opentelemetry::/)'

# cargo-semver-checks on `goodfetch-collie-client`, `goodfetch-collie` and
# `goodfetch-foxhound`, their testing kits included, against the previous
# release's commit `compat/api.toml` names (ADRs 0030, 0069, issue 148).
# It builds both trees' rustdoc, minutes, so the full gate runs it and the
# Quick suite's `xtask api-check` does not.
semver-checks:
    ci/tool.sh cargo-semver-checks {{ _xtask }} semver-checks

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
    # Each module runs once; a `for` loop with no `break` retries nothing
    # (xtask no-retry).
    set -f
    IFS=$'\n'
    for module in $modules; do
      RUSTFLAGS="${RUSTFLAGS:-} --cfg goodfetch_loom" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}/loom" \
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
# `target/simulation/model-traces/<model>/` (GOODFETCH_MODEL_TRACES), and
# TLC then validates each one against the model's trace spec (issue 360);
# without Java that part is listed as skipped.
simulation:
    #!/usr/bin/env bash
    set -euo pipefail
    traces="${CARGO_TARGET_DIR:-$PWD/target}/simulation/model-traces"
    rm -rf "$traces"
    mkdir -p "$traces"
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
    idx=0
    for seed in "${seeds[@]}"; do
      idx=$((idx + 1))
      echo "The Simulation from seed $seed ($idx of ${#seeds[@]}):"
      GOODFETCH_TEST_SEED="$seed" GOODFETCH_TEST_SUITE=pre-merge GOODFETCH_MODEL_TRACES="$traces" \
        RUSTFLAGS="${RUSTFLAGS:-} --cfg tokio_unstable" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}/simulation" \
        cargo nextest run --locked "${packages[@]}" --test it --cargo-profile {{ test_profile }} \
        -E "$sim_filter" || red+=("$seed")
    done
    # Each trace is validated once, whatever the others' verdicts.
    unmatched=()
    if compgen -G "$traces/*/*.ndjson" >/dev/null; then
      ci/tool.sh java {{ just_executable() }} tlc-fetch
      for trace in "$traces"/*/*.ndjson; do
        model=$(basename "$(dirname "$trace")")
        ci/tool.sh java cargo run --quiet --bin xtask -- tlc validate "$model" --trace "$trace" \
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
    {{ just_executable() }} _test-tools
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

# Checks that every commit from `base` to `head`, merges aside, is signed off
# by its author (ADR 0018). Locally: since the merge base with `origin/main`.
# A commit any layer judged green before, in the gate's records
# (`ci/gate-records.sh`), is not judged again: the pre-push hook judges the
# pushed commits, and `just merge` the rest, its own merge of `main`'s tip
# among them (ADR 0135's amendment of 2026-11-22).
dco base="" head="HEAD":
    #!/usr/bin/env bash
    set -euo pipefail
    base="{{ base }}"
    [[ -n "$base" ]] || base=$(git merge-base origin/main "{{ head }}")
    {{ _xtask }} dco --base "$base" --head "{{ head }}" \
      --records "$(ci/gate-records.sh)"

# The recorded starting point of the Conventional Commits rule
# (CONTRIBUTING.md): this commit, the tip of spec #130's integration branch
# when the owner adopted the rule on 2026-10-19, and its ancestors keep their
# messages, since history is never rewritten.
conventional_commits_since := "9e62a6c527577f8dc08b119bdf2acb952fcc62b1"

# Checks that every commit from `base` to `head`, merges aside, after the
# rule's starting point has a Conventional Commits subject (CONTRIBUTING.md).
# Locally: since the merge base with `origin/main`. As for `just dco`, a commit
# judged green before on the same rules is not judged again.
commit-messages base="" head="HEAD":
    #!/usr/bin/env bash
    set -euo pipefail
    base="{{ base }}"
    [[ -n "$base" ]] || base=$(git merge-base origin/main "{{ head }}")
    {{ _xtask }} commit-messages --base "$base" --head "{{ head }}" \
      --since "{{ conventional_commits_since }}" --records "$(ci/gate-records.sh)"

# Whether this checkout's builds reuse the C and C++ objects other checkouts
# compiled (TESTING.md, Compiler cache): where the Rust compiler wrapper is
# sccache, it reports sccache's base directories not listing this checkout, or
# CMake's compiler launcher bypassing sccache, and fails on them only where
# COMPILER_CACHE_REQUIRED=1 (the shared build server, `just merge`); where no
# build uses sccache it is skipped. `just quick` and `just merge` run it
# before any build.
compiler-cache:
    ci/compiler-cache.sh

# The full gate's units that only the gate host runs, on this worktree's HEAD
# before `just merge` of a pull request that will take it (the 2026-11-13
# retro: six of nine full gates failed on defects the branch could show
# without the gate's lock): the counted rows and the PR-scoped stress run,
# planned and recorded as the full gate's are.
# Each result goes into the record every worktree shares
# (ci/gate-records.sh), by the layer `preflight`, so `just merge`'s full gate
# on the same tree reuses it; a red step ends no step after it, and the end
# names each red step (ci/pre-merge.sh; ADR 0135's amendment of 2026-11-22).
# Run it in the pull request's own worktree, on a head that holds `main`'s
# tip: the stress run's result holds for that base alone.
# Runs the full gate's gate-host units ahead of it: `just preflight`.
preflight:
    PATH="$(dirname "{{ just_executable() }}"):$PATH" ci/pre-merge.sh preflight

# The floor guard (ADR 0140; TESTING.md, Quality register): what the change
# since the merge base with `base` does to the bar. A flagged change passes only
# when a `Quality-change: <file or row>: <reason>` trailer of the change names it.
floor-guard base="origin/main" head="HEAD":
    {{ _xtask }} floor-guard --base "{{ base }}" --head "{{ head }}"

# Removes from ci/copies.json the copies of Rust code the tree no longer
# holds, after a change that removed one (ci/copies.sh, a step of `just
# lint`). It never adds a copy: a deliberate one is marked in the code.
copies-shrink:
    ci/copies.sh --shrink

# The module structure check (ci/deslop-please.sh, ADR 0126's note of
# 2026-11-26): a step of the full gate alone, and an implementer's at a spec's
# end, before code-review, as it indexes the whole workspace again after any
# change (about 6 minutes and 10 GB; seconds on a tree it indexed).
deslop-please:
    ci/tool.sh deslop-please ci/deslop-please.sh

# Removes from ci/deslop-please.allow the module structure findings the tree
# no longer holds, after a change that fixed one. It never adds a finding.
deslop-please-shrink:
    ci/deslop-please.sh --shrink

# Runs the static checks against fixtures that each must fail (ADR 0062's bans
# and the snapshot rules), proving the configurations refuse what they should.
proofs:
    ci/proofs/run.sh

# Opts in to the git hooks: pre-commit checks formatting, pre-push checks the
# pushed commits' sign-offs and subjects, then runs `just quick` unless it
# already passed on the pushed tree (TESTING.md, Checks by role).
hooks:
    git config core.hooksPath .githooks

# Merges a pull request only when its gate passes on its head, merged with
# the base's tip when it lacks it (ADR 0135's amendment of 2026-11-17), in a
# clean checkout in the gate's own worktree (AGENTS.md, "Merging"): `just
# pre-merge docs` when it is documents alone (`xtask affected`'s
# `gate=docs`), `just pre-merge quick` (`T1`) when no test reads the change
# (`gate=quick`), and `just pre-merge t2` (`T2` no-new-red ratchet mode, D2;
# pass `--observe-t2` during the initial 3-5 merge observation window) when
# a test reads the change (`gate=full`). Only the owner asks for the full
# gate, `just pre-merge all`, which starts with `just quick all`'s lint and
# runs the Quick suite's tests in its Pre-merge suite: `just merge <number> --full`
# (ADR 0135's note of 2026-11-26). It refuses once 10 merges have landed on
# `main` since the backstop's last green run (ci/merge-cap.sh) unless the
# owner passes `--past-cap`: `just merge <number> --past-cap`. It refuses to start a gate
# under GOODFETCH_GATE_MIN_FREE_GB (65) free on the file system of the gate's
# `target/` or, on Linux, a full gate unless GOODFETCH_LAZYFS names the LazyFS
# build `just stress` needs, keeps a failing gate's log and test results in the common Git
# folder's `goodfetch-gate-failures/` for 30 days, and sweeps the gate's
# `target/` after the gate, still holding its lock. The gate outlives the
# shell that starts it: it runs in a session of its own, with its output in
# the common Git folder's `goodfetch-gate-logs/`, and this command follows
# that log and ends with the gate's status. Stopping this command leaves the
# gate running; SIGTERM to the process it names stops the gate and releases
# its lock.
merge number *override:
    ci/merge-pr.sh {{ number }} {{ override }}

# Removes a Cargo target folder's dead units, which no build has read for
# `--unused-hours` (48 by default, at least 25) or since the day before the
# Unix time `--read-since` gives (`just merge` passes its gate's start), and
# keeps whole each unit a build read:
# `just sweep-target --target <folder> [--dry-run]`. With `--free-gb <N>`
# and one `--target` per folder, it does nothing while their file systems
# have N GB free and otherwise removes the units least recently read first,
# none read in the last `--keep-hours` (2 by default), until they do; the
# disk monitor runs it every few minutes.
sweep-target *args:
    {{ _xtask }} sweep-target {{ args }}

# Runs ADR 0135's Rosetta trial in a throwaway Lima VM: Callgrind, the pinned
# Playwright image and `cargo fuzz check` under Rosetta for Linux.
rosetta-trial:
    ci/vm/rosetta-trial.sh

# Builds the commit's executables that tests run (each Product's, the Proving
# ground's, goodfetch-test-env, goodfetch-scripted-engine and
# goodfetch-conformance, those the workspace has) with the tests' Cargo profile, and writes the test tool
# manifest of their paths to target/test-tools.json; `--engine <path>` names
# that executable for both Products instead (a skew run's). Beside it goes
# the manifest's input record, target/test-tools.inputs.json, by which a test
# is refused tools older than their sources (TESTING.md, Shared helpers): run
# this after a merge, a `git switch` or an edit, before a test run that no
# recipe starts.
[positional-arguments]
_test-tools *arguments:
    {{ _xtask }} test-tools build --cargo-profile {{ test_profile }} --out "$PWD/target/test-tools.json" "$@"

# Prints the quarantine exclusions JSON once so chunked T2/pre-merge runs
# hoist the lookup before chunk 1 (Spec #4301 / #4307).
_quarantine-exclude:
    {{ _xtask }} quarantine exclude

# Runs Rust doctests over the selected library crates (or `--workspace` when
# none are named), with the local Proving ground and docs-samples count
# reporting. Hoisted once after all Rust chunks in chunked T2/pre-merge runs
# (Spec #4301 / #4307).
[positional-arguments]
_test-doctests *packages:
    #!/usr/bin/env bash
    set -euo pipefail
    doc_packages=()
    if [[ $# -eq 0 ]]; then
      doc_packages=(--workspace)
    else
      libraries=$(cargo metadata --no-deps --format-version 1 \
        | jq -r '.packages[] | select(any(.targets[].kind[]; IN("lib", "rlib", "dylib", "proc-macro"))) | .name')
      for pkg in "$@"; do
        if grep -qxF -- "$pkg" <<< "$libraries"; then doc_packages+=(-p "$pkg"); fi
      done
      all_libs=true
      while IFS= read -r lib; do
        [[ -z "$lib" ]] && continue
        found=false
        for pkg in "$@"; do
          if [[ "$pkg" == "$lib" ]]; then found=true; break; fi
        done
        if ! $found; then all_libs=false; break; fi
      done <<< "$libraries"
      if $all_libs && [[ ${#doc_packages[@]} -gt 0 ]]; then
        doc_packages=(--workspace)
      fi
    fi
    if [[ ${#doc_packages[@]} -eq 0 ]]; then
      echo "Doctests: no selected package has a library target"
      exit 0
    fi
    doc_env_pid=""
    doc_env_fifo=""
    doc_env_out=""
    doc_test_log=$(mktemp "${TMPDIR:-/tmp}/goodfetch-doctest-log.XXXXXX")
    cleanup_doc_env() {
      if [[ -n "$doc_env_pid" ]]; then
        exec 9>&- 2>/dev/null || true
        wait "$doc_env_pid" 2>/dev/null || true
        doc_env_pid=""
      fi
      rm -f "$doc_env_fifo" "$doc_env_out" "$doc_test_log"
      doc_env_fifo=""
      doc_env_out=""
    }
    trap cleanup_doc_env EXIT
    doc_cmd_env=()
    if [[ -f "target/docs-samples/manifest.json" ]]; then
      doc_cmd_env+=("GOODFETCH_DOCS_SAMPLES_DIR=${PWD}/target/docs-samples")
    fi
    if [[ -z "${GOODFETCH_DOCS_ORIGIN:-}" && -f "${GOODFETCH_TEST_TOOLS:-}" ]]; then
      test_env_bin=$(jq -r '.test_env // empty' "$GOODFETCH_TEST_TOOLS")
      if [[ -n "$test_env_bin" && -x "$test_env_bin" ]]; then
        doc_env_fifo=$(mktemp -u "${TMPDIR:-/tmp}/goodfetch-doctest-env.XXXXXX")
        mkfifo "$doc_env_fifo"
        doc_env_out=$(mktemp "${TMPDIR:-/tmp}/goodfetch-doctest-out.XXXXXX")
        "$test_env_bin" --browser --proving-ground 0 < "$doc_env_fifo" > "$doc_env_out" &
        doc_env_pid=$!
        exec 9>"$doc_env_fifo"
        for _ in $(seq 1 300); do
          if [[ $(wc -l < "$doc_env_out") -ge 1 ]]; then break; fi
          sleep 0.1
        done
        pg_addr=$(jq -r '.proving_ground.address // empty' "$doc_env_out" 2>/dev/null || true)
        if [[ -n "$pg_addr" ]]; then
          pg_port="${pg_addr##*:}"
          doc_cmd_env+=("GOODFETCH_DOCS_ORIGIN=http://search.test:${pg_port}")
        fi
        while IFS= read -r kv; do
          [[ -n "$kv" ]] && doc_cmd_env+=("$kv")
        done < <(jq -r '.env // {} | to_entries[] | select(.key | startswith("GOODFETCH_")) | "\(.key)=\(.value)"' "$doc_env_out" 2>/dev/null || true)
      fi
    fi
    host_triple=$(rustc -vV | awk '/^host:/ { print $2 }')
    runner_var="CARGO_TARGET_${host_triple^^}_RUNNER"
    runner_var="${runner_var//-/_}"
    doc_cmd_env+=("${runner_var}=${PWD}/ci/doctest-run.sh")
    doc_status=0
    set +e
    env "${doc_cmd_env[@]}" cargo test "${doc_packages[@]}" --doc --profile {{ test_profile }} 2>&1 | tee "$doc_test_log"
    doc_status=${PIPESTATUS[0]}
    set -e
    if [[ $doc_status -eq 0 && -f "target/docs-samples/manifest.json" ]]; then
      counts_dir="${GOODFETCH_DOCS_SAMPLES_COUNTS_DIR:-target/docs-samples-counts}"
      mkdir -p "$counts_dir"
      for prod in collie foxhound; do
        if grep -qF "Doc-tests goodfetch_${prod}" "$doc_test_log"; then
          cnt=$(grep -cE "^test .* - docs_samples::sample_[0-9]+_rust_${prod}_.* \.\.\. ok" "$doc_test_log" || true)
          if [[ -n "${GOODFETCH_DOCS_SAMPLES_RUN_ID:-}" ]]; then
            jq -n --arg runner rustdoc --arg product "$prod" --argjson count "$cnt" \
              --arg run_id "$GOODFETCH_DOCS_SAMPLES_RUN_ID" \
              '{runner: $runner, product: $product, count: $count, run_id: $run_id}' \
              > "${counts_dir}/rustdoc-${prod}.json"
          else
            jq -n --arg runner rustdoc --arg product "$prod" --argjson count "$cnt" \
              '{runner: $runner, product: $product, count: $count}' \
              > "${counts_dir}/rustdoc-${prod}.json"
          fi
        fi
      done
    fi
    cleanup_doc_env
    trap - EXIT
    exit "$doc_status"

# Judges unreferenced insta snapshots once across all Rust chunks of a
# chunked `pre-merge` run (Spec #4301 / #4307).
[positional-arguments]
_test-unreferenced-snapshots quarantine_file references_dir *packages:
    #!/usr/bin/env bash
    set -euo pipefail
    quarantine_file=$1
    references_dir=$2
    shift 2
    ref_files=()
    for f in "$references_dir"/*.txt; do
      [[ -f "$f" ]] && ref_files+=("$f")
    done
    referenced=""
    if [[ ${#ref_files[@]} -gt 0 ]]; then
      referenced=$(sort -u "${ref_files[@]}")
    fi
    warn_only=false
    if [[ -s "$quarantine_file" ]] && jq -e '(.nextest // []) | length > 0' "$quarantine_file" >/dev/null 2>&1; then
      warn_only=true
    fi
    meta=$(cargo metadata --no-deps --format-version 1)
    missing=()
    for pkg in "$@"; do
      manifest_dir=$(jq -r --arg name "$pkg" '.packages[] | select(.name == $name) | .manifest_path' <<< "$meta")
      manifest_dir=${manifest_dir%/Cargo.toml}
      [[ -n "$manifest_dir" && -d "$manifest_dir" ]] || continue
      while IFS= read -r snap; do
        [[ -n "$snap" ]] || continue
        if ! grep -qxF -- "$snap" <<< "$referenced"; then
          missing+=("$snap")
        fi
      done < <(find "$manifest_dir" -type f -name '*.snap' | sort)
    done
    if [[ ${#missing[@]} -gt 0 ]]; then
      for snap in "${missing[@]}"; do
        echo "insta: unreferenced snapshot: $snap" >&2
      done
      if $warn_only; then
        echo "insta: unreferenced snapshots warn while the quarantine list skips a nextest test" >&2
        exit 0
      fi
      exit 1
    fi

# Removes the exercise records and the nextest JUnit file of an earlier
# Pre-merge, T2 or Release run, which `just features-audit` would read.
_clear-exercise-records:
    rm -rf target/test-records target/nextest/ci/junit.xml target/nextest/t2/junit.xml target/non-junit-failure.txt

# Extracts docs code samples into `target/docs-samples/` before concurrent
# suite runners start so doctests and non-Rust runners share one manifest
# without racing (`S4`, spec #4312 / #4333).
_docs-samples-extract:
    #!/usr/bin/env bash
    set -euo pipefail
    xtask_bin="${GOODFETCH_XTASK_BIN:-${CARGO_TARGET_DIR:-target}/debug/xtask}"
    if [[ -x "$xtask_bin" ]]; then
      exec "$xtask_bin" docs-samples extract
    fi
    exec cargo run --quiet --bin xtask -- docs-samples extract

# Verifies extracted docs code samples against language-check and every runner
# count file left by doctests, Vitest, and pytest (`S4`, spec #4312 / #4333).
_docs-samples-check:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ ! -f "target/docs-samples/manifest.json" ]]; then
      if [[ -f "target/docs-site/language-check.json" ]]; then
        echo "error: target/docs-site/language-check.json exists but target/docs-samples/manifest.json is missing; run \`xtask docs-samples extract\` first" >&2
        exit 1
      fi
      exit 0
    fi
    docs_check_args=()
    if [[ -f "target/docs-site/language-check.json" ]]; then
      docs_check_args+=(--language-check target/docs-site/language-check.json)
    fi
    for count_file in target/docs-samples/counts/*.json; do
      if [[ -f "$count_file" ]]; then
        docs_check_args+=(--runner-counts "$count_file")
      fi
    done
    if [[ ${#docs_check_args[@]} -gt 0 ]]; then
      cargo run --quiet --bin xtask -- docs-samples check "${docs_check_args[@]}"
    fi

# One suite's tests over the whole workspace with `all`, else over what changed.
_suite suite all="":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{ all }}" in
      all) {{ just_executable() }} {{ _just_xtask }} test {{ suite }} ;;
      "") {{ just_executable() }} {{ _just_xtask }} test-affected {{ suite }} ;;
      *) echo "error: the only argument is \`all\`, not {{ all }}" >&2; exit 2 ;;
    esac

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
        selection=$(cargo run --quiet --bin xtask -- affected --local)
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

# The gate's `kennel` step: the Kennel's checks when the change reaches
# its job (`xtask affected`'s `kennel`: a change to `kennel/`, to the root
# crates it is built on or to the executables its tests run, ADR 0141), and
# always with `all`.
_kennel all="":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{ all }}" in
      all) ;;
      "")
        selection=$(cargo run --quiet --bin xtask -- affected --local)
        source ci/output-value.sh
        jobs=$(output_value jobs "$selection")
        reached=$(jq 'index("kennel") != null' <<< "$jobs")
        if [[ $reached != true ]]; then
          echo "The change does not reach the Kennel."
          exit 0
        fi
        ;;
      *) echo "error: the only argument is \`all\`, not {{ all }}" >&2; exit 2 ;;
    esac
    {{ just_executable() }} kennel-check

# Runner configs define the `visual` projects only inside the pinned image
# (ci/visual/run.sh), so no host test command runs them.
_visual-elsewhere:
    @mkdir -p target
    @echo "visual projects: skipped, they run only in the pinned Playwright image (CI's visual job, ADR 0073)" >>target/skipped.txt

# The steps a form of `just pre-merge` runs (`all`, `changed`, `quick`, `t2`,
# `batch`, `docs` or `preflight`), in their order, with each one's `just` command, which
# ci/pre-merge.sh follows (`xtask gate steps`, ADR 0135).
_gate-steps form:
    {{ _xtask }} gate steps --form {{ form }}

# Executes a gate form through the resource-token step DAG scheduler
# (`xtask gate run`, S3, spec #4312 / #4331). Uses a prebuilt `xtask` binary
# when available so `SIGTERM` reaches the scheduler directly via `exec`.
[positional-arguments]
_gate-run *args:
    #!/usr/bin/env bash
    set -euo pipefail
    xtask_bin="${GOODFETCH_XTASK_BIN:-${CARGO_TARGET_DIR:-target}/debug/xtask}"
    if [[ -x "$xtask_bin" ]]; then
      exec "$xtask_bin" gate run "$@"
    fi
    exec cargo run --quiet --bin xtask -- gate run "$@"

# The incremental gate's plan for HEAD (ADR 0135), from the results earlier
# gate runs of every layer recorded in the folder every worktree shares
# (ci/gate-records.sh); GOODFETCH_GATE_FULL=1 reuses nothing.
# Vitest's and Playwright's listings since a recorded head, the evidence of
# what the TypeScript tests read, load each test file, which reads only the
# keys of the test tool manifest: an empty one serves. Before it reuses a
# green lint on the same tree, the plan reads each quarantined test's issue
# again, as lint's quarantine check does, with the same token. The plan is
# of the form `form` of `just pre-merge`, by the layer `layer`; the hosted
# runs' records a hosted job or the Release suite downloaded
# (GOODFETCH_GATE_HOSTED_RECORDS, ci/hosted-records.sh; `just merge` reads
# none, ADR 0135's note of 2026-11-25) count for the
# hosted-owned steps when they name the repository GOODFETCH_GATE_REPOSITORY
# names; a hosted job's fingerprint names its runner image
# (GOODFETCH_GATE_RUNNER_IMAGE).
_gate-plan form="all" layer="merge":
    ci/gate-plan.sh {{ form }} {{ layer }} {{ quote(xtask_bin) }}

# Records a gate step's result (`pass`, `fail`, or `waived`) for the head the plan was
# made for, which must still be checked out on a clean tree (ADR 0135), by
# the layer `by` that ran it (`merge`, `preflight`, `backstop`); a failed
# step run per member's `evidence` (`--junit`, `--selection`) records each
# crate that passed in full green.
_gate-record by head step status *evidence:
    {{ _xtask }} gate record --records "$(ci/gate-records.sh)" --by {{ by }} --head {{ head }} \
      --now "$(date +%s)" --step {{ step }} --status {{ status }} {{ evidence }}

# Appends the signed run-closed marker to the gate record for `head` once the
# gate run concludes cleanly (`R3`, owner decision `P19`, ADR 0135).
_gate-close head *args:
    {{ _xtask }} gate close --records "$(ci/gate-records.sh)" --head {{ head }} {{ args }}

# Evaluates the `t2-integration` bounded circuit breaker (`#4202`): exits 0
# to continue or 1 when tripped (> 15 new failing tests excluding
# `ci/known-failures.toml`, >= 3 failing packages, or an infrastructure fault).
_gate-circuit-breaker *args:
    {{ _xtask }} gate circuit-breaker {{ args }}

# Evaluates T2 JUnit XML outcomes against `ci/known-failures.toml` in
# no-new-red ratchet mode (`D2`, spec #4187 / #4212): exits `0` (`pass`) when
# every failure is accounted for, `10` (`waived`) when `--observe-t2` waives
# unlisted test failures, or `1` (`fail`), and emits `note[ratchet-cleanup]`
# reminders whenever a listed failure now passes.
_gate-evaluate-ratchet *args:
    {{ _xtask }} gate evaluate-ratchet {{ args }}

# Validates an invocation's immutable evidence directory manifest (`E1`, #4320).
_gate-validate-evidence dir:
    {{ _xtask }} gate validate-evidence --dir {{ dir }}

# Enforces expected runner listings against observed JUnit evidence per
# `(runner, member)` (`E6`, #4308): fails closed on unexpected zero-test units,
# missing/unmatched test IDs, or unreadable manifests/listings.
_gate-inventory *args:
    {{ _xtask }} gate inventory {{ args }}

# Automatically ingests passing and failing JUnit XML outputs from a local T1
# or T2 gate run into the persistent local history store (`GOODFETCH_RESULTS_DIR`,
# defaulting to `<git-common-dir>/goodfetch-test-results`; spec #4186, #4203).
_gate-ingest-results form status:
    {{ _xtask }} results ingest --local --store "$(ci/results/store-dir.sh)" --form {{ form }} --status {{ status }}

# Checks a gate run's signed verdict before `just merge` merges it (ADR 0135):
# every unit of every required step of `form` holds a signed green result on
# `head` or reused from an earlier signed run on an ancestor with that
# ancestor's tree. Prints each reused ancestor as `origin\t<commit>`. Pass
# `--allow-observe-t2-waived` only from `--observe-t2` merges (`E7`).
_gate-verify form head *args:
    #!/usr/bin/env bash
    set -euo pipefail
    verify_args=(--records "$(ci/gate-records.sh)" --form "{{ form }}" --head "{{ head }}")
    if [[ ${GOODFETCH_OBSERVE_T2:-0} == 1 ]]; then
      verify_args+=(--observe-t2)
    fi
    {{ _xtask }} gate verify "${verify_args[@]}" {{ args }}

# Content-keyed docs-site Playwright accessibility sweep helper (`N3`, #4340).
_gate-docs-axe *args:
    {{ _xtask }} gate docs-axe {{ args }}

# Exits 0, naming the run, when `just quick` in the form `form` (`changed` or
# `all`) already passed on `head`'s tree against `base`, on this host and in
# this environment, within a day, as a layer recorded it in the gate's
# records (ci/gate-records.sh; ADR 0135's amendment of 2026-11-22); exits 1,
# saying why, when it is due. As `_gate-plan` does before it reuses a lint,
# it reads each quarantined test's issue again.
_quick-held head base form:
    #!/usr/bin/env bash
    set -euo pipefail
    records=$(ci/gate-records.sh)
    variables=$(ci/gate-variables.sh)
    zizmor_token="${GH_TOKEN:-}${GITHUB_TOKEN:-}${ZIZMOR_GITHUB_TOKEN:-}"
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      {{ _xtask }} gate quick held --records "$records" --head "{{ head }}" \
      --base "{{ base }}" --form {{ form }} --now "$(date +%s)" --environment "$variables" \
      ${zizmor_token:+--zizmor-online}

# Records a run of `just quick` in the form `form` on `head`'s tree against
# `base` (`pass` or `fail`), by the layer `by` that ran it (`quick`,
# `pre-push`), in the gate's records; nothing when the working tree is no
# longer `head`'s or lint's zizmor read GitHub.
_quick-record by head base form status:
    #!/usr/bin/env bash
    set -euo pipefail
    variables=$(ci/gate-variables.sh)
    zizmor_token="${GH_TOKEN:-}${GITHUB_TOKEN:-}${ZIZMOR_GITHUB_TOKEN:-}"
    cargo run --quiet --bin xtask -- gate quick record --records "$(ci/gate-records.sh)" --by {{ by }} \
      --head "{{ head }}" --base "{{ base }}" --form {{ form }} --status {{ status }} --now "$(date +%s)" \
      --environment "$variables" ${zizmor_token:+--zizmor-online}

# Event-driven, zero-cron `T3` full-workspace safety net (ADR 0135, spec #4188
# / #4213, D1): runs with `fail-fast = false`, fails closed under 65 GB free
# disk or a held `quiet share` lock, and resets `N/10 merges since last green
# T3` on green. `--mode quiet-window` (default) covers all suites plus
# `counts --deep`, `xtask perf`, and isolated `Daemon soak`; `--mode
# disjoint-cores` reserves 16 cores / 64 GiB RAM via `cgroup v2` for functional
# suites and 32-target fuzzing.
t3-run *args:
    ci/t3-run.sh {{ args }}

# The incremental gate's backstop (ADR 0135), started by hand on `main`'s
# head, since no cron or timer runs tests (ADR 0135's note of 2026-11-26),
# each run with that commit's own scripts: in a gate
# worktree of its own, `just pre-merge all` in full (`GOODFETCH_GATE_FULL=1`), then
# each result an incremental run of `just merge` on the same tree reused and the
# full run found red, a selection miss to fix, and a whole-count stress run of
# each crate whose result in a merge since its last green run counted earned
# passes (ci/gate-backstop.sh). It needs GOODFETCH_LAZYFS on Linux, and its way
# past a miss nothing can clear is TESTING.md's, never an edit of its results.
# It waits for a running gate of `just merge` before its full run, as a gate
# started meanwhile waits for it. After its day's line, still holding its
# lock, it runs `just existing-code-sweep --apply` (ADR 0144) and sweeps its
# worktree's `target/`. It has a switch, the one word of
# ci/gate-backstop.state (`on` or `off`): switched off, a run does nothing.
# Its log and results go to ~/gate-backstop/ (GOODFETCH_GATE_BACKSTOP_LOG). Run
# from the main checkout.
gate-backstop ref="origin/main":
    ci/gate-backstop.sh {{ ref }}

# Checks issue <issue>'s `Existing code` list against `origin/main`, fetched
# first (ADR 0144): each citation's path, symbol and lines, or a spec that
# lacks its list. A cited line that only moved passes and prints where it
# went; one that changed names the merge that changed it. It first runs
# `just load-proofs <issue>`, the other check before `ready-for-agent`.
# Reads the tracker with GITHUB_TOKEN or the GitHub CLI's token, and changes
# nothing there.
existing-code issue: (load-proofs issue)
    git fetch --quiet origin
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      cargo run --quiet --bin xtask -- existing-code check {{ issue }}

# Fails when issue <issue>'s acceptance criteria or task-list items ask for a
# proof under artificial load: `stress-ng`, busy loops, or a count of runs in
# a row (TESTING.md, A flaky test found after merge). Run before the issue
# takes `ready-for-agent` and before a run or relay takes it. Reads the
# tracker with GITHUB_TOKEN or the GitHub CLI's token, and changes nothing
# there.
load-proofs issue:
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      cargo run --quiet --bin xtask -- load-proofs check {{ issue }}

# The same check over every open issue; it changes nothing in the tracker.
load-proofs-sweep:
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      cargo run --quiet --bin xtask -- load-proofs sweep

# The same check over every open `ready-for-agent` issue (ADR 0144), but
# those of a spec whose run has started (`spec/<n>`). A dry run by default,
# which only prints what it would do; `--apply` takes `ready-for-agent` from
# each issue that fails, applies `needs-triage` and comments once with what
# moved. The backstop runs it with `--apply` (ci/gate-backstop.sh).
existing-code-sweep *arguments:
    git fetch --quiet origin
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      cargo run --quiet --bin xtask -- existing-code sweep {{ arguments }}

# The test-health runs, started by hand on the gate host while Actions is
# off (TESTING.md, After merge), since no cron or timer runs tests (ADR
# 0135's note of 2026-11-26), on `main`'s head, in the backstop's gate
# worktree: `mutants`, the advisory mutation run over the last day's Rust
# changes, and `constrained`, the constrained test-health run
# (ci/test-health/scheduled.sh). Each skips
# while `just merge`'s gate runs, and a gate started during one waits for it.
# Logs and results go to ~/test-health/ (GOODFETCH_TEST_HEALTH_LOG). Run from
# the main checkout.
test-health run ref="origin/main":
    ci/test-health/scheduled.sh {{ run }} {{ ref }}

# The backstop's comparison (ADR 0135): each result an incremental run in
# `runs` on the full run's tree reused and the full run on `full` found red, and
# each result of a run merged since the green backstop run on `since` that
# counted earned passes, on whichever tree. The full run's record is in the
# gate's records (ci/gate-records.sh), which the backstop names its own.
_gate-compare full runs since="":
    cargo run --quiet --locked --bin xtask -- gate compare --records "$(ci/gate-records.sh)" \
      --runs "{{ runs }}" --full {{ full }} {{ if since == "" { "" } else { "--since " + since } }}

# The duplicate-run check (ADR 0135's amendment of 2026-11-22): fails, naming
# both layers, on each unit a run in the gate's records (ci/gate-records.sh)
# ran, not reused, on a tree where an earlier run had recorded it green.
# `hosted`, a folder of hosted runs' records that `ci/hosted-records.sh`
# downloaded, adds their runs, so a unit the gate ran after a
# hosted job had run it green is found too (spec #3373).
duplicate-runs hosted="":
    cargo run --quiet --locked --bin xtask -- gate duplicates --records "$(ci/gate-records.sh)" \
      {{ if hosted == "" { "" } else { "--hosted-records " + quote(hosted) } }}

# Starts and checks the real OS services the tests use (ci/os-services.sh),
# which `just pre-merge` runs first on a Linux host.
_os-services:
    ci/os-services.sh setup

# Runs the pinned MCP conformance suite against Collie's executable and the
# test-only fixture server for `revision` (or every supported revision when
# omitted), plus implemented extensions and StrictStdout stdio checks (ADR 0070,
# ticket #414).
mcp-conformance revision="":
    cargo build --quiet -p goodfetch-collie --bin goodfetch-collie --features executable
    cargo build --quiet -p goodfetch-mcp-fixture-server
    node conformance/mcp/run-conformance.mjs {{ revision }}

# Runs the MCP client matrix across TypeScript v1/v2, Python `mcp`, and Rust
# `rmcp` over stdio (StrictStdout) and Streamable HTTP against Collie's
# executable and the local Proving ground (ADR 0070, ticket #416).
mcp-matrix:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ just_executable() }} _test-tools
    export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    pnpm exec vitest run --project integration conformance/mcp/tests/client-matrix.test.ts
    uv run pytest conformance/mcp/python/tests/integration/test_client_matrix.py
    cargo nextest run --ignore-default-filter -P quick -p goodfetch-collie --test it mcp_matrix

# Runs the pinned MCP Inspector CLI (`--format json --stored-auth-only`) for
# boot smoke (stdio + Streamable HTTP), `--strict` on every profile, and
# `--verify --require-digests` on skills for `artifact` (`all`, `collie`,
# `foxhound`, or a binary path; ADR 0070, ticket #418).
mcp-inspector artifact="all":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{ artifact }}" in
      all)
        cargo build --quiet -p goodfetch-collie --bin goodfetch-collie --features executable
        cargo build --quiet -p goodfetch-foxhound --bin goodfetch-foxhound --features executable
        ;;
      collie)
        cargo build --quiet -p goodfetch-collie --bin goodfetch-collie --features executable
        ;;
      foxhound)
        cargo build --quiet -p goodfetch-foxhound --bin goodfetch-foxhound --features executable
        ;;
    esac
    node --experimental-strip-types conformance/mcp/run-inspector.mjs "{{ artifact }}"

# Unified cross-platform benchmarking harness (ADRs 0025, 0071, 0087; specs #4140-#4145).
# Dispatches Layer 1 atomic microbenchmarks, Layer 2 ablation/open-loop/extraction,
# and Layer 3 competitive benchmarks/validation/release-gate without affecting
# `just quick` or `just merge`:
#   just bench micro <family>[/<case>] [--mode counted|wall|both] [--allow-dev-slot] [--page-cache cold|warm] [--require-valgrind] [--profile] [--json <path>]
#   just bench extraction [--pages <n>] [--seed <seed>] [--local-corpus <dir>] [--json <path>]
#   just bench open-loop [--target daemon-rpc|goodfetch-mcp|live-view|collie-pool|politeness-jitter] [--schedule constant-rate|poisson] [--rate <rps>] [--requests <n>] [--trials <n>] [--json <path>]
#   just bench ablation --product foxhound|collie [--feature <name>] [--mode wall|counted|both] [--allow-dev-slot] [--dry-run] [--json <path>]
#   just bench validate <competitor-or-dir>
#   just bench compare [--tier core|full] [--competitor <name>...] [--scenario <name>...] [--blocks <n>] [--json <path>]
#   just bench release-gate <input.json> [--mode release|patch-correctness-only]
bench *args:
    cargo run --release -p goodfetch-bench --bin goodfetch-bench -- {{ args }}

# Runs the benchmark release-gate decision in patch correctness-only mode
# (ADRs 0025, 0030, 0032, 0094; spec #4144). Exits 0 on pass, 1 on block/failed,
# 75 on insufficient_data (e.g. host-gate refusal or missing inputs).
bench-release-gate-patch input:
    cargo run --release -p goodfetch-bench --bin goodfetch-bench -- release-gate "{{ input }}" --mode patch-correctness-only

_skips-report:
    #!/usr/bin/env bash
    if [[ -s target/skipped.txt ]]; then
      echo "Not run on this host:"
      sed 's/^/  - /' target/skipped.txt
    fi
