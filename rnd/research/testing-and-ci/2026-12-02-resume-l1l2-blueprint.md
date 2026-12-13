# Architectural Blueprint — Modular Resumable Execution (Level 1 + Level 2) Across All Tiers & ADR 0064/0135 Stress Amendments

Audited against branches `spec/4300` (`466101d767`) and `spec/4360` (`00ad700c21`, noting `spec/4300` has `54078629db` + `466101d767` not yet merged into `spec/4360`).

---

## 1. Level 1 — Sub-Block Caching & Signed `content_key` Across ALL Tiers

### 1.1 Logical Sub-Block Decomposition (Decouple Cache Key from Positional Chunking)
Today `dag_exec.rs` batches Rust crates into positional `chunk-1..N` (`rust_crates.chunks(t2_chunk_size)`), which shifts whenever membership changes. **Level 1 MUST key and persist artifacts by canonical logical sub-block ID, while `dag_exec` still batches *uncached* Rust sub-blocks into `t2_chunk_size` chunks for execution speed and fail-fast.**

| Tier / Step | Canonical `subblock_id` | Execution Batching | Order-Seed Policy |
|---|---|---|---|
| `T1` `quick` | `nextest:<crate>`, `vitest:<pkg>`, `pytest:<pkg>` | Rust uncached crates run via single `GOODFETCH_QUICK_PACKAGES` `--workspace` quick-target build; TS/Py per-package or single invocation | Rust: seedless (cross-commit). TS/Py in `Form::Quick`: includes `GOODFETCH_ORDER_SEED` (same-tree resume only) |
| `T2` `t2-suite` | `nextest:<crate>`, `rustdoc:<crate>`, `vitest:<pkg>`, `playwright:<pkg>`, `pytest:<pkg>`, `vitest::unowned`, `playwright::unowned`, `pytest::unowned` | Filter `rust_crates` against L1 cache -> chunk *only* `missing_crates` into batches of `t2_chunk_size`; doctests run *only* on uncached library crates; non-Rust DAG runs *only* uncached packages | Rust/doctests: seedless (cross-commit). TS/Py in `Form::T2` (outside Release): seedless per `P12`/`N7` (cross-commit!) |
| `T3` `pre-merge` (`Form::All`) | Same as `t2-suite` (with `nextest_profile=ci`, `unreferenced=reject`, `features-audit` records) | Same filter-then-chunk; also caches per-crate `insta-refs.txt` + `test-records/` + `docs-samples-counts/` side-fragments | Rust/doctests: seedless (cross-commit unless `GOODFETCH_GATE_FULL=1` / `--no-resume` / `Layer::Release`). TS/Py: includes `GOODFETCH_ORDER_SEED` (same-tree resume; fresh on tree change) |
| `T3` `just t3-run` | Functional: `t3-nextest:<crate>` (`-P t3` excl. `soak::`), `t3-docker:<crate>` (`-P container`), `t3-vitest:<pkg>`, `t3-playwright:<pkg>`, `t3-pytest:<pkg>`, `t3-journeys:<runner>`, `t3-conformance:<runner>`, `t3-visual`, `t3-lint-docs`, `stress:t3:<runner>:<member>` | Same filter-then-chunk; restores `target/t3-junit/<phase>/` for `junit-scan` + `triage-from-junit` | Functional Rust/Docker/Journeys/Conformance: content-keyed (cross-commit unless `--no-resume`). Non-deterministic/metrology (`counts-deep`, `perf`, `daemon-soak`, `fuzz-32`, `swarm-dst-proptest`, `constrained-shuffled`): **same-commit `(head, host_tag, mode, phase)` checkpoint ONLY** — NEVER reused across commits |
| `smoke-journeys` | `smoke:nextest`, `smoke:vitest`, `smoke:pytest` (N2 `GOODFETCH_T2_SMOKE_EVIDENCE` already omits vitest/pytest when proven by `t2-suite`) | Per-runner `selection.tsv` slices | `smoke:nextest` cross-commit; `smoke:vitest`/`smoke:pytest` cross-commit in `T2` (P12), seeded in `All`/`Release` |
| `stress` | `stress:<tier>:<runner>:<member>` | Filter selected tests by L1 cache before invoking `just _repeat`; partial red runs continue using `EarnedPasses` + L2 journal | `nextest` cross-commit when `(member inputs, selection)` unchanged; shuffled runners include `GOODFETCH_ORDER_SEED` |

**Bypass rules (fail-closed):** `GOODFETCH_GATE_FULL=1`, `--no-resume`, `Layer::Release`, `--observe-t2` / `Status::Waived` NEVER read or write cross-commit L1 entries (mirroring `docs_axe::CachePolicy`). Same-commit L1+L2 resume stays active on `t3-run` unless `--no-resume` is passed.

### 1.2 Exact `content_key` Formula (Zero False Positives Even on a NEW Commit)
`content_key = hex(SHA-256(domain || length-prefixed canonical fields))` with domain `"goodfetch-subblock-v1\n"`. Every path hash reads committed git OIDs (`git rev-parse <head>:<path>`) on a verified clean `HEAD` (never mtimes).

1. **Common Global Envelope (every sub-block):**
   - `step`, `subblock_id`, `runner`, `suite` (`quick`/`pre-merge`/`t2`/`t3`/`release`), `nextest_profile`, `cargo_profile`, `vitest_t2_tags_filter` (when `t2-suite`), `stress_tier` (when `stress`).
   - Full 64-hex `host_fingerprint` (`xtask::gate::host::host_fingerprint` — pins OS, dpkg, node, pnpm, uv, python, rustc, mold, cargo tools, rustup components, `.venv/pyvenv.cfg`, git ignores, and all non-excluded env vars).
   - Git OIDs of shared test harness/runtime inputs: `.config/nextest.toml`, `.cargo`, `rust-toolchain.toml`, `Cargo.toml`, `Cargo.lock`, `quarantine.toml`, `ci/gate-build-env.sh`, `ci/just/test.just`, `ci/just/gate.just`, `justfile`, `ci/nextest-skips.sh`, `ci/quick-nextest.sh`, `ci/insta-nextest-wrapper.sh`, `ci/doctest-run.sh`, `ci/doctest-env.sh`, `proving-ground/pages`, `proving-ground/fixtures`, `test-support/fixtures`, `chromium`, `crates/goodfetch-collie/src/pins.json`.
   - `ci/known-failures.toml` OID (for `t2-suite`, `smoke-journeys`, `stress:t2`).
   - Runner-affecting `xtask` modules OIDs (`xtask/src/{quarantine,test_tools,docs_samples,journeys,stress,repeat,runners,known_failures}` + `xtask/Cargo.toml`); for `subblock_id` owning `xtask`, hash all of `xtask/`.
   - `target/skipped.txt` digest (for `nextest`, pinning host OS-service skips).
2. **Rust (`nextest:<crate>`, `rustdoc:<crate>`, `t3-nextest:<crate>`, `t3-docker:<crate>`):**
   - Own crate full git tree OID (`<head>:<crate_folder>`).
   - Transitive Cargo dependency closure (`normal + build + dev`, plus `goodfetch-workspace-hack` & `goodfetch-dev-workspace-hack` & any transitive `proc-macro` crate via `cargo metadata` / `affected::workspace`): for each dependency crate `D != <crate>`, hash `D`'s git tree **excluding `D/tests/`** UNLESS `affected::readers::tests_read_elsewhere` flags `D/tests/` (preserves `#2238` optimization!).
   - Transitive `[package.metadata.goodfetch] runs` executables (`built_from` closure of each executable crate, excluding their `tests/`) and `reads` non-Rust package closures (`Workspace::crates`).
   - **Cargo dep-info + `rerun-if-changed` (`xtask/src/gate/evidence.rs` `RustInputs`):** git blob OID of every repo-relative file outside `<crate_folder>` read by `<crate>`'s lib/bin/build/test targets. **Fail-closed:** if dep-info is missing for any required test target of `<crate>`, do NOT use a cross-commit key (pin `HEAD^{tree}` so only same-commit resume works).
   - **Literal readers (`affected::literal_readers`):** git blob OID of every unowned file matched by `<crate>`'s literal scan + `target/docs-samples/manifest.json` digest for `goodfetch-{collie,foxhound}` (`docs_samples` / `rustdoc`).
   - `rustdoc:<crate>` additionally hashes `GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS` when applicable.
3. **Vitest (`vitest:<pkg>` / `vitest::unowned`):**
   - `pnpm-lock.yaml`, `pnpm-workspace.yaml`, `package.json`, `vitest.config.ts`, `tsconfig*.json` OIDs.
   - `<pkg>` git tree OID + transitive TS workspace deps (`Package::dependencies`) + all `loaded_by_every_run` TS packages (`test-support/typescript`, etc.) + `Package::runs` Rust executable `built_from` closures.
   - `target/docs-samples/manifest.json` digest for `sdks/typescript/{collie,foxhound}`.
   - `GOODFETCH_ORDER_SEED` **iff** tier requires tree-seeded order (omitted in `Form::T2` per `P12`).
4. **Playwright (`playwright:<pkg>` / `playwright::unowned`):**
   - `pnpm-lock.yaml`, `pnpm-workspace.yaml`, `package.json`, `playwright.config.ts`, `ci/visual/image.toml`, resolved `playwright-core/browsers.json` (reusing `docs_axe::hash_playwright_browsers_json`).
   - `<pkg>` + transitive TS deps + `loaded_by_every_run` + `Package::runs` Rust closures + built `target/docs-site/build` digest (when `<pkg> == website`) + `GOODFETCH_DOCS_{AXE,LINKS}_SEPARATE`.
   - `GOODFETCH_ORDER_SEED` **iff** non-T2 tier.
5. **pytest (`pytest:<pkg>` / `pytest::unowned`):**
   - `uv.lock`, `pyproject.toml`, root/ancestor `conftest.py` OIDs.
   - `<pkg>` + transitive Python deps + `loaded_by_every_run` Python packages + `Package::runs` Rust closures + `target/docs-samples/manifest.json` digest for `sdks/python/{collie,foxhound}`.
   - `GOODFETCH_ORDER_SEED` **iff** non-T2 tier.
6. **`smoke-journeys` (`smoke:<runner>`):**
   - Canonical sorted `selection.tsv` lines for `<runner>` + `goodfetch-protocol` journeys catalog + every owning crate/package tree OID for selected smoke tests + all 6 test-tools executable `built_from` closures (`collie`, `foxhound`, `proving_ground`, `test_env`, `scripted_engine`, `scripted_plugin`).
7. **`stress` (`stress:<tier>:<runner>:<member>`):**
   - Exact sorted list of `(required_count, test_id)` selected by `xtask stress select` for `(runner, member)` + `<member>`'s transitive input digest above + `GOODFETCH_ORDER_SEED` for shuffled runners.

### 1.3 Signed Ledger, Evidence Fragment Caching & Airtight Inventory Verification
- **Ledger:** `<records>/subblocks.tsv` (HMAC-SHA256 signed under domain `subblock-v1` with the host gate key, mirroring `docs-axe.tsv`):
  `subblock\t<step>\t<subblock_id>\t<content_key>\t<host>\t<origin>\t<tree>\t<at>\t<by>\t<artifact_digest>\t<mac>`
- **Artifact store:** `<records>/subblocks/<host_tag>/<content_key>/` (never in the worktree -> clean-worktree guard untouched; shared across all worktrees on host!):
  - `manifest.json` (`EvidenceManifest` v1), `<runner>.xml` (for batched Rust chunks, `xtask` splits chunk `nextest.xml` by `<testsuite name="<crate>::...">` into per-crate `nextest.xml` with recomputed `<testsuites tests=... failures=...>` and verifies round-trip `junit::test_cases` count parity before signing!).
  - **Side-fragments** (all pinned by `artifact_digest`, canonical SHA-256 of sorted `(rel_path, file_sha256)`):
    - `insta-refs.txt` (filtered to `<crate>`'s manifest dir — unioned by `_test-unreferenced-snapshots` in `pre-merge`!)
    - `test-records/` (per-crate JSON exercise records — materialized into `target/test-records/` for `features-audit` in `pre-merge`!)
    - `docs-samples-counts/*.json` (re-stamped with current `GOODFETCH_DOCS_SAMPLES_RUN_ID` on verified materialization so `docs-samples check` stays airtight!)
    - `rustdoc.status.json` (for `rustdoc:<crate>`)
- **Materialization & Inventory Proof (`83/83` stays 100% airtight):**
  - On cache hit: verify MAC, `host == current_host`, `!past_max_age(now, at)`, `artifact_digest` over all files on disk (symlink-escape checked). Copy into `target/gate-evidence/<seq>-<step>-reused-<subblock>/` and append to `step_evidence_dirs`.
  - **NEVER skip `xtask gate inventory` or `xtask gate evaluate-ratchet`!** Both run unchanged over the union of fresh + materialized reused `step_evidence_dirs`. If any live listing adds/renames a test or `known-failures.toml` tightens, inventory/ratchet catches it and fails closed!
  - `xtask gate record` clamps unit `at` to `min(at of reused subblocks, now)` so chained reuse can never outlive 24h `MAX_AGE`.
  - `target/t2-smoke-evidence` (`N2`) works with zero changes because materialized dirs hold valid `manifest.json` + `vitest.xml`/`pytest.xml`.
  - **GC:** `xtask gate cache-gc --records <dir> --max-age-hours 48 --max-gib 2` called in `ci/merge-pr.sh` `on_exit` alongside `sweep-target`.

---

## 2. Level 2 — Per-Test Signed Execution Journal & Exact Failed/Unrun Resumption

### 2.1 Signed Journal Schema & Storage
- **Path:** `<records>/journals/<host_tag>/<head>/<step>--<subblock_slug>.tsv`
- **Signing domain:** `journal-v1:<head>--<host_tag>:<step>:<subblock_id>` (HMAC-SHA256 per line with host gate key; any unsigned, truncated, malformed, or foreign-key line invalidates the entire journal fail-closed -> full fresh rerun of that sub-block).
- **Line formats (append-only, atomic temp-write + flush or `O_APPEND` verified on read):**
  1. Header: `header\t<content_key>\t<host>\t<tree>\t<order_seed>\t<created_at>\t<mac>`
  2. Attempt record: `attempt\t<attempt_n>\t<exit_status>\t<interrupted:0|1>\t<junit_rel_path>\t<junit_sha256>\t<at>\t<mac>`
  3. Per-test outcome: `test\t<attempt_n>\t<runner>\t<test_id>\t<pass|fail|skip>\t<duration_ms>\t<at>\t<mac>`
- **Immutable attempt JUnit fragments:** saved beside the journal at `<records>/journals/<host_tag>/<head>/<step>--<subblock_slug>/attempt-<n>.xml` (+ optional `attempt-<n>.insta-refs.txt`, `attempt-<n>.test-records/`).
- **Flush semantics:**
  - **Primary (100% genuine runner JUnit, zero synthetic XML):** On runner completion — normal exit, test failure (`100`/`1`), OR `SIGTERM` graceful drain (nextest/vitest/playwright/pytest all flush partial JUnit on `SIGTERM`) — `xtask gate journal record` parses the runner's JUnit XML (verifying clean `HEAD` and `content_key`), copies it to `attempt-<n>.xml`, and atomically appends signed `attempt` + `test` lines.
  - Because L1 sub-blocks are per-crate / per-package (and huge crates like `goodfetch-foxhound::it` can optionally be split into 2–4 deterministic module-prefix sub-blocks if needed), every invocation flushes cleanly in bounded time. On `SIGKILL`/OOM with no JUnit XML written, the journal stays cleanly at `attempt-(n-1)` (fail-closed, zero corrupt state).

### 2.2 Exact Resume Computation & Runner Filter Syntax
Given expected executable tests `E` (from live runner listing minus `quarantine.toml` and `target/skipped.txt`) and the latest valid signed journal for `(head, host_tag, step, subblock_id)` matching `header.content_key == current_content_key`:
- `P = { t in E | latest signed outcome of t is pass }`
- `F = { t in E | latest signed outcome of t is fail }`
- `U = E \ (P ∪ F)` (unrun tests from interrupted/halted attempt)
- **`R = F ∪ U`** (the EXACT set to execute; **NEVER skips a `fail` test**).
- If `R` is empty AND `F` is empty -> sub-block is already complete (materialize merged JUnit directly!).
- All multi-test commands use `xtask::repeat::Limits::of_host` (`64 KiB` arg / `ARG_MAX/2` command) for safe batching!

| Runner | Exact Resume Filter Syntax (reusing `xtask/src/runners.rs` & `repeat.rs` primitives) | Edge-Case Handling |
|---|---|---|
| **nextest** | Choose smaller of `R` vs `P`: if `\|R\| <= \|P\|`, `--filterset='(binary_id(=<bin>) & test(=<name>)) \| ...'`; else `--filterset='package(=<crate>) & not ((binary_id(=<bin>) & test(=<name>)) \| ...)'`. | Passed via `GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE` read by `ci/quick-nextest.sh` & `ci/insta-nextest-wrapper.sh` so `cargo insta test` works identically! Quarantine `skip_nextest` stays appended. |
| **vitest** | Exact inclusion regex via `runners::vitest_patterns_within(&R, max_bytes)` -> `--testNamePattern="^(?:...)$"` PLUS pass only the unique files containing tests in `R` as positional args! | **Quarantine collision fix:** Vitest honors only one `--testNamePattern`. Assert `R ∩ quarantined == ∅` fail-closed, then omit `skip_vitest` when passing the inclusion `--testNamePattern`. |
| **playwright** | Exact inclusion regex via `runners::playwright_patterns_within(&R, max_bytes)` -> `--grep="(?:^\| )(?:...)(?: \|$)"` PLUS pass only `.spec.ts` files containing `R`! | Composes cleanly with Playwright quarantine `--grep-invert=...`. |
| **pytest** | If `\|R\| <= \|P\|`: pass exact node IDs (`path/test_x.py::Class::test_fn[param]`) via batched positional args (or `@<argsfile>`). Else: pass package paths + `--deselect=<passed_node_id>`! | Composes cleanly with quarantine `--deselect=...`. |
| **rustdoc** | Enumerate crate doctests via `cargo test -p <crate> --doc -- --list`; run only `R` via `cargo test -p <crate> --doc -- --exact <name1> <name2> ...` (batched within `Limits`). | Preserves passed doctest count per product in journal for `docs-samples-counts` merge. |

### 2.3 JUnit Merging & Inventory Completeness Proof
- `xtask gate journal merge-junit` reads `attempt-1.xml .. attempt-k.xml` (verifying every file's `junit_sha256` from the signed journal):
  - Indexes `<testcase>` by canonical `(runner, test_id)` (`xtask::junit::test_cases`).
  - Applies latest-attempt-wins *strictly* for tests executed in a later attempt (`P` from attempt 1 + `R` from attempt 2 -> complete union covering `E`).
  - Writes canonical `merged-<runner>.xml` (recomputed `<testsuites tests=... failures=... errors=...>`) + standard `manifest.json` into `target/gate-evidence/<seq>-<step>-<subblock>/` and unions `insta-refs.txt` + `test-records/` across attempts.
  - **`xtask gate inventory`** runs on the merged evidence dir against the live listing `E` and proves `100%` test-ID identity completeness (`0` missing, `0` unmatched, `0` zero-tests).

### 2.4 ADR 0064 Integrity Guardrails (Airtight, Zero Silent Retries)
1. **Zero silent retry within one run:** runner retry locks stay strictly `0` (`retries = 0`, `flaky-result = "fail"`, `failOnFlakyTests: true`, no pytest rerun plugins — enforced by `xtask no-retry`). `dag_exec` NEVER re-runs a failed sub-block inside the same invocation.
2. **Automatic invalidation on `content_key` change:** any edit to crate source, transitive deps, `quarantine.toml`, `known-failures.toml`, config, or host fingerprint changes `content_key` -> journal header mismatches -> old journal ignored immediately, sub-block runs fresh.
3. **Explicit signed audit & flake capture on EVERY resumed `FAIL -> PASS`:**
   - Whenever attempt `k` passes a test `t` whose attempt `< k` on the **same `content_key`** recorded `fail`:
     1. Emit loud diagnostic: `warning[adr-0064-resume-fail-to-pass] step=<step> subblock=<id> runner=<r> test=<t> content_key=<key> prev_attempt=<j> curr_attempt=<k>`
     2. Append HMAC-signed audit line to `<records>/resume-audit.tsv` (domain `resume-audit-v1`).
     3. Ingest **BOTH** raw attempt JUnit XMLs (`attempt-j.xml` with `FAIL` AND `attempt-k.xml` with `PASS`) into `GOODFETCH_RESULTS_DIR/index.jsonl` so `xtask results scan` ALWAYS flags `(test_id, tree_hash, config)` as a confirmed flake (ADR 0064: *"Every attempt's results are kept, so a pass on a re-run would also be caught as a flaky test"*).
     4. **Quarantine L1 promotion:** a sub-block that experienced ANY `FAIL -> PASS` transition is **NEVER** written to the cross-commit Level 1 `subblocks.tsv` cache (only clean passes or pure `UNRUN`-resumed passes enter L1!).
     5. Surface the resumed `FAIL -> PASS` list in `just merge`'s commit body (`Resumed FAIL->PASS audit (ADR 0064): ...`) and provide `--strict-resume` (optional fail-closed refusal on `FAIL -> PASS` if ever desired).
4. **`--no-resume` flag (`GOODFETCH_GATE_NO_RESUME=1`):** accepted on `just merge`, `just pre-merge`, `just t3-run`, and `xtask gate run`. Forces fresh execution bypassing both L1 cache and L2 journal (and excluded from host fingerprint!).

---

## 3. Coherent Integration with Owner-Authorized ADR 0064 & ADR 0135 Amendments

| Change | Exact Code & Doc Touchpoints | Governance & Invariants |
|---|---|---|
| **`10×` default stress for new/changed tests (`T2` & `T3`)** | `xtask/src/stress.rs`: `const CHANGED_RUNS: u32 = 10;` (was `20`). Update `docs/adr/0064-*.md`, `docs/testing/flaky-tests-and-live-checks.md`, `ci/just/test.just` comments, and unit/it tests in `xtask/src/stress.rs` + `xtask/tests/it/`. | Applies uniformly to both `--tier t2` and `--tier t3`. Earned passes (`EarnedPasses`) and L1/L2 stress caching scale automatically to `10`. Diagnostic post-merge runs (`20`) and daily quarantined runs (`50`) unchanged unless explicitly amended. |
| **`50×` lightweight / `20×` heavy quarantine exit** | `xtask/src/quarantine.rs`: `ExitTier::Lightweight => 50` (was `200`), `ExitTier::HeavyT3 => 20` (was `50`). Update `stratified_quarantine_exit_*` unit tests, `stress.rs` tests, `docs/adr/0064-*.md`, `docs/testing/`. | `quarantine exit-plan` and `stress select` both read `ExitTier::runs()` — single source of truth. |
| **`HeavyT3` classification of slow E2E tests (e.g. `goodfetch-foxhound::it exports::`)** | `xtask/src/runners.rs`: add `is_heavy_foxhound_e2e(binary, name)` inside `is_heavy_nextest` matching `binary == "goodfetch-foxhound::it"` with `exports::` (plus any slow real-binary/tmpfs/browser E2E modules confirmed by the [2026-12-02 harness deep audit](2026-12-02-harness-deep-audit.md), e.g. `export_formats::`, `metamorphic_browser::`, `browser_fetch::`, `browser_redirects::`, `daemon::`, `code_free::`, `code_free_resume::`, `checkpoint_resume::`, `partitioned_crawl::`). | Single source of truth in `runners::is_heavy_test_with_tags`: automatically defers `exports::` out of synchronous `T2` stress (`--tier t2`) to asynchronous `T3` stress (`--tier t3` at `10×`) AND sets its quarantine exit to `20×` in `T3`. |
| **Owner-only `--skip-stress` on `just merge`** | `ci/merge-pr.sh` (`--skip-stress` CLI flag, merge-commit body note `"Stress skipped: the owner passed --skip-stress (ADR 0064 / ADR 0135)."` + `skip_stress` telemetry field), `ci/pre-merge.sh` (explicit `--skip-stress` CLI flag, NOT ambient-only), `xtask/src/gate.rs` + `plan.rs` + `dag_exec.rs` + `verdict.rs` (`--skip-stress` plans `Step::Stress` as `Action::Skipped` / records `Status::NotRun` for `stress:*`, and `gate verify --skip-stress` accepts `NotRun` *only* for `Step::Stress`, while default `gate verify` still rejects it!). | **Host fingerprint exclusion:** add `GOODFETCH_GATE_SKIP_STRESS` and `GOODFETCH_GATE_NO_RESUME` to `LAUNCHER_VARIABLES` in `xtask/src/gate/host.rs` AND exclude in `ci/gate-variables.sh` so `--skip-stress` / `--no-resume` NEVER bust host fingerprint reuse! Under `R3`/`P19`, recording `Status::NotRun` (never fake `Pass`) ensures later runs without `--skip-stress` still stress touched members cleanly. Governance matches `--full`/`--past-cap` (owner-only, documented in `AGENTS.md`, `docs/adr/0064`, `docs/adr/0135`, `docs/testing/merging.md`, `ci/just/gate.just`). |

---

## 4. Proposed Clean Spec & Child-Ticket Breakdown (Ready for GitHub Issues)

Splitting into **2 independent parent Specs** lets **Spec A** ship immediately (minutes to implement, instant T2 merge-speed relief) while **Spec B** lands cleanly in 6 modular, collision-free tickets.

### Parent Spec A — ADR 0064 & ADR 0135 Stress/Quarantine Amendments + Owner `--skip-stress`
- **Ticket A1: Update stress & quarantine counts + `HeavyT3` slow-E2E classification**
  - **Files:** `xtask/src/stress.rs`, `xtask/src/quarantine.rs`, `xtask/src/runners.rs`, `ci/just/test.just`, `docs/adr/0064-*.md`, `docs/testing/flaky-tests-and-live-checks.md`, `xtask/tests/it/` (affected fixtures).
  - **Seam:** Pure functions `quarantine::ExitTier::runs()`, `runners::is_heavy_test_with_tags()`, `stress::owed_count()`.
  - **Testing decisions:** Unit tests for `10×` changed (T2 & T3), `50×`/`20×` quarantine exit, `goodfetch-foxhound::it exports::` (and audit-confirmed heavy modules) classifying as `HeavyT3` (deferred in `--tier t2`, selected in `--tier t3` at `10×`, exit at `20×`).
- **Ticket A2: Owner-only `just merge --skip-stress` with fail-closed `gate verify` & host-fingerprint invariance**
  - **Files:** `ci/merge-pr.sh`, `ci/pre-merge.sh`, `ci/gate-variables.sh`, `ci/just/gate.just`, `xtask/src/gate.rs`, `xtask/src/gate/host.rs`, `xtask/src/gate/plan.rs`, `xtask/src/gate/dag_exec.rs`, `xtask/src/gate/verdict.rs`, `AGENTS.md`, `docs/adr/0064-*.md`, `docs/adr/0135-*.md`, `docs/testing/merging.md`.
  - **Seam:** `gate plan --skip-stress`, `gate verify --skip-stress`, `host::step_variables()`.
  - **Testing decisions:** Integration tests proving: (1) `just merge --skip-stress` records `stress:*` as `not-run`, passes `gate verify --skip-stress`, and appends owner note to merge body; (2) default `gate verify` (without `--skip-stress`) rejects `stress:* = not-run` fail-closed; (3) `R3`/`P19` ancestor walk after a `--skip-stress` commit reruns stress on a subsequent commit that touched the member; (4) `GOODFETCH_GATE_SKIP_STRESS=1` produces byte-identical `host_fingerprint` (`host.rs` + `ci/gate-variables.sh`).

### Parent Spec B — Modular Resumable Execution (Level 1 Sub-Block Cache + Level 2 Per-Test Signed Journal) Across All Tiers
- **Ticket B1: Transitive `content_key` engine (`xtask::gate::subblock_key`)**
  - **Files:** New `xtask/src/gate/subblock_key.rs`, wired in `xtask/src/gate.rs` (reusing `affected::workspace`, `gate::evidence::RustInputs`, `affected::readers`, `gate::docs_axe::hash_playwright_browsers_json`).
  - **Seam:** Pure deterministic `compute_subblock_key(ctx, SubblockSpec) -> Result<ContentKey>` over git OIDs + dep-info + literal readers + host fingerprint.
  - **Testing decisions:** Fixture-repo unit tests verifying zero false positives across: dependency crate `src/` edit (busts), dependency crate `tests/`-only edit (preserves `#2238` hit unless `tests_read_elsewhere`), `quarantine.toml` edit (busts), `ci/known-failures.toml` edit (busts T2/smoke/stress:t2, preserves T1/T3), `runs` binary crate edit (busts TS/Py/smoke), missing dep-info (fails closed to `HEAD^{tree}`), T2 vs T3 `GOODFETCH_ORDER_SEED` inclusion.
- **Ticket B2: Signed Level 1 `subblocks.tsv` ledger, JUnit crate-splitter, side-fragment store & `cache-gc`**
  - **Files:** New `xtask/src/gate/subblock_cache.rs`, `xtask/src/junit.rs` (add `split_nextest_by_crate` with round-trip test-count assertion), `xtask/src/gate.rs` (`xtask gate cache-gc`), `ci/merge-pr.sh` (`on_exit` GC call).
  - **Seam:** `SubblockStore::{lookup, record, materialize, gc}` with HMAC-SHA256 (`subblock-v1`), `MAX_AGE`, `artifact_digest`, symlink-escape guard.
  - **Testing decisions:** Unit tests for valid hit/materialize, tampered MAC, modified cached XML (`artifact_digest` mismatch -> fail-closed miss), expired `> MAX_AGE`, `--observe-t2`/`Waived` refusal, JUnit split round-trip count equality, `insta-refs` + `test-records` + `docs-samples-counts` restoration, and GC eviction bounds.
- **Ticket B3: Level 1 integration in `dag_exec` across `quick`, `t2-suite`, `pre-merge`, `smoke-journeys`, and `stress` + `--no-resume` flag**
  - **Files:** `xtask/src/gate/dag_exec.rs`, `xtask/src/gate/record.rs`, `xtask/src/gate/verdict.rs`, `xtask/src/gate/duplicates.rs`, `xtask/src/gate/compare.rs`, `xtask/src/gate/host.rs`, `ci/gate-variables.sh`, `ci/pre-merge.sh`, `ci/merge-pr.sh`, `ci/just/test.just`, `ci/just/gate.just`.
  - **Seam:** Pre-execution partition (`reused` vs `missing`) inside `ProcessStepExecutor::{execute_suite_chunked, execute_standard_step}` + `NonRustSubExecutor`, with unchanged `xtask gate inventory` + `evaluate-ratchet` over merged `step_evidence_dirs`.
  - **Testing decisions:** End-to-end scripted-runner tests in `xtask/tests/it/` proving: (1) new commit touching 1 crate reuses all other crates + doctests + untouched TS/Py sub-blocks in 0s and passes `inventory` (`N/N`) + `verdict::verify`; (2) `pre-merge` (`Form::All`) unions cached + fresh `insta-refs.txt` & `test-records/` cleanly; (3) `GOODFETCH_GATE_FULL=1` and `--no-resume` bypass L1 completely; (4) `GOODFETCH_GATE_NO_RESUME` is host-fingerprint invariant.
- **Ticket B4: Level 2 signed per-test journal, runner filter builders, JUnit merger & ADR 0064 `resume-audit.tsv`**
  - **Files:** New `xtask/src/gate/journal.rs`, `xtask/src/runners.rs` (expose shared filter/batch helpers with `repeat.rs`), `xtask/src/gate.rs` (`xtask gate journal {plan,record,merge-junit}`).
  - **Seam:** Pure `JournalState::remaining_tests(expected, quarantined)` + `build_resume_filters(runner, remaining, passed, limits)` + `merge_attempt_junits(attempts)` + `detect_fail_to_pass(prev, curr)`.
  - **Testing decisions:** Unit tests for all 5 runners (`nextest` include & `not(...)` modes, `vitest` inclusion without quarantine collision, `playwright` `--grep` + `--grep-invert`, `pytest` nodeids & `--deselect`, `rustdoc` `--exact`), `ARG_MAX` batch splitting, tampered journal line fail-closed invalidation, `content_key` change invalidation, JUnit merge completeness, and `FAIL -> PASS` detection + signed `resume-audit.tsv` + L1 promotion refusal.
- **Ticket B5: Level 2 integration into `dag_exec`, `cargo-insta` wrappers, and `just merge` audit reporting**
  - **Files:** `xtask/src/gate/dag_exec.rs`, `ci/quick-nextest.sh`, `ci/insta-nextest-wrapper.sh`, `ci/just/test.just`, `ci/merge-pr.sh`, `xtask/src/results.rs` (dual-attempt JUnit ingestion on resume).
  - **Seam:** `GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE` env handoff (auto-excluded from host fingerprint via `GOODFETCH_GATE_RUNTIME_*` prefix!).
  - **Testing decisions:** Fake-runner integration tests simulating: (1) mid-chunk `FAIL` on 2/20 tests -> resume runs ONLY those 2 tests -> merges JUnit -> passes `xtask gate inventory` 20/20 -> logs `warning[adr-0064-resume-fail-to-pass]` + writes `resume-audit.tsv` + ingests both `FAIL` & `PASS` into `GOODFETCH_RESULTS_DIR` + does NOT write L1 cross-commit cache; (2) `SIGTERM` interrupt with 10/20 passed -> resume runs ONLY 10 unrun tests -> clean pass -> eligible for L1 cache; (3) code edit changing `content_key` invalidates journal and runs all 20 fresh.
- **Ticket B6: `T3` (`ci/t3-run.sh`) Level 1 + Level 2 resumable orchestration & ADR 0064/0135 documentation**
  - **Files:** `ci/t3-run.sh`, `xtask/src/gate/t3.rs` (add `t3-exec` or phase-checkpoint + subblock/journal hooks, `--no-resume` flag), `docs/adr/0064-*.md`, `docs/adr/0135-*.md`, `docs/testing/merging.md`, `docs/testing/checks-by-role.md`, `docs/testing/flaky-tests-and-live-checks.md`.
  - **Seam:** `t3::PhaseCheckpoint` (same-commit only for metrology/stochastic phases) + shared `subblock_cache` & `journal` for deterministic functional phases (`nextest-t3`, `ts-python`, `journeys`, `docker-sinks`, `conformance`, `heavy-stress`).
  - **Testing decisions:** Dry-run & fixture-runner tests proving `just t3-run` resumes cleanly after phase-N failure/SIGTERM, restores `target/t3-junit/<phase>/` for `junit-scan`/`triage-from-junit`, NEVER reuses `swarm-dst-proptest`/`constrained-shuffled`/`fuzz-32`/`perf`/`daemon-soak` across commits, and honors `--no-resume`.
