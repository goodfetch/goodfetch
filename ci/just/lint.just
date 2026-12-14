# Lint, formatting checks, commit checks, supply-chain, and static checks (`R4`, #4347).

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
lint *args:
    ci/lint.sh all {{ test_profile }} {{ args }}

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

# The third-party notice inventory (ADRs 0018 and 0047): fails on a
# dependency of any ecosystem, or an input a `third-party.toml` declares, whose
# license ADR 0018's allowlist refuses for its use. `--out <file>` writes the
# inventory, and `--inputs <file>` adds a file of inputs.
notices *arguments:
    {{ _xtask }} notices {{ arguments }}

# Installs locked dependencies for every competitor adapter under
# `goodfetch-bench/competitors/` (on-demand; outside routine `just lint`).
competitors-install:
    #!/usr/bin/env bash
    set -euo pipefail
    for d in goodfetch-bench/competitors/*; do
      [[ -f "$d/competitor.toml" ]] || continue
      if [[ -f "$d/pnpm-lock.yaml" ]]; then
        pnpm install --frozen-lockfile --reporter=silent --dir "$d"
      fi
      if [[ -f "$d/uv.lock" ]]; then
        uv sync --frozen --quiet --directory "$d"
      fi
    done

# The security advisories of the Cargo, pnpm and uv lockfiles (the workspace's
# and external competitor adapters discovered declaratively from
# `goodfetch-bench/competitors/*/competitor.toml`), against the advisory
# snapshot ci/advisories.toml pins (ADR 0064), offline.
audit:
    {{ if xtask_bin != "" { "GOODFETCH_XTASK_BIN=" + quote(xtask_bin) + " " } else { "" } }}ci/audit.sh all-with-competitors rust rust=kennel/Cargo.toml npm python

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

# The floor guard (ADR 0140; TESTING.md, Quality register): what the change
# since the merge base with `base` does to the bar. A flagged change passes only
# when a `Quality-change: <file or row>: <reason>` trailer of the change names it.
floor-guard base="origin/main" head="HEAD":
    {{ _xtask }} floor-guard --base "{{ base }}" --head "{{ head }}"

# On-demand advisory Rust module structure check (ci/deslop-please.sh, OD-01):
# never wired into the implementer loop or merge gate, as it indexes the whole
# workspace again after any change (about 6 minutes and 10 GB; seconds on a
# tree it indexed).
deslop-please:
    ci/tool.sh deslop-please ci/deslop-please.sh

# Runs the static checks against fixtures that each must fail (ADR 0062's bans
# and the snapshot rules), proving the configurations refuse what they should.
proofs:
    ci/proofs/run.sh
