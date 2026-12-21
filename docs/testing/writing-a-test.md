## Writing a test

- **One behaviour per test, through the interface.** Several assertions are fine when they check that one behaviour.
- **Arrange, act, assert, in that order, with one act.**
- **No branch or loop computes an expected value.** Expected values come from a literal, the spec or the Proving ground's oracle.
  _Why:_ an expected value computed the way the code computes it can never disagree with the code.
- **Assert a failure on its Error code, never on its message text.**
  _Why:_ Error codes are the contract (ADR 0038); messages change freely.
- **Every test creates its own data.** No test reads another test's data or depends on test order.
  - One exception: a fixture workspace that a fixed setup function makes once per nextest run and stress iteration, which no test changes and each test copies before use (`Workspace::made_once_per_run` in `xtask`'s tests). `xtask codegen`'s tests read their generated fixtures this way.
  _Why:_ the setups generate the same tree for every test that reads it, and generating it once per setup takes about 80 CPU-seconds and 20 seconds of wall time off each run of the codegen tests.
- **Names state the behaviour in glossary terms**, never `_Avoid_` terms:
  - Rust: `resumed_run_never_repeats_an_effect`, with no `test_` prefix.
  - Python: `test_resumed_run_never_repeats_an_effect`.
  - TypeScript: `describe("<interface under test>")` with `test("resumed run never repeats an Effect")`, at most two `describe` levels.
  - No `should`, no issue numbers, no `it_works`.
  - Integration-test modules and files are named by behaviour area (`tests/it/resume.rs`), not by source file.
- **Every case of a parameterized test has a name:** rstest's `#[case::name]` in Rust, Vitest's `test.for` with the name in the title, pytest's `parametrize` with an `id` per case. Never loop over cases inside one test.
  _Why:_ a loop stops at the first failing case and hides the others; rstest makes each case its own nextest test.
- **No mocking of owned code:**
  - `cargo-deny` denies `mockall`, `mockito`, `wiremock`, `faux` and `mry`;
  - oxlint's `vitest/no-restricted-vi-methods` refuses at least `vi.mock`, `vi.doMock`, `vi.importMock`, `vi.mockObject`, `vi.spyOn`, `vi.stubGlobal` and `vi.stubEnv`;
  - ruff's `TID251` bans `unittest.mock`, `pytest.MonkeyPatch` and `_pytest.monkeypatch`, the module `pytest.MonkeyPatch` is imported from;
  - pytest-mock is in no dependency group (CI checks `uv.lock`), and the test-support pytest plugin fails the collection of any test that requests `monkeypatch` or `mocker`, directly or through another fixture. A third-party plugin fixture that uses `monkeypatch` therefore cannot be adopted.

  _Why:_ a mocked collaborator ties the test to the implementation.
- **The TypeScript and Python SDKs read their environment from a map an option can replace**, defaulting to the process's own. Tests pass the map instead of patching the environment.
  _Why:_ a patched environment leaks between tests and hides what a call depends on.
- **Tests keep zero runner-level or silent retries** (outside the audited `1×` targeted retry of `1..=2` isolated failures in a `t2-suite` sub-block; [Flaky tests and Live checks](flaky-tests-and-live-checks.md)). A flaky test is quarantined the same day, with an issue, and blocks its milestone and every release.
  _Why:_ a retry turns a real race into a green run, and people stop trusting red ones.
- **Cross-OS process, browser, shell, and sanitizer invariants:** read [Cross-OS traps](cross-os-traps.md) before writing tests or helpers that clear environments, spawn `.cmd`/browsers, touch macOS paths/Bash, or enforce Linux rlimits under `AddressSanitizer`.
