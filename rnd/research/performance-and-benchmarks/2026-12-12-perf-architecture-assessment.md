# Consolidated Multi-Model Performance & Architecture Assessment — Goodfetch (`40b9b917b5`)

**Date:** `2026-12-12T03:30Z`  
**Pinned Commit Reviewed:** `40b9b917b5e43d368183b4b99b4a7d9e36dfda0b` (clean read-only checkout)  
**Independent Assessors Synthesized (4/4 completed across 3 distinct model families):**
1. **Gemini 4 Neon XHigh #1 (`assess-http-nx`)** — HTTP hot path, Frontier/SQLite, benchmark fairness, startup/RSS (`report-neon-http-nx.md`, 54 KB)
2. **Gemini 4 Neon XHigh #2 (`assess-arch-nx`)** — Browser `rendered`, Collie Guard/`egress_proxy`, architecture, strategic plan (`report-neon-arch-nx.md`, 64 KB)
3. **Astra 6.3 Max (`gpt-6.3-astra`, `reasoning_effort=max`, Codex CLI)** — Full 6-section end-to-end audit (`report-astra-6.3-max.md`, 83 KB)
4. **Fable 5.2 xhigh (`claude-fable-5-2`, `--effort xhigh`, Claude CLI, 4 parallel subagents)** — Full 6-section end-to-end audit (`report-fable-5.2-xhigh.md`, 25 KB)

*All critical code citations (`run_state.rs:432, 2021-2029`, `egress_relay.rs:905, 995`, `check.js:242-246, 461-466`, `xtask/src/rss/peak.rs:63-78`) were independently re-verified by the coordinator directly against `40b9b917b5`.*

---

## 1. Executive Consensus Verdict (4/4 Unanimous)

1. **Architecture Verdict — KEEP the product architecture; DO NOT rewrite around Spider.**
   - All 4 reports unanimously agree: dual-product composition (`Collie` ⊂ `Foxhound`, ADR 0084), `attached-engine` / Daemon JSON-RPC boundary (ADR 0024), Frontier + Page-analysis + Resource governor semantics (ADR 0138), Guard-by-default browser safety (ADR 0019), and the local `EgressRelay` security model are **fundamentally sound**.
   - **JSON-RPC is NOT the HTTP bottleneck:** `raw`/`handled` sends only **3 JSON-RPC messages total** (`hello`, `crawl.start`, `run.finish`) for 10,000 pages (~0.76% wall overhead). Switching to an in-process Rust library would barely move 10k HTTP throughput (`3,040 -> ~3,085 p/s`).
2. **`#1932` Strategic Verdict — DO NOT freeze all proposed ceilings today.**
   - All 4 reports unanimously recommend **holding formal timed & resident-memory ceiling acceptance in `#1932`** and running a **short, targeted pre-M3 optimization & measurement-integrity sprint (~5–8 engineering days)** first (Fable recommends approving deterministic *counted* ceilings now while holding timed/RSS ceilings; all 4 warn against locking in broken baselines or starting `#1933`'s **90-day merge-blocking clock** on `foxhound.spider_instruction_ratio <= 1.00` while Foxhound sits at `~3.0×` CPU/page and `F1.bytes_allocated` `X3` sits at `234.45 = 117×` contract).
3. **Why Performance Trailed — Concrete Bugs, Mis-Tuned Defaults, and Hot-Path Waste (Not "Too Much Architecture"):**
   - One **2-line TCP bug (`TCP_NODELAY`)** explains nearly a full second (`+981 ms`) on Collie page loads.
   - One **real ADR 0019 safety bug** (`check.js:461-466`) hides inside Collie Guard-on's `-8.0%` headline win (`actionability/5` `false_success`).
   - One **measurement bug (`xtask/src/rss/peak.rs:63-78`)** fabricated the flat `28 MiB` idle RSS floor across both binaries (actual Hyperfine idle RSS: `14.3 MiB` Collie, `18.9 MiB` Foxhound).
   - **5–6 benchmark integrity bugs** invalidated several headline M1+M2 claims in *both* directions (most severely: `#2857` `handled` ran zero handlers; Spider `peak/matched` RAM bloat came from unpurged 32-thread `mimalloc` while Spider `system`/`jemalloc` beat Foxhound at every size; `rendered/matched` left Foxhound controls ON).

---

## 2. Cross-Model Audit of Prior Claims A–F

| Claim | Consensus Verdict | Cross-Checked Truth & What Was Refuted |
|---|---|---|
| **A.** `raw` marginal `7.56×` = `2.96×` CPU/p (`0.770` vs `0.260 ms`) × `2.55×` active cores (`2.53` vs `6.45`) | **VERIFIED (4/4)** (cause refined) | Math reproduced to 3 decimals by all 4 models. **Refinement:** `worker_threads = 2` is only *half* the concurrency cap — `#2200` proved raising `worker_threads` to `per_core` STILL capped `article_1000p` at `2.20` cores due to the single `deliver()` actor + single SQLite writer (`Durability::OFF`). Also, `#2200` never swept `raw/matched` (`realistic` offloaded to `CpuPool`). |
| **B.** No product feature justifies `6–7×` in `matched` | **PARTIAL / MOSTLY VERIFIED (4/4)** | Switched-off defaults don't explain it (`default` is far worse: `3.53 ms/p`, `11.9–13.6×` Spider CPU, `11.5 s` kernel CPU!). However, `matched` still retains SQLite Run-state batches (`Durability::OFF = BatchSync::Off`), leases, egress/scope/trap-link checks, and hooks. Exact split of intrinsic vs accidental CPU needs a 10k `matched` CPU profile. |
| **C.** Internet RTT (`20–100 ms`) shrinks the HTTP gap to `6–30%` | **REFUTED (4/4 Unanimous)** | Adding `0.43 ms` (actually `handled` wall delta, not `0.51 ms` CPU delta) to `RTT / 16` mixes throughput and latency. **Capacity model:** at `c=16`, loss is actually `0–2%`, BUT Foxhound saturates at **`c ≈ 65`** (`20 ms` RTT, `matched`) / **`c ≈ 38`** (`default`), whereas Spider scales to `c ≈ 500`. At `c=256, 20 ms` (standard multi-domain crawl / HTTP/2), demand is `11.6–12.8k p/s` and Foxhound delivers only `3.28k p/s` (`3.5–3.9×` slower even over WAN) while burning `3.0×–13.6×` more CPU per million pages (container density / host capacity limit). |
| **D.** Spider in-process vs Foxhound `attached-engine` JSON-RPC | **PARTIAL (4/4)** | Process boundary is real (`procs=2` vs `1`), **but per-page JSON-RPC overhead is REFUTED for `raw`/`handled`** (only **3 RPCs total** for 10,000 pages; ~25–50 ms startup only = `0.8%` on 10k). Meanwhile, `raw`/`handled` return `items = []` for Foxhound while Spider serializes 10k JSON records. |
| **E.** `rendered` (`55.7 p/s`, `61` procs, `4.76 GiB`, `149s` CPU) caused by 2 Chrome pools | **PARTIAL (4/4)** | Numbers exact (`8.31` busy CPUs out of 10 assigned, `52.5 s` kernel CPU vs Playwright `15.3 s`). It is **one** pool opening 2 Chromes due to `session_concurrency = 1` (16 isolated `BrowserContext`s) × `contexts_per_process = 8`, compounded by `max_uses = 50` (simultaneous rotation churn -> `32` contexts / `34` targets), `egress_relay` Nagle bug, Chrome sandbox ON (vs Playwright/Puppeteer `--no-sandbox`), Puppeteer warm browser reuse, and `first_party.rs:317-343` leaving `consent`/`hiding`/`page_check`/`egress_proxy` ON in `rendered/matched`. Raising `contexts_per_process` alone will NOT reach `27` procs because 16 isolated contexts still keep separate renderers. |
| **F.** Startup `jiff` (`33.5%`), `+egress_proxy` (`+981 ms`), Guard-off (`11.73` CDP), DuckDB idle RSS | **PARTIAL — 3 MAJOR REFUTATIONS** | 1. **Startup (Fable + Astra):** `jiff::tz::db` is `33.52%` of **6.68M GNU instructions (~1–2 ms)**, NOT one-third of the `25 ms` musl wall time! Hyperfine shows **`27.4 ms` kernel CPU vs `7.6 ms` user CPU** (`77–79%` kernel time — suspects: `executable.rs:1006-1008` state-file rewrite w/ 2× `fsync`, thread creation, mimalloc purge; needs `strace -c -f` on musl).<br>2. **Idle RSS `28 MiB` (Fable + Neon):** DuckDB is **REFUTED** (DuckDB-free Collie also reads `28.4 MiB`), AND **Fable found the smoking gun**: `xtask/src/rss/peak.rs:63-78` calls `getrusage(RUSAGE_CHILDREN)`, which inherits **`xtask`'s own `~28 MiB` fork high-water mark**! Actual Hyperfine idle RSS is **`14.3 MiB` (Collie)** and **`18.9 MiB` (Foxhound)**.<br>3. **Guard-off & `+egress_proxy`:** See §4 below (Nagle/Delayed-ACK + `actionability/9` 1,000 ms wait + `persist_page_state` + whole-trial CDP denominator). |

---

## 3. Code-Proven Root Causes: Foxhound HTTP (`raw` / `handled`) vs Spider

All 4 assessors independently traced one HTTP page through `crates/foxhound/` vs `spider-2.53.9` (`website.crawl_raw()`):

1. **Streaming HTML Pass Overhead (`crates/goodfetch-extractor/src/stream.rs:105-246, 485-489, 869-893, 971-1007`):**
   - Registers wildcard `element!("*", ...)`, `.text("*")`, `.comments("*")` to preserve `html5ever` tree-builder equivalence.
   - On **every HTML element**, allocates tag `String` + `Vec<(String, String)>` attributes, locks `Arc<Mutex<State>>`, and heap-boxes an `on_end_tag` closure. On **every `<a>`**, deep-clones the entire open ancestor stack (`Vec<Held>`).
   - Spider registers only `a[href]` + `base[href]` with zero wildcard, zero shadow stack, zero per-element closures.
2. **Discarded `EnqueuedLink` Materialization (`crates/foxhound/goodfetch-crawl/src/run_state/admission.rs:247-263, 356-433`) — *Astra 6.3 Max*:**
   - `defer_links()` allocates `Vec::with_capacity(batch.links.len())` and builds up to **`488,745` `EnqueuedLink` structs** over 10k pages inside the serialized admission path — then `code_free` discards the entire collection except `admitted.suspected`.
3. **51.2% Repeated Link Preparation + Double URL Parsing (`proving-ground/src/crawl/comparison/realistic.rs:7-19`, `goodfetch-crawl/src/enqueue/links.rs:465-479`, `goodfetch-frontier/src/admit.rs:298-348`, `goodfetch-engine/src/egress.rs:702`) — *Astra + Fable*:**
   - `250,097` of `488,745` anchor occurrences on the 10k `realistic` site repeat an `href` already present on the same page; Foxhound runs full URL resolution, scope, egress (which parses the URL a **second time** at `egress.rs:702`!), and identity keying before dedup.
   - **1M-URL scale warning (*Fable*):** `ci/quality-register.toml` records `frontier.admission_ns_per_url = 10.4 µs` per duplicate at 1M URLs → `0.3–1.0 ms/page` just for 30–100 repeated links at 1M scale.
4. **SQLite `RunState` Active on `durability = "off"` + Redundant Queries (`crates/goodfetch-engine/src/run_state.rs:432-433, 2021-2029`, `goodfetch-crawl/src/run_state/stored.rs:956-1035`, `lease.rs:300-351`, `work_items.rs:581-605, 1030, 1345-1394`) — *Neon HTTP*:**
   - `Durability::OFF` (`Self::batches(BatchSync::Off)`) still runs every claim and commit through ONE dedicated SQLite writer thread wrapped in `SAVEPOINT write` / `RELEASE write`, executing ~15–20 SQL statements/page including **3 duplicate lease checks** (`lease.rs:318`, `admission.rs:341`, `work_items.rs:1030`) and a **5-query `leasable_added` read-back** of rows just inserted!
   - Meanwhile Spider's `disk` feature stays 100% in RAM below 15,000 visited links (`A/spider/Cargo.toml:69-75`).
5. **`governor.worker_threads = 2` Meeting Inline Streaming (`crates/goodfetch-protocol/src/governor.rs:296, 367-372`, `goodfetch-fetch-tier/src/tiers.rs:705-721`, `untouched.rs:29-36`) — *All 4*:**
   - `governor.rs:369` assumes parsing runs on `CpuPool`, yet streaming `lol_html` runs inline on the 2 Tokio async workers! And `#2200` never swept `raw/matched` (`realistic` had learning/filters on -> offloaded to `CpuPool`).
6. **Unresolved `X3` Allocation Debt (`ci/quality-register.toml:115-122`) — *Astra*:**
   - `F1.bytes_allocated` sits at **`234.45` bytes/body-byte (`117.2×` contract `<= 2`)** under Exception `X3`; must be profiled and tracked separately from startup Callgrind.

---

## 4. Code-Proven Root Causes: Collie (`+egress_proxy` & Guard), Browser `rendered`, Startup & RSS

### 4.1 Collie `+egress_proxy` (`+981.5 ms` `/plain`, `+797.9 ms` `/ads`) — **Unanimous Top Suspect (4/4)**
- **Exact code:** `crates/goodfetch-page/src/egress_relay.rs:902-907, 995` never calls `set_nodelay(true)` on either browser or upstream TCP socket (unlike `crates/goodfetch-engine/src/transport.rs:451`), while `egress_relay/serve.rs:1066-1076` performs separate header + body `write_all` + `flush` calls on HTTP/1.1 keep-alive connections.
- **Exact arithmetic match:** On 6 Chromium connections, `/plain` (`150/6 = 25` waves × `40 ms` Linux Delayed ACK = **`1,000 ms`** vs **`+981.5 ms`**; `39.0 ms/resp`); `/ads` (`120/6 = 20` waves × `40 ms` = **`800 ms`** vs **`+797.9 ms`**; `39.6 ms/resp`) — even though `+egress_proxy` **eliminates 80% of CDP commands** (`40` vs `197`).
- **Action:** Verify immediately with a 2-line `set_nodelay(true)` + coalesced header+body write A/B test (Astra & Fable rightly note it's a top-confidence hypothesis until confirmed by a 5-min test).

### 4.2 Collie Guard-On Safety Bug & Guard-Off Latency — **Unanimous (3/4 + confirmed by coordinator)**
- **CRITICAL ADR 0019 SAFETY BUG (`crates/goodfetch-page/src/guard/check.js:157-165, 461-467`):** Collie Guard-on checks stability ONLY when CSS `getAnimations()` is active. On `actionability/5` (`moving`, JS `setInterval`), Collie clicks prematurely and produces a **`false_success`** rejected by the oracle — while Playwright passes `actionability/5` cleanly and fails `actionability/27` safely (`0` false clicks). Skipping Playwright's unconditional 2-rAF stability wait also accounts for Collie's nominal `-8.0%` wall lead!
- **Guard-Off (`+958 ms` slower wall despite *less* CPU than Playwright `5.57 s` vs `5.73 s`):**
  1. `check.js:242-246` checks `found.length > 1` BEFORE `if (force)` (`check.js:458`), sleeping the full **`1,000 ms` timeout** on `actionability/9` + `180 ms` on `actionability/27` (Playwright fails strict mode in `~2 ms`).
  2. `pages.rs:2835` → `sessions.rs:3269` → `carry.rs:940-1010` (`persist_page_state`) fires **`Storage.getCookies` + `Runtime.evaluate(localStorage)` synchronously on every action even with `durability = off`** (~168–206 wasted CDP round-trips!).
  3. `guard.rs:1312-1314` still invokes `CALL_SETTLED` on forced clicks (`5` CDP cmds vs `4`), and `collie_actions.rs:287` divides whole-trial `CdpEncodes` (`985`, including 19 `goto` + 38 `evaluate`) by `84` actions (`11.73`).

### 4.3 Foxhound `rendered` (`55.7 p/s`, `4.76 GiB`, `61` procs, `149.2 s` CPU vs Playwright `88.7 p/s`, `2.48 GiB`, `27` procs, `54.6 s` CPU)
- **5 compounding factors verified across all 4 reports:**
  1. `session_concurrency = 1` (`session_pool.rs:217-221`) → 16 isolated `BrowserContext`s vs 1 shared context + 16 tabs in Playwright/Puppeteer.
  2. `contexts_per_process = 8` (`governor.rs:442-446`, `pool/rules.rs:305`) → 2 full Chrome browser trees (`52.5 s` kernel CPU vs Playwright's `15.3 s`).
  3. `max_uses = 50` (`session_pool.rs:145-150`) → all 16 Sessions rotate simultaneously around page 800 (`32` contexts / `34` targets in `2183-ac1-cdp-trace.json`, causing the 60–67 process spike).
  4. Active controls & relay left ON in `rendered/matched` (`first_party.rs:317-343`: `egress_proxy` Nagle bug, `consent`, `hiding`, `page_check`), plus Chrome **sandbox ON** (vs Puppeteer `--no-sandbox` / Playwright default) and Puppeteer reusing Chrome across warm trials.
  5. **Important nuance (Astra + Fable):** Raising `contexts_per_process` alone only removes one browser's fixed overhead — it will NOT drop `61` procs to `27` while 16 separate `BrowserContext`s remain isolated. Run a controlled 5-row factor ablation (1 vs 2 Chromes, 1 vs 16 contexts, staggered rotation, matched controls) to price isolation honestly without silently breaking session isolation!

### 4.4 Startup (`25 ms`) & Idle RSS (`28 MiB`)
- **Idle RSS (`xtask/src/rss/peak.rs:63-78`):** `getrusage(RUSAGE_CHILDREN).ru_maxrss` inherits `xtask`'s own `~28 MiB` parent HWM on Linux, fabricating a flat `28.2–28.6 MiB` floor across Collie and Foxhound! Real Hyperfine idle RSS is **`14.3 MiB` (Collie)** and **`18.9 MiB` (Foxhound)**. DuckDB (`43.2 MiB` `.text` in Foxhound) adds only `+2.3 MiB` idle exec pages; splitting DuckDB is NOT a priority for idle RSS.
- **Startup (`21.4–25.0 ms`):** `Human::new` → `jiff::tz::db::zoneinfo::inner::walk` is `33.52%` of the 6.68M GNU instructions (~1 ms), worth making lazy (`executable.rs:584`), **but `77–79%` of shipped musl startup CPU (`27.4 ms` sys vs `7.6 ms` user) is kernel time** — run `strace -c -f` on shipped musl `attached-engine` (checking `executable.rs:1006-1008` state-file 2× `fsync`, thread creation, `mimalloc` purge-at-once).

---

## 5. Benchmark Fairness & Integrity Audit (Consolidated Across All 4 Reports)

| # | Defect | Direction | Exact Code Proof |
|---:|---|---|---|
| **1** | **`#2857` `handled` runs ZERO user handlers for Foxhound & Spider** (runs identical `crawl.start` / `crawl_raw()` as `raw`), while Crawlee-JS, Crawlee-Py & Scrapy execute real per-page callbacks + extraction | **Flatters Foxhound** (invalidates `3.8–5.9×` handled claim!) | `first_party.rs:274-275, 1096-1122` vs `crawlee-js/adapter.mjs:59-127`, `scrapy/adapter.py:245-285` |
| **2** | **Spider `peak/matched` uses stock `mimalloc` (`118 MiB` on 10k, unpurged 32 threads), while Spider `system` (`37.6 MiB`) and `jemalloc` (`48.9 MiB`) beat Foxhound (`60.2 MiB`) at EVERY size** | **Flatters Foxhound** (invalidates `#2205` "2× less RAM than Spider"!) | `competitors/spider/competitor.toml:26-47`, `compare.rs:1287-1295` |
| **3** | **Foxhound `raw`/`handled` returns `items = []` (`read_dataset = false`)** while Spider deduplicates & serializes all `1k–10k` JSON records; high-throughput oracle only checks HTTP `200` count | **Flatters Foxhound** | `first_party.rs:1143`, `compare.rs:1593-1626, 1813-1826`, `spider/src/main.rs:334-396` |
| **4** | **All `compare-*.json` ran with `page_cache_mode = "unchanged"`** (report claimed *"page-cache dropped"*); `B = 5` is below confirmatory floor (`7–10`) so **all Standings are `inconclusive` (`publishable: false`)**; `release-gate` decision = `failed` | **Integrity defect** | `compare.rs:876, 1528-1536`, `compare-report.json:99, 488-515`, `release-gate-release.json` |
| **5** | **`xtask/src/rss/peak.rs:63-78` `getrusage(RUSAGE_CHILDREN)`** fabricates a `28 MiB` idle RSS floor; warm `adapter.rs:1121-1125` adds `+25–62 MiB` of `goodfetch-bench` harness PSS to Foxhound | **Penalizes Foxhound** (distorts RSS ceilings!) | `xtask/src/rss/peak.rs:63-78`, `adapter.rs:1121-1125` |
| **6** | **`rendered/matched` leaves `egress_proxy`, `consent`, `hiding`, `page_check` & Chrome sandbox ON** for Foxhound; Puppeteer reuses Chrome across `--warm` trials; Collie ran linked GNU in-process (not shipped musl); `compare.rs:1840-1851` conflates safe `failed` refusals with `false_success_count` | **Mixed (penalizes Foxhound `rendered`; flatters Collie Guard-on & provenance)** | `first_party.rs:317-343`, `puppeteer-stagehand/adapter.mjs:203, 626-639`, `collie_actions.rs:205-288`, `compare.rs:1840-1851` |
| **7** | **Spider `100p` takes `426 ms` (`0.26` core) vs `131 ms` for `1,000p`** + Spider runs 2–6× above PG's certified envelope on loopback + `#2200` `rtt20` proxy shaper failed calibration (`within_tolerance: false`) | **Flatters Foxhound** at `100p`; uncalibrated `rtt20` | `compare-100.ndjson`, `2200-thread-sweep.json` |

---

## 6. Cross-Model Disagreements & Adjudication

Where the 4 reports differed slightly — and how to resolve each cleanly:

1. **Rewrite `Durability::OFF` to pure in-memory + raise `worker_threads` immediately (`Neon XHigh`) vs Profile first & keep `worker_threads = 2` provisionally (`Astra 6.3 Max` + `Fable 5.2 xhigh` nuance):**
   - **Adjudication:** **Profile first (Day 1–2), fix the 100%-certain waste immediately, then decide `Durability::OFF` & `worker_threads` on hard numbers!** Specifically:
     - Take ONE multi-thread CPU/allocation profile of `raw/matched` 10,000p (`samply` / `perf` / DHAT) + sweep `worker_threads` (`2, 4, 8, per_core`) on `raw/matched` 10k!
     - Land the zero-ambiguity cuts immediately (discarded `488k` `EnqueuedLink`s, per-document `href` dedup + removing double URL parse in `egress.rs:702`, deleting the 2 duplicate lease checks + 5-query `leasable_added` read-back, fast `a[href]` streaming in `stream.rs`).
     - Owner decides contractually (while `pre-release`!): should `run_state.durability = "off"` mean **zero SQLite run file** (pure in-memory Frontier, ~4–5× faster, no resume) OR **unsynced SQLite run file** (current ADR 0138)?
2. **Amend `foxhound.spider_instruction_ratio <= 1.00` (`Fable`) vs Target `<= 1.5×` (`~12–15k p/s`, `0.35–0.40 ms/p`, `Neon` + `Astra`):**
   - **Adjudication:** Both agree! Do NOT start `#1933`'s 90-day merge-blocking clock on `<= 1.00` today; re-measure after the targeted sprint, then set a realistic, contract-honest ceiling (`<= 1.5×` or scoped to an explicit lean/in-memory `durability = "off"` mode).

---

## 7. Ruthlessly Ranked Master Action Plan (Pre-M3 Targeted Sprint: ~5–7 Days)

| Rank | Cut & Exact Target (`file:line`) | Expected Impact | Effort | Risk | Timing |
|---:|---|---|:---:|---|---|
| **1** | **Fix Collie Guard-on safety bug (`actionability/5` `false_success`) + Guard-off `actionability/9` timeout + `persist_page_state`:** fix `check.js:461-467` (unconditional 2-frame stability), fail fast on `found.length > 1` under `force: true` (`check.js:242-246`), gate `sessions.rs:3269` (`persist_page_state`) off `durability=off`/per-click path, skip `CALL_SETTLED` when `forced` (`guard.rs:1312`), separate `false_success` vs `failed` in `compare.rs:1840-1851`. | Restores **ADR 0019 `19/19` safety (`0` false clicks)**; Collie Guard-off **`43.6 -> ~28–32 ms/act`** (beats Playwright) and `-200+` wasted CDP cmds. | **S–M** (1–2d) | Low | **BEFORE M3–M7** |
| **2** | **Verify & fix `EgressRelay` TCP Nagle + 40 ms Delayed ACK:** `set_nodelay(true)` on both sockets (`egress_relay.rs:902-907, 995`) + coalesce response headers & buffered first body chunk (`egress_relay/serve.rs:1066-1076`). | **Collie `+egress_proxy` & `default`: `-800 to -980 ms/page` (`~2×` faster!)**; **Foxhound `rendered`: `-2.0 to -2.5 s`!** | **S** (0.5d) | Very Low | **BEFORE M3–M7** |
| **3** | **Fix the 6 Benchmark & Measurement Integrity Bugs:** (a) fix `xtask/src/rss/peak.rs:63-78` (replace `getrusage(RUSAGE_CHILDREN)` with cgroup/child-only peak); (b) fix warm harness PSS leak (`adapter.rs:1121-1125`); (c) add fair Spider `jemalloc`/`system` comparison on `peak/matched` (`spider/competitor.toml:26-47`, `compare.rs:1287-1295`); (d) make `rendered/matched` actually matched (`first_party.rs:317-343`) + align Puppeteer warm Chrome launch + sandbox; (e) restore real handler workload in `#2857` `handled` (or relabel) + match `raw` item output; (f) enforce `page_cache_mode = cold` when claimed + confirmatory `B >= 7..10`. | Restores 100% trustworthy baselines for `#1932` & M3–M7; immediately drops reported idle RSS from bogus `28 MiB` to real `~14–19 MiB`. | **M** (2d) | Low | **BEFORE M3–M7** |
| **4** | **Profile 10k `raw/matched` + Land Zero-Risk HTTP Hot-Path Cuts:** (a) remove discarded `488,745` `EnqueuedLink` allocations (`admission.rs:247-263, 356-433`); (b) per-document `href` dedup (`250,097` repeats) + kill double URL parse (`admit.rs:298-348`, `egress.rs:702`); (c) delete 2 duplicate lease checks + 5-query `leasable_added` read-back (`admission.rs:341`, `work_items.rs:581-605, 1030`); (d) fast-path link-only `lol_html` (`stream.rs:105-246`, no `*` wildcard / no `Arc<Mutex>` / no ancestor clones when `formats` empty); (e) sweep `worker_threads` (`2..8`) on `raw/matched` (and offload or scale inline streaming); (f) resolve `X3` (`F1.bytes_allocated = 234.45`). | **Foxhound `raw/matched`: `3,282 -> ~8,000–15,000 p/s` (`2.5–4.5×` faster!), CPU/page `0.77 -> ~0.35–0.45 ms` (`-40–55%`), durable mode `~1.5–2×` faster.** | **M** (2–3d) | Low–Med | **BEFORE M3–M7** |
| **5** | **Controlled Browser `rendered` Placement Experiment & Pool Fix:** benchmark 1 vs 2 Chrome processes, 1 vs 16 contexts (decoupling stateless tab concurrency from per-session `BrowserContext` isolation per ADR 0143), staggered `max_uses` (`50 -> 250+`), and skipping `Fetch` pauses when unnecessary (`interception.rs:830-854`). | **Foxhound `rendered`: `55.7 -> ~80–100 p/s`, RAM `4.76 GiB -> ~1.3–2.2 GiB`, CPU `149s -> ~60–80s`.** | **M** (1–2d) | Low–Med | **BEFORE M3–M7** |
| **6** | **Trace Shipped Musl Startup Kernel Time (`strace -c -f`) + Lazy `Human`/Config/Pins:** fix `executable.rs:584` (lazy `Human`/`jiff`), skip `executable.rs:1006-1008` per-start state rewrite/fsync on `attached-engine`, share `pins.json` via `Arc`. | Cuts `25 ms` cold startup (both user `jiff` and the newly discovered `27 ms` kernel time!) toward `<= 10–12 ms`. | **S** (1d) | Low | **BEFORE or EARLY M3** |
| **7** | **Owner Contract Decision on `durability = "off"` & `foxhound.spider_instruction_ratio`:** decide whether `durability = "off"` bypasses SQLite completely (pure in-memory Frontier, no resume) and amend `#1933`'s `spider_instruction_ratio <= 1.00` 90-day clock to a realistic contract before triggering `#1933`. | Prevents an unavoidable 90-day CI lockup after `#1933` and settles `pre-release` durability semantics cleanly. | **Decision + S/L** | Owner | **BEFORE `#1933`** |
| **8** | **Re-Run Clean Confirmatory `#1932` Campaign (`B = 7..10`, 20-run RSS per ADR 0134) → Close `#1932` / `#1933` / `#440` → Unfreeze M3–M7 PRs (`#4575`–`#4580`, `#4117`).** | Clean, defensible, publishable baselines locked into `ci/perf-reference.toml` and Quality register. | **1 quiet day** | Zero | **End of Sprint** |
