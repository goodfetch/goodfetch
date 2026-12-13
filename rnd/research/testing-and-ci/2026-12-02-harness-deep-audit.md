# Merge Gate & Test Harness — Deep Bottleneck Audit (2026-12-02)

Read-only deep bottleneck & beyond-optimization audit across Pass 9 (`2673s`), Pass 10 (`9139s`), Pass 11-fail (FD 8 lock), and Pass 11 (`1269s`, PR #4353 merged), cross-checked against commits `466101d767` and `00ad700c21` (Spec #4360). All numbers are directly measured from gate logs, `.timing.tsv`, JUnit XMLs, and ELF headers (zero double-counting of Spec #4360's `cross-compile` scoping/parallelism, `lint` scoping, or `target_pool`).

---

### 1. Exact Measured Time Breakdown (Pass 9 / Pass 10 / Pass 11)

| Phase / Step | Pass 9 (`54078629`) | Pass 10 (`466101d7`) | Pass 11 (`466101d7` retry) | Measured Cgroup / Root Cause |
|---|---:|---:|---:|---|
| Pre-`os-services` (PR read, pre-filter, worktree, 25+ fetches) | 99s | 97s | 65s | 25 sequential `fetch.sh` + `cargo/pnpm/uv` syncs |
| `os-services` + `gate-plan` + `docs-samples extract` + DAG boot | 48s | 48s | 48s | `gate-plan` = **20s**, `docs-samples` + DAG boot = **27s** |
| Metadata (`dco`/`msgs`/`floor-guard`/`leaks`/`audit`/`notices`) | 34s | 30s | 32s | `audit` = 20–24s (avg 4.8 cores), `floor-guard` = 7s |
| `cross-compile` *(addressed by Spec #4360)* | 370s | 379s | reused | Spec #4360 scopes & parallelizes |
| `lint` *(partially scoped by Spec #4360)* | 102s | 102s | reused | Top: `clippy-excluded` 38s, `xtask-features` 30s, `xtask-modules` 29s, `xtask-sdk-api` 28s, `pyright` 26s, `mypy` 25s, `xtask-codegen` 25s, `clippy` 24s |
| `counts-fast` / `journeys-tasks` / `codegen-tests` | 47 / 18 / 82s | 45 / 18 / 83s | reused | `codegen-tests`: 53.1s nextest + 29s overhead |
| `docs-site-build` + `docs-site-links` / `docs-site-axe` | 77 + 18s | 76 + 18s | axe 46s | Axe ran on Pass 11 (46s, avg 1.5 cores) |
| **`miri` + `tlc` + `loom` starvation gap before `t2-suite`** | **350s idle** | **350s idle** | reused | `miri`(8)+`loom`(8)=16 tokens leaves 8<12 for `t2-suite`! |
| **`t2-suite` TOTAL** | **985s** | **1028s** | **1054s** | Breakdown directly below |
| ↳ `test-tools` + setup | 1s | 1s | **12s** | Pass 11 rebuilt `collie`+`foxhound` (11.3s) due to `docs-samples extract` overwrite! |
| ↳ `t2-suite-chunk-1` (8 crates: `bench..counted-work`) | 91s | 95s (91.6s nx) | **137s** (90.5s nx) | Pass 11: **43.6s** rebuild from `docs-samples` overwrite; avg **7.0 cores**, peak 33.8 GB |
| ↳ `t2-suite-chunk-2` (6 crates: `crawl..fetch-tier`) | 50s | 50s (47.6s nx) | 50s (47.0s nx) | 6,340 tests, avg **10.7 cores** |
| ↳ `t2-suite-chunk-3` (4 crates: `foxhound..mcp`) | **238s** | **238s** (235.4s nx) | **238s** (234.7s nx) | **avg 3.7 cores (85% idle!)**; 3 tests >202s each |
| ↳ `t2-suite-chunk-4` (6 crates: `notification..runtime`) | 70s | 71s (68.1s nx) | 70s (67.3s nx) | 4,350 tests, avg **6.0 cores** |
| ↳ `t2-suite-chunk-5` (7 crates: `saved-file..sql-tab`) | **7s** | **7s** (4.1s nx) | **7s** (4.6s nx) | 704 tests, avg **4.1 cores** (pure imbalance!) |
| ↳ `t2-suite-chunk-6` (4 crates: `stub-gateway..xtask`) | 101s | 102s (99.1s nx) | 91s (88.3s nx) | 4,780 tests, avg **16.4 cores** (`sys=625s`, `cpu_psi=13.6s`) |
| ↳ `t2-suite` doctests (`cargo test --doc --workspace`) | **63s** | **59s** | **59s** | **36/42 crates have 0 doctests**; 5 active crates = **5.30s** total! |
| ↳ `t2-suite-playwright` (parallel w/ vitest) | 92s | 91s | 89s | 76 tests (sum 177s); **1 test = 74.1s (81% of wall!)** |
| ↳ `t2-suite-vitest` (parallel w/ pw, then pytest) | 173s | 198s | 180s | 1,755 tests (sum 1,304s), 12 workers |
| ↳ `t2-suite-pytest` (**blocked 89–91s waiting on pw!**) | 182s | 222s | 219s | 3,071 tests (sum 1,268s), 12 workers; critical path `pw+py = 308–313s` |
| ↳ **Post-suite `inventory_check`** (`dag_exec.rs:1596`) | **~75s** | **77s** | **79s** | Re-runs live listings of all 4 runners serially after tests finish! |
| **`stress`** | 254s (red iter 1) | **6,676s (111m!)** | reused | 1,489 tests × 20 **serial** bash loop invocations (`_repeat`)! |
| **`smoke-journeys`** | **142s** | **143s** | reused | Serial `nextest`(33s)→`vitest`(36s, 229 files)→`pytest`(39s) + ~35s listings/setup |
| **Total wall (`request_to_verdict`)** | **2,673s (44.5m)** | **9,139s (152.3m)** | **1,269s (21.1m)** | |

#### Exact Quantification: 6-Chunk Re-invocation vs Alphabetical Chunking vs LPT / Unified Scheduling (Pass 10: 19,122 tests, 8,376.9 test-seconds, 24 workers)
- **Direct 6-invocation non-exec overhead** (`cargo nextest` metadata/startup/JUnit/ratchet × 6): **17.0s** warm (`563s - 546.0s`; `60.6s` on Pass 11 due to chunk-1's 43.6s rebuild). Using `--binaries-metadata` + `--cargo-metadata` (or single pre-build + archive) removes ~12–15s of metadata/cargo re-checks, and collapsing to 1–2 runs removes both invocation and barrier waste.
- **Chunk barrier & alphabetical imbalance waste** (exact 24-worker simulation on all 19,122 measured Pass 10 durations):
  - Ideal lower bound (`8,376.9 / 24`): **349.0s**
  - Current 6 alphabetical 8-crate chunks (`dag_exec.rs:1719`): **546.0s** exec (**563s** wall) — **197.0s wasted** on barriers & idle cores (`chunk-3` = 235s @ 3.7 cores vs `chunk-5` = 4.1s)!
  - 6 LPT-balanced crate chunks (with slowest-first inside each chunk): **486.3s** (**-60s**), still constrained by `goodfetch-foxhound` (3,121 test-s, max 207.3s) sitting alone in chunk 1.
  - **Single unified nextest run with slowest-first / LPT scheduling**: **349.0s** (**-197s exec / -214s wall**!).
  - **Unified LPT + moving `>100s` tests (4 tests) to `HeavyT3`**: **306.5s** (**-256s wall**!).
  - **Unified LPT + moving `>40s` tests (12 tests) to `HeavyT3`**: **277.0s** (**-286s wall**!).

---

### 2. Top 30 Slowest Individual Tests (Measured, Pass 10 & Pass 11)

#### A. Rust `nextest` (`t2-suite`, Pass 10 & 11 JUnit XMLs)
| # | Duration | Test (`binary test_name`) | Class / Root Cause |
|---:|---:|---|---|
| 1 | **207.3s** | `goodfetch-foxhound::it learned_rules::a_calendar_trap_closes_after_a_hundred_months_and_leaves_the_run_unverified` | **HeavyT3** (2 full 100-month crawls + known-fail) |
| 2 | **202.9s** | `goodfetch-foxhound::it outcomes::a_reader_that_stalls_does_not_hold_back_a_crawl_of_the_proving_ground` | **HeavyT3** (full scale proving-ground daemon crawl) |
| 3 | **202.8s** | `goodfetch-foxhound::it exports::an_export_answered_is_whole_after_the_engine_is_killed_during_the_next_call` | **HeavyT3** (200-page crawl + kill + re-export; cost **4,065s** in Pass 10 stress!) |
| 4 | **100.9–133.4s** | `goodfetch-foxhound::it governor::two_crawls_take_the_governors_http_admissions_in_turn` | **HeavyT3** (multi-crawl governor timing + known-fail) |
| 5 | **71.8–73.6s** | `goodfetch-collie::it invalid_calls::every_invalid_call_over_stdio_gets_a_typed_error_and_changes_no_file_of_the_home` | **HeavyT3 or tune proptest cases** (spawns 681MB binary per proptest case!) |
| 6 | **54.5–56.4s** | `goodfetch-bench::it http_parse::parse_extract_runs_wall_and_adblock_median_of_3_when_valgrind_available` | **HeavyT3 / harness leak!** Runs **3× Callgrind/Valgrind** (`goodfetch-bench/tests/it/http_parse.rs:148`) inside T2! |
| 7 | **51.0–51.7s** | `goodfetch-foxhound::it partition_handoff::membership_changes_hand_off_domains_fenced_with_no_concurrent_fetches` | **HeavyT3** (multi-node partition handoff) |
| 8–15 | **44.4–45.0s × 8** | `xtask::it test_tiers::nextest_cost_and_suite_profiles_resolve_expected_tests::case_1..8` *(Pass 10 cold)* | **Avoidable harness overhead!** 8 parallel `cargo nextest list` calls contending on same `target/tmp/test-tiers-nextest` (`test_tiers.rs:137`); **356 CPU-s**! |
| 16 | **43.4–43.9s** | `xtask::it gate_hardening::every_gate_step_turns_red_on_a_planted_break` | **HeavyT3** (multi-step harness E2E; cost **798s** in stress) |
| 17 | **42.1–42.3s** | `goodfetch-crawl start::tests::start_table::a_start_answers_as_the_start_table_says_...` | Heavy model proptest |
| 18 | **41.3s** | `goodfetch-foxhound::it exports::a_write_the_full_filesystem_refuses_fails_with_file_write_failed_and_leaves_no_file` | **HeavyT3** (cost **828s** in stress!) |
| 19 | **41.2s** | `goodfetch-foxhound::it exports::an_export_at_the_critical_storage_level_fails_before_writing` | **HeavyT3** (cost **827s** in stress!) |
| 20–21 | **34.4s × 2** | `goodfetch-foxhound::it pacing::the_adaptive_delay_lengthens_...::case_{1_shared,2_the_runs_own}` | Real-time backoff sleeps |
| 22 | **31.8–31.9s** | `goodfetch-foxhound::it exports::an_export_of_a_logged_in_crawl_carries_no_session_cookie_or_storage` | **HeavyT3** (browser/crawl export) |
| 23 | **28.7–29.1s** | `xtask::it gate_hardening::every_lint_check_class_turns_red_on_a_real_planted_break` | **HeavyT3** (cost **535s** in stress) |
| 24 | **27.3–27.7s** | `goodfetch-crawl start::tests::model::delivery_commits_each_answered_attempt_once_...` | Model proptest |
| 25 | **27.0–27.1s** | `goodfetch-foxhound::it learned_rules::an_offset_listing_gives_way_to_its_cursor` | Crawl integration |
| 26 | **26.8–27.0s** | `goodfetch-foxhound::it pacing::a_browser_tier_crawl_lengthens_its_gaps_under_the_adaptive_delay` | Browser crawl (`browser` tier — should be HeavyT3!) |
| 27 | **23.6–24.0s** | `goodfetch-foxhound::it seeds::a_million_seeds_stream_through_add_seeds_...` | **HeavyT3** (1M seed stress test!) |
| 28 | **23.6s** | `goodfetch-page::it session_counts::a_pool_pages_opening_counts_its_windows_identity_too` | Browser pool test |
| 29 | **23.6–23.7s** | `goodfetch-foxhound::it limits::engines_of_one_user_never_charge_past_a_limit_...::case_1_seed_7` | Multi-engine kill test |
| 30 | **22.7s** | `goodfetch-foxhound::it saved_identities::foxhound_cli_identity_commands_round_trip` | Spawns 1GB CLI repeatedly |
*(Also notable in `stress`: `xtask::it stress::a_green_stress_run_runs_every_iteration_of_each_count_on_one_test_tools_build` = **62.5s** × 20 = **1,249s** in Pass 10!)*

#### B. Vitest, Playwright, Pytest, & `smoke-journeys` Top Slowest (Pass 11 JUnit XMLs + Pass 10 logs)
- **Playwright (89–91s wall, 12 workers, sum 177.0s):**
  1. **`website/tests/pages.spec.ts:26` `every page of every kept version loads cleanly and links the accessibility statement` — 74.09s** (2nd slowest is **6.42s**!). **Single unsharded test keeps 11/12 workers idle for 57s and blocks `pytest` from starting!**
- **Vitest (180–198s wall, 12 workers, sum 1,304.0s):**
  1. `conformance/mcp/tests/client-matrix.test.ts` — **129.2s file wall** (21 tests serial in 1 file, ~13–15s each!)
  2. `integrations/foxhound/core/tests/n8n-integration.test.ts` — **102.5–111.5s** (1 container/daemon test -> HeavyT3!)
  3. `sdks/typescript/foxhound/tests/journeys/J-164.test.ts` — **92.1–98.2s** (1 journey test -> HeavyT3!)
  4. `test-support/typescript/tests/integrations.test.ts` — **82.5s file** (6 container harness tests, 16–20s each -> HeavyT3!)
  5. `sdks/typescript/collie/tests/journeys/J-131.test.ts` — **71.0–73.4s** (1 journey test -> HeavyT3!)
  6. `conformance/mcp/tests/inspector.test.ts` — **66.2s file** (9 tests, 22–26s boot smokes)
  7. `integrations/collie/core/tests/n8n-integration.test.ts` — **61.8–63.4s** (1 container test -> HeavyT3!)
  8. `sdks/typescript/collie/tests/install.install.test.ts` — **38.1s** (30.5s tarball check)
  9. `sdks/typescript/foxhound/tests/journeys/J-005.test.ts` — **31.4–32.7s**
- **Pytest (219–222s wall, 12 workers, sum 1,267.9s):**
  1. `sdks/python/foxhound/tests/journeys/test_j164.py::test_j164` — **90.65s** (HeavyT3!)
  2. `sdks/python/collie/tests/journeys/test_j131.py::test_j131` — **55.74s** (HeavyT3!)
  3. `sdks/python/foxhound/tests/journeys/test_j005.py::test_j005` — **31.21s**
  4. `adapters/foxhound/llamaindex/tests/journeys/test_j081.py::test_j081` — **15.35s**
  5. `sdks/python/foxhound/tests/integration/test_workers.py::test_workers_across_processes_async[{trio,asyncio}]` — **15.17s / 14.87s**
  6. `conformance/mcp/python/tests/integration/test_client_matrix.py` (4 foxhound variants) — **13.0–14.8s each**
  7. `sdks/python/collie/tests/journeys/test_j130.py::test_j130` — **14.38s**
- **`smoke-journeys` (143s wall):**
  - `nextest`: **33.1s** (10 tests; slowest `j005::sdk_rust` 32.9s, `j005::cli` 28.6s, `j010::cli` 12.4s, `j043::cli` 9.9s)
  - `vitest`: **36.0s** (4 tests run / **225 files skipped**, **49% import + 10% transform** = ~21s wasted scanning all 229 files; `J-005` = 31.3s)
  - `pytest`: **38.6s** (4 tests; `test_j005` = 31.2s)
  - Plus **~35s** overhead (`xtask journeys listings` re-listing all 4 runners + `test-tools` + post-step `inventory`).

#### C. Avoidable Binary Bloat Discovery (`readelf -SW` on `merge-gate/target/debug`)
- `target/debug/deps` = **41 GB**! Top binaries: `it-375859e63813ddc5` = **1.23 GB**, `goodfetch-foxhound` = **1.01 GB**, `goodfetch-bench` = **947 MB**, `goodfetch-collie` = **681 MB**.
- **Surprise root cause (NOT `.debug_*`!):** `ci/gate-build-env.sh` + `split-debuginfo = "unpacked"` already squeezed `.debug_*` down to **11.9%** (120–147 MB). Instead, **`.strtab` alone is 504 MB in `goodfetch-foxhound` (50.0%) and 600 MB in `it-*` (48.8%)**, plus `.symtab` 46–55 MB = **550–655 MB (54%) per binary!**
- Sampling `.strtab` shows **98.7% is `_R` Rust v0 mangled symbols** (1.58M+ symbols, avg 315 bytes, mostly from 590 statically linked dependencies since `debug = false` omits DWARF, not `.symtab`/`.strtab`).
- Every `nextest` test spawn & every CLI/daemon subprocess `execve()` mmaps a 0.7–1.2 GB binary, and every link writes 1+ GB to disk (`t2-suite-chunk-6` spent **625s in kernel `sys` time**!). Evaluating `strip = "symbols"` (or `mold` `--icf=safe` + `--gc-sections` + checking whether `line-tables-only` DWARF retains panic backtraces without `.symtab`/`.strtab`, or splitting giant `it` binaries) could cut binary sizes **~2× (1.2 GB → ~500 MB)** and shrink `target/` by ~20 GB.

---

### 3. Reliability & Harness Bugs / Gaps Pinpointed in Real Runs

1. **Orphan FD 8 Lock Leak (`unknown holder` failure on Pass 11-fail `20261202T213526Z`) — EXACT ROOT CAUSE:**
   - **Leak origin:** `ci/gate-host.sh:752` opens `goodfetch-bench-host.lock` with `exec 8>>"$lock_path"` (bash never sets `O_CLOEXEC`) and locks FD 8 via `perl` `flock(LOCK_EX | LOCK_NB)` (called from `ci/merge-pr.sh:781` and `ci/pre-merge.sh:226`).
   - **Inheritance into detached daemons:** Every gate child (`pre-merge.sh` → `xtask` → `just` → `nextest` → `smoke-journeys` `j010`/`j013`/`j043`) inherits FD 8. In `crates/goodfetch-collie/src/executable/daemon/launched.rs:56-98`, Unix `detach()` calls `command.process_group(0)` so the daemon survives process-group teardown, **but never closes inherited FDs `>= 3`** (lines 112–115 only sanitize Windows handles!).
   - **Failure mode:** When the gate exits, `gate_release_quiet_share_lock()` (`ci/gate-host.sh:772-773`) deletes `.lock.holder` and closes FD 8 in bash only — any lingering detached daemon still holds the OFD `flock`, causing the next gate to fail with `unknown holder` (`ci/gate-host.sh:759`).
   - **Dual fix:** (a) Close FD 8 before spawning gate children (`8>&-` on `ci/pre-merge.sh` in `ci/merge-pr.sh` and on `start_gate_dag` in `ci/pre-merge.sh`, OR hold the lock in a dedicated tiny `perl` sidecar whose stdin pipe EOFs on parent exit so bash never holds FD 8 open to children); (b) In `launched.rs:95` Unix `detach()`, add `pre_exec` calling `close_range(3, u32::MAX, 0)` (with fallback loop) so Goodfetch daemons never leak caller FDs in production or tests.

2. **Flaky `sdks/python/collie/tests/journeys/test_j046.py::test_j046` (Pass 10 L35423):**
   - **Exact failure:** `test_j046.py:196`: `assert (offline_report.recording.misses or []) == []` failed with `Left contains one more item: 'GET http://2.catalog.test:37659/favicon.ico'`.
   - **Root cause:** Classic Chromium async favicon race: in `record_run` (`test_j046.py:114-125`), `page.goto()` + `page.read()` + `started.finish()` completed in ~110ms before Chromium asynchronously fetched `/favicon.ico`, so the WARC recording omitted `/favicon.ico`. In `offline_run` (`test_j046.py:127-135`), Chromium fired `/favicon.ico` slightly earlier before `finish()`, hitting a recording miss!
   - **Fix:** Either serve `<link rel="icon" href="data:,">` on the Proving Ground product page fixture (or wait for favicon/network-idle during `record_run`, or ignore implicit browser `/favicon.ico` misses in replay-miss assertions if product contract allows — fixing the Proving Ground fixture page is cleanest and eliminates the race for Rust/TS/Python twins simultaneously).

3. **5 Additional Concrete Harness Gaps Observed in Pass 9/10/11:**
   - **A. `stress` serial 20× bash loop (`ci/just/test.just:1084-1095`) + missing `HeavyT3` exclusions (`xtask/src/runners.rs`):** Pass 10 ran 1,489 tests × 20 **sequential** `cargo nextest run` invocations (30,309 test-s → 1,263s ideal @ 24 cores, actual **6,676s = 5,413s idle barrier waste**!), and `is_heavy_nextest()` missed `exports::` (203s + 41s + 41s), `outcomes::` (203s), `learned_rules::` (207s), `governor::` (133s), `goodfetch-bench::it` (56s Valgrind), `xtask::it stress::` (62s), and `xtask::it gate_hardening::` (44s + 29s).
   - **B. `xtask/modules.toml` global invalidation cascade (Pass 10 L349-378):** Touching `xtask/modules.toml` forced full reruns of `cross-compile` (379s), `counts-fast` (45s), `tlc` (147s), `miri` (445s), `loom` (340s), `docs-site-*` (94s), `t2-suite`, `stress`, `smoke-journeys` — none of which depend on `xtask`'s internal module layout!
   - **C. `docs-samples extract` non-idempotent overwrite (`ci/pre-merge.sh:256`, Pass 11 L383):** Printed `37 written, 0 unchanged` on an identical retry HEAD, bumping mtimes and forcing **54.9s** of redundant Cargo recompilation (`test-tools` 11.3s + `chunk-1` 43.6s)!
   - **D. `smoke-journeys` T2 dedup disabled under known-failures (`dag_exec.rs:1639`):** `capture_t2_smoke_evidence` requires `!non_rust_waived`, so whenever `ci/known-failures.toml` waives *any* unrelated Vitest/Pytest test, `smoke-journeys` refuses to reuse already-passed `J-002`/`J-005`/`J-013`/`J-043` XML passes and re-runs Vitest (36s) + Pytest (39s) + listings (~25s) serially!
   - **E. Duplicate live runner listings 4–5× per gate (~150s wasted):** `gate-plan` (20s), `t2-suite` post-step `inventory_check` (**77–79s!**), `stress select` (~25s), `smoke-journeys` `journeys listings` (~25s) + `inventory` (~25s) all re-invoke `nextest list`/`vitest list`/`playwright --list`/`pytest --collect-only` on the exact same immutable `HEAD`!
   - **F. Shadow cache false-hit poisoning (Pass 11 L33405):** `hits=0 misses=48 false_hits=34` on identical HEAD because 1 failed Python test (`test_j046`) recorded all 34 green Rust crates as `prior=fail`.

---

### 4. Ranked ROI Optimization Matrix (Beyond PR #4353 & Spec #4360)

| Rank | Optimization | Exact Measured Current | Projected Saved | Effort | Risk | Proposed Spec / Ticket |
|---:|---|---:|---:|---|---|---|
| **1** | **Fix `stress` serial 20× barrier + classify `>30s`/E2E/Valgrind/harness tests as `HeavyT3`** (`runners.rs`, `test.just:1084`, nextest `--stress-count` / parallel sharded iterations) | **6,676s** (Pass 10) | **5,800–6,400s** (worst-case PRs); ~200s avg | Medium | Low (ADR 0064 Option A already permits) | **Spec A / T1–T2** |
| **2** | **Fix `miri`/`loom` vs `t2-suite` token starvation** (`dag.rs:258-307`, `budget.rs:373`: prioritize `t2-suite` over `loom` or cap `miri`/`loom` at 6 tokens so `6+6+12=24`) | **350s idle wait** (Pass 9 & 10) | **280–350s** on formal-triggered PRs | Low (10 LOC) | Very Low | **Spec B / T1** |
| **3** | **Eliminate 6-chunk alphabetical barriers → unified LPT / slowest-first nextest + move top 6 `>50s` tests to `HeavyT3`** (`dag_exec.rs:1719`, `.config/nextest.toml`, `--binaries-metadata`) | **563–593s** Rust chunks | **210–285s** on every full T2 | Medium | Low (preserves fail-fast & JUnit) | **Spec A / T3** + **Spec B / T2** |
| **4** | **Cache immutable per-`HEAD` 4-runner listings once (parallel on miss)** across `gate-plan`, `t2-suite inventory` (**79s**!), `stress`, `smoke-journeys` | **~150–170s** (79s in `t2-suite` alone) | **120–145s** on every T2 | Medium | Low (content-keyed by `HEAD` + env) | **Spec B / T3** |
| **5** | **Shard Playwright `pages.spec.ts:26` (74s → ~15s) + rebalance non-Rust DAG tokens so `pytest` starts immediately** (`dag.rs:394-650`: e.g. pw=6, vitest=9, pytest=9 or pw sharded first) | **308–313s** non-Rust critical path | **90–125s** on every full T2 | Low | Very Low | **Spec B / T4** |
| **6** | **Fix `smoke-journeys` per-variant T2 dedup (`dag_exec.rs:1639`), parallelize `nextest`/`vitest`/`pytest`, & pass exact 4 Vitest file paths** (stop scanning 229 files!) | **143s** | **85–110s** (down to ~33–40s!) | Low | Low (per-variant JUnit check stays fail-closed) | **Spec B / T5** |
| **7** | **Fix `docs-samples extract` write-if-changed idempotency** (stop touching 37 unchanged files & triggering 55s Cargo rebuilds) | **54.9s** rebuild on Pass 11 | **50–55s** on retries / warm slots | Trivial (15 LOC) | None | **Spec C / T1** |
| **8** | **Scope `doctests` to crates with actual doctests (5/42 crates, 5.3s vs 59–63s)** (`ci/just/test.just:1388`) | **59–63s** | **45–53s** on every T2 | Low | Very Low (static/rustdoc check enforces list) | **Spec B / T6** |
| **9** | **Fix `xtask/modules.toml` invalidation blast radius** (scope `xtask` metadata to `xtask`-only steps, not `cross-compile`/`miri`/`loom`/`docs-site`) | **~900s** wasted on Pass 10 | **100–900s** whenever `xtask/modules.toml` changes | Low | Low | **Spec C / T2** |
| **10** | **Parallelize `fetch` & skip no-op `fetch.sh` scripts via single stamp** (25 sequential scripts in pre-`os-services`: 65–99s) | **65–99s** | **35–55s** on every `just merge` | Low | Low | **Spec C / T3** |
| **11** | **Split `conformance/mcp/tests/client-matrix.test.ts` (129s serial) & fix `xtask::it test_tiers` 8× lock contention (356 CPU-s)** | 129s Vitest file / 356 CPU-s Rust | **30–50s** wall | Low | Very Low | **Spec A / T4** |
| **12** | **Trim 504–600 MB `.strtab` bloat in 1.0–1.2 GB test binaries** (investigate `strip = "symbols"` w/ `line-tables-only` DWARF or `--icf=safe` / split `it` bins) | 41 GB `target/`, 625s kernel `sys` time | **~20–40s** link+exec + **~20 GB disk** | Medium (benchmark) | Medium (verify backtraces) | **Spec D / T1** |
| **R1** | **[P0 Reliability] Fix FD 8 lock leak (`ci/gate-host.sh:752` + `launched.rs:95` `close_range`)** | Aborted Pass 11 (`unknown holder`) | Eliminates stuck-host lockouts | Low | Very Low | **Spec C / T4 (Hotfix!)** |
| **R2** | **[P0 Reliability] Fix `test_j046` `/favicon.ico` race** (`ProvingGround` `<link rel="icon" href="data:,">`) + per-crate shadow status | Caused Pass 10 full T2 failure + 34 shadow false-hits | Eliminates Pass 10–class flake retries (**1,269s+** saved per avoided retry!) | Trivial | None | **Spec C / T5 (Hotfix!)** |

**Combined steady-state projection (full T2 PR, beyond PR #4353 & Spec #4360):**
- Full `t2-suite`: **1,028–1,054s → ~420–480s** (**-55%**)
- Full `just merge` T2 (warm slot, post-#4360): **~21–44m → ~8–11m**, and worst-case `stress` PRs: **152m → ~12–15m** (**>10× speedup**)!

**Proposed Grouping:**
- **Hotfix PR (Spec C — immediate, 1–2 hrs, zero risk):** R1 (FD 8 `CLOEXEC`/`8>&-` + daemon `close_range`), R2 (`test_j046` favicon + shadow per-crate status), #7 (`docs-samples extract` idempotency), #9 (`xtask/modules.toml` scoping), #10 (parallel/stamped fetch).
- **Spec A (Test Tiering & Stress Concurrency):** #1 (`stress` parallelized iterations + `HeavyT3` duration/module policy), #3a (move `>50s` / Valgrind / E2E tests to `HeavyT3`), #11 (`test_tiers` & `client-matrix` de-serialization).
- **Spec B (Gate Execution Engine Phase 2):** #2 (`miri`/`loom`/`t2-suite` token priority), #3b (unified LPT nextest + `--binaries-metadata`), #4 (shared per-`HEAD` 4-runner listing cache), #5 (sharded Playwright + non-Rust token rebalance), #6 (`smoke-journeys` parallel + per-variant dedup + exact file args), #8 (scoped doctests).
- **Spec D (Binary Footprint Spike):** #12 (504–600 MB `.strtab` reduction benchmark & backtrace verification).
