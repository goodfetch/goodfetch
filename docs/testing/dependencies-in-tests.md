## Dependencies in tests

A module is tested according to the kind of dependency it has, using the four categories of `codebase-design`:

- **In-process** (pure logic: URL normalization, robots, frontier rules, extraction, run-state rules): through the module's interface; `proptest` for parsers.
- **Local-substitutable** (a real local stand-in exists): SQLite in a temporary file; a real Chromium (the Goodfetch build of ADR 0035) against Proving ground pages served locally. CDP is never mocked ad hoc: JS, DOM, guard, and browser-semantics tests run against pinned real Chrome for Testing, while pure CDP wire-framing, transport-disconnect, and `B2` microbenchmark paths use the shared Certified stand-in `CertifiedFakeCdp` proved against real Chromium by the dual-target CDP conformance suite (`goodfetch-conformance`, spec `#4190`, `D5`).
  _Why:_ an uncertified fake browser lets tests pass where a real one fails, which is the false success ADR 0025 measures.
- **Remote but owned** (Goodfetch's own processes across a boundary: sink processes, process Plugins, the Daemon): the logic is tested through an in-memory adapter of the protocol and, for several hosts, in the [Simulation](simulation-model-checking-and-crash-testing.md#simulation), and the real processes through the conformance suites.
- **True external** (model providers, CAPTCHA services): a stand-in adapter. For Model providers, the Scripted model in-process, Model recordings replayed by `httpmock` at the adapter's base URL (matched on the body, secrets removed by an allowlist), and the Proving ground's Fake model end to end; no test calls a live model ([AI features and agent skills](ai-features-and-agent-skills.md), ADR 0065).
- **An `httpmock` test binds a socket, so it sits in `tests/it`**, never among the unit tests ([The three suites](suites-commands-and-time-budgets.md#the-three-suites)).

How each dependency is injected is in [Injection and determinism](injection-and-determinism.md).

### Governed test-seam allowlist

Every permitted test-only seam in production crates and every shared Certified stand-in is listed below and enforced by `xtask test-seams` in `just lint` (spec `#4190`). Any unlisted `*_for_test` function in a production crate or any uncertified scripted-browser call fails `just lint`.

| Seam | File | Kind | Rationale |
|---|---|---|---|
| `CertifiedFakeCdp` | `crates/goodfetch-test-support/src/certified_fake_cdp.rs` | Certified stand-in | Dual-target CDP conformance-proved stand-in for pure CDP framing, transport disconnects, and `B2` microbenchmarks (`D5`). |
| `write_for_test` | `crates/goodfetch-engine/src/mask.rs` | `#[cfg(test)]` production seam | Holds the `Mask` write lock in panic-interruption tests (ADR 0148). |
| `lock_for_test` | `crates/goodfetch-engine/src/ledger/charging/live.rs` | `#[cfg(test)]` production seam | Holds the charging lock in panic-interruption tests (ADR 0148). |

### Transitional ScriptedBrowsers freeze list

Frozen pending migration to real Chrome for Testing (`#4224`) and cutover to `CertifiedFakeCdp` (`#4225`). No new file may be added here; each migrated file is removed from this list so uncertified scripted usage cannot return.

- `crates/goodfetch-page/src/cdp/launch.rs`
- `crates/goodfetch-page/src/cdp/import.rs`
- `crates/goodfetch-page/src/lib.rs`
- `crates/goodfetch-page/src/sessions/tests.rs`
- `crates/goodfetch-page/benches/session.rs`
- `crates/goodfetch-page/tests/it/borrow.rs`
- `crates/goodfetch-page/tests/it/cdp_session.rs`
- `crates/goodfetch-page/tests/it/code_sources.rs`
- `crates/goodfetch-page/tests/it/gesture_input.rs`
- `crates/goodfetch-page/tests/it/human_pause.rs`
- `crates/goodfetch-page/tests/it/input_no_target.rs`
- `crates/goodfetch-page/tests/it/lending.rs`
- `crates/goodfetch-page/tests/it/page_events_lost.rs`
- `crates/goodfetch-page/tests/it/profile_directory.rs`
- `crates/goodfetch-page/tests/it/recovery_consent.rs`
- `crates/goodfetch-page/tests/it/root_events_lost.rs`
- `crates/goodfetch-page/tests/it/run_only_imports.rs`
- `crates/goodfetch-page/tests/it/saved_identities.rs`
- `crates/goodfetch-page/tests/it/secrets_and_auth.rs`
- `crates/goodfetch-page/tests/it/turns.rs`
- `crates/goodfetch-page/tests/it/wall_allowance.rs`
