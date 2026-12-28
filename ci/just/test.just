# Test suites, docs-site verification, skew/journeys, cross-compile, and platform checks (`R4`, #4347).

# Builds the deterministic Docusaurus docs site into `target/docs-site/build/`,
# extracts docs samples, and verifies language-check parity (`N3`, #4340;
# ADR 0135): runs in its own gate step before Playwright so gate runs pass
# `GOODFETCH_DOCS_SITE_PREBUILT=1` instead of rebuilding inside Playwright setup.
docs-site-build:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ if xtask_bin != "" { "GOODFETCH_XTASK_BIN=" + quote(xtask_bin) + " " } else { "" } }}pnpm --filter @goodfetch/website run build
    if [[ "${GOODFETCH_DOCS_SAMPLES_EXTRACTED:-}" != "1" || ! -f target/docs-samples/manifest.json ]]; then
      {{ _xtask }} docs-samples extract
    fi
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
    tmp_filter="$PWD/target/docs-samples-changed-filter.json"
    trap 'rm -f "$tmp_filter"' EXIT
    diff_args=(--write-filter "$tmp_filter")
    [[ -z "{{ base }}" ]] || diff_args+=(--base "{{ base }}")
    [[ -z "{{ head }}" ]] || diff_args+=(--head "{{ head }}")
    summary=$({{ _xtask }} docs-samples changed "${diff_args[@]}")
    count=$(output_value count "$summary")
    if [[ "$count" == "0" ]]; then
      mv -f "$tmp_filter" "$filter_file"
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
    mv -f "$tmp_filter" "$filter_file"
    tools=(--tool proving_ground --tool test_env)
    if (( vitest_collie + pytest_collie + trycmd_collie + rmcp_collie > 0 )) || [[ -n "$rustdoc_collie" ]]; then
      tools+=(--tool collie)
    fi
    if (( vitest_foxhound + pytest_foxhound + trycmd_foxhound + rmcp_foxhound > 0 )) || [[ -n "$rustdoc_foxhound" ]]; then
      tools+=(--tool foxhound)
    fi
    export GOODFETCH_TEST_SUITE=pre-merge
    {{ quote(just_executable()) }} {{ _just_xtask }} _test-tools "${tools[@]}"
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

# Multi-axis test slicing across cargo nextest, Vitest, pytest, and Playwright
# by `--product`, `--surface`, `--cost`, `--module`/`--area`, `--milestone`, or
# `--test` (spec #4187, #4208). Pass `--dry-run` to print resolved runner
# commands without running them. Direct runner invocations stay unchanged.
[positional-arguments]
test-slice *arguments:
    {{ _xtask }} test-slice "$@"

# Conformance test slice with the same aligned `--product`, `--surface`,
# `--cost`, `--module`/`--area`, `--milestone`, `--test`, and `--dry-run` flags
# as `just test-slice` and `just journeys` (spec #4187, #4208).
[positional-arguments]
conformance *arguments:
    {{ _xtask }} test-slice --conformance "$@"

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
      export GOODFETCH_TEST_SUITE="${GOODFETCH_TEST_SUITE:-pre-merge}"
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
    if $smoke; then
      export GOODFETCH_JOURNEYS_PARALLEL=1
    fi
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
    {{ quote(just_executable()) }} test pre-merge goodfetch-foxhound || status=$?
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
    {{ quote(just_executable()) }} test pre-merge goodfetch-conformance || status=$?
    if [[ -n "$junit" && -f "$report" ]]; then mv "$report" "$junit/nextest.xml"; fi
    exit "$status"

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
            | sdks/typescript/collie-live-view | sdks/typescript/collie-live-view/* \
            | sdks/typescript/collie-live-view-react | sdks/typescript/collie-live-view-react/* \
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
        {{ quote(just_executable()) }} {{ _just_xtask }} _test-tools ${GOODFETCH_TEST_ENGINE:+--engine "$GOODFETCH_TEST_ENGINE"} ${tool_args[@]+"${tool_args[@]}"}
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
    vitest_order=()
    while IFS= read -r line; do [[ -z "$line" ]] || vitest_order+=("$line"); done < <(ci/order-arguments.sh vitest)
    playwright_order=()
    while IFS= read -r line; do [[ -z "$line" ]] || playwright_order+=("$line"); done < <(ci/order-arguments.sh playwright)
    pytest_order=()
    while IFS= read -r line; do [[ -z "$line" ]] || pytest_order+=("$line"); done < <(ci/order-arguments.sh pytest)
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
    # Level 2 per-test resume filter handoff (`#4376`, MR5): read optional
    # runtime filter files (excluded from host fingerprint via
    # `GOODFETCH_GATE_RUNTIME_*`). Multiple nextest `-E` flags are OR'd by
    # cargo-nextest, so combine with any existing expression using `&` in a
    # single `-E` flag.
    resume_nextest_filter=""
    if [[ -n "${GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE:-}" && -s "$GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE" ]]; then
      while IFS= read -r resume_line || [[ -n "$resume_line" ]]; do
        [[ -n "$resume_line" ]] || continue
        resume_nextest_filter="${resume_nextest_filter:+$resume_nextest_filter | }($resume_line)"
      done < "$GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE"
    fi
    if [[ -n "$resume_nextest_filter" && ${#select_nextest[@]} -gt 0 ]]; then
      merged_select_nextest=()
      existing_select_e=""
      idx=0
      while (( idx < ${#select_nextest[@]} )); do
        arg="${select_nextest[$idx]}"
        case "$arg" in
          -E|--filterset)
            if (( idx + 1 < ${#select_nextest[@]} )); then
              existing_select_e="${existing_select_e:+$existing_select_e | }(${select_nextest[$((idx + 1))]})"
              idx=$((idx + 2))
            else
              merged_select_nextest+=("$arg")
              idx=$((idx + 1))
            fi
            ;;
          --filterset=*)
            existing_select_e="${existing_select_e:+$existing_select_e | }(${arg#--filterset=})"
            idx=$((idx + 1))
            ;;
          *)
            merged_select_nextest+=("$arg")
            idx=$((idx + 1))
            ;;
        esac
      done
      if [[ -n "$existing_select_e" ]]; then
        select_nextest=(-E "($existing_select_e) & ($resume_nextest_filter)" ${merged_select_nextest[@]+"${merged_select_nextest[@]}"})
      else
        select_nextest=(-E "$resume_nextest_filter" ${merged_select_nextest[@]+"${merged_select_nextest[@]}"})
      fi
    fi
    resume_vitest_args=()
    resume_vitest_has_pos=false
    if [[ -n "${GOODFETCH_GATE_RUNTIME_VITEST_ARGS_FILE:-}" && -s "$GOODFETCH_GATE_RUNTIME_VITEST_ARGS_FILE" ]]; then
      while IFS= read -r resume_line || [[ -n "$resume_line" ]]; do
        [[ -n "$resume_line" ]] || continue
        resume_vitest_args+=("$resume_line")
        [[ "$resume_line" == -* ]] || resume_vitest_has_pos=true
      done < "$GOODFETCH_GATE_RUNTIME_VITEST_ARGS_FILE"
    fi
    if [[ "${GOODFETCH_GATE_RUNTIME_VITEST_OMIT_QUARANTINE:-0}" == 1 ]]; then
      skip_vitest=()
    fi
    resume_playwright_args=()
    resume_playwright_replaces_targets=false
    if [[ -n "${GOODFETCH_GATE_RUNTIME_PLAYWRIGHT_ARGS_FILE:-}" && -s "$GOODFETCH_GATE_RUNTIME_PLAYWRIGHT_ARGS_FILE" ]]; then
      prev_takes_val=false
      while IFS= read -r resume_line || [[ -n "$resume_line" ]]; do
        [[ -n "$resume_line" ]] || continue
        resume_playwright_args+=("$resume_line")
        if $prev_takes_val; then
          prev_takes_val=false
          continue
        fi
        case "$resume_line" in
          --test-list)
            resume_playwright_replaces_targets=true
            prev_takes_val=true
            ;;
          --test-list=*)
            resume_playwright_replaces_targets=true
            ;;
          --grep | -g | --grep-invert | --project | --config)
            prev_takes_val=true
            ;;
          -*)
            ;;
          *)
            resume_playwright_replaces_targets=true
            ;;
        esac
      done < "$GOODFETCH_GATE_RUNTIME_PLAYWRIGHT_ARGS_FILE"
    fi
    resume_pytest_args=()
    if [[ -n "${GOODFETCH_GATE_RUNTIME_PYTEST_ARGS_FILE:-}" && -s "$GOODFETCH_GATE_RUNTIME_PYTEST_ARGS_FILE" ]]; then
      while IFS= read -r resume_line || [[ -n "$resume_line" ]]; do
        [[ -n "$resume_line" ]] || continue
        resume_pytest_args+=("$resume_line")
      done < "$GOODFETCH_GATE_RUNTIME_PYTEST_ARGS_FILE"
    fi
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
          quick_targets=()
          while IFS= read -r line; do [[ -z "$line" ]] || quick_targets+=("$line"); done <<< "$targets"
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
          if [[ ${#resume_vitest_args[@]} -gt 0 ]]; then
            if $resume_vitest_has_pos; then
              pnpm exec vitest run --project unit --slowTestThreshold=1000 "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} "${resume_vitest_args[@]}" ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
            else
              pnpm exec vitest run --project unit --slowTestThreshold=1000 "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest[@]+"${vitest[@]}"} "${resume_vitest_args[@]}" ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
            fi
          else
            pnpm exec vitest run --project unit --slowTestThreshold=1000 "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest[@]+"${vitest[@]}"} ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
          fi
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
          if [[ ${#resume_pytest_args[@]} -gt 0 ]]; then
            uv run pytest "${pytest_workers[@]}" --timeout=15 "${pytest_order[@]}" --ignore-glob='*/tests/integration/*' --ignore-glob='*/tests/journeys/*' "${resume_pytest_args[@]}" ${skip_pytest[@]+"${skip_pytest[@]}"} || rc=$?
          else
            uv run pytest "${pytest_workers[@]}" --timeout=15 "${pytest_order[@]}" --ignore-glob='*/tests/integration/*' --ignore-glob='*/tests/journeys/*' ${pytest[@]+"${pytest[@]}"} ${skip_pytest[@]+"${skip_pytest[@]}"} || rc=$?
          fi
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
          {{ quote(just_executable()) }} _clear-exercise-records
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
        active_selected_runners=0
        if [[ "${GOODFETCH_JOURNEYS_PARALLEL:-0}" == 1 && -n "${GOODFETCH_TEST_SELECTION:-}" ]]; then
          $rust && ((active_selected_runners += 1)) || true
          $vitest_runs && ((active_selected_runners += 1)) || true
          $playwright_runs && ((active_selected_runners += 1)) || true
          $python && ((active_selected_runners += 1)) || true
        fi
        if (( active_selected_runners > 1 )); then
          # Parallel smoke-journeys execution (`GE5`, #4383): spawn each
          # remaining selected runner concurrently with isolated log/status
          # files, wait for all to complete, then capture JUnit artifacts and
          # emit one unified evidence manifest in deterministic runner order.
          par_dir=$(mktemp -d "${TMPDIR:-/tmp}/goodfetch-smoke-par.XXXXXX")
          cleanup_par_dir() { rm -rf "$par_dir"; }
          trap cleanup_par_dir EXIT
          pid_nextest="" pid_vitest="" pid_playwright="" pid_pytest=""
          if $rust; then
            [[ -z "$evidence_dir" ]] || rm -f "target/nextest/${nextest_profile}/junit.xml"
            (
              rc=0
              NEXTEST_NO_TESTS="$nextest_no_tests" INSTA_UPDATE=no cargo nextest run "${packages[@]}" --profile "$nextest_profile" \
                --cargo-profile {{ test_profile }} "${select_nextest[@]}" ${skip_nextest[@]+"${skip_nextest[@]}"} || rc=$?
              printf '%s\n' "$rc" > "$par_dir/nextest.rc"
              if [[ $rc -ne 0 && $rc -ne 100 ]]; then
                printf 'nextest-crash:%s\n' "$rc" > "$par_dir/nextest.non_test"
              fi
            ) >"$par_dir/nextest.log" 2>&1 &
            pid_nextest=$!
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
            (
              rc=0
              if [[ ${#resume_vitest_args[@]} -gt 0 ]]; then
                if $resume_vitest_has_pos; then
                  pnpm exec vitest run "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest_tier[@]+"${vitest_tier[@]}"} "${resume_vitest_args[@]}" ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
                else
                  pnpm exec vitest run "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest_tier[@]+"${vitest_tier[@]}"} ${vitest[@]+"${vitest[@]}"} "${resume_vitest_args[@]}" ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
                fi
              else
                pnpm exec vitest run "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest_tier[@]+"${vitest_tier[@]}"} ${vitest[@]+"${vitest[@]}"} ${select_vitest[@]+"${select_vitest[@]}"} ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
              fi
              printf '%s\n' "$rc" > "$par_dir/vitest.rc"
            ) >"$par_dir/vitest.log" 2>&1 &
            pid_vitest=$!
          fi
          if $playwright_runs; then
            [[ -z "$evidence_dir" ]] || rm -f target/junit/playwright.xml
            playwright_empty_flag=(--pass-with-no-tests)
            if [[ -n "$evidence_dir" ]] && { $shuffled_all || [[ ${#select_playwright[@]} -gt 0 ]] || [[ ${#vitest_folders[@]} -eq 0 && ${#playwright_files[@]} -eq 0 ]]; }; then
              playwright_empty_flag=()
            fi
            (
              rc=0
              if [[ ${#resume_playwright_args[@]} -gt 0 ]]; then
                if $resume_playwright_replaces_targets; then
                  pnpm exec playwright test ${playwright_empty_flag[@]+"${playwright_empty_flag[@]}"} "${playwright_order[@]}" "${resume_playwright_args[@]}" ${skip_playwright[@]+"${skip_playwright[@]}"} || rc=$?
                else
                  pnpm exec playwright test ${playwright_empty_flag[@]+"${playwright_empty_flag[@]}"} "${playwright_order[@]}" ${vitest_folders[@]+"${vitest_folders[@]}"} ${playwright_files[@]+"${playwright_files[@]}"} "${resume_playwright_args[@]}" ${skip_playwright[@]+"${skip_playwright[@]}"} || rc=$?
                fi
              else
                pnpm exec playwright test ${playwright_empty_flag[@]+"${playwright_empty_flag[@]}"} "${playwright_order[@]}" ${vitest_folders[@]+"${vitest_folders[@]}"} ${playwright_files[@]+"${playwright_files[@]}"} ${select_playwright[@]+"${select_playwright[@]}"} ${skip_playwright[@]+"${skip_playwright[@]}"} || rc=$?
              fi
              printf '%s\n' "$rc" > "$par_dir/playwright.rc"
            ) >"$par_dir/playwright.log" 2>&1 &
            pid_playwright=$!
          fi
          if $python; then
            [[ -z "$evidence_dir" ]] || rm -f target/junit/pytest.xml
            (
              rc=0
              if [[ ${#resume_pytest_args[@]} -gt 0 ]]; then
                uv run pytest "${pytest_workers[@]}" "${pytest_order[@]}" "${resume_pytest_args[@]}" ${skip_pytest[@]+"${skip_pytest[@]}"} || rc=$?
              else
                uv run pytest "${pytest_workers[@]}" "${pytest_order[@]}" ${pytest[@]+"${pytest[@]}"} ${select_pytest[@]+"${select_pytest[@]}"} ${skip_pytest[@]+"${skip_pytest[@]}"} || rc=$?
              fi
              if [[ $rc -eq 5 ]]; then
                if [[ -n "$evidence_dir" ]] && { $shuffled_all || [[ ${#select_pytest[@]} -gt 0 ]] || [[ ${#pytest[@]} -eq 0 ]]; }; then
                  printf 'pytest-no-tests:5\n' > "$par_dir/pytest.non_test"
                else
                  rc=0
                fi
              fi
              printf '%s\n' "$rc" > "$par_dir/pytest.rc"
            ) >"$par_dir/pytest.log" 2>&1 &
            pid_pytest=$!
          fi
          [[ -z "$pid_nextest" ]] || wait "$pid_nextest" || true
          [[ -z "$pid_vitest" ]] || wait "$pid_vitest" || true
          [[ -z "$pid_playwright" ]] || wait "$pid_playwright" || true
          [[ -z "$pid_pytest" ]] || wait "$pid_pytest" || true
          collect_parallel_runner() {
            local rname=$1 rlabel=$2 junit_src=$3 rc=1 line=""
            if [[ -s "$par_dir/${rname}.log" ]]; then
              cat "$par_dir/${rname}.log"
            fi
            if [[ -s "$par_dir/${rname}.rc" ]]; then
              rc=$(tr -d '[:space:]' < "$par_dir/${rname}.rc")
            fi
            if [[ -s "$par_dir/${rname}.non_test" ]]; then
              mkdir -p target
              while IFS= read -r line; do
                [[ -z "$line" ]] && continue
                echo "$line" >> target/non-junit-failure.txt
                evidence_non_test+=("$line")
              done < "$par_dir/${rname}.non_test"
            fi
            evidence_capture_runner "$rname" "$rc" "$junit_src"
            if [[ $rc -ne 0 ]]; then
              failed_runners+=("$rlabel")
              [[ $first_failure -ne 0 ]] || first_failure=$rc
            fi
          }
          if $rust; then
            collect_parallel_runner nextest nextest "target/nextest/${nextest_profile}/junit.xml"
          fi
          if $vitest_runs; then
            collect_parallel_runner vitest Vitest target/junit/vitest.xml
          fi
          if $playwright_runs; then
            collect_parallel_runner playwright Playwright target/junit/playwright.xml
          fi
          if $python; then
            collect_parallel_runner pytest pytest target/junit/pytest.xml
          fi
          cleanup_par_dir
          trap - EXIT
          rust=false
          vitest_runs=false
          playwright_runs=false
          python=false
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
          bin_meta="${GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA:-}"
          cargo_meta="${GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA:-}"
          lpt_cfg="${GOODFETCH_GATE_RUNTIME_NEXTEST_LPT_CONFIG:-}"
          meta_profile="${GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE:-}"
          meta_cargo_profile="${GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE:-}"
          meta_profile_ok=false
          if [[ "$meta_profile" == ci || "$meta_profile" == default || "$meta_profile" == t3 || "$meta_profile" == "$nextest_profile" ]]; then
            if [[ -z "$meta_cargo_profile" || "$meta_cargo_profile" == "{{ test_profile }}" ]]; then
              meta_profile_ok=true
            fi
          fi
          if $meta_profile_ok && [[ -n "$bin_meta" && -f "$bin_meta" && -n "$cargo_meta" && -f "$cargo_meta" ]]; then
            nextest_prebuilt_args=(--binaries-metadata "$bin_meta" --cargo-metadata "$cargo_meta" --profile "$nextest_profile")
            if [[ -n "$lpt_cfg" && -s "$lpt_cfg" ]]; then
              nextest_prebuilt_args+=(--tool-config-file "goodfetch:$lpt_cfg")
            fi
            pkg_filter=""
            if [[ "${packages[0]}" == -p ]]; then
              pkg_names=()
              for ((i = 1; i < ${#packages[@]}; i += 2)); do
                pkg_names+=("${packages[i]}")
                pkg_filter="${pkg_filter:+$pkg_filter | }package(=${packages[i]})"
              done
            fi
            combined_prebuilt_filter=""
            if [[ -n "$pkg_filter" && -n "$resume_nextest_filter" ]]; then
              combined_prebuilt_filter="($pkg_filter) & ($resume_nextest_filter)"
            elif [[ -n "$pkg_filter" ]]; then
              combined_prebuilt_filter="$pkg_filter"
            elif [[ -n "$resume_nextest_filter" ]]; then
              combined_prebuilt_filter="$resume_nextest_filter"
            fi
            if [[ -n "$combined_prebuilt_filter" ]]; then
              nextest_prebuilt_args+=(-E "$combined_prebuilt_filter")
            fi
            nextest_bin="${GOODFETCH_REAL_CARGO_NEXTEST:-cargo-nextest}"
            prebuilt_ref_dir=""
            if [[ "$unreferenced" != ignore && -z "${INSTA_SNAPSHOT_REFERENCES_FILE:-}" ]]; then
              prebuilt_ref_dir=$(mktemp -d "${TMPDIR:-/tmp}/goodfetch-insta-refs.XXXXXX")
              NEXTEST_NO_TESTS="$nextest_no_tests" INSTA_UPDATE=no \
                INSTA_SNAPSHOT_REFERENCES_FILE="$prebuilt_ref_dir/refs.txt" \
                "$nextest_bin" nextest run "${nextest_prebuilt_args[@]}" ${skip_nextest[@]+"${skip_nextest[@]}"} || nextest=$?
            else
              NEXTEST_NO_TESTS="$nextest_no_tests" INSTA_UPDATE=no \
                "$nextest_bin" nextest run "${nextest_prebuilt_args[@]}" ${skip_nextest[@]+"${skip_nextest[@]}"} || nextest=$?
            fi
            nextest_raw="$nextest"
            insta_status="$nextest"
            evidence_capture_runner nextest "$nextest" "target/nextest/${nextest_profile}/junit.xml"
            if [[ -n "$prebuilt_ref_dir" ]]; then
              if [[ $nextest -eq 0 ]]; then
                unref_status=0
                if [[ "${packages[0]}" == -p ]]; then
                  {{ quote(just_executable()) }} {{ _just_xtask }} _test-unreferenced-snapshots "${GOODFETCH_TEST_QUARANTINE_FILE:-}" "$prebuilt_ref_dir" "${pkg_names[@]}" || unref_status=$?
                else
                  all_pkgs=$(jq -r '.workspace_members as $m | .packages[] | select(.id as $id | $m | index($id)) | .name' "$cargo_meta")
                  ws_pkgs=()
                  while IFS= read -r line; do [[ -z "$line" ]] || ws_pkgs+=("$line"); done <<< "$all_pkgs"
                  {{ quote(just_executable()) }} {{ _just_xtask }} _test-unreferenced-snapshots "${GOODFETCH_TEST_QUARANTINE_FILE:-}" "$prebuilt_ref_dir" "${ws_pkgs[@]}" || unref_status=$?
                fi
                if [[ $unref_status -ne 0 ]]; then
                  insta_status=$unref_status
                fi
              fi
              rm -rf "$prebuilt_ref_dir"
            fi
          else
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
                {{ quote(just_executable()) }} {{ _just_xtask }} _test-unreferenced-snapshots "${GOODFETCH_TEST_QUARANTINE_FILE:-}" "$unified_ref_dir" "${unified_names[@]}" || unref_status=$?
                if [[ $unref_status -ne 0 ]]; then
                  insta_status=$unref_status
                  [[ -n "$nextest_raw" ]] || nextest_raw=0
                fi
              fi
              rm -rf "$unified_ref_dir"
            fi
          fi
          if [[ "${GOODFETCH_TEST_SKIP_DOCTESTS:-0}" != 1 ]]; then
            doc_args=()
            if [[ "${packages[0]}" == -p ]]; then
              for ((i = 1; i < ${#packages[@]}; i += 2)); do doc_args+=("${packages[i]}"); done
            fi
            doc_status=0
            {{ quote(just_executable()) }} {{ _just_xtask }} _test-doctests ${doc_args[@]+"${doc_args[@]}"} || doc_status=$?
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
          vitest_t2_env=()
          if [[ "{{ suite }}" == t2 && ${#select_vitest[@]} -eq 0 ]]; then
            vitest_t2_env+=(GOODFETCH_T2_EXCLUDE_JOURNEYS_AND_DOCS=1)
            if [[ "${GOODFETCH_T2_SKIP_MCP_CONFORMANCE:-0}" == 1 ]]; then
              vitest_t2_env+=(GOODFETCH_T2_SKIP_MCP_CONFORMANCE=1)
            fi
            if [[ -n "${GOODFETCH_VITEST_T2_TAGS_FILTER:-}" ]]; then
              vitest_tier=("--tags-filter=${GOODFETCH_VITEST_T2_TAGS_FILTER}")
            fi
          fi
          rc=0
          if [[ ${#resume_vitest_args[@]} -gt 0 ]]; then
            if $resume_vitest_has_pos; then
              env ${vitest_t2_env[@]+"${vitest_t2_env[@]}"} pnpm exec vitest run "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest_tier[@]+"${vitest_tier[@]}"} "${resume_vitest_args[@]}" ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
            else
              env ${vitest_t2_env[@]+"${vitest_t2_env[@]}"} pnpm exec vitest run "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest_tier[@]+"${vitest_tier[@]}"} ${vitest[@]+"${vitest[@]}"} "${resume_vitest_args[@]}" ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
            fi
          else
            env ${vitest_t2_env[@]+"${vitest_t2_env[@]}"} pnpm exec vitest run "${vitest_order[@]}" ${vitest_empty_guard[@]+"${vitest_empty_guard[@]}"} ${vitest_tier[@]+"${vitest_tier[@]}"} ${vitest[@]+"${vitest[@]}"} ${select_vitest[@]+"${select_vitest[@]}"} ${skip_vitest[@]+"${skip_vitest[@]}"} || rc=$?
          fi
          evidence_capture_runner vitest "$rc" target/junit/vitest.xml
          [[ $rc -eq 0 ]] || runner_failed Vitest "$rc"
        fi
        if [[ "{{ suite }}" == t2 && ${#select_playwright[@]} -eq 0 && "${GOODFETCH_T2_SKIP_PLAYWRIGHT:-0}" == 1 ]]; then
          playwright_runs=false
        fi
        if $playwright_runs; then
          [[ -z "$evidence_dir" ]] || rm -f target/junit/playwright.xml
          playwright_empty_flag=(--pass-with-no-tests)
          if [[ -n "$evidence_dir" ]] && { $shuffled_all || [[ ${#select_playwright[@]} -gt 0 ]] || [[ ${#vitest_folders[@]} -eq 0 && ${#playwright_files[@]} -eq 0 ]]; }; then
            playwright_empty_flag=()
          fi
          rc=0
          if [[ ${#resume_playwright_args[@]} -gt 0 ]]; then
            if $resume_playwright_replaces_targets; then
              pnpm exec playwright test ${playwright_empty_flag[@]+"${playwright_empty_flag[@]}"} "${playwright_order[@]}" "${resume_playwright_args[@]}" ${skip_playwright[@]+"${skip_playwright[@]}"} || rc=$?
            else
              pnpm exec playwright test ${playwright_empty_flag[@]+"${playwright_empty_flag[@]}"} "${playwright_order[@]}" ${vitest_folders[@]+"${vitest_folders[@]}"} ${playwright_files[@]+"${playwright_files[@]}"} "${resume_playwright_args[@]}" ${skip_playwright[@]+"${skip_playwright[@]}"} || rc=$?
            fi
          else
            pnpm exec playwright test ${playwright_empty_flag[@]+"${playwright_empty_flag[@]}"} "${playwright_order[@]}" ${vitest_folders[@]+"${vitest_folders[@]}"} ${playwright_files[@]+"${playwright_files[@]}"} ${select_playwright[@]+"${select_playwright[@]}"} ${skip_playwright[@]+"${skip_playwright[@]}"} || rc=$?
          fi
          evidence_capture_runner playwright "$rc" target/junit/playwright.xml
          [[ $rc -eq 0 ]] || runner_failed Playwright "$rc"
        fi
        if $python; then
          [[ -z "$evidence_dir" ]] || rm -f target/junit/pytest.xml
          pytest_t2_ignores=()
          if [[ "{{ suite }}" == t2 && ${#select_pytest[@]} -eq 0 ]]; then
            pytest_t2_ignores+=(
              --ignore-glob='*/tests/journeys/*'
              --ignore-glob='**/test_*_docs_samples.py'
            )
            if [[ "${GOODFETCH_T2_SKIP_PYTEST_ATTACHED:-0}" == 1 ]]; then
              pytest_t2_ignores+=(--ignore-glob='**/test_*_attached.py')
            fi
            if [[ "${GOODFETCH_T2_SKIP_MCP_CONFORMANCE:-0}" == 1 ]]; then
              pytest_t2_ignores+=(--ignore-glob='conformance/mcp/*')
            fi
          fi
          rc=0
          if [[ ${#resume_pytest_args[@]} -gt 0 ]]; then
            uv run pytest "${pytest_workers[@]}" "${pytest_order[@]}" ${pytest_t2_ignores[@]+"${pytest_t2_ignores[@]}"} "${resume_pytest_args[@]}" ${skip_pytest[@]+"${skip_pytest[@]}"} || rc=$?
          else
            uv run pytest "${pytest_workers[@]}" "${pytest_order[@]}" ${pytest_t2_ignores[@]+"${pytest_t2_ignores[@]}"} ${pytest[@]+"${pytest[@]}"} ${select_pytest[@]+"${select_pytest[@]}"} ${skip_pytest[@]+"${skip_pytest[@]}"} || rc=$?
          fi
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
        if [[ "{{ suite }}" != t2 ]] \
          && [[ "${GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK:-0}" != 1 ]] \
          && [[ -z "${GOODFETCH_DOCS_SAMPLES_DEFER_CHECK:-}" ]] \
          && [[ -z "${GOODFETCH_TEST_SELECTION:-}" ]] \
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
            if $non_rust_only; then
              if $typescript && $vitest_given; then
                docs_check_args+=(--expected-runner vitest)
              fi
              if $python; then
                docs_check_args+=(--expected-runner pytest)
              fi
            elif $rust_only; then
              if [[ "${GOODFETCH_TEST_SKIP_DOCTESTS:-0}" != 1 ]]; then
                docs_check_args+=(--expected-runner rustdoc)
              fi
              docs_check_args+=(--expected-runner trycmd --expected-runner rmcp)
            fi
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
    {{ quote(just_executable()) }} _test-tools
    {{ quote(just_executable()) }} _repeat "$@"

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
    # `--until-red`, first (the stress run's): the run stops on failure
    # (ADR 0064's amendments of 2026-10-28 and 2026-12-02, #4368). nextest
    # runs all `count` iterations natively via `--stress-count=<count>
    # --fail-fast` inside each batch (instead of a serial bash loop of
    # single-iteration invocations); after a red batch or runner, no later
    # batch or runner runs. It lists each command that goes red,
    # `<runner>\t<status>`, which `xtask gate record` judges the run by:
    # nextest exits 100 for a failed test run, which a cancelled run also is,
    # so only a failing test in its files accounts for it.
    until_red=false
    if [[ "${1:-}" == --until-red ]]; then until_red=true; fi
    export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    GOODFETCH_ORDER_SEED=$(ci/order-seed.sh)
    export GOODFETCH_ORDER_SEED
    # The arguments that order each runner's tests by that seed, one source
    # for every recipe (ci/order-arguments.sh, which xtask's stress tests run).
    vitest_order=()
    while IFS= read -r line; do [[ -z "$line" ]] || vitest_order+=("$line"); done < <(ci/order-arguments.sh vitest)
    playwright_order=()
    while IFS= read -r line; do [[ -z "$line" ]] || playwright_order+=("$line"); done < <(ci/order-arguments.sh playwright)
    pytest_order=()
    while IFS= read -r line; do [[ -z "$line" ]] || pytest_order+=("$line"); done < <(ci/order-arguments.sh pytest)
    vitest_seed="${vitest_order[2]#--sequence.seed=}"
    echo "Test order seed: $GOODFETCH_ORDER_SEED (Vitest seed: $vitest_seed; set GOODFETCH_ORDER_SEED to repeat an order)"
    # Derive pytest-xdist workers with the same precedence as `_suite`
    # (`GOODFETCH_PYTEST_WORKERS`, then `GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS`,
    # then `NEXTEST_TEST_THREADS` / `CI ? 8 : 4` capped at 8), using
    # `--dist=loadgroup` with the shared `--randomly-seed` from `pytest_order`.
    # Never clamp `-n` to the raw selected ID count before `count`x expansion.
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
      for (( batch = 1; batch <= batches; batch++ )); do
        if $until_red && (( status != 0 )); then
          echo "Repeat run: batch $batch of $batches for $runner does not run after a red batch"
          continue
        fi
        selected=()
        arguments=$(jq -r --arg runner "$runner" --argjson batch "$batch" '.[$runner][$batch - 1][]' <<< "$batched")
        while IFS= read -r argument; do [[ -z "$argument" ]] || selected+=("$argument"); done <<< "$arguments"
        ended=0
        case "$runner" in
          nextest)
            bin_meta="${GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA:-}"
            cargo_meta="${GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA:-}"
            lpt_cfg="${GOODFETCH_GATE_RUNTIME_NEXTEST_LPT_CONFIG:-}"
            meta_profile="${GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE:-}"
            meta_cargo_profile="${GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE:-}"
            if [[ "$meta_profile" == ci || "$meta_profile" == default || "$meta_profile" == t3 ]] \
              && [[ -z "$meta_cargo_profile" || "$meta_cargo_profile" == "{{ test_profile }}" ]] \
              && [[ -n "$bin_meta" && -f "$bin_meta" && -n "$cargo_meta" && -f "$cargo_meta" ]]; then
              repeat_meta_args=(--binaries-metadata "$bin_meta" --cargo-metadata "$cargo_meta" --profile ci)
              if [[ -n "$lpt_cfg" && -s "$lpt_cfg" ]]; then
                repeat_meta_args+=(--tool-config-file "goodfetch:$lpt_cfg")
              fi
              "${GOODFETCH_REAL_CARGO_NEXTEST:-cargo-nextest}" nextest run "${repeat_meta_args[@]}" "${selected[@]}" || ended=$?
            else
              cargo nextest run --workspace --profile ci --cargo-profile {{ test_profile }} "${selected[@]}" || ended=$?
            fi
            report=target/nextest/ci/junit.xml name=nextest-ci ;;
          vitest)
            pnpm exec vitest run "${vitest_order[@]}" "${selected[@]}" || ended=$?
            report=target/junit/vitest.xml name=vitest ;;
          playwright)
            pnpm exec playwright test "${playwright_order[@]}" "${selected[@]}" || ended=$?
            report=target/junit/playwright.xml name=playwright ;;
          pytest)
            uv run pytest "${pytest_workers[@]}" "${pytest_order[@]}" "${selected[@]}" || ended=$?
            report=target/junit/pytest.xml name=pytest ;;
        esac
        if (( ended != 0 )); then
          status=$ended
          if $until_red; then
            mkdir -p target
            printf '%s\t%s\n' "$runner" "$ended" >> target/stress-red-commands.tsv
          fi
        fi
        if (( batches > 1 )) && [[ -f "$report" ]]; then
          mkdir -p target/junit
          mv "$report" "target/junit/$name.$batch.xml"
        fi
      done
    done
    exit "$status"

# The stress run before merge (ADR 0064): each lightweight test the change since
# `base` (the merge base with `origin/main` by default) adds or changes runs 20
# times in `T2` (heavy tests deferred to `T3`), and each test it takes off the
# quarantine list runs 50 times (lightweight) or 20 times (heavy), through
# `just repeat`, in the order the tree under test seeds. `xtask stress select`
# chooses them; the base's listings are those the cache-warming job saved,
# else listed from a checkout of the base. Each count's JUnit files go to
# target/junit/repeat-<count>/, which the results store's ingest reads as run
# that many times. Nothing skips it and no count is lowered; it counts
# against the Pre-merge budget. A red run stops early (`just repeat
# --until-red`): one failure has failed it already.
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
# Tiered PR-scoped lightweight stress testing (ADR 0064, amended 2026-11-30 and
# 2026-12-02; spec #4186/#4205, #4367/#4368): defaults to `--tier t2`
# (lightweight hermetic tests of the current PR diff against `git merge-base
# origin/main HEAD`, 20x `--until-red`), deferring heavy browser/container/E2E/
# Valgrind/harness tests to asynchronous `T3` (`GOODFETCH_STRESS_TIER=t3`).
# Cumulative `stress.base` walkback is retired.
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
    {{ quote(just_executable()) }} {{ _just_xtask }} _test-tools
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
      {{ quote(just_executable()) }} {{ _just_xtask }} _repeat "$count" --until-red --tests-file "$tests" || status=$?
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
      [[ "{{ suite }}" == quick ]] || {{ quote(just_executable()) }} _clear-exercise-records
      exit 0
    fi
    if [[ "{{ suite }}" == t2 && -n "$vitest_t2_filter" ]]; then
      GOODFETCH_VITEST_T2_TAGS_FILTER="$vitest_t2_filter" {{ quote(just_executable()) }} {{ _just_xtask }} test {{ suite }} "${packages[@]}"
    else
      {{ quote(just_executable()) }} {{ _just_xtask }} test {{ suite }} "${packages[@]}"
    fi

# xtask's codegen tests (xtask/tests/it_heavy_fixtures/codegen.rs) when the change reaches
# what only they check (`xtask affected`'s `codegen-tests=true`, from
# `CODEGEN_TEST_INPUTS` in xtask/src/affected/selection.rs): the emitter and
# what it renders the tests' fixture from. They are `tests/` tests, which the Quick
# suite never runs, so `just quick` and the quick gate run them on their own
# and a change like that cannot merge with them red (issue 2892); the
# Pre-merge suite runs them with every test. They build with the
# workspace's features (`--workspace --test it_heavy_fixtures`), as the Pre-merge suite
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
    bin_meta="${GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA:-}"
    cargo_meta="${GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA:-}"
    meta_cargo_profile="${GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE:-}"
    if [[ -n "$bin_meta" && -f "$bin_meta" && -n "$cargo_meta" && -f "$cargo_meta" ]] \
      && [[ -z "$meta_cargo_profile" || "$meta_cargo_profile" == "{{ test_profile }}" ]]; then
      INSTA_UPDATE=no "${GOODFETCH_REAL_CARGO_NEXTEST:-cargo-nextest}" nextest run --binaries-metadata "$bin_meta" --cargo-metadata "$cargo_meta" \
        -E 'binary_id(xtask::it_heavy_fixtures) & test(/^codegen::/)' ${skip_nextest[@]+"${skip_nextest[@]}"}
    else
      INSTA_UPDATE=no cargo nextest run --workspace --test it_heavy_fixtures --cargo-profile {{ test_profile }} \
        -E 'binary_id(xtask::it_heavy_fixtures) & test(/^codegen::/)' ${skip_nextest[@]+"${skip_nextest[@]}"}
    fi

# Each suite lists the parts it could not run on this host, with the reason,
# even when a part fails: the list is printed when the suite stops.

# The Kennel's checks (ADR 0141): its module check and its workspace's
# tests, the Client's against goodfetch-scripted-engine and the Run controls'
# against a real Daemon of goodfetch-collie, which the root workspace builds
# with the tests' profile. On macOS every crate; elsewhere the non-graphical
# crate (kennel/scripts/check.sh). Its Clippy is `just lint`'s
# (ci/clippy-excluded.sh), so no gate lints it twice.
# Runs the Kennel's module check and tests.
kennel-check:
    kennel/scripts/check.sh {{ test_profile }}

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
cross-compile *args:
    ci/cross-compile.sh {{ args }}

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

# Keeps each archive of test-support/lazyfs/sources.toml in
# target/lazyfs/sources/, downloading only a file that lacks its pinned
# SHA-256; a download whose SHA-256 differs fails (ADR 0060).
# Downloads LazyFS's pinned source archives, before the outbound-traffic deny.
lazyfs-fetch:
    {{ _xtask }} lazyfs fetch

# Linux, with cmake, a C++17 compiler and libfuse3's headers
# (ci/host/lazyfs.sh installs them on a runner); it builds nothing again
# while target/lazyfs/bin/ holds a build of the same pins.
# Builds LazyFS from its pinned source archives into target/lazyfs/bin/.
lazyfs-build:
    {{ quote(just_executable()) }} {{ _just_xtask }} lazyfs-fetch
    {{ _xtask }} lazyfs build

# The Release suite runs them on Linux x64 (ADR 0060), and nextest's
# profiles leave them out of every other run; they need /dev/fuse and
# fusermount3, and fail, never skip, where a mount cannot be made.
# Runs the LazyFS power cuts (`lazyfs::` tests) on the LazyFS build.
lazyfs-test:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ quote(just_executable()) }} {{ _just_xtask }} lazyfs-fetch
    GOODFETCH_LAZYFS=$({{ _xtask }} lazyfs build)
    if [[ "${GOODFETCH_TEST_TOOLS_PREPARED:-0}" == 1 && -f "${GOODFETCH_TEST_TOOLS:-}" ]]; then
      export GOODFETCH_TEST_TOOLS
    elif [[ "${GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY:-0}" == 1 && -f "$PWD/target/test-tools.json" ]]; then
      export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    else
      {{ quote(just_executable()) }} {{ _just_xtask }} _test-tools --tool proving_ground
      export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    fi
    export GOODFETCH_LAZYFS GOODFETCH_TEST_SUITE=release
    cargo nextest run -p goodfetch-test-lazyfs -p goodfetch-engine -p goodfetch-collie -p goodfetch-foxhound --profile ci \
      --cargo-profile {{ test_profile }} --ignore-default-filter \
      -E 'kind(test) & test(/^lazyfs::/)'

# Builds the workspace with the toolchain of its `rust-version`, the MSRV of
# ADR 0030 (latest stable minus two).
msrv:
    ci/msrv.sh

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

# Runs Rust doctests over the crates that carry them (`doctest_crates`),
# intersected with any requested packages, with the local Proving ground and
# docs-samples count reporting. Hoisted once after all Rust chunks in chunked
# T2/pre-merge runs (Spec #4301 / #4307; scoped in Spec #4378 / #4383 GE5).
# `xtask test-tiers` parses `doctest_crates=(...)` and fails closed if any
# unlisted workspace library crate adds a doctest.
[positional-arguments]
_test-doctests *packages:
    #!/usr/bin/env bash
    set -euo pipefail
    doctest_crates=(goodfetch-collie goodfetch-collie-client goodfetch-foxhound goodfetch-test-support)
    doc_packages=()
    if [[ $# -eq 0 ]]; then
      for pkg in "${doctest_crates[@]}"; do
        doc_packages+=(-p "$pkg")
      done
    else
      for crate in "${doctest_crates[@]}"; do
        for pkg in "$@"; do
          if [[ "$pkg" == "$crate" ]]; then
            doc_packages+=(-p "$crate")
            break
          fi
        done
      done
    fi
    if [[ ${#doc_packages[@]} -eq 0 ]]; then
      echo "Doctests: no selected package carries Rust doctests"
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
    host_triple_upper=$(printf '%s' "$host_triple" | tr 'a-z-' 'A-Z_')
    runner_var="CARGO_TARGET_${host_triple_upper}_RUNNER"
    doc_cmd_env+=("${runner_var}=${PWD}/ci/doctest-run.sh")
    resume_rustdoc_args=()
    if [[ -n "${GOODFETCH_GATE_RUNTIME_RUSTDOC_ARGS_FILE:-}" && -s "$GOODFETCH_GATE_RUNTIME_RUSTDOC_ARGS_FILE" ]]; then
      while IFS= read -r resume_line || [[ -n "$resume_line" ]]; do
        [[ -n "$resume_line" ]] || continue
        resume_rustdoc_args+=("$resume_line")
      done < "$GOODFETCH_GATE_RUNTIME_RUSTDOC_ARGS_FILE"
    fi
    doc_status=0
    set +e
    if [[ ${#resume_rustdoc_args[@]} -gt 0 ]]; then
      env "${doc_cmd_env[@]}" cargo test "${doc_packages[@]}" --doc --profile {{ test_profile }} -- "${resume_rustdoc_args[@]}" 2>&1 | tee "$doc_test_log"
    else
      env "${doc_cmd_env[@]}" cargo test "${doc_packages[@]}" --doc --profile {{ test_profile }} 2>&1 | tee "$doc_test_log"
    fi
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

# Compiles workspace test binaries once and emits nextest binaries/cargo
# metadata plus an ephemeral LPT priority `--tool-config-file` (`GE2`, #4380).
[positional-arguments]
_test-nextest-prepare nextest_profile out_dir:
    #!/usr/bin/env bash
    set -euo pipefail
    nextest_profile=$1
    out_dir=$2
    mkdir -p "$out_dir"
    cargo metadata --format-version 1 > "$out_dir/cargo-metadata.json"
    cargo nextest list --list-type binaries-only --message-format json --workspace \
      --profile "$nextest_profile" --cargo-profile {{ test_profile }} > "$out_dir/binaries-metadata.json"
    printf '%s\n' "$nextest_profile" > "$out_dir/profile.txt"
    printf '%s\n' '{{ test_profile }}' > "$out_dir/cargo-profile.txt"
    if head_oid=$(git rev-parse --verify --quiet HEAD 2>/dev/null); then
      printf '%s\n' "$head_oid" > "$out_dir/head.txt"
    else
      rm -f "$out_dir/head.txt"
    fi
    if ! {{ _xtask }} gate nextest-lpt \
      --binaries-metadata "$out_dir/binaries-metadata.json" \
      --out "$out_dir/lpt-priority.toml"; then
      rm -f "$out_dir/lpt-priority.toml"
    fi

# Judges unreferenced insta snapshots once across all Rust chunks of a
# chunked `pre-merge` run (Spec #4301 / #4307; GE2 #4380).
[positional-arguments]
_test-unreferenced-snapshots quarantine_file references_dir *packages:
    #!/usr/bin/env bash
    set -euo pipefail
    quarantine_file=$1
    references_dir=$2
    shift 2
    cargo_meta="${GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA:-}"
    if [[ -n "$cargo_meta" && -f "$cargo_meta" ]]; then
      q_args=()
      [[ -z "$quarantine_file" ]] || q_args=(--quarantine-file "$quarantine_file")
      exec {{ _xtask }} gate unreferenced-snapshots \
        --cargo-metadata "$cargo_meta" \
        --references-dir "$references_dir" \
        ${q_args[@]+"${q_args[@]}"} \
        "$@"
    fi
    ref_files=()
    for f in "$references_dir"/*.txt; do
      [[ -f "$f" ]] && ref_files+=("$f")
    done
    pwd_prefix="${PWD%/}/"
    referenced=""
    if [[ ${#ref_files[@]} -gt 0 ]]; then
      referenced=$(
        while IFS= read -r ref_line; do
          [[ -n "$ref_line" ]] || continue
          printf '%s\n' "${ref_line#"$pwd_prefix"}"
        done < <(cat "${ref_files[@]}") | sort -u
      )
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
        rel_snap="${snap#"$pwd_prefix"}"
        if ! grep -qxF -- "$rel_snap" <<< "$referenced"; then
          missing+=("$rel_snap")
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
    exec {{ _xtask }} docs-samples extract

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
      {{ _xtask }} docs-samples check "${docs_check_args[@]}"
    fi

# One suite's tests over the whole workspace with `all`, else over what changed.
_suite suite all="":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{ all }}" in
      all) {{ quote(just_executable()) }} {{ _just_xtask }} test {{ suite }} ;;
      "") {{ quote(just_executable()) }} {{ _just_xtask }} test-affected {{ suite }} ;;
      *) echo "error: the only argument is \`all\`, not {{ all }}" >&2; exit 2 ;;
    esac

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
        selection=$({{ _xtask }} affected --local)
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
    {{ quote(just_executable()) }} kennel-check

# Runner configs define the `visual` projects only inside the pinned image
# (ci/visual/run.sh), so no host test command runs them.
_visual-elsewhere:
    @mkdir -p target
    @echo "visual projects: skipped, they run only in the pinned Playwright image (CI's visual job, ADR 0073)" >>target/skipped.txt

# Path-gated T2 Rust real-Chromium browser canary (`C4` / `P1-11`): runs 4
# targeted `[profile.browser]` integration tests when `crates/goodfetch-page/`,
# `crates/goodfetch-cdp/`, `crates/goodfetch-engine/src/plugin_kinds/hook.rs`,
# or `crates/goodfetch-collie/tests/it/hooks.rs` change.
t2-browser-canary:
    #!/usr/bin/env bash
    set -euo pipefail
    export GOODFETCH_TEST_SUITE=pre-merge
    if [[ "${GOODFETCH_TEST_TOOLS_PREPARED:-0}" == 1 && -f "${GOODFETCH_TEST_TOOLS:-}" ]]; then
      export GOODFETCH_TEST_TOOLS
    elif [[ "${GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY:-0}" == 1 && -f "$PWD/target/test-tools.json" ]]; then
      export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    else
      {{ quote(just_executable()) }} {{ _just_xtask }} _test-tools
      export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    fi
    export GOODFETCH_TEST_RESULT_DOCUMENTS="$PWD/target/result-documents"
    export GOODFETCH_TEST_CASE_LOGS="$PWD/target/case-logs"
    exclusions=$({{ _xtask }} quarantine exclude)
    skips=$(ci/nextest-skips.sh "$exclusions")
    skip_nextest=()
    while IFS= read -r argument; do [[ -z "$argument" ]] || skip_nextest+=("$argument"); done <<< "$skips"
    filter='(package(=goodfetch-page) & binary(=it) & (test(=page_navigation::a_goto_the_pages_own_navigation_supersedes_is_interrupted) | test(=cdp_session::cdp_session_frames_are_bound_to_lease_check) | test(=cdp_session::cdp_session_relays_raw_commands_refuses_escape_audits_marks_unguarded_and_blocks_secrets))) | (package(=goodfetch-collie) & binary(=it) & test(=hooks::settings_named_hooks_run_in_layer_order_and_set_cookie_around_navigation))'
    INSTA_UPDATE=no cargo nextest run --profile browser --cargo-profile {{ test_profile }} \
      -p goodfetch-page -p goodfetch-collie -E "$filter" ${skip_nextest[@]+"${skip_nextest[@]}"}

# Path-gated T2 Docker sinks suite (`C4` / `P1-11`): runs `[profile.container]`
# tests for `goodfetch-sink` and `goodfetch-foxhound` only when
# `crates/foxhound/sinks/` or `crates/foxhound/goodfetch-sink/` change.
t2-docker-sinks:
    #!/usr/bin/env bash
    set -euo pipefail
    export GOODFETCH_TEST_SUITE=pre-merge
    if [[ "${GOODFETCH_TEST_TOOLS_PREPARED:-0}" == 1 && -f "${GOODFETCH_TEST_TOOLS:-}" ]]; then
      export GOODFETCH_TEST_TOOLS
    elif [[ "${GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY:-0}" == 1 && -f "$PWD/target/test-tools.json" ]]; then
      export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    else
      {{ quote(just_executable()) }} {{ _just_xtask }} _test-tools
      export GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json"
    fi
    export GOODFETCH_TEST_RESULT_DOCUMENTS="$PWD/target/result-documents"
    export GOODFETCH_TEST_CASE_LOGS="$PWD/target/case-logs"
    exclusions=$({{ _xtask }} quarantine exclude)
    skips=$(ci/nextest-skips.sh "$exclusions")
    skip_nextest=()
    while IFS= read -r argument; do [[ -z "$argument" ]] || skip_nextest+=("$argument"); done <<< "$skips"
    INSTA_UPDATE=no cargo nextest run --profile container --cargo-profile {{ test_profile }} \
      -p goodfetch-sink -p goodfetch-foxhound ${skip_nextest[@]+"${skip_nextest[@]}"}
