# Foxhound Slow-3 Integration Tests Audit (`goodfetch-foxhound::it`)

## Summary

All three `goodfetch-foxhound::it` tests that exceeded `150s` during PR `#4354` `t2-suite` runs share **one identical root cause**: each crawls **200–204 HTTP pages on a single `ProvingGround` domain key** without overriding `politeness.domain.delay`, which defaults to **`1 s` (`1000 ms`) per request start** (ADR 0086, `crates/goodfetch-protocol/src/foxhound/settings.rs:240`).

As a result, each test spends **~200–204 seconds purely sleeping in `domain_delay`** and only **~2.5–4 seconds** doing actual work. Setting `"politeness": { "domain": { "delay": 0 } }` (matching existing `goodfetch-foxhound::it` tests such as `soak.rs:100`, `exports.rs:1352`, `body_limits.rs:127`, `analysis_budget.rs:280`) preserves **100% of behavioral coverage, page counts, and assertions** while cutting each test from **~203–207s down to ~2–4s** (~50–100x speedup, eliminating the `t2-suite` tail latency).

---

## Exact Timings from PR `#4354` Gate Logs

| Test (`goodfetch-foxhound::it`) | Run 1 (`20261203T000319Z-pr4354-3451479.log`) | Run 2 (`20261203T003949Z-pr4354-497256.log`) | Pages on 1 host | Implied sleep (`1s/req`) |
|---|---:|---:|---:|---:|
| `exports::an_export_answered_is_whole_after_the_engine_is_killed_during_the_next_call` | `PASS [202.474s]` | `PASS [203.005s]` | 200 (`shop.test`) | ~200s |
| `learned_rules::a_calendar_trap_closes_after_a_hundred_months_and_leaves_the_run_unverified` | `FAIL [207.469s]`* | `FAIL [207.444s]`* | 103 + 101 = 204 (`learning.test`) | ~204s |
| `outcomes::a_reader_that_stalls_does_not_hold_back_a_crawl_of_the_proving_ground` | `PASS [202.835s]` | `PASS [202.753s]` | 200 (`scale.test`) | ~200s |

\* Pre-existing known failure (`103 vs 102` pages before trap closes), tracked under `#4258` in `ci/known-failures.toml:575-580` (unrelated to runtime; its 207s runtime is still caused by `politeness.domain.delay = 1s`).

**Bonus finding in `exports.rs`:** Two additional tests calling `exports::crawl(..., 40)` (`a_write_the_full_filesystem_refuses_fails_with_file_write_failed_and_leaves_no_file` at `41.47s / 41.31s` and `an_export_at_the_critical_storage_level_fails_before_writing` at `41.15s / 41.27s`) also trigger `SLOW [> 30.000s]` for the exact same reason (`40 pages * 1s`).

---

## Classification & Issue Tracker Audit

- **`xtask/src/stress.rs` / `xtask/src/runners.rs` (`HeavyT3`)**: None of the three tests (`exports::`, `learned_rules::`, `outcomes::`) are classified as `HeavyT3` (`is_heavy_nextest` in `xtask/src/runners.rs:267-335`).
- **`.config/nextest.toml`**: All three modules are in `[profile.hermetic]` (line 245) and are **not** in `timing-sensitive` (line 219).
- **Recommendation on tiering**: **Keep all three in `[profile.hermetic]`** (do **not** reclassify to `HeavyT3`). They are pure HTTP-tier local `ProvingGround` tests with no browser, container, LazyFS, or soak workload; once `domain.delay = 0` is set, they are genuinely fast hermetic tests.
- **Open GitHub issues (`gh issue list --state open --search ...`)**: No open issue tracks the >150s slowness of these 3 tests. Only `#4258` (D9 known-failures baseline) mentions `a_calendar_trap_closes_after_a_hundred_months_and_leaves_the_run_unverified` for its functional `103 vs 102` assertion mismatch.

---

## Per-Test Root-Cause Analysis & Minimal Safe Fix Plan

### 1. `exports::an_export_answered_is_whole_after_the_engine_is_killed_during_the_next_call`
- **Source**: `crates/foxhound/goodfetch-foxhound/tests/it/exports.rs:413-456` (helper `crawl_with` at lines 69-92).
- **Root cause**: Calls `crawl((&mut engine, &site), "killed", 200)` -> `crawl_with(..., json!({}))` on `Site::engine` (`site.rs:48-66`, which sets only `fetch.tier = "http"`, `network.resolve`, `egress.private_ranges`). `crawl_with` sets `crawl.handler.concurrency = 1` and leaves `politeness.domain.delay` at the `1s` default. All 200 seeds target `shop.test`, serializing 200 requests behind 200 x 1s `domain_delay` waits.
- **Safety check**: Neither `exports.rs` nor `export_formats.rs` (the only cross-module caller of `exports::crawl`) asserts on `report["warnings"]`, `report["weakened"]`, or politeness behavior. Another test in `exports.rs:1352` already sets `"politeness": { "domain": { "delay": 0 } }`. Keeping `200` pages preserves the exact export payload size for the mid-export kill test.
- **Exact minimal fix**: In `crates/foxhound/goodfetch-foxhound/tests/it/exports.rs` inside `crawl_with` (line 75):
  ```rust
  settings["crawl"]["handler"] = json!({ "concurrency": 1 });
  settings["politeness"] = json!({ "domain": { "delay": 0 } });
  ```
  *(Also eliminates the 40s `SLOW` warnings on both tmpfs export tests in `exports.rs:649`.)*
- **Expected runtime**: `~203s -> ~2–3s` (and tmpfs tests `~41s -> ~1.5s`).

### 2. `learned_rules::a_calendar_trap_closes_after_a_hundred_months_and_leaves_the_run_unverified`
- **Source**: `crates/foxhound/goodfetch-foxhound/tests/it/learned_rules.rs:363-430` (helper `crawl_keying` at lines 73-160).
- **Root cause**: Runs two sequential crawls on `learning.test`: `calendar` (102 expected / 103 actual pages) and `agenda` (101 pages), each page enqueuing the next month one by one (`run_state.batch.per_attempt = true`, `handler.concurrency = 1`). `crawl_keying` leaves `politeness.domain.delay` at the `1s` default -> `(103 + 101) * 1s = ~204s` of pure `domain_delay` sleep.
- **Safety check**:
  - Do **not** put `politeness.domain.delay = 0` inside `crawl_keying` globally, because `with_learning_off_no_rule_is_learned_and_the_report_says_so` (`learned_rules.rs:301-353`) asserts exact `report["warnings"] == ["learning_off"]` and lowering `domain.delay < 1s` marks the run as pressing harder.
  - `a_calendar_trap_closes_after_a_hundred_months_and_leaves_the_run_unverified` asserts only on `refused`, `fetched`, `learned_rules`, `completeness`, and `completeness_reasons` — never on `warnings` or `weakened`.
  - `crawl_under` (`learned_rules.rs:60-68`) already exists to pass per-test top-level settings merged into `settings` (`learned_rules.rs:101-103`).
- **Exact minimal fix**: In `crates/foxhound/goodfetch-foxhound/tests/it/learned_rules.rs:365-377`, switch the two `crawl(...)` calls to `crawl_under(...)` with `json!({ "politeness": { "domain": { "delay": 0 } } })`:
  ```rust
  let no_delay = json!({ "politeness": { "domain": { "delay": 0 } } });
  let (env, proving_ground) = ground();
  let calendar = crawl_under(
      &env,
      &proving_ground,
      "calendar",
      &[("learning.test", "/calendar/2026/01")],
      no_delay.clone(),
  );
  let (agenda_env, agenda_ground) = ground();
  let agenda = crawl_under(
      &agenda_env,
      &agenda_ground,
      "agenda",
      &[("learning.test", "/agenda/2026/01")],
      no_delay,
  );
  ```
- **Expected runtime**: `~207s -> ~2–4s` (preserves 100% of the 100-month trap threshold and agenda boundary assertions; orthogonal to `#4258`).

### 3. `outcomes::a_reader_that_stalls_does_not_hold_back_a_crawl_of_the_proving_ground`
- **Source**: `crates/foxhound/goodfetch-foxhound/tests/it/outcomes.rs:43-133`.
- **Root cause**: Crawls `PAGES = 200` items on `scale.test` with `fetch_tiers::settings(&proving_ground, &json!({ "fetch": { "tier": "http" } }))` (lines 67-70), leaving `politeness.domain.delay` at the `1s` default -> `200 * 1s = ~200s` of `domain_delay` sleep.
- **Safety check**:
  - Asserts only on `lifecycle`, `fetched == 200`, `prefixes == 64`, `outcomes.len() == 200`, and `ended == true` — never on `warnings`/`weakened`/politeness.
  - Verified `crates/foxhound/goodfetch-crawl/src/outcomes.rs:86-101`: `run.outcomes` blocks on `reader.changed().await` until `!page.outcomes.is_empty() || !live`, so the `count > 0` prefix check (`outcomes.rs:104`) has **zero race** when the crawl runs faster.
  - Running at full speed actually exercises socket backpressure from the 64 unread `run.outcomes` responses more realistically than 1 req/sec.
- **Exact minimal fix**: In `crates/foxhound/goodfetch-foxhound/tests/it/outcomes.rs:67-70`:
  ```rust
  "settings": crate::fetch_tiers::settings(
      &proving_ground,
      &json!({
          "fetch": { "tier": "http" },
          "politeness": { "domain": { "delay": 0 } },
      }),
  ),
  ```
- **Expected runtime**: `~203s -> ~2–3s`.

---

## Aggregate Impact

- **3 target tests**: `~203s / ~207s / ~203s` -> **`~2–4s` each** (~600s CPU-slot wall time saved; eliminates all three `>150s` tail blockers in `t2-suite`).
- **2 bonus `exports` tmpfs tests**: `~41s` each -> **`~1.5s` each**.
- **Zero assertions weakened, zero page counts reduced, zero tier downgrades.**
