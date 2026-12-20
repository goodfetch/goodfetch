# Developer-only helper recipes reached by zero gate steps (`R4`, #4347).

# Formats Rust, TypeScript and Python.
fmt:
    cargo fmt --all
    cd kennel && cargo fmt
    pnpm exec oxfmt .
    uv run ruff format .

# Regenerates every file generated from goodfetch-protocol's types: the JSON
# Schema bundle and catalog, each Product's projection, the names only
# Foxhound carries, deny.toml's wrappers list and each SDK's generated/ layer
# (ADR 0038). Commit what it writes.
codegen:
    pnpm install --frozen-lockfile
    uv sync --frozen
    {{ _xtask }} codegen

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
    selection=$({{ _xtask }} affected "${change[@]}")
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
    {{ _xtask }} features scan "${packages[@]/#/--package=}"
    echo "Missing:"
    status=0
    missing=$({{ _xtask }} features check "${packages[@]/#/--package=}") || status=$?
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
      {{ quote(just_executable()) }} _test-tools
      export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
      # The arguments that skip the quarantined tests (ADR 0064).
      exclusions=$({{ _xtask }} quarantine exclude)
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
      selection=$({{ _xtask }} affected --local)
      source ci/output-value.sh
      selected=$(output_value vitest-packages "$selection")
      read -ra vitest <<< "$selected"
      [[ ${#vitest[@]} -gt 0 ]] || typescript=false
    fi
    # The tests find the commit's executables as under `just test`.
    export GOODFETCH_TEST_SUITE=pre-merge
    {{ quote(just_executable()) }} _test-tools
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
    {{ quote(just_executable()) }} _test-tools
    export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    exec {{ _xtask }} flake-check \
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
    exec {{ _xtask }} t3-triage \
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
    exec {{ _xtask }} quarantine triage \
      --runner "$runner" \
      --id "$test_id" \
      --issue "$issue" \
      "$@"

# The Kennel (ADR 0141), from the repository. On macOS: its release
# executable in `Kennel.app`, signed ad hoc under the stable bundle
# identifier `dev.goodfetch.kennel` (a rebuild keeps the desktop-notice
# permission), installed by rename into ~/Applications and opened with
# `open`, through LaunchServices; a Kennel already running is quit first.
# On Linux and Windows, its executable runs (kennel/scripts/install.sh).
# Builds, installs and opens the Kennel.
kennel:
    kennel/scripts/install.sh

# While GitHub Actions is off, stands in for the `update-screenshots`
# workflow (ADR 0073's note of 2026-10-20): rewrites the changed or missing
# Reference screenshots in the pinned Playwright image, through Docker or
# Podman, and copies them into the working tree. Look at each, then commit
# them in a commit of their own, with your own sign-off.
screenshots-update:
    ci/visual/container.sh update

# The measurements before a browser joins the `visual` projects (ADR 0073),
# through Docker or Podman, on a copy of HEAD: the host's emulation of the
# pinned image, its pixels against the committed References (CI's), then
# every Playwright visual case 20 times on each browser (chromium, firefox
# and webkit by default, or those named, separated by commas). Record what
# it prints in the shared visual config's REPEATABILITY.
# Measures screenshot repeatability per browser in the pinned image.
visual-repeatability browsers="chromium,firefox,webkit":
    ci/visual/repeatability.sh "{{ browsers }}"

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
        {{ quote(just_executable()) }} _test-tools
        export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
        ci/asan.sh test
        ;;
      *) echo "error: the phase is build or test, not {{ phase }}" >&2; exit 2 ;;
    esac

# The Release suite's V8 memory-corruption scripts on the test V8 build
# (ADR 0067), a slot until that build exists (#210): `fetch` or `test`.
v8-corruption phase="test":
    ci/v8-corruption.sh {{ phase }}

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

# Removes from ci/copies.json the copies of Rust code the tree no longer
# holds, after a change that removed one (ci/copies.sh, a step of `just
# lint`). It never adds a copy: a deliberate one is marked in the code.
copies-shrink:
    ci/copies.sh --shrink

# Removes from ci/deslop-please.allow the module structure findings the tree
# no longer holds, after a change that fixed one. It never adds a finding.
deslop-please-shrink:
    ci/deslop-please.sh --shrink

# Opts in to the git hooks: pre-commit checks formatting, pre-push checks the
# pushed commits' sign-offs and subjects, then runs `just quick` unless it
# already passed on the pushed tree (TESTING.md, Checks by role).
hooks:
    git config core.hooksPath .githooks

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
      {{ _xtask }} existing-code check {{ issue }}

# Fails when issue <issue>'s acceptance criteria or task-list items ask for a
# proof under artificial load: `stress-ng`, busy loops, or a count of runs in
# a row (TESTING.md, A flaky test found after merge). Run before the issue
# takes `ready-for-agent` and before a run or relay takes it. Reads the
# tracker with GITHUB_TOKEN or the GitHub CLI's token, and changes nothing
# there.
load-proofs issue:
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      {{ _xtask }} load-proofs check {{ issue }}

# The same check over every open issue; it changes nothing in the tracker.
load-proofs-sweep:
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      {{ _xtask }} load-proofs sweep

# The same check over every open `ready-for-agent` issue (ADR 0144), but
# those of a spec whose run has started (`spec/<n>`). A dry run by default,
# which only prints what it would do; `--apply` takes `ready-for-agent` from
# each issue that fails, applies `needs-triage` and comments once with what
# moved.
existing-code-sweep *arguments:
    git fetch --quiet origin
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}" \
      {{ _xtask }} existing-code sweep {{ arguments }}

# Checks a local issue or spec draft Markdown file offline (zero GitHub API
# calls or token required): load-proofs, 65,536-char body cap (warn >58,000),
# unresolved placeholders, citation formatting, acceptance-criteria code
# fences, wording.toml prose terms, and `Existing code` against local
# `origin/main`. Pass `--spec` to enforce a spec-level `Existing code` list.
check-issue-draft file *arguments:
    {{ _xtask }} load-proofs check --file {{ quote(file) }}
    {{ _xtask }} existing-code check --file {{ quote(file) }} {{ arguments }}

# Explicit on-demand triage sweep combining `load-proofs-sweep` and
# `existing-code-sweep`. Passes any extra flags (such as `--apply`) to
# `existing-code-sweep`; offline `just quick` and merge gates never invoke it.
triage-sweep *arguments: load-proofs-sweep
    {{ quote(just_executable()) }} {{ _just_xtask }} existing-code-sweep {{ arguments }}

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
    {{ quote(just_executable()) }} _test-tools
    export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    pnpm exec vitest run --project integration conformance/mcp/tests/client-matrix-*.test.ts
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

# Refreshes the embedded browser release schedule table
# (`crates/goodfetch-page/src/version_check/browser-releases.toml`) from
# Chromium Dash and Mozilla's release calendar (ADR 0035; spec #599).
browser-releases *arguments:
    {{ _xtask }} browser-releases {{ arguments }}
