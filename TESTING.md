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
- **No edit to the gate's own files** (its benchmarks, the harnesses `xtask counts` runs and the Callgrind and SQLite readers they share, the floor guard, the register check, the copy check and its list of known copies, the module structure check and its list of known findings) without a `Quality-change` trailer. The guard reads them from this line, at the merge base; a new file of the gate adds to the bar and passes: `ci/copies.sh`, `ci/copies.json`, `ci/deslop-please.sh`, `ci/deslop-please.allow`, `ci/quality-register.toml`, `xtask/src/codegen/quality_register.rs`, `xtask/src/floor_guard.rs`, `xtask/src/floor_guard/`, `xtask/src/known_failures.rs`, `xtask/tests/it/floor_guard.rs`, `xtask/src/register.rs`, `xtask/src/register/`, `xtask/tests/it/register.rs`, `xtask/src/markdown.rs`, `xtask/src/git.rs`, `xtask/src/counts.rs`, `xtask/src/counts/`, `xtask/tests/it/counts.rs`, `xtask/src/stress/deleted.rs`, `crates/foxhound/goodfetch-foxhound/benches/`, `crates/goodfetch-page/benches/`, `crates/goodfetch-engine/benches/`, `crates/foxhound/goodfetch-foxhound/examples/counts.rs`, `crates/goodfetch-page/examples/counts.rs`, `crates/goodfetch-engine/examples/counts.rs`, `crates/goodfetch-engine/examples/support/charge_counts.rs`, `crates/foxhound/goodfetch-foxhound/examples/counts-extraction.rs`, `crates/goodfetch-test-support/src/callgrind.rs`, `crates/goodfetch-test-support/src/callgrind/`, `crates/goodfetch-test-support/src/counting_vfs.rs`, `crates/goodfetch-test-support/src/counting_vfs/`.
- **No new or edited Known-failure ratchet entry without a `Quality-change` trailer** (`ci/known-failures.toml`, ADR 0135): removals are allowed freely without a trailer, malformed or unlinked entries fail unconditionally, and any added or modified entry requires `Quality-change: ci/known-failures.toml: <reason>`. `xtask release check` refuses any release while any entry remains.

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
| Rust module structure | 0 module cycles, tangles of a module and its child, struct fields used outside their owner and shallow modules beyond those `ci/deslop-please.allow` lists, a list that only shrinks, each edit to it a recorded change ([Floor](#floor)); deslop-please's caps on file length and folder width are not checked ([ADR 0126](docs/adr/0126-each-crate-declares-which-of-its-modules-may-import-which-each-module-names-one-concern-and-a-file-past-1000-lines-states-why.md)'s note of 2026-11-26) | `ci/deslop-please.sh` (`just deslop-please`) | implementer at a spec's end, before `code-review`; the full gate (`just merge <n> --full`), never the quick gate |
| Secrets in commits | 0 findings | `just commit-leaks` | merge gate |
| Secret canaries' rule | catches every leaked artifact, passes the clean one | `ci/tool.sh gitleaks ci/canary-rule.sh` (`just lint`) | merge gate |
| Dependency advisories | 0 | `just audit` | merge gate |
| Dependency bans, licenses and sources | 0 | `cargo deny check … bans licenses sources` and `ci/deny/products.sh` (`just lint`) | merge gate |
| Workflow security | 0 findings | `zizmor` and `actionlint` (`just lint`) | merge gate |
| Generated code | current | `xtask codegen --check` (`just lint`) | merge gate |
| Feature declarations | inventory current, every declaration known | `xtask features check` (Quick) and `just features-tests` (Pre-merge), [Feature coverage](#feature-coverage) | merge gate |
| Quality register | no drift from ADR 0140 or `xtask perf`'s ceilings ([Rules](#rules)) | `xtask register check` (`just lint`) | merge gate |

#### Counted work

Blocking internal invariants (`tier = "enforced"`). Historical per-row measurement notes live in [ADR 0140](docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md).

| Row | Path | Family | Scaling | Runs at | Contract | Today | Tolerance | Exception |
|---|---|---|---|---|---|---|---|---|
| `F1.parses` | F1 | B1, B4 | `marginal_slope` | `counts_fast` | ≤ 1 (0 streaming) | 1 | 0 | — |
| `F1.selector_compilations` | F1 | B1 | `marginal_slope` | `counts_fast` | 0 | 0.077 | 0 | X1 |
| `F1.readability_runs` | F1 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `F1.file_opens` | F1 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F1.locale_form_builds` | F1 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F1.plugin_serializations` | F1 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 0 | 0 | — |
| `F1.plugin_answer_parses` | F1 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 0 | 0 | — |
| `F1.tree_copies` | F1 | B1, B4 | `marginal_slope` | `counts_fast` | ≤ 1 (2 in B4's `single_attempt` cell, whose one main-content attempt reads the cleaned tree in place; the owner, 2026-11-16, #2639's option A) | B1 1, B4 1, B4 single_attempt 2 | 0 | — |
| `F1.share_readability_runs` | F1 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F1.block_classifications` | F1 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `F1.rule_list_builds` | F1 | B4 | `per_run` | `counts_fast` | at most one per host the cache misses: on B4's one-host cells, 1 for the crawl (#2186) | 1 | 0 | — |
| `F1.rule_tests` | F1 | B4 | `marginal_slope` | `counts_fast` | the figure of spec #2164's tuned run | 1 | 0 | — |
| `F1.analysis_handoffs` | F1 | B1, B4 | `marginal_slope` | `counts_fast` | at most 1, and 0 when no reader needs a tree (#2189) | 1 | 0 | — |
| `F2.transactions` | F2 | B1 | `marginal_slope` | `counts_fast` | ≤ 2 | 1.616 | 0 | X4 |
| `F2.syncs` | F2 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 2.385 | 0 | X4 |
| `F2.prepares` | F2 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | 0 | — |
| `F2.writer_reads` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F2.page_waits` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F2.page_waits.full` | F2 | B1 | `marginal_slope` | `counts_fast` | ≤ 2 | 1 | 0 | — |
| `F2.batches` | F2 | B1 | `per_run` | `counts_fast` | ≤ 2 | 2 | 0 | — |
| `F2.evidence_reads` | F2 | B1 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 0.429 | 0 | — |
| `F2.admission_evidence` | F2 | B1 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 0.924 | 0 | — |
| `F2.page_learning` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F2.learning_off_evidence` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F2.configuration_reads` | F2 | B1 | `per_run` | `counts_fast` | 1 | 2 | 0 | X5 |
| `F2.prunes` | F2 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.invariant_reads` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.invariant_reads.hop` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.invariant_reads.sitemap` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.compilations` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.compilations.hop` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.compilations.sitemap` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.compilations.payload` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.prepares` | F3 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | 0 | — |
| `F3.prepares.hop` | F3 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | 0 | — |
| `F3.prepares.sitemap` | F3 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | 0 | — |
| `F3.transactions` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.transactions.hop` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.transactions.sitemap` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.payload_serializations` | F3 | B1 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `F3.validations` | F3 | B1 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `F3.actor_round_trips` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `F3.second_copy_round_trips` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `F3.politeness_read_round_trips` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 2 | 2 | 0 | — |
| `F3.hop_round_trips` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `F3.hop_round_trips.end` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `F3.in_flight_serializations` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.lease_reads` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.lease_reads.spilled` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 0.353 | 0 | — |
| `F3.state_reads` | F3 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F3.revisits_due_window_reads` | F3 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `F3.counted_work_constructions` | F3 | B1 | `marginal_slope` | `counts_deep` | 0 | 0 | 0 | — |
| `F4.declaration_reads` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F4.validator_builds` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F4.validations` | F4 | B1 | `marginal_slope` | `counts_fast` | ≤ 1, and 1 more | 1 | 0 | — |
| `F4.serializations` | F4 | B1 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `F4.deep_copies` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F4.constant_lookups` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `F4.transactions` | F4 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C1.encodes` | C1 | B2 | `marginal_slope` | `counts_fast` | 1 | 2 | 0 | X21 |
| `C1.sends` | C1 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C1.file_opens` | C1 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C1.log_sends_off` | C1 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C1.event_visits` | C1 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C1.pending_orphans` | C1 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C1.event_decodes` | C1 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C2.commands` | C2 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C2.world_creations` | C2 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C2.document_worlds` | C2 | B2 | `marginal_slope` | `counts_fast` | ≤ 1 | 0 | 0 | — |
| `C2.serialization_commands` | C2 | B2 | `marginal_slope` | `counts_fast` | 2 | 2 | 0 | — |
| `C2.read_commands` | C2 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C2.owner_round_trips` | C2 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C3.script_sends` | C3 | B2 | `marginal_slope` | `counts_fast` | 0 | 1 | 0 | X11 |
| `C3.check_commands` | C3 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | X11 |
| `C3.commands` | C3 | B2 | `marginal_slope` | `counts_fast` | no cap yet (ADR 0140, open question 2) | click 5, fill 2, press 4; a scroll collection's scroll, human-like input and typing not run yet (#807, #1018, #1022) | 0 | — |
| `C3.owner_round_trips` | C3 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C4.detection_reads` | C4 | B2 | `marginal_slope` | `counts_fast` | ≤ 2 | 2 | 0 | — |
| `C4.compilations` | C4 | B2 | `marginal_slope` | `counts_fast` | 0 | 1 | 0 | X12 |
| `C4.script_compilations` | C4 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C4.provenance_entries` | C4 | B2 | `marginal_slope` | `counts_fast` | 1 | 1.334 | 0 | X12 |
| `C5.fetch_messages_no_rule` | C5 | B2 | `marginal_slope` | `counts_fast` | 0 | 3.5 | 0 | X18 |
| `C5.spawns` | C5 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C5.file_opens` | C5 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C5.matches` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 0.667 | 0 | — |
| `C5.answers` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C5.compilations` | C5 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C5.entries` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C7.pool_walks` | C7 | B2 | `marginal_slope` | `counts_fast` | 0 | 0.667 | 0 | X17 |
| `C7.opening_commands` | C7 | B2 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 13 | 0 | — |
| `C7.contexts_created` | C7 | B2 | `per_run` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `C7.page_tasks` | C7 | B2 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 11 | 0 | — |
| `E1.deep_copies` | E1 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E1.encodes` | E1 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `E1.decodes` | E1 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `E1.store_reads` | E1 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E1.instructions` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | B3 14950.05, B3 default 15264.2, B3 log_off 15261.74, B3 websocket 24191.48; the cells' parts are temporary, under X41 | 0.5 % | X41 |
| `E1.instructions_large` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | B3 1053425.29, B3 websocket 1588903.04; the cell's part is temporary, under X41 | 0.5 % | X41 |
| `E1.allocations` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | B3 9.47, B3 websocket 11.34; the cell's part is temporary, under X41 | 0.5 % | X41 |
| `E1.allocations_large` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | 25.13 | 0.5 % | — |
| `E1.bytes_allocated` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | B3 2092.41, B3 default 2189.88, B3 log_off 2189.88, B3 websocket 2337.88; the cells' parts are temporary, under X41 | 0.5 % | X41 |
| `E1.bytes_allocated_large` | E1 | B3 | `marginal_slope` | `counts_deep` | 1.10 × the figure after #1577 (ADR 0134) | 449037.13 | 0.5 % | — |
| `E2.configuration_reads` | E2 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E2.opens` | E2 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E2.prepares` | E2 | B3 | `marginal_slope` | `counts_deep` | 0 | 0 | 0 | — |
| `E2.prunes` | E2 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E2.transactions` | E2 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `E2.syncs` | E2 | B3 | `marginal_slope` | `counts_fast` | no cap (ratchet) | 2.1 | 0 | — |
| `E2.log_opens` | E2 | B3 | `per_run` | `counts_fast` | 1 | 1 | 0 | — |
| `E2.log_transactions` | E2 | B3 | `per_run` | `counts_fast` | ≤ 2 | 2 | 0 | — |
| `E2.log_prepares` | E2 | B3 | `per_run` | `counts_deep` | no cap (ratchet) | 21 | 0 | — |
| `E3.statements` | E3 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E3.slice_transactions` | E3 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `E3.opens` | E3 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E3.prepares` | E3 | B3 | `marginal_slope` | `counts_deep` | 0 | 0 | 0 | — |
| `E4.configuration_reads` | E4 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E4.meminfo_opens` | E4 | B3 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `E4.static_opens` | E4 | B3 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E4.process_reads` | E4 | B3 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `E5.file_opens` | E5 | B1, B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E5.spawns` | E5 | B1, B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E5.run_file_opens` | E5 | B1, B2 | `per_run` | `counts_fast` | ≤ 4 | 2 | 0 | — |
| `E5.run_spawns` | E5 | B1, B2 | `per_run` | `counts_fast` | 1 | 1 | 0 | — |
| `E5.formatting_off` | E5 | B1, B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E6.transactions` | E6 | B1, B2 | `marginal_slope` | `counts_fast` | 0 (ADR 0142's contract for a key one Run uses, or Runs of one engine share) | 0 | 0 | — |
| `E6.undelegated_transactions` | E6 | B1 | `marginal_slope` | `counts_fast` | ≤ 3 per attempt beside a Run's own and its origins' transactions (`E6.run_transactions` ≤ 3 per Run, `E6.origin_transactions` ≤ 3 per origin): ADR 0140's cap of 3 transactions on the file per attempt (owner, 2026-11-17 and 2026-11-29) | 3 | 0 | — |
| `E6.delegations` | E6 | B1 | `per_run` | `counts_fast` | 1 | 1 | 0 | — |
| `E6.delegation_transactions` | E6 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | 0 | — |
| `E6.run_transactions` | E6 | B1 | `per_run` | `counts_fast` | ≤ 4, approved by the owner on 2026-11-22 (#1899's pull request): the file's open (2), the stop's withdrawal of the Run's waiters and its idle Delegation given back, 3 at `politeness.delegation: false`, which takes none | 4 | 0 | — |
| `E6.origin_transactions` | E6 | B1 | `per_origin` | `counts_fast` | ≤ 3, approved by the owner on 2026-11-22 (#1899's pull request): the copy read and, once fetched, written (2, `two_origins` 4 over its 2 origins), and at `politeness.delegation: false` the Crawl-delay read outside a Delegation, whether or not it changed the row (3) | 3 | 0 | — |
| `E6.shared_transactions` | E6 | B1 | `marginal_slope` | `counts_fast` | ≤ 3: ADR 0140's one cap of 3 transactions on the file per attempt (owner, 2026-11-17), which replaced ADR 0142's at most 2 on a key engines share | 2.924 | 0 | — |
| `E6.opens` | E6 | B1, B2 | `marginal_slope` | `counts_deep` | 0 | 0 | 0 | — |
| `E6.script_sends` | E6 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E6.robots_parses` | E6 | B1 | `per_origin` | `counts_fast` | 1 | 1 | 0 | — |
| `E6.robots_reads` | E6 | B1 | `per_origin` | `counts_fast` | 1 | 1 | 0 | — |
| `E6.off_work` | E6 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `E6.private_transactions` | E6 | B1 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |

### Telemetry and measured rows

Ratcheted and trend rows (`tier = "telemetry"`) tracked pre-`0.1.0`.

| Row | Path | Family | Scaling | Runs at | Contract | Today | Tolerance | Exception |
|---|---|---|---|---|---|---|---|---|
| `F1.bytes_allocated` | F1 | perf | `marginal_slope` | `perf` | ≤ 2 (ADR 0134) | 234.45 | 0 | X3 |
| `F1.analysis_handoffs.handler` | F1 | B1 | `marginal_slope` | `counts_fast` | one per read of the kept tree | 2 | 0 | — |
| `F1.host_cache_entries` | F1 | B4 | `per_run` | `counts_fast` | ≤ 1,024 (`filter_lists.host_cache`) | 1024 | 0 | — |
| `F1.host_cache_bytes` | F1 | B4 | `per_run` | `counts_fast` | reported, then a ceiling from spec #2164's measured figure | 705536 (689 KiB at 1,024 hosts, under 16 MiB, so the default bound stays 1,024) | 0 | — |
| `F1.clean_up_instructions` | F1 | B4 | `marginal_slope` | `counts_deep` | at most 40 % of spec #2164's base, which is this row's first figure (#2191) | 887064.563 | 0.5 % | — |
| `F1.selector_compilation_instructions` | F1 | B4 | `per_run` | `counts_deep` | no cap (ratchet) | 118302 | 0.5 % | — |
| `F1.generic_set_instructions` | F1 | B4 | `per_run` | `counts_deep` | no cap (ratchet) | 11088372 | 0.5 % | — |
| `C2.closed_root_commands` | C2 | B2 | `marginal_slope` | `counts_fast` | ≤ 3 | not run yet (#726) | 0 | — |
| `C2.live_view_commands` | C2 | B2 | `marginal_slope` | `counts_fast` | no cap (ratchet) | not run yet (#1683) | 0 | — |
| `E1.handled_page_wire_share` | E1 | B1 | `marginal_slope` | `counts_deep` | no cap (the owner reads it) | 11.524 | 0.5 % | — |
| `C5.cache_lookups` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | not run yet (#796) | 0 | — |
| `C5.cache_file_opens` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | not run yet (#796) | 0 | — |
| `C5.cache_body_writes` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | not run yet (#796) | 0 | — |
| `C5.body_reads` | C5 | B2 | `marginal_slope` | `counts_fast` | 1 | not run yet (#1291) | 0 | — |
| `C5.charset_refetches` | C5 | B2 | `marginal_slope` | `counts_fast` | ≤ 1 | not run yet (#1783) | 0 | — |
| `C5.pauses_at_defaults` | C5 | B2 | `marginal_slope` | `counts_fast` | no cap: a Filter list is a rule, and this path's contract counts per paused request | not run yet (#1895); read in the code, not run: 1 per request and 1 more per document | 0 | — |
| `C7.hop_pages_opened` | C7 | B2 | `marginal_slope` | `counts_fast` | set by the rule of where `auto` sends its HTTP from | not run yet (#2294); read in the code, not run: 1 | 0 | — |
| `C7.hop_commands` | C7 | B2 | `marginal_slope` | `counts_fast` | set by the same rule | not run yet (#2294); read in the code, not run: 17 with a window, 18 headless | 0 | — |
| `C7.hop_pauses` | C7 | B2 | `marginal_slope` | `counts_fast` | set by the same rule | not run yet (#2294); read in the code, not run: 2 | 0 | — |
| `E4.cpu_stat_opens` | E4 | B3 | `marginal_slope` | `counts_fast` | ≤ 1 | not run yet (#1306) | 0 | — |
| `F2.effect_syncs` | F2 | B1 | `marginal_slope` | `counts_fast` | 1 | not run yet (#1550) | 0 | — |
| `F5.messages_no_hook` | F5 | B1 | `marginal_slope` | `counts_fast` | 0 | not run yet (#1481) | 0 | — |
| `F5.calls` | F5 | B1 | `marginal_slope` | `counts_fast` | 1 each | not run yet (#1481) | 0 | — |
| `F5.builds` | F5 | B1 | `marginal_slope` | `counts_fast` | 0 | not run yet (#1481) | 0 | — |
| `F6.opens` | F6 | B1 | `marginal_slope` | `counts_fast` | 0 | not run yet (#1121) | 0 | — |
| `F6.transactions` | F6 | B1 | `marginal_slope` | `counts_fast` | 1 | not run yet (#1121) | 0 | — |
| `F6.writer_reads` | F6 | B1 | `marginal_slope` | `counts_fast` | 0 | not run yet (#1121) | 0 | — |
| `C6.file_opens` | C6 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C6.compilations` | C6 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C6.spawns` | C6 | B2 | `marginal_slope` | `counts_fast` | 0 | 0 | 0 | — |
| `C6.acknowledgements` | C6 | B2 | `marginal_slope` | `counts_fast` | 1 | 1 | 0 | — |
| `C6.seals` | C6 | B2 | `marginal_slope` | `counts_fast` | 1 | not run yet (#1646) | 0 | — |
| `drift.reference` | meta | perf | `marginal_slope` | `perf` | ≤ 1.10 (#1577's tuned build, then each release tag), or a figure's `[[accepted]]` value in `ci/perf-reference.toml` (ADR 0140's note of 2026-11-13) | pinned at `5d900125e`, #1577's tuned build (`ci/perf-reference.toml`, #2281); first compared on #2281's full gate | 0 | X40 |
| `frontier.heap_per_url` | meta | perf | `marginal_slope` | `perf` | ≤ 8 (ADR 0134) | 5.24 (#2169, with the batch's visits memory holds until they are written; 4.14 without memory) | 0 | — |
| `frontier.heap_growth_per_url` | meta | perf | `marginal_slope` | `perf` | ≤ 8 (ADR 0142) | 0.02 (#2169) | 0 | — |
| `frontier.heap_before_spill` | meta | perf | `marginal_slope` | `perf` | ≤ 95 (ADR 0142) | 85.89 (#2169) | 0 | — |
| `run_state.heap_past_spill` | meta | perf | `marginal_slope` | `perf` | ≤ 110 (ADR 0142: the budget + 10 %) | 101.49 (#2169) | 0 | — |
| `frontier.admission_ns_per_url` | meta | perf | `marginal_slope` | `perf` | none until the owner sets one (#2318) | Foxhound 22,649 and 10,377 at 1,000,000 (peak 84.08 MiB, held 64.27 MiB, 1,584,897 spilled lookups), 23,109 and 8,062 at 10,000,000 (peak 94.52 MiB, held 64.45 MiB, 37,607,515); Spider `disk` on 132,088 and 123,417, then 134,742 and 132,837 (peak 37.67 MiB); `disk` off 501 and 476, then 762 and 737 (peak 672.08 MiB); one run per cell, 1-minute load 3 to 45 on the gate host | 0 | — |
| `coverage.project` | meta | perf | `marginal_slope` | `perf` | none: a ratchet (ADR 0072) | 88.61 % | 0.5 % | — |

### Exceptions

Dated gaps between today's code and ADR 0140 contracts. Each expires automatically unless removed or extended by the owner.

| ID | Rule | Path | Reason | Owner | Expires | Removed by |
|---|---|---|---|---|---|---|
| X1 | `F1.selector_compilations` | F1 | since #1910 a crawl request's own document is parsed once, its readers of the untouched page (refresh, `<base>`, AI-use signals, links, fields, the Page check with `noindex`, `rel=canonical` and the Page signature, which consumes the tree) built once per Run (`goodfetch-fetch-tier/src/untouched.rs`), so B1's code-free cells parse 1 a page, 7 before, and since #1911 a Run whose readers need no tree (no Page signature, so `frontier.learning: false`, no `XPath` field, every selector one lol-html reads) reads a document whose tree its streaming pass vouches for with no parse and no selector compiled for it (`goodfetch-extractor/src/stream.rs`), so B1's `learning_off` cell parses 0 a page; since #1912 every selector, regular expression and glob compiles once for the engine, kept in its bounded cache (`goodfetch-counted-work/src/compiled.rs`), the Clean-up rules' keyed by their digest too, and the engine's own (the untouched page's readers', the main-content step's, a handler's markup waits') as the crawl starts, so no code-free cell compiles any a page, 4 before; since #1918 a page whose Run has a handler keeps its untouched tree for the attempt, one owner task of the Run's lending it to each of the handler's reads on the CPU pool through a bounded channel (`goodfetch-page/src/kept_tree.rs`), so its served calls, `crawl_request.links` and navigation for a selector the Run did not ask for read that tree and `page.formats` reads a copy of it, and the worst cell, `document_tier_handler`, parses 1 a page, 3 before, with one copy a page for its Page signature (`F1.tree_copies`, 0 before); it compiles 0.077 a page, 8 before: the handler's own `h1`, once for the engine at its first wait, as no Run knows a handler's selectors before it names them; since #1913 the main-content step takes the page's tree, dom-smoothie through `with_document`, so the Page signature runs its Run's chosen Extractor once on the untouched tree with no parse and no copy of its own (`F1.readability_runs` at its contract, 1 a page, none under `frontier.learning: false`), and a read of the main content after the Clean-up rules reads the clean-up's tree with one copy for the landmarks fallback (`F1.tree_copies`), and since #1916 rs-trafilatura reads that tree too, through its vendored fork's document entry (`vendor/rs-trafilatura`, on this workspace's `dom_query`), so `content.extractor = trafilatura` adds no parse; the clean-up removes in place on one tree since #1912, and since #1909's demand plan runs for no request that reads nothing of it; since #1914 every format reads that one tree (`goodfetch-extractor/src/formats.rs`): its shadow roots composed in place, tables, structured data, contacts, images and media read it with `dom_query`, full Markdown, text, "fit" and the main content's Markdown walk it (htmd's converter, built once, reads it walked into an rcdom tree), and it is serialized only for `html.cleaned` the rules changed, so one formats read parses the page once with every format asked (`formats::tests::tree`), 6 before with every format on a page the rules change; since #2189 a code-free crawl that asks for a format reads its formats in its page's one hand-off, on a copy of the tree its untouched readers parsed, before the Page signature takes the tree as served (`goodfetch-page/src/pages/served_formats.rs`), so B4 parses 1 a page, 2 before, and `F1.parses` keeps no gap under this Exception; since #1917 the gate's use signals on a handler's navigation read a document whose markup names one in one streaming pass of the untouched readers' parsed selectors, and parse it only when the pass cannot vouch for its tree (`goodfetch-fetch-tier/src/untouched.rs`, `markup_use_signals`), and a browser page's `page.formats` read runs one formats read of its one serialization, with the runner's hidden selectors, parsing it once (`goodfetch-page` `clean_up::tests`). #1914 to #1918 move the rest onto the Page analysis | Jean-Baptiste Manillier | 2027-01-30 | no ticket: #2189 closed the parse gap, and a handler's own selectors still compile once for the engine at its first wait; the owner chooses a ticket or a changed Contract at #1932 or at the notice 21 days before the date (ADR 0140's note of 2026-11-10; #2453), whichever comes first |
| X3 | `F1.bytes_allocated` | F1 | 234.45 bytes allocated per body byte against ADR 0134's 2 | Jean-Baptiste Manillier | 2027-01-30 | #2289 names its ticket or the reason it stays; if it stays, as X1 |
| X4 | `F2.transactions`, `F2.syncs` | F2 | 3.385 commits (the handler's cell; 2.385 at concurrency 1, 1.539 at 16) and 2.385 fsyncs (`full`; the handler's cell and concurrency 1, 31 over 13; 1.539 at 16, 1.308 in the `durability_fast` cell) per page on B1 since #1886 (#2592) counted the Run index's 11 syncs a Run, which were on disk before it (1.539, 20 over 13, 0.693 at 16 and 0.462 in the `durability_fast` cell, before it) since #2117 folded the run file's own syncs into the commits it acknowledges: a new file's switch to WAL syncs its journal once, its opening commits its tables unsynced, a crawl's start declares the deferred charges' bound, the seeds' keying and the intake's close defer, and a clean stop syncs its last write and runs no `TRUNCATE` checkpoint, the run file's own syncs going from 12 a Run to 4 (its switch's 2, its start, its end) and the audit log's from 6 to 3 (its switch's 2 and its grouped entries; 2.385 fsyncs before, 0.924 in the `durability_fast` cell, since #2110 grouped the Run's audit log entries and left its Usage ledger unwritten without a Limit, its connections closing without a checkpoint (the `durability_fast` cell, the Run's own syncs alone, from 25 to 12 a Run; 3.385 fsyncs since #1926 synced each group once and left an attempt's claim, a handler's `learn` and enqueue, a hop's check-and-set and the per-domain queues' journal unsynced; 3.462 and 5.308 once an attempt's outcome became one job with #1925, 5.539 and 7.385 once a page's claim became one with #1924, 7.539 and 9.385 after #1922's run-file settings, 9.385 and 11.231 on its first measure): a code-free attempt takes 2 jobs, its claim and its outcome, and one sync, its outcome's; the rest is the Run's own: its jobs (its start, its seeds' keying, its intake's close, its end, 4 over 13 attempts at concurrency 1, and the synced commit declaring its deferred charges' bound) and its other files' syncs, its audit log's and Usage ledger's, 25 a Run before #2110 and 6 since (the audit log's creation in the benchmark's new home and its one grouped commit of the Run's switched-off controls; the ledger's none without a Limit, and one per Slice taken and one to give them back with one), the run file's open and end making the `durability_fast` cell's other 6, with the jobs of their own the spec keeps (a followed redirect's check-and-set, a handler's `learn` and a program's enqueue, which the handler's cell adds per page); reads left the writer with #1923 (`F2.writer_reads` 0). Since #2117 the floor is what a guarantee needs: at concurrency 1 each of the 13 outcomes syncs alone, 1 per attempt by itself, and the Run adds 7 a guarantee keeps (the run file's switch to WAL, 2, its start and its end; the audit log's switch, 2, and its entries) and the Run index's 11 (its switch to WAL, 2, and 9 WAL syncs), so the row cannot reach 1 there without the outcomes or those 7 syncing less | Jean-Baptiste Manillier | 2027-01-30 | no ticket: spec #2138 keeps the gap; the owner chooses as for X1 |
| X5 | `F2.configuration_reads` | F2, F3, F4 | a Run reads the settings files once, as it is admitted, but the engine reads them once more as it starts, for its snapshot of the machine's settings, which its managed Limits read first (ADR 0140; `goodfetch-engine/src/engine.rs`, `write_managed`), and B1's one Run per engine counts that read as the Run's: 2 a Run | Jean-Baptiste Manillier | 2027-01-30 | no ticket: the owner chooses whether an engine's start read is counted as a Run's |
| X11 | `C3.script_sends`, `C3.check_commands` | C3 | every check sends `check.js`'s 9,631 bytes (`goodfetch-page/src/guard.rs:205`) | Jean-Baptiste Manillier | 2027-01-30 | #1893 |
| X12 | `C4.compilations`, `C4.provenance_entries` | C4 | the Page check compiles its globs per judgment (`recovery.rs:182`); a Consent prompt's outcome writes a Provenance entry of its own beside the built-in detector's (`consent.rs:534`). `C4.detection_reads` left X12 with #3239 at its Contract (`≤ 2`, Today `2`: the Consent prompt runner's start per document and `recovery`'s one composed read) | Jean-Baptiste Manillier | 2027-01-30 | #3240 |
| X17 | `C7.pool_walks` | C7 | each page opened in the browser pool but a browser's first walks its browser again (`goodfetch-page/src/pool.rs:590`), which B2's pool cell reaches: `C7.pool_walks` reads 0.667 there, 2 walks for 3 pages (#2177; `E4.pool_walks` until ADR 0143); that walk is a blocking task per page opened (`pool.rs:586`, the audit #1882's E4-4); #1889 took E4's rows out, each at its contract | Jean-Baptiste Manillier | 2027-01-30 | #2179 of spec #2139 |
| X18 | `C5.fetch_messages_no_rule` | C5 | every page pauses every request for the egress check, the domain policy and the relay's 407 (`goodfetch-page/src/interception.rs:576`, `:1084`); those are security guarantees of ADRs 0014 and 0017 until the relay enforces them | Jean-Baptiste Manillier | 2027-01-30 | #1895 |
| X20 | ADR 0071's +5 % comparison and ADR 0134's ceilings | all | `GATING` is `Informational` (ADR 0134): a waiver, which ends at #1933's merge or on this date, whichever comes first (extended by the owner on 2026-11-10, grilling of G-09, Qc: #1577's pull request merged on 2026-11-07 and the ceilings wait for #1932) | Jean-Baptiste Manillier | 2027-01-30 | #1933 |
| X21 | `C1.encodes` | C1 | a typed command's params are serialized to a `serde_json::Value` before the driver frames the command, two encodes of each (`goodfetch-cdp/src/connection.rs:282`, `:415`); found by B2's first measure (#1861's Decision 3) | Jean-Baptiste Manillier | 2027-01-30 | #2071 |
| X31 | work no row counts yet | C1 | found by the audit #1884 (2026-11-03), case IDs as in its pull request: each answer is parsed into a `serde_json::Value` and walked again into its typed returns, and a read's caller converts it a third time (C1-1, `goodfetch-cdp/src/connection.rs:484`, `:357`, `goodfetch-page/src/recovery.rs:278`) | Jean-Baptiste Manillier | 2027-01-30 | #2071 |
| X32 | work no row counts yet | C2 | found by the audit #1884 (2026-11-03): every read sends its whole function's source, copied twice in Rust first, the links read's 7,912 bytes among them (C2-1, `goodfetch-page/src/driver.rs:1522`, `driver/world.rs:18`); `Pages::read` copies the Session's lifted rules and the main frame's cosmetic rules on every read and sends each applied selector with it (C2-2, `goodfetch-page/src/hiding.rs:318`, `:326`, `pages.rs:967`); a page function's `evaluate` in the isolated world makes the world every time, and each `wait_for_function` interval sends `walk.js`'s 6,289 bytes again (C2-4, `driver.rs:1585`, `:1596`) | Jean-Baptiste Manillier | 2027-01-30 | #1892 |
| X33 | work no row counts yet | C3 | found by the audit #1884 (2026-11-03): the guard's world is cleared only after a failed command, so the first check in a new document fails and sends `check.js` again (C3-1, `goodfetch-page/src/driver.rs:1154`, `:1184`, `guard.rs:221`); each check of a wait makes an isolated world (C3-2, `driver.rs:1511` from `guard.rs:543`); a check that finds its target hidden copies every applied hiding rule and sends them all (C3-3, `hiding.rs:317`, `:434`); every page call copies its `OpenPage`, and each attempt and wait check copies the `PageDriver` (C3-4, `sessions.rs:924`, `driver.rs:1641`); a click sends `disarm.js`, a picked fill `set_value.js` and a press its own function's source beside `check.js` (C3-5, `guard.rs:379`, `:427`, `:370`) | Jean-Baptiste Manillier | 2027-01-30 | #1893 |
| X34 | work no row counts yet | C4 | found by the audit #1884 (2026-11-03): each detection read and the Consent runner's start make a world of their own (C4-2, `driver.rs:1522`, `consent.rs:376`); the Consent runner adds its binding again in every document and spawns a task per frame navigation (C4-3, `consent.rs:394`, `:282`); live hiding refreshes each document 3 times, each with a world, a read and a rule lookup, spawning 4 tasks (C4-4, `hiding.rs:289`, `:302`, `:222`, `:247`); a domain whose Filter lists were learned off writes a second Provenance entry on every navigation (C4-5, `pages/blocking_off.rs:90`); the Block markers' list is rebuilt, sorted and encoded per navigation from a constant table (C4-6, `goodfetch-collie/src/block_detection.rs:93`). C4-1 left X34 with #3239 (`document.characterSet` is read inside `recovery`'s composed read with no separate `Runtime.evaluate`) | Jean-Baptiste Manillier | 2027-01-30 | #3240 |
| X35 | work no row counts yet | C5 | found by the audit #1884 (2026-11-03): a paused request, a paused response or a `Fetch.authRequired` whose verdict waits for the navigation gate or a Permit gets a task of its own, every other being answered by the Page's reader since #2269 (C5-1, `goodfetch-page/src/interception/pipeline.rs`'s `request_waits`, `response_waits`, `authentication_waits`); a route's settled request spawns a watcher (C5-2, `pipeline.rs:822`); every service worker request appends a Run-trace entry, allowed or not, its task gone since #2269 (C5-3, `pipeline.rs`'s `trace_service_worker`); a request's URL is parsed 3 to 4 times, the egress check's parse thrown away (C5-5, `interception/steps.rs:124`, `pipeline.rs:1032`, `:1086`, `interception.rs:226`); `proxy.bypass` is parsed again per hop and per document response (C5-6, `proxy/bypass.rs:15`); a route's `fetch` rebuilds the Run's response limits and encodes its body to Base64 twice (C5-7, `pipeline.rs:710`, `:752`, `:1820`); a request to a relay-terminated host sends one `Network.getCookies` more (C5-8, `pipeline.rs:1039`); a Borrowed browser, and a launched Session no egress relay is under (#2435), looks up each paused request's host with no reuse, a change ADR 0056's rebinding check governs (C5-9, `goodfetch-engine/src/http_client.rs`'s `lookup`; `goodfetch-page/src/sessions.rs`'s `open_in_interception`); a Filter-list block encodes its details twice for an error then dropped (C5-10, `pipeline.rs:1646`) | Jean-Baptiste Manillier | 2027-01-30 | #1895 |
| X40 | `drift.reference` | F2 | two figures of `goodfetch-frontier`'s enqueue bench sit over 1.10 times the pinned reference `5d900125e`, measured on #3326's head `29485a1b6`: `frontier::enqueue/hundred_thousand_urls` 765474 global-maximum bytes (reference 659708) and 471291982 total bytes (391467115). The eight admission and staging figures measured with them came back within 1.10 on #3326's full gate of 2026-11-24, and their entries left. Each is held to its measured figure by an `[[accepted]]` entry in `ci/perf-reference.toml`; the coordinator's decision of 2026-11-23 under the register's rule of 2026-11-21 | Jean-Baptiste Manillier | 2027-01-30 | #3488 |
| X41 | `E1.instructions`, `E1.instructions_large`, `E1.allocations`, `E1.bytes_allocated` | E1 | eight cells of B3 read over their rows' limits under `just counts --valgrind` on `main`'s tip `7e293ce5d`, measured for #3326, whose head `60a121f76` reads the same within 0.4 %: in the stdio cells `default` and `log_off`, `E1.instructions` 15245.64 and 15261.74 per message (limit 14950.05) and `E1.bytes_allocated` 2189.88 in both (limit 2092.41), from a change on `main` not yet found; in the cell `websocket`, which #2361 added and held to the stdio limits, leaving a figure above them to the owner, `E1.instructions` 24129.31, `E1.instructions_large` 1588883.2 (limit 1053425.29), `E1.allocations` 11.34 (limit 9.47) and `E1.bytes_allocated` 2337.88. Each cell is held to the higher of the two heads' figures by a temporary cell part of its row's Today, which this Exception alone allows; no other cell's limit and no Contract changes. The coordinator's decision of 2026-11-23 under the register's rule of 2026-11-21 | Jean-Baptiste Manillier | 2027-01-30 | #3628 removes the `default` and `log_off` parts; #3629 removes the `websocket` parts |

<!-- xtask codegen: end -->

### Rules

- **"Runs at" names one of three execution tiers:** `counts_fast` (in-memory deterministic `CountedWork` and `CountingVfs` invariants), `counts_deep` (Callgrind/DHAT/`strace` checks), or `perf` (`xtask perf` ceilings, drift reference, and weekly coverage). In a `/implement-spec` run, counts run in a full gate only when the owner asks for it with `just merge <number> --full` ([Checks by role](docs/testing/checks-by-role.md)).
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
- **No gate is informational without an owner and an expiry.** A waiver names its figures, its owner and a date or a named merge, and the gate blocks again by itself when it ends (ADR 0134, as ADR 0140 amends it).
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
