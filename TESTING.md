# Testing

How Goodfetch is tested: every surface, at every level. Each rule comes with its reason, and the hard-to-reverse ones are decided in ADRs. [`STYLE.md`](STYLE.md) shapes the code these tests drive. Here a *snapshot* is a stored expected value, never a Checkpoint, a Group backup or a Reference screenshot.

## Contents

1. [Levels and layout](docs/testing/levels-and-layout.md): test levels by the seam crossed, where each kind of test lives, which Product's executable a test runs, the Cloud-readiness conformance suite; read it before adding a test file.
2. [Writing a test](docs/testing/writing-a-test.md): the rules every test follows; read it before writing or changing any test.
3. [Dependencies in tests](docs/testing/dependencies-in-tests.md): how a module is tested by its kind of dependency: in-process, local stand-in, owned process or external service; read it when a test needs a database, a browser, another process or a model provider.
4. [Shared helpers](docs/testing/shared-helpers.md): the test-support helpers in Rust, TypeScript and Python; read it before writing a helper or setup code.
5. [Fixtures and data files](docs/testing/fixtures-and-data-files.md): where fixtures live, their size limit and their `.source.toml` files; read it when adding or changing a fixture.
6. [Snapshots](docs/testing/snapshots.md): snapshot tools, what they cover, redaction and how they change; read it when a test stores an expected value.
7. [Property tests, fuzzing and doctests](docs/testing/property-tests-fuzzing-and-doctests.md): property tests, fuzz targets and doctests; read it when testing a parser or a stateful rule.
8. [Injection and determinism](docs/testing/injection-and-determinism.md): what is injected and how, time, randomness, storage, network and OS services, isolation, SDK timers; read it when a test depends on time, randomness or the host.
9. [Simulation, model checking and crash testing](docs/testing/simulation-model-checking-and-crash-testing.md): simulation, model checking, crashes, concurrency and real processes for distributed and crash behaviour; read it when touching leases, epochs, Checkpoints, the writer lock or Sink delivery.
10. [Flaky tests and Live checks](docs/testing/flaky-tests-and-live-checks.md): what a test is, no retries, before and after merge, quarantine, Live checks; read it when a test fails intermittently or reaches the network.
11. [Test-first process](docs/testing/test-first-process.md): red then green, the Evidence section, a bug fix starting from its test; read it before starting a ticket.
12. [Checks by role](docs/testing/checks-by-role.md): the checks an implementer, a merger and a pull request run; every implementer, merger and orchestrator reads it.
13. [Review checklist](docs/testing/review-checklist.md): what a pull request's tests must meet, and the proof a review finding takes; read it when reviewing.
14. [Suites, commands and time budgets](docs/testing/suites-commands-and-time-budgets.md): the three suites, the `just` commands, time budgets, sharding, the compiler cache, the merge queue; read it when running or changing a suite, a recipe or the gate.
15. [AI features and agent skills](docs/testing/ai-features-and-agent-skills.md): model stand-ins, recordings, pinned models, Evaluations, agent skills and tool descriptions; read it when touching an AI feature, a prompt or a skill.
16. [Journeys](docs/testing/journeys.md): the Journey catalog, its data, tests, results and owner tests; read it when adding or changing an end-to-end test.
17. [Upgrades and version mismatches](docs/testing/upgrades-and-version-mismatches.md): the format registry, the Compatibility corpus, `upgrade-files`, refusals, released artifacts; read it when changing a stored format or a contract.
18. [SDK and CLI tests](docs/testing/sdk-and-cli-tests.md): SDK tests, Client conformance cases, the install harness, CLI tests and where they run; read it when touching an SDK or the CLI.
19. [MCP, framework adapters and Integrations](docs/testing/mcp-framework-adapters-and-integrations.md): tests of the MCP server, the framework adapters and the Integrations; read it when touching one of them.
20. [Performance budgets](docs/testing/performance-budgets.md): what gates a change, benchmarks, the base comparison, ceilings, reference build, targets, counts, memory, profiling; read it when a change may cost time or memory.
21. [Quality register](#quality-register): the project's quality bar, kept in this file (ADR 0140); read it before code on a Shared path.
22. [Security](docs/testing/security.md): trust boundaries, fuzzing, confinement, egress and hostile input, endpoints, secrets; read it when touching a trust boundary, a parser of outside input or a secret.
23. [Browser tests and the docs site](docs/testing/browser-tests-and-the-docs-site.md): browser components, browser state, served tests, browsers, the docs site and its code samples; read it when touching browser-run code or the docs site.
24. [Feature coverage](docs/testing/feature-coverage.md): the Feature inventory, declaring what a test proves, what counts as tested, coverage and mutants; read it when adding a Feature or a `Covers:` line.
25. [Accessibility, localization and visual regression](docs/testing/accessibility-localization-and-visual-regression.md): accessibility, localization and visual tests; read it when touching a page or a screenshot.
26. [Which stories need a Journey](docs/testing/which-stories-need-a-journey.md): when a user story needs a Journey; read it when writing or triaging a story.
27. [Goodfetch Chromium](docs/testing/goodfetch-chromium.md): the Chromium build gate, the Control build and Goodfetch's tests of the build; read it when touching the Chromium build.
28. [Free tiers and local secrets](docs/testing/free-tiers-and-local-secrets.md): free tiers, the AI Gateway and local secrets in tests and CI; read it when a test needs an account, a credit or a secret.
29. [Benchmarking host contract](docs/testing/benchmarking-host-contract.md): the exclusive host lock, `strict-exclusive` vs `dev-isolated` execution classes, per-OS isolation and capability disclosures, pre-checks, `HostIdentity` report fields and fail-closed diagnostics; read it before running timed benchmarks.
30. [Merging](docs/testing/merging.md): local gate mechanics, `just merge`, tiered `T0`–`T4` execution, event-driven `T3` safety net, spec-branch pull request rules and Release suite dispatch; read it when merging a pull request, running a gate or changing gate/CI settings.

Sections 1 to 7, 11 and 12 are decided in [ADR 0062](docs/adr/0062-tests-sit-beside-their-code-and-share-one-test-support-written-once.md), apart from section 2's rule that a test is never retried, which [ADR 0064](docs/adr/0064-tests-are-never-retried-and-unpinned-checks-run-as-live-checks.md) wrote in place of the line ADR 0062 moved there.

## [Levels and layout](docs/testing/levels-and-layout.md)

## [Writing a test](docs/testing/writing-a-test.md)

## [Dependencies in tests](docs/testing/dependencies-in-tests.md)

## [Shared helpers](docs/testing/shared-helpers.md)

## [Fixtures and data files](docs/testing/fixtures-and-data-files.md)

## [Snapshots](docs/testing/snapshots.md)

## [Property tests, fuzzing and doctests](docs/testing/property-tests-fuzzing-and-doctests.md)

## [Injection and determinism](docs/testing/injection-and-determinism.md)

## [Simulation, model checking and crash testing](docs/testing/simulation-model-checking-and-crash-testing.md)

## [Flaky tests and Live checks](docs/testing/flaky-tests-and-live-checks.md)

## [Test-first process](docs/testing/test-first-process.md)

## [Checks by role](docs/testing/checks-by-role.md)

## [Review checklist](docs/testing/review-checklist.md)

## [Suites, commands and time budgets](docs/testing/suites-commands-and-time-budgets.md)

## [AI features and agent skills](docs/testing/ai-features-and-agent-skills.md)

## [Journeys](docs/testing/journeys.md)

## [Upgrades and version mismatches](docs/testing/upgrades-and-version-mismatches.md)

## [SDK and CLI tests](docs/testing/sdk-and-cli-tests.md)

## [MCP, framework adapters and Integrations](docs/testing/mcp-framework-adapters-and-integrations.md)

## [Performance budgets](docs/testing/performance-budgets.md)

## Quality register

Decided in [ADR 0140](docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md), in the format of the `system-qualities` skill's register. The single typed source of truth is [`ci/quality-register.toml`](ci/quality-register.toml); the tables below are generated from it by `xtask codegen` (verified by `xtask codegen --check` and `xtask register check`), and historical per-row measurement prose lives in [ADR 0140](docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md#historical-quality-register-notes-archived-from-testingmd). The project has no `CONSTRAINTS.md`. Read it before writing code on a Shared path (ADR 0140's inventory: F1 to F6, C1 to C7, E1 to E6). Change a limit only by the rules below: tighten it in the pull request that earns it, loosen it with the owner.

`just floor-guard` checks the Floor on every merge (`xtask floor-guard`, in `just merge`'s gate); it reads `ci/quality-register.toml` and the Floor/Recorded changes/Rules sections below, and `code-review` still checks the Floor as judgement too. `just stress`'s selection checks deleted tests by the IDs the runners collect.

### Floor

Always enforced on the diff. A breach is a hard violation in `code-review`.

- **No new suppression comment,** except these forms, which never expire and always name what they suppress:
  - Rust: `#[expect(lint, reason = "…")]` ([`STYLE.md`](STYLE.md)), never `#[allow]`;
  - a test run as a child process by another test: `#[ignore = "run as a child by <test>"]`;
  - the SDKs' type tests: `@ts-expect-error` and `# type: ignore[code]` ([SDKs](docs/testing/sdk-and-cli-tests.md#sdks));
  - Python: `# pyright: ignore[rule]`;
  - Rust code that copies code the tree holds, where a decision asks for the copy: `// jscpd:ignore-start` and `// jscpd:ignore-end` around it, under a comment that names the decision ([`STYLE.md`](STYLE.md#lints-formatting-and-toolchain)); `ci/copies.sh` refuses a marker with no comment above it;
  - TypeScript: `oxlint-disable-next-line <rule> -- <reason>`. [Oxlint's documentation](https://oxc.rs/docs/guide/usage/linter/ignore-comments) gives the comment and its rules and no reason syntax; its parser takes what follows ` -- ` as the description, so the guard asks for that form.
- **No unimplemented stub, or empty catch, standing in for the work.**
- **No skipped or deleted test without a `Quality-change` trailer.** A test replaced at a deepened module's interface names its replacement. The floor guard reads the diff's lines, where a test removed from one file and one of its name added in another cancel out, so `xtask stress select` also compares each runner's listing at the head with the base's: a test ID listed at the base and not at the head is deleted, a renamed or moved test too, and fails the selection unless a trailer names that ID. An rstest case, `case_<n>_<description>` with `<n>` its position zero-padded to the width of the case count, is matched on its description, so a case inserted or reordered deletes none of the cases it renumbers; a case with no description, `case_<n>`, is matched on its position.
- **No secret in source.**
- **No register row weakened outside the rules below.**
- **No edit to the gate's own files** (its benchmarks, the harnesses `xtask counts` runs and the Callgrind and SQLite readers they share, the floor guard, the register check, the copy check and its list of known copies, the module structure check and its list of known findings, the gate/stress/triage/perf harness scripts and modules, and the runner configurations) without a `Quality-change` trailer. The guard reads them from this line, at the merge base; a new file of the gate adds to the bar and passes: `ci/copies.sh`, `ci/copies.json`, `ci/deslop-please.sh`, `ci/deslop-please.allow`, `ci/quality-register.toml`, `ci/merge-pr.sh`, `ci/pre-merge.sh`, `ci/quick.sh`, `ci/t3-run.sh`, `ci/t3-debt.sh`, `ci/fuzz-nightly.sh`, `ci/gate-host.sh`, `ci/gate-worktree.sh`, `ci/gate-variables.sh`, `ci/preserved-target-dirs.txt`, `ci/target-stamp.sh`, `ci/test-health/`, `ci/just/`, `xtask/src/codegen/quality_register.rs`, `xtask/src/floor_guard.rs`, `xtask/src/floor_guard/`, `xtask/src/known_failures.rs`, `xtask/tests/it_gate/floor_guard.rs`, `xtask/src/register.rs`, `xtask/src/register/`, `xtask/tests/it_gate/register.rs`, `xtask/src/markdown.rs`, `xtask/src/git.rs`, `xtask/src/counts.rs`, `xtask/src/counts/`, `xtask/tests/it_gate/counts.rs`, `xtask/src/gate.rs`, `xtask/src/gate/`, `xtask/src/affected.rs`, `xtask/src/affected/`, `xtask/src/stress.rs`, `xtask/src/stress/`, `xtask/src/bisect.rs`, `xtask/src/flake_check.rs`, `xtask/src/junit.rs`, `xtask/src/junit/`, `xtask/src/results.rs`, `xtask/src/results/`, `xtask/src/scan.rs`, `xtask/src/quarantine.rs`, `xtask/src/perf.rs`, `xtask/src/perf/`, `.config/nextest.toml`, `vitest.config.ts`, `playwright.config.ts`, `crates/goodfetch-collie/benches/`, `crates/foxhound/goodfetch-foxhound/benches/`, `crates/goodfetch-page/benches/`, `crates/goodfetch-engine/benches/`, `crates/foxhound/goodfetch-foxhound/examples/counts.rs`, `crates/goodfetch-page/examples/counts.rs`, `crates/goodfetch-engine/examples/counts.rs`, `crates/goodfetch-engine/examples/support/charge_counts.rs`, `crates/foxhound/goodfetch-foxhound/examples/counts-extraction.rs`, `crates/goodfetch-test-support/src/callgrind.rs`, `crates/goodfetch-test-support/src/callgrind/`, `crates/goodfetch-test-support/src/counting_vfs.rs`, `crates/goodfetch-test-support/src/counting_vfs/`.
- **No new or edited Known-failure ratchet entry without a `Quality-change` trailer** (`ci/known-failures.toml`, ADR 0135): removals are allowed freely without a trailer, malformed or unlinked entries fail unconditionally, and any added or modified entry requires `Quality-change: ci/known-failures.toml: <reason>`. `xtask release check` refuses any release while any entry remains.
- **No new or edited quarantine entry without a `Quality-change` trailer** (`quarantine.toml`, ADR 0064): removals are allowed freely without a trailer, malformed or unlinked entries fail unconditionally, and any added or modified entry requires `Quality-change: quarantine.toml: <reason>`. `xtask release check` refuses any release while any entry remains.

_Why:_ the floor is diff-scoped, so the suppressions the code already holds (412 `#[expect]`, 28 `#[ignore]`, 51 `oxlint-disable` on 2026-11-01) fail nothing, while a new bare one does.

### Recorded changes

- **A change the Floor would flag but these rules allow carries a commit trailer:** `Quality-change: <file or row>: <reason>`. That covers a test removed with its replacement named, a row raised within its Cost contract, and an edit to the gate's own files.
- **The floor guard accepts a flagged change that a trailer names,** and `code-review` checks each trailer against the spec and ADR 0140. A file's trailer names its path, a row's its name (`F1.parses`, `X1`), a deleted test's its ID as its runner lists it at the base (`xtask::it stress::selects`, `tests/test_x.py::test_y`), an rstest case's with its number (`xtask::it pre_merge::forms::case_3_what_changed`), an ID that itself holds `: `, as a Vitest or Playwright title may, whole before its reason (`changed > kept: at one: <reason>`), and a change to a section of rules names that section (`Floor`, `Recorded changes`, `Rules`). The guard reads the trailers of every commit from the merge base to the head, and lists what each accepted as a `note[quality-change]` line.

<!-- xtask codegen: begin, Quality register tables from ci/quality-register.toml (ADR 0140). Never edit by hand; run `xtask codegen`. -->

### Enforced

Limits that fail the merge gate. Generated from [`ci/quality-register.toml`](ci/quality-register.toml) by `xtask codegen`.

| Dimension | Rule | Checked by | Runs at |
|---|---|---|---|
| Rust lints and types | 0 warnings | `cargo clippy --workspace --all-targets --all-features -- -D warnings` (`just lint`) | merge gate |
| Rust lints and types, the first-party crates the workspace excludes | 0 warnings | `ci/clippy-excluded.sh` (`just lint`) | merge gate |
| TypeScript types | 0 errors | `pnpm exec tsc -p tsconfig.json` and `pnpm -r --if-present run typecheck` (`just lint`) | merge gate |
| Python types | 0 errors | `uv run pyright` and `uv run mypy .`, both strict (`just lint`) | merge gate |
| TypeScript and Python lints | 0 errors | `pnpm exec oxlint` and `uv run ruff check .` (`just lint`) | merge gate |
| Copied Rust code under `crates/` | 0 copies of 15 lines and 100 tokens or more beyond those `ci/copies.json` lists, a list that only shrinks, each edit to it a recorded change ([Floor](#floor)); a deliberate copy is marked in the code ([`STYLE.md`](STYLE.md#lints-formatting-and-toolchain)) | `ci/copies.sh` (`just lint`) | merge gate |
| Rust module structure | 0 module cycles, tangles of a module and its child, struct fields used outside their owner and shallow modules beyond those `ci/deslop-please.allow` lists, a list that only shrinks, each edit to it a recorded change ([Floor](#floor)); deslop-please's caps on file length and folder width are not checked ([ADR 0126](docs/adr/0126-each-crate-declares-which-of-its-modules-may-import-which-each-module-names-one-concern-and-a-file-past-1000-lines-states-why.md)'s note of 2026-11-26) | `ci/deslop-please.sh` (`just deslop-please`) | on-demand only (`GOODFETCH_RUN_DESLOP=1`, owner decision of 2026-11-29; never the implementer loop or merge gate) |
| Secrets in commits | 0 findings | `just commit-leaks` | merge gate |
| Secret canaries' rule | catches every leaked artifact, passes the clean one | `ci/tool.sh gitleaks ci/canary-rule.sh` (`just lint`) | merge gate |
| Dependency advisories | 0 | `just audit` | merge gate |
| Dependency bans, licenses and sources | 0 | `cargo deny check … bans licenses sources` and `ci/deny/products.sh` (`just lint`) | merge gate |
| Workflow security | 0 findings | `zizmor` and `actionlint` (`just lint`) | merge gate |
| Generated code | current | `xtask codegen --check` (`just lint`) | merge gate |
| Feature declarations | inventory current, every declaration known | `xtask features check` (Quick) and `just features-tests` (Pre-merge), [Feature coverage](#feature-coverage) | merge gate |
| Quality register | no drift from ADR 0140 or `xtask perf`'s ceilings ([Rules](#rules)) | `xtask register check` (`just lint`) | merge gate |
| MCP `tools/list` byte and `o200k_base` token ceilings | 0 profiles above pinned `tools/list` wire-byte or `o200k_base` token ceilings (`browser` ≤ 143,000 B / 36,000 tok; `crawl` ≤ 172,000 B / 44,000 tok; `full` ≤ 253,000 B / 64,000 tok; Spec #4664 / #4729) | `goodfetch-mcp::tests::per_profile_tools_list_byte_and_o200k_token_caps_enforce_and_fail_closed` (`just test quick`, `just quick`) | merge gate |
| MCP zero inline base64 in text and `structuredContent` | 0 raw base64 image bytes in `ContentBlock::text` or `structuredContent` (image bytes live solely in `ContentBlock::image`; Spec #4664 / #4729) | `goodfetch-mcp::tests::zero_inline_base64_guard_passes_deduplicated_and_fails_closed_on_injected_base64` (`just test quick`, `just quick`) | merge gate |

#### Counted work

Blocking internal invariants (`tier = "enforced"`). Historical per-row measurement notes live in [ADR 0140](docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md).

| Row | Path | Family | Scaling | Runs at | Contract | Today | Direction | Tolerance | Exception |
|---|---|---|---|---|---|---|---|---|---|
| `F1.parses` | F1 | B1, B4 | `marginal_slope` | `counts_fast` | ≤ 1 (0 streaming) | 1 | must not grow | 0 | — |
| `F1.selector_compilations` | F1 | B1 | `marginal_slope` | `counts_fast` | 0 per added page (marginal slope; startup compile tracked on F1.selector_compilations.startup) | 0 | must not grow | 0 | — |
| `F1.readability_runs` | F1 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `F1.file_opens` | F1 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F1.locale_form_builds` | F1 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F1.rule_list_builds` | F1 | B4 | `per_run` | `counts_fast` | at most one per host the cache misses: on B4's one-host cells, 1 for the crawl (#2186) | 1 | must not grow | 0 | — |
| `F1.rule_tests` | F1 | B4 | `marginal_slope` | `counts_fast` | the figure of spec #2164's tuned run | 1 | must not grow | 0 | — |
| `F2.transactions` | F2 | B1 | `marginal_slope` | `counts_fast` | ≤ 2 per added attempt (marginal slope; fixed Run transactions on F2.transactions.run) | 2 | must not grow | 0 | — |
| `F2.syncs` | F2 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 per added attempt at full (marginal slope; fixed Run syncs on F2.syncs.run) | 1 | must not grow | 0 | — |
| `F2.prepares` | F2 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | must not grow | 0 | — |
| `F2.writer_reads` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F2.configuration_reads` | F2 | B1 | `per_run` | `counts_fast` | 1 per Run (engine startup snapshot tracked on F2.configuration_reads.engine) | 1 | must not grow | 0 | — |
| `F2.prunes` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.invariant_reads` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.compilations` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.prepares` | F3 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | must not grow | 0 | — |
| `F3.transactions` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.lease_reads` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.state_reads` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F4.declaration_reads` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F4.validator_builds` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F4.validations` | F4 | B1 | `marginal_slope` | `counts_fast` | ≤ 1, and 1 more | 1 | must not grow | 0 | — |
| `F4.transactions` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C1.encodes` | C1 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C1.sends` | C1 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C1.file_opens` | C1 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C2.commands` | C2 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C2.world_creations` | C2 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C2.read_commands` | C2 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C3.script_sends` | C3 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C3.check_commands` | C3 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C4.detection_reads` | C4 | B2 | `marginal_slope` | `counts_fast` | ≤ 2 | 2 | must not grow | 0 | — |
| `C4.compilations` | C4 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C4.script_compilations` | C4 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C5.file_opens` | C5 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C5.answers` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C5.compilations` | C5 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C5.observed_body_reads` | C5 | B2 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `C7.contexts_created` | C7 | B2 | `per_run` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `C7.runner_registrations` | C7 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C7.release_commands` | C7 | B2 | `marginal_slope` | `counts_fast` | 0 (1 under `spare_page: blank`) | B2 0, B2 pool_spare_blank 1 | must not grow | 0 | — |
| `E1.encodes` | E1 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E1.store_reads` | E1 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E2.configuration_reads` | E2 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E2.opens` | E2 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E3.statements` | E3 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E3.opens` | E3 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E4.configuration_reads` | E4 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E4.static_opens` | E4 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E5.file_opens` | E5 | B1, B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E6.transactions` | E6 | B1, B2 | `marginal_slope` | `counts_fast` | 0 (ADR 0142's contract for a key one Run uses, or Runs of one engine share) | 0 | must not grow | 0 | — |
| `E6.opens` | E6 | B1, B2 | `marginal_slope` | `counts_deep` | 0 | 0 | must not grow | 0 | — |
| `C2.closed_root_commands` | C2 | B2 | `marginal_slope` | `counts_fast` | ≤ 3 | 2 | must not grow | 0 | — |
| `C5.cache_lookups` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 0.473 | must not grow | 0 | — |
| `C5.cache_file_opens` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C5.cache_body_writes` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C5.body_reads` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 0.7 | must not grow | 0 | — |
| `C5.charset_refetches` | C5 | B2 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `F5.messages_no_hook` | F5 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F5.calls` | F5 | B1 | `marginal_slope` | `counts_fast` | 1 each | 1 | must not grow | 0 | — |
| `F5.builds` | F5 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F6.opens` | F6 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F6.transactions` | F6 | B1 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `F6.writer_reads` | F6 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F6.postgres_round_trips_per_batch` | F6 | B1 | `marginal_slope` | `counts_fast` | ≤ 3 | 3 | must not grow | 0 | — |

### Measured, not yet enforced

Ratcheted and trend rows (`tier = "telemetry"`) tracked pre-`0.1.0`.

| Row | Path | Family | Scaling | Runs at | Contract | Today | Direction | Tolerance | Exception |
|---|---|---|---|---|---|---|---|---|---|
| `F1.selector_compilations.startup` | F1 | B1 | `per_engine` | `counts_fast` | ≤ 1 per engine (handler/XPath first-use compile) | 1 | must not grow | 0 | — |
| `F1.plugin_serializations` | F1 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 0 | must not grow | 0 | — |
| `F1.plugin_answer_parses` | F1 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 0 | must not grow | 0 | — |
| `F1.tree_copies` | F1 | B1, B4 | `marginal_slope` | `counts_fast` | ≤ 1 (2 in B4's `single_attempt` cell, whose one main-content attempt reads the cleaned tree in place; the owner, 2026-11-16, #2639's option A) | B1 1, B4 1, B4 single_attempt 2 | must not grow | 0 | — |
| `F1.share_readability_runs` | F1 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F1.block_classifications` | F1 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `F1.analysis_handoffs` | F1 | B1, B4 | `marginal_slope` | `counts_fast` | at most 1, and 0 when no reader needs a tree (#2189) | 1 | must not grow | 0 | — |
| `F2.transactions.run` | F2 | B1 | `per_run` | `counts_fast` | ≤ 6 per Run | 4 | must not grow | 0 | — |
| `F2.syncs.run` | F2 | B1 | `per_run` | `counts_fast` | ≤ 18 per Run | 18 | must not grow | 0 | — |
| `F2.page_waits` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F2.page_waits.full` | F2 | B1 | `marginal_slope` | `counts_fast` | ≤ 2 | 1 | must not grow | 0 | — |
| `F2.batches` | F2 | B1 | `per_run` | `counts_fast` | ≤ 2 | 2 | must not grow | 0 | — |
| `F2.evidence_reads` | F2 | B1 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 0.429 | must not grow | 0 | — |
| `F2.admission_evidence` | F2 | B1 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 0.924 | must not grow | 0 | — |
| `F2.page_learning` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F2.learning_off_evidence` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F2.configuration_reads.engine` | F2 | B1 | `per_engine` | `counts_fast` | 1 per engine | 1 | must not grow | 0 | — |
| `F3.invariant_reads.hop` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.invariant_reads.sitemap` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.compilations.hop` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.compilations.sitemap` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.compilations.payload` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.prepares.hop` | F3 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | must not grow | 0 | — |
| `F3.prepares.sitemap` | F3 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | must not grow | 0 | — |
| `F3.transactions.hop` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.transactions.sitemap` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.payload_serializations` | F3 | B1 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `F3.validations` | F3 | B1 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `F3.actor_round_trips` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `F3.second_copy_round_trips` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `F3.politeness_read_round_trips` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 2 | 2 | must not grow | 0 | — |
| `F3.hop_round_trips` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `F3.hop_round_trips.end` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `F3.in_flight_serializations` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F3.lease_reads.spilled` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 0.353 | must not grow | 0 | — |
| `F3.revisits_due_window_reads` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `F3.counted_work_constructions` | F3 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | must not grow | 0 | — |
| `F4.serializations` | F4 | B1 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `F4.deep_copies` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F4.constant_lookups` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C1.log_sends_off` | C1 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C1.event_visits` | C1 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C1.pending_orphans` | C1 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C1.event_decodes` | C1 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C1.decodes` | C1 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C1.page_events_no_listener` | C1 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C2.document_worlds` | C2 | B2 | `marginal_slope` | `counts_fast` | ≤ 1 | 0 | must not grow | 0 | — |
| `C2.serialization_commands` | C2 | B2 | `marginal_slope` | `counts_fast` | 2 | 2 | must not grow | 0 | — |
| `C2.owner_round_trips` | C2 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C3.commands` | C3 | B2 | `marginal_slope` | `counts_fast` | no cap yet (ADR 0140, open question 2) | click 5, fill 2, human_input 8.667, press 4, scroll_collect 1; a separate human-like typing kind not run yet (#1022) | must not grow | 0 | — |
| `C3.owner_round_trips` | C3 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C4.provenance_entries` | C4 | B2 | `marginal_slope` | `counts_fast` | ≤ 1 ordinary per navigation (+1 only when the Consent prompt runner actually acted; Filter-list retries separate; ADR 0140 Q4) | 1 | must not grow | 0 | — |
| `C5.fetch_messages_no_rule` | C5 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C5.spawns` | C5 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C5.matches` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 0.667 | must not grow | 0 | — |
| `C5.entries` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C7.pool_walks` | C7 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C7.opening_commands` | C7 | B2 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 13 | must not grow | 0 | — |
| `C7.stealth_setup_commands` | C7 | B2 | `marginal_slope` | `counts_fast` | no cap (ratchet) | B2 0, B2 stealth_pool 4, B2 stealth_pool_js_injection 1 | must not grow | 0 | — |
| `C7.page_tasks` | C7 | B2 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 11 | must not grow | 0 | — |
| `C7.relay_auth_pages` | C7 | B2 | `per_run` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `C7.cache_digests` | C7 | B2 | `per_run` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E1.deep_copies` | E1 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E1.decodes` | E1 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E1.instructions` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | B3 14950.05, B3 default 15264.2, B3 log_off 15261.74; stdio cells; default and log_off parts temporary under X41 | must not grow | 0.5 % | X41 |
| `E1.instructions_large` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | 1053425.29 | must not grow | 0.5 % | — |
| `E1.allocations` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | 9.47 | must not grow | 0.5 % | — |
| `E1.allocations_large` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | 25.13 | must not grow | 0.5 % | — |
| `E1.bytes_allocated` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | B3 2092.41, B3 default 2189.88, B3 log_off 2189.88; stdio cells; default and log_off parts temporary under X41 | must not grow | 0.5 % | X41 |
| `E1.bytes_allocated_large` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | 449037.13 | must not grow | 0.5 % | — |
| `E1.instructions.websocket` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the WebSocket figure (#3629, ADR 0134) | 24191.48 | must not grow | 0.5 % | — |
| `E1.instructions_large.websocket` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the WebSocket figure (#3629, ADR 0134) | 1588903.04 | must not grow | 0.5 % | — |
| `E1.allocations.websocket` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the WebSocket figure (#3629, ADR 0134) | 11.34 | must not grow | 0.5 % | — |
| `E1.allocations_large.websocket` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the WebSocket figure (#3629, ADR 0134) | 25.13 | must not grow | 0.5 % | — |
| `E1.bytes_allocated.websocket` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the WebSocket figure (#3629, ADR 0134) | 2337.88 | must not grow | 0.5 % | — |
| `E1.bytes_allocated_large.websocket` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the WebSocket figure (#3629, ADR 0134) | 449037.13 | must not grow | 0.5 % | — |
| `E1.instructions.http_rpc` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the HTTP RPC figure (#4056, ADR 0134) | 100980.44 | must not grow | 0.5 % | — |
| `E1.instructions_large.http_rpc` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the HTTP RPC figure (#4056, ADR 0134) | 1269458.66 | must not grow | 0.5 % | — |
| `E1.allocations.http_rpc` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the HTTP RPC figure (#4056, ADR 0134) | 72.04 | must not grow | 0.5 % | — |
| `E1.allocations_large.http_rpc` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the HTTP RPC figure (#4056, ADR 0134) | 76.14 | must not grow | 0.5 % | — |
| `E1.bytes_allocated.http_rpc` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the HTTP RPC figure (#4056, ADR 0134) | 31820.11 | must not grow | 0.5 % | — |
| `E1.bytes_allocated_large.http_rpc` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the HTTP RPC figure (#4056, ADR 0134) | 427301.21 | must not grow | 0.5 % | — |
| `E2.prepares` | E2 | B3 | `marginal_slope` | `counts_deep` | 0 | 0 | must not grow | 0 | — |
| `E2.prunes` | E2 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E2.transactions` | E2 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E2.syncs` | E2 | B3 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 2.1 | must not grow | 0 | — |
| `E2.log_opens` | E2 | B3 | `per_run` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E2.log_transactions` | E2 | B3 | `per_run` | `counts_fast` | ≤ 2 | 2 | must not grow | 0 | — |
| `E2.log_prepares` | E2 | B3 | `per_run` | `counts_deep` | no cap (ratchet) | 21 | must not grow | 0 | — |
| `E3.slice_transactions` | E3 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E3.prepares` | E3 | B3 | `marginal_slope` | `counts_deep` | 0 | 0 | must not grow | 0 | — |
| `E4.meminfo_opens` | E4 | B3 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `E4.process_reads` | E4 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E5.spawns` | E5 | B1, B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E5.run_file_opens` | E5 | B1, B2 | `per_run` | `counts_fast` | ≤ 4 | 2 | must not grow | 0 | — |
| `E5.run_spawns` | E5 | B1, B2 | `per_run` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E5.formatting_off` | E5 | B1, B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E6.undelegated_transactions` | E6 | B1 | `marginal_slope` | `counts_fast` | ≤ 3 per attempt beside a Run's own and its origins' transactions (`E6.run_transactions` ≤ 3 per Run, `E6.origin_transactions` ≤ 3 per origin): ADR 0140's cap of 3 transactions on the file per attempt (owner, 2026-11-17 and 2026-11-29) | 3 | must not grow | 0 | — |
| `E6.delegations` | E6 | B1 | `per_run` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E6.delegation_transactions` | E6 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |
| `E6.run_transactions` | E6 | B1 | `per_run` | `counts_fast` | ≤ 4, approved by the owner on 2026-11-22 (#1899's pull request): the file's open (2), the stop's withdrawal of the Run's waiters and its idle Delegation given back, 3 at `politeness.delegation: false`, which takes none | 4 | must not grow | 0 | — |
| `E6.origin_transactions` | E6 | B1 | `per_origin` | `counts_fast` | ≤ 3, approved by the owner on 2026-11-22 (#1899's pull request): the copy read and, once fetched, written (2, `two_origins` 4 over its 2 origins), and at `politeness.delegation: false` the Crawl-delay read outside a Delegation, whether or not it changed the row (3) | 3 | must not grow | 0 | — |
| `E6.shared_transactions` | E6 | B1 | `marginal_slope` | `counts_fast` | ≤ 3: ADR 0140's one cap of 3 transactions on the file per attempt (owner, 2026-11-17), which replaced ADR 0142's at most 2 on a key engines share | 2.924 | must not grow | 0 | — |
| `E6.script_sends` | E6 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E6.robots_parses` | E6 | B1 | `per_origin` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E6.robots_reads` | E6 | B1 | `per_origin` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `E6.off_work` | E6 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `E6.private_transactions` | E6 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `F1.bytes_allocated` | F1 | perf | `marginal_slope` | `perf` | ≤ 2 (ADR 0134) | 234.45 | must not grow | 0 | X3 |
| `F1.analysis_handoffs.handler` | F1 | B1 | `marginal_slope` | `counts_fast` | one per read of the kept tree | 2 | must not grow | 0 | — |
| `F1.host_cache_entries` | F1 | B4 | `per_run` | `counts_fast` | ≤ 1,024 (`filter_lists.host_cache`) | 1024 | must not grow | 0 | — |
| `F1.host_cache_bytes` | F1 | B4 | `per_run` | `counts_fast` | reported, then a ceiling from spec #2164's measured figure | 689152 (673 KiB at 1,024 hosts, under 16 MiB, so the default bound stays 1,024) | must not grow | 0 | — |
| `F1.clean_up_instructions` | F1 | B4 | `marginal_slope` | `counts_deep` | at most 40 % of spec #2164's base, which is this row's first figure (#2191) | 887064.563 | must not grow | 0.5 % | — |
| `F1.selector_compilation_instructions` | F1 | B4 | `per_run` | `counts_deep` | no cap (ratchet) | 90883 | must not grow | 0.5 % | — |
| `F1.generic_set_instructions` | F1 | B4 | `per_run` | `counts_deep` | no cap (ratchet) | 3108954 | must not grow | 0.5 % | — |
| `C2.live_view_commands` | C2 | B2 | `marginal_slope` | `counts_fast` | no cap (ratchet) | not run yet (#1683) | must not grow | 0 | — |
| `E1.handled_page_wire_share` | E1 | B1 | `marginal_slope` | `counts_deep` | no cap (the owner reads it) | 11.524 | must not grow | 0.5 % | — |
| `C5.pauses_at_defaults` | C5 | B2 | `marginal_slope` | `counts_fast` | no cap: a Filter list is a rule, and this path's contract counts per paused request | 1.167 | must not grow | 0 | — |
| `C7.hop_pages_opened` | C7 | B2 | `marginal_slope` | `counts_fast` | set by the rule of where `auto` sends its HTTP from | 0 | must not grow | 0 | — |
| `C7.hop_commands` | C7 | B2 | `marginal_slope` | `counts_fast` | set by the same rule | 4 | must not grow | 0 | — |
| `C7.hop_pauses` | C7 | B2 | `marginal_slope` | `counts_fast` | set by the same rule | 2 | must not grow | 0 | — |
| `E4.cpu_stat_opens` | E4 | B3 | `marginal_slope` | `counts_fast` | ≤ 1 | not run yet (#1306) | must not grow | 0 | — |
| `F2.effect_syncs` | F2 | B1 | `marginal_slope` | `counts_fast` | 1 | not run yet (B1 Effect cell pending; #1550 journal landed) | must not grow | 0 | — |
| `C6.file_opens` | C6 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C6.compilations` | C6 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C6.spawns` | C6 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | must not grow | 0 | — |
| `C6.acknowledgements` | C6 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | must not grow | 0 | — |
| `C6.seals` | C6 | B2 | `marginal_slope` | `counts_fast` | 1 | not run yet (#1646) | must not grow | 0 | — |
| `drift.reference` | meta | perf | `marginal_slope` | `perf` | ≤ 1.10 (re-pinned post-#4662/#4663/#4664 baseline, then each release tag), or a figure's `[[accepted]]` value in `ci/perf-reference.toml` (+5 % `budget::INCREASE_PERCENT` for benchmark figures, exact for non-benchmark entries); follows `budget::GATING` / `--gating` while `drift-reference-not-measured` always fails and `drift-reference-acceptance-unneeded` is informational (ADR 0140, notes of 2026-11-13, 2026-12-09, and #4729) | pinned at `3b5471df0d`, post-#4662/#4663/#4664 baseline (`ci/perf-reference.toml`, #4729) | must not grow | 0 | — |
| `frontier.heap_per_url` | meta | perf | `marginal_slope` | `perf` | ≤ 8 (ADR 0134) | 5.24 (#2169, with the batch's visits memory holds until they are written; 4.14 without memory) | must not grow | 0 | — |
| `frontier.heap_growth_per_url` | meta | perf | `marginal_slope` | `perf` | ≤ 8 (ADR 0142) | 0.02 (#2169) | must not grow | 0 | — |
| `frontier.heap_before_spill` | meta | perf | `marginal_slope` | `perf` | ≤ 95 (ADR 0142) | 85.89 (#2169) | must not grow | 0 | — |
| `run_state.heap_past_spill` | meta | perf | `marginal_slope` | `perf` | ≤ 110 (ADR 0142: the budget + 10 %) | 101.49 (#2169) | must not grow | 0 | — |
| `frontier.admission_ns_per_url` | meta | perf | `marginal_slope` | `perf` | none until the owner sets one (#2318) | Foxhound 22,649 and 10,377 at 1,000,000 (peak 84.08 MiB, held 64.27 MiB, 1,584,897 spilled lookups), 23,109 and 8,062 at 10,000,000 (peak 94.52 MiB, held 64.45 MiB, 37,607,515); Spider `disk` on 132,088 and 123,417, then 134,742 and 132,837 (peak 37.67 MiB); `disk` off 501 and 476, then 762 and 737 (peak 672.08 MiB); one run per cell, 1-minute load 3 to 45 on the gate host | must not grow | 0 | — |
| `coverage.project` | meta | perf | `marginal_slope` | `perf` | none: a ratchet (ADR 0072) | 88.61 % | must not fall | 0.5 % | — |

### Exceptions

Dated gaps between today's code and ADR 0140 contracts. Each expires automatically unless removed or extended by the owner.

| ID | Rule | Path | Reason | Owner | Expires | Removed by |
|---|---|---|---|---|---|---|
| X3 | `F1.bytes_allocated` | F1 | 234.45 bytes allocated per body byte against ADR 0134's 2 | Jean-Baptiste Manillier | 2027-01-30 | #1932 (owner ceiling/contract decision after #2289 audit; post-T3 allocation follow-ups #5016, #5017) |
| X20 | ADR 0071's +5 % comparison, ADR 0134's ceilings, and ADR 0140's `drift.reference` | all | `GATING` is `Informational` on per-PR merges until #1933 flips it to `Enforced` (extended by the owner on 2026-11-10, grilling of G-09, Qc; extended to `drift.reference` on 2026-12-09, ADR 0140, while `drift-reference-not-measured` always fails). Per owner decision `D3` (2026-11-30, #4217), every `T3` `xtask perf` or `counts --deep` red triggers mandatory single-test/benchmark regression bisect (`just t3-triage`) and a milestone-blocking regression ticket, ending any non-blocking ambiguity (stale Exceptions X19 and X39 were retired/closed under #1899 and #2164) | Jean-Baptiste Manillier | 2027-01-30 | #1933 |
| X41 | `E1.instructions`, `E1.bytes_allocated` | E1 | stdio cells `default` and `log_off` of B3 read over their limits under Callgrind/DHAT (`E1.instructions` 15264.2 / 15261.74 vs 14950.05; `E1.bytes_allocated` 2189.88 vs 2092.41); dedicated `E1.*.websocket` rows now hold WebSocket ceilings separately (#3629) | Jean-Baptiste Manillier | 2027-01-30 | #3628 |

<!-- xtask codegen: end -->

### Rules

- **"Runs at" names one of three execution tiers:** `counts_fast` (in-memory deterministic `CountedWork` and `CountingVfs` invariants), `counts_deep` (Callgrind/DHAT/`strace` checks), or `perf` (`xtask perf` ceilings, drift reference, and weekly coverage). `counts_fast` (`just counts --fast`) runs in `T0` on Shared paths and in `T1`/`T2` (`counts-fast`), while `counts_deep` and `perf` run in `T3` (`just t3-run` or when the owner asks for `just merge <number> --full`, [Checks by role](docs/testing/checks-by-role.md) and [Merging](docs/testing/merging.md)).
- **Every enforced row has a number and a command.** A dimension with a number and no command stays `tier = "telemetry"` until its command exists.
- **Counters only.** An enforced row counts counted work (ADR 0140), or instructions, allocations, bytes or system calls. Wall time and resident memory stay [Performance targets](docs/testing/performance-budgets.md#performance-targets), each figure with the setup it was measured on, and compared only with a figure from the same setup. Work is counted per unit of the outcome that does it, and each benchmark's input produces every outcome its path has.
- **A ceiling is the measured value, or the value an ADR sets,** never a round number above it. For work ADR 0140 plans and no code does yet, the row starts at the ADR's value. Raising a row up to its Cost contract, in the pull request whose spec names the added count, is not a loosening: the commit records it with a `Quality-change:` trailer. Above the contract, it is a loosening.
- **The ratchet.** A measured figure is compared with its recorded Today value. The pull request that improves a figure writes the new value in `ci/quality-register.toml` and regenerates `TESTING.md` via `xtask codegen` in the same change. Counted work has zero tolerance. A figure that varies (coverage, instructions, bytes allocated) carries an explicit `tolerance` in `ci/quality-register.toml`.
- **Coverage is a ratchet,** "must not fall", with no per-changed-line threshold; test quality, when measured, is ADR 0072's mutation score.
- **Tightening is silent; loosening is loud.** These need no approval:
  - lowering a number, adding a row or promoting a `telemetry` row to `enforced`;
  - extending a benchmark's input or counters to a new outcome or feature.

  These need the owner, and an amendment of ADR 0140 when they raise a Cost contract:
  - raising a number (outside the contract case above), or removing or demoting a row;
  - changing a row's command or `runs_at`;
  - narrowing a benchmark's input or what its counters see;
  - adding or extending an Exception.

  A loosening never rides in the pull request of the feature that failed the limit.
- **A temporary Exception is the coordinator's call** (owner, 2026-11-21, « Ok, alors fais comme tu recommandes et vas-y, enchaîne. », after X19 waited three days for an answer). Moving or extending an Exception needs no owner when all of these hold: an open ticket that has its place in the order of work removes it; its figures are measured on the head that needs it; its expiry is unchanged; and it raises no Cost contract. It still rides in a pull request of its own. The coordinator records the decision on that pull request and in `.claude/handoff/decisions.md`, and names it in the next hourly report, where the owner can reverse it. Anything else in the list above stays the owner's.
- **Exceptions expire.** Each has an owner and an expiry date, 90 days by default. From 21 days before a date, `xtask register check` lists the Exception in every gate's log, with its date and its "Removed by", as a note that fails nothing; the agent that runs the work brings that list to the owner as a decision to take. At the notice, each listed Exception is in one of two cases (the owner's decisions of 2026-11-10):
  - **the ticket it names is open and has its place in the order of work:** it is extended by 90 days, every such Exception in one pull request the owner approves;
  - **anything else,** an Exception that names no ticket or whose ticket is closed: the owner chooses, before the date, a ticket, which makes it the first case, or a Contract changed by an amendment of ADR 0140. It gets no new date without an open ticket. An Exception no ticket removes is also decided when the owner approves the ceilings ([#1932](https://github.com/goodfetch/goodfetch/issues/1932)), if that comes first.
- **No gate is informational without an owner and an expiry.** A waiver names its figures, its owner and a date or a named merge, and the gate blocks again by itself when it ends (ADR 0134, as ADR 0140 amends it). Under owner decision `D3` (2026-11-30, `#4217`), every red `T3` `xtask perf` or `counts --deep` run mandates regression bisect (`just t3-triage`) and a milestone-blocking regression ticket, ending `X20`'s "Enforced non-blocking" ambiguity (stale Exceptions `X19` and `X39` are retired/closed).
- **Drift has a fixed baseline.** No counted figure passes 1.10 times its pinned reference build, #1577's tuned build and then each release tag, without an amendment the owner approves (ADR 0071, as ADR 0140 amends it).
- **The typed manifest is the single source of the numbers.** `ci/quality-register.toml` feeds `xtask counts`, `xtask register`, `xtask floor-guard`, and `xtask codegen`, which renders the tables above; `xtask register check` compares `xtask perf`'s ceilings against the manifest and fails on a difference.
- **The register check, `xtask register check`, runs with the merge gate through `just lint`.** It fails when:
  - `ci/quality-register.toml` is missing, malformed, or declares duplicate IDs or unknown Exceptions;
  - a competitive comparison ratio (`foxhound.spider_*`, `collie.playwright_command_ratio`) appears in the internal register;
  - an enforced check or `tier = "enforced"` row's command does not exist: each code span must be a recipe of the justfile, a command of `xtask`, a file of the repository, or text a recipe runs;
  - an Exception has expired;
  - a Shared path of ADR 0140 has no row in `ci/quality-register.toml`;
  - a row's Today figure is over its `contract.max` with no Exception naming it;
  - a ceiling of `xtask perf` differs from the row whose `benchmark` names it, or either has no counterpart.
- **Each counter proves it can fail.** A benchmark's own tests plant one extra unit of each counted work it gates and expect a failure.
- **A row changes in the pull request that lowers its figure, raises it within its contract as its spec names, or amends ADR 0140.** Nothing waits for a separate maintenance task.

## [Security](docs/testing/security.md)

## [Browser tests and the docs site](docs/testing/browser-tests-and-the-docs-site.md)

## [Feature coverage](docs/testing/feature-coverage.md)

## [Accessibility, localization and visual regression](docs/testing/accessibility-localization-and-visual-regression.md)

## [Which stories need a Journey](docs/testing/which-stories-need-a-journey.md)

## [Goodfetch Chromium](docs/testing/goodfetch-chromium.md)

## [Free tiers and local secrets](docs/testing/free-tiers-and-local-secrets.md)

## [Benchmarking host contract](docs/testing/benchmarking-host-contract.md)

## [Merging](docs/testing/merging.md)
