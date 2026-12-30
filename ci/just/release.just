# Release packaging, artifact fetching, CI release dispatch, and nightly fuzzing (`R4`, #4347).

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
      if [[ -f "$d/uv.lock" ]]; then env -u UV_PYTHON uv sync --frozen --directory "$d"; fi; \
    done
    # The Rust advisories' proof (ci/proofs/run.sh) runs cargo-deny offline
    # over this fixture, which locks a crate no workspace takes.
    cargo fetch --locked --manifest-path ci/proofs/advisories/Cargo.toml
    cd kennel && cargo fetch --locked
    ci/fuzz-check.sh fetch
    pnpm install --frozen-lockfile
    uv sync --frozen --all-extras
    uv sync --frozen --quiet --directory sdks/python/collie/tests/integration/mcp-frameworks
    uv sync --frozen --quiet --directory sdks/python/collie/tests/integration/google-adk
    uv sync --frozen --quiet --directory sdks/python/collie/tests/integration/lending-libraries
    uv sync --frozen --quiet --directory integrations/foxhound/airbyte/runtime
    uv sync --frozen --quiet --directory adapters/foxhound/llamaindex
    ci/fetch-assets.sh

# Builds Rust (with the given Cargo profile), TypeScript and Python.
build profile="dev":
    cargo build --workspace --all-targets --profile {{ profile }}
    pnpm -r --if-present run build
    uv build --all-packages --out-dir target/python-dist

# This host's cell of the Release suite. The other cells run in CI only:
# `just release-ci`.
release:
    #!/usr/bin/env bash
    set -euo pipefail
    just="{{ just_executable() }}"
    rm -f target/skipped.txt
    trap '"$just" _skips-report' EXIT
    "$just" lint
    # Report truthful advisory snapshot age during pre-release 0.0.0; enforce
    # the 30-day staleness limit on release cuts via
    # `GOODFETCH_ADVISORIES_FAIL_STALE=1` or `GOODFETCH_AUDIT_MODE=release`.
    GOODFETCH_ADVISORIES_FAIL_STALE="${GOODFETCH_ADVISORIES_FAIL_STALE:-0}" "$just" audit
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
# it, the skipped ones included; off-`main` and partial-`cells` runs therefore
# propagate that verdict's non-zero exit code until every cell is green.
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
    dispatch_token="rc-$(date -u +%Y%m%dT%H%M%SZ)-$$-$(od -An -tx1 -N4 /dev/urandom 2>/dev/null | tr -d '[:space:]' || printf '%x' "$RANDOM")"
    gh workflow run "$workflow" --ref "$branch" \
      -f cells="{{ cells }}" \
      -f commit="$commit" \
      -f dispatch_token="$dispatch_token"
    run=""
    for _ in $(seq 60); do
      sleep 2
      run=$(gh run list --workflow "$workflow" --branch "$branch" --event workflow_dispatch --limit 20 --json databaseId,displayTitle \
        | jq -r --arg token "[$dispatch_token]" '[.[] | select((.displayTitle // "") | contains($token))][0].databaseId // empty')
      [[ -n "$run" ]] && break
    done
    if [[ -z "$run" ]]; then
      echo "error: the dispatched run ($dispatch_token) did not appear within two minutes" >&2
      exit 2
    fi
    echo "Release run $run on $branch, cells {{ cells }}."
    if [[ "$branch" != main ]]; then
      echo "Off main, the macOS cells do not run (ADR 0108)."
    fi
    watch_reconnects=0
    max_watch_reconnects=10
    while true; do
      status=0
      gh run watch "$run" --interval 30 --exit-status || status=$?
      if ((status == 0)); then
        break
      fi
      run_state=$(gh run view "$run" --json status --jq .status 2>/dev/null || true)
      case "$run_state" in
        "" | queued | in_progress | waiting | pending | requested)
          if ((watch_reconnects >= max_watch_reconnects)); then
            echo "error: gh run watch disconnected $watch_reconnects times while run $run remained ${run_state:-unavailable}" >&2
            break
          fi
          watch_reconnects=$((watch_reconnects + 1))
          echo "gh run watch exited $status while run $run is still ${run_state:-unavailable}; reconnecting ($watch_reconnects/$max_watch_reconnects) in 5s..." >&2
          sleep 5
          ;;
        *)
          break
          ;;
      esac
    done
    # A green run may hold skipped cells (the macOS ones off `main`, those not
    # asked for): the verdict names every cell not green on the commit, so
    # none passes unnoticed.
    [[ -n "$commit" ]] || commit=$(gh run view "$run" --json headSha --jq .headSha)
    echo "Commit $commit across its dispatches:"
    verdict_status=0
    if GITHUB_TOKEN=$(gh auth token) {{ _xtask }} release-suite verdict \
      --repository "$repository" --commit "$commit"; then
      echo "Every cell is green on $commit."
    else
      verdict_status=$?
    fi
    if ((status == 0 && verdict_status != 0)); then
      status=$verdict_status
    fi
    exit "$status"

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

# Keeps the released artifacts compat/releases.toml lists, both Products'
# files of each release with their attestation bundles, and Sigstore's
# trusted root in target/artifacts/<the list's SHA-256>/, each checked by
# its SHA-256 and by `gh attestation verify` offline, and prints the set's
# versions.json: the current build alone while nothing is released (ADR 0066).
# Downloads before the outbound-traffic deny; a second run uses the kept set.
artifacts:
    {{ _xtask }} artifacts fetch

# The cache-warming job's build (ADRs 0061 and 0071): the pull-request tier's
# dependencies, tests and benchmark targets with its profiles, run by nothing:
# the Pre-merge job's own `just build ci` among them; the benchmark targets
# twice, the second time into the target folder's perf-base/, where `xtask
# perf build` builds the base. It also saves the four runners' listings of
# the commit into the target folder's stress-listings/, where `just stress`
# reads a change's base listings (ADR 0064).
warm:
    pnpm exec tsc -p tsconfig.json
    cargo clippy --workspace --lib --bins --all-features -- -D warnings
    cargo clippy --workspace --tests --benches --examples --all-features -- -D warnings -A clippy::unwrap_used -A clippy::too_many_lines -A clippy::print_stdout -A clippy::print_stderr
    cargo build --bin xtask
    cargo nextest run --workspace --profile ci --cargo-profile ci-test --no-run
    {{ quote(just_executable()) }} _test-tools
    GOODFETCH_TEST_SUITE=pre-merge GOODFETCH_TEST_TOOLS="$PWD/target/test-tools.json" \
      {{ _xtask }} stress listings --cargo-profile ci-test \
      --out "$(cargo metadata --format-version 1 --no-deps | jq -r .target_directory)/stress-listings"
    {{ quote(just_executable()) }} build ci
    cargo bench --workspace --no-run
    CARGO_TARGET_DIR="$(cargo metadata --format-version 1 --no-deps | jq -r .target_directory)/perf-base" cargo bench --workspace --no-run
    ci/msrv.sh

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

# The Feature and Journey reports (ADRs 0063 and 0072), run by hand on
# `main`'s head while the hosted workflows are off (zero server test crons;
# ADR 0135's note of 2026-11-26): every runner's listings on this build, then `xtask features report`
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
    {{ _xtask }} journeys listings --out target/journey-listings \
      --cargo-profile {{ test_profile }}
    {{ _xtask }} features report --milestone "{{ milestone }}" \
      --store "$store" --listings target/journey-listings --out "$out/features" >"$out/features.txt"
    {{ _xtask }} journeys report --store "$store" \
      --listings target/journey-listings --out "$out/journeys" >"$out/journeys.md"
    {{ _xtask }} journeys report --owner-test "{{ milestone }}" \
      >"$out/journeys/journeys-to-try.md"
    {{ quote(just_executable()) }} leaks "$out"
    cat "$out/features.txt"
    git -C "$store" add "reports/$day"
    if git -C "$store" diff --cached --quiet; then
      echo "The store already holds the reports of $day."
      exit 0
    fi
    git -C "$store" commit --quiet --message "Reports of $day"
    git -C "$store" push --quiet origin HEAD
    echo "Reports of $day written into $out and pushed."
