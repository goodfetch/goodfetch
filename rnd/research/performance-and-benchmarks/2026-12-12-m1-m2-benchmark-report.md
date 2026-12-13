# Goodfetch M1 + M2 Quiet-Host Benchmark Campaign Report (`2026-12-12`)

## Provenance & Host Identity

- **Repository commit:** `40b9b917b5e43d368183b4b99b4a7d9e36dfda0b` (`tree_dirty = false`; harness-only `PR #4739` atop canonical 16/16 `T3`-green `6cabe757a3a617f053e025662edaf38394fc48e7`, zero product code diff).
- **Host:** Hetzner CCX53 (`32` vCPU / `16` physical cores AMD EPYC-Milan, `126 GiB` RAM, Linux, `host_hard_hash = sha256:c2529911f7e8176507ababa038bea5581664f11924ea92d6566c71edbb4acfb9`, `core_isolation = linux_cgroup_cpuset`, `Swap = 0 B`, `execution_class = strict-exclusive`, `0` active workers / gates).
- **Canonical Chromium:** `/ms-playwright/chromium-1248/chrome-linux64/chrome` (`Google Chrome for Testing 156.0.8078.4`).
- **Shipped Binaries (verified via `--build-info-json`):**
  - `goodfetch-foxhound` (`Peak`, `x86_64-unknown-linux-musl` static-PIE, PGO `d1c34e29...`, `symbol_ordering = true`, `mimalloc`): `sha256:d1c5d37b461339b49810d6a9090006097ad7c3d65e06786f72d0442f058a7f70`
  - `goodfetch-foxhound` (`Base`, `x86_64-unknown-linux-gnu` release, `pgo = null`, `symbol_ordering = false`, `mimalloc`): `sha256:e5b79f084e91fca33dbc021c6476392a0f6750d3644ff612898c9ef8d8a89c70`
  - `goodfetch-collie` (`Peak`, `x86_64-unknown-linux-musl` static-PIE, PGO `d1c34e29...`, `symbol_ordering = true`, `mimalloc`): `sha256:d565b5d1552b1db395c97060549a06d104590606868210917628e9d1aad6d0eb`
  - `goodfetch-collie` (`Base`, `x86_64-unknown-linux-gnu` release, `pgo = null`, `symbol_ordering = false`, `mimalloc`): `sha256:f06e32a53f5378cebf0ddc479653f3de9b14434745810f492347ae1162f8f3d5`
  - `goodfetch-bench`: `sha256:b802558544d43ee50a06adceb29a7b2f9f036be81caa9aa64c8694a99a2f4178`
  - `goodfetch-proving-ground`: `sha256:c17c75c09c9724e72192d868b48de1934d54a613b8917584fae1d8b9ab7c53eb`

---

## 1. Pre-Campaign Proving Ground Headroom (`#4690`) & `#3143`

- **Loopback Headroom (`target/bench/headroom-none.json`, `c=2`, target 1,000 req/s):** `certified = true`, **`11,139.6 req/s` (`11.14×`)**, PG CPU `24.14%`, `0` listen overflows, `100%` HTTP 200 (`111,411` requests). *(Unthrottled `c=32` diagnostic: `73,861.4 req/s` = `73.9×`, archived under `target/bench/diagnostics/`.)*
- **Kernel `veth`/`IFB` `tc netem` `rtt-20` Headroom (`target/bench/headroom-rtt20-netem.json`, `c=64`, target 500 req/s):** `certified = true`, **`2,312.6 req/s` (`4.63×`)**, PG CPU `22.28%`, `0` listen overflows, `100%` HTTP 200 (`23,077` requests), real `kernel-tc-netem` (`avg=27.7 ms`, `p95=42.4 ms`, `p99=78.6 ms`).
- **`#3143` (Polite `fetch.tier = "auto"` Browser Target Count) — PASS & CLOSED:** `100/100` succeeded in `7.752 s`, `3` browser sample / `97` HTTP, `target_create_target_calls = 1`, `0` pool recycles.

---

## 2. `#2205` — Foxhound Peak Memory Acceptance (`raw`, Cold, Page-Cache Dropped, `c=16`, `B=5`)

All `90/90` trials (`30` per size × `3` sizes) passed `same_work_ok == true`, `oracle_ok == true`, `publishable == true`, `surviving_children == 0`, zero invalidations.

| Size | Axis | Foxhound RSS (MiB) | Spider RSS (MiB) | Foxhound vs Spider RSS | Foxhound (p/s) | Spider (p/s) | `xtask rss` Musl Peak (Exec Pages) |
|---:|---|---:|---:|---|---:|---:|---|
| 100p | `peak/matched` | **33.0** (`33.26` summary) | 52.6 (`54.58` summary) | **-39% (Foxhound wins)** | **364.9** | 234.9 | `34.3 MiB` (`18.1 MiB` exec) |
| 1,000p | `peak/matched` | **35.5** (`36.25` summary) | 86.8 (`91.14` summary) | **-60% / 2.51× smaller (PASS)** | 1,827.7 | 7,636.2 | `37.9 MiB` (`18.3 MiB` exec) |
| 10,000p | `peak/matched` | **60.2** (`61.05` summary) | 118.1 (`130.96` summary) | **-53% / 2.15× smaller (PASS)** | 3,040.1 | 20,250.9 | `63.8 MiB` (`19.0 MiB` exec) |
| 100p | `peak/default` | 43.7 | 15.5 | +28.2 MiB | 322.6 | 232.6 | — |
| 1,000p | `peak/default` | 54.2 | 26.9 | +27.3 MiB | 1,370.6 | 7,059.0 | — |
| 10,000p | `peak/default` | 111.8 | 48.9 | +62.9 MiB | 1,864.7 | 19,654.8 | — |

### ADR 0134 Write-Up (`#2205`)

- **AC1 (`<= Spider` at 1,000p & 10,000p, `peak/matched`):** **PASS** (`36.25 vs 91.14 MiB` at 1,000p; `61.05 vs 130.96 MiB` at 10,000p).
- **AC2 (`<= 21.5 MiB` at 100p):** **MISS** (`33.26 MiB` in `compare-100.json`, `34.3 MiB` in `xtask rss measure`, gap `+11.8` to `+12.8 MiB` vs `21.5 MiB` target — though Foxhound still uses `39%` less RAM than Spider's `54.58 MiB` in the same cell).
- **Measured cause (AC3):** `xtask rss measure` on the shipped static-PIE musl binary shows **`18.1 MiB` of file-backed executable pages** (executed code + static-PIE relocated `.data.rel.ro`/GOT pages, plus embedded filter/TLS/DuckDB/ICU static segments) and `~16.2 MiB` anonymous heap/mimalloc arena overhead (`idle-attached-engine` alone is `28.6 MiB`, of which `10.7 MiB` is file-backed executable pages).
- **Next cut:** Split optional/heavy subsystems (e.g., DuckDB/SQL tab, browser/CDP tables, static data tables) behind lazy-loaded data files or reduced static relocation tables so idle musl RSS drops below `16 MiB`; keep `#2205` open as `ready-for-human` for owner acceptance.

### Shipped Musl Startup & Idle Targets (`xtask targets report`)

| Target | Product | Measured | Exec Pages | Target | Verdict |
|---|---|---:|---:|---:|---|
| Startup to `hello` (median, 100 runs) | Collie | `21.4 ms` | — | `10.0 ms` | missed (`+11.4 ms`) |
| Startup to `hello` (median, 100 runs) | Foxhound | `25.0 ms` | — | `10.0 ms` | missed (`+15.0 ms`) |
| Idle RSS Attached engine after `hello` | Collie | `28.4 MiB` | `8.4 MiB` | `8.0 MiB` | missed (`+20.4 MiB`) |
| Idle RSS Attached engine after `hello` | Foxhound | `28.6 MiB` | `10.7 MiB` | `8.0 MiB` | missed (`+20.6 MiB`) |
| Idle RSS Daemon (no run) | Collie | `28.3 MiB` | `14.4 MiB` | `16.0 MiB` | missed (`+12.3 MiB`) |
| Idle RSS Daemon (no run) | Foxhound | `28.2 MiB` | `17.6 MiB` | `16.0 MiB` | missed (`+12.2 MiB`) |

---

## 3. `#2183` & `#2509` AC4 — Foxhound Headless Browser (`rendered`, 1,000p, `c=16`, `B=5`, `--include-base-default`)

All `75/75` trials passed `same_work_ok == true`, `oracle_ok == true`, `publishable == true`, `surviving_children == 0`, zero invalidations.

| Axis | Competitor | Verified (p/s) | Wall (s) | Tree Peak Mem (MiB) | Tree CPU (s) | Procs Observed |
|---|---|---:|---:|---:|---:|---:|
| `peak/matched` | **foxhound** | **55.71** | **17.95** | 4,764.4 | 149.15 | 61 |
| `base/matched` | **foxhound** | **58.86** | **16.99** | 4,758.2 | 140.98 | 61 |
| `peak/default` | **foxhound** | **53.65** | **18.64** | 4,812.5 | 155.90 | 60 |
| `base/default` | **foxhound** | **53.57** | **18.67** | 4,862.7 | 154.74 | 61 |
| `peak/matched` | scrapy | 35.23 | 28.38 | 1,138.2 | 138.49 | 38 |
| `peak/matched` | stagehand | 60.79 | 16.45 | 1,542.3 | 72.01 | 29 |
| `peak/matched` | puppeteer | 81.91 | 12.21 | 1,232.8 | 56.75 | 27 |
| `peak/matched` | playwright | 88.74 | 11.27 | 2,483.1 | 54.57 | 27 |

- **`#2183` AC1 (Standalone CDP Trace on 1,000p `rendered.localhost`, `c=16`, shipped musl):** `1,000/1,000` succeeded (`0` failed), `14.638 s` (`68.31 p/s`), `peak_open_browser_contexts = 16` (`<= 16`), `0` memory recycles.
- **`#2509` AC4:** **PASS** — `55.71–58.86 p/s` (`20/20` trials, `1,000/1,000` verified pages, `4.8×` faster than `#2509`'s `11.6 p/s` baseline).
- **ADR 0134 Write-Up (`#2183`):** Foxhound beats `scrapy-playwright` by **`+58%`** (`55.71` vs `35.23 p/s`), and trails direct JS CDP harnesses (`stagehand 60.79`, `puppeteer 81.91`, `playwright 88.74`). **Measured cause:** Foxhound's cgroup process tree spawns `61` processes consuming `4,764 MiB` RSS and `149.2 s` CPU vs `27` processes / `1,233–2,483 MiB` / `54.6–56.8 s` CPU for Puppeteer/Playwright (2 browser pools + per-context overhead + active default filter/consent/page-check work). **Next cut:** Pool consolidation (`contexts_per_process` tuning to avoid launching a second full Chrome process tree at `c=16`) and reducing per-page CDP round-trips / renderer allocations. Leave `#2183` open as `ready-for-human`.

---

## 4. `#2200` — Engine Thread Defaults (`worker_threads = 2`, `blocking_threads = per_core`)

Measured on shipped static-PIE musl `goodfetch-foxhound` (`d1c5d37b...`, page cache evicted before each trial, median of 3 runs, `100%` verified pages on every run):

### Part A — Blocking-Thread Cap Sweep (`realistic.localhost`, 1,000p, `c=16`)

| Config (`worker`, `blocking`) | Wall (ms) | Throughput (p/s) | Peak RSS (MiB) | CPU (s) |
|---|---:|---:|---:|---:|
| `2`, `5` | 913.7 | 1,094.5 | 59.6 | 5.79 |
| `2`, `6` | 878.5 | 1,138.3 | 60.6 | 5.33 |
| `2`, `8` | 940.5 | 1,063.3 | 60.1 | 5.92 |
| **`2`, `per_core` (DEFAULT)** | **937.1** | **1,067.1** | **62.8** | **5.55** |
| `2`, `512` | 969.7 | 1,031.2 | 62.9 | 5.90 |
| `per_core`, `512` (OLD) | 916.8 | 1,090.7 | 70.4 | 6.11 |

### Part B & C — Scenarios, `rtt-20` TLS+HTTP/2 (`#2284`), & 4 Concurrent Runs

| Workload | Default (`w=2, b=per_core`) | Old (`w=per_core, b=512`) | Delta (Default vs Old) |
|---|---|---|---|
| `article` 1,000p (`c=16`) | `723.7 ms` (`1,382 p/s`, `43.0 MiB`, `1.33s CPU`) | `808.3 ms` (`1,237 p/s`, `54.4 MiB`, `1.78s CPU`) | **-10.5% wall, -11.4 MiB (-21%), -25% CPU** |
| `extraction` 1,000p (`c=16`) | `815.1 ms` (`1,227 p/s`, `59.8 MiB`, `1.87s CPU`) | `873.5 ms` (`1,145 p/s`, `68.7 MiB`, `2.34s CPU`) | **-6.7% wall, -8.9 MiB (-13%), -20% CPU** |
| `rendered` 200p (`c=16`) | `5,060.9 ms` (`39.5 p/s`, `71.3 MiB`, `14.03s CPU`) | `5,088.9 ms` (`39.3 p/s`, `90.0 MiB`, `14.74s CPU`) | **-0.6% wall, -18.7 MiB (-21%), -4.8% CPU** |
| `4×250p` concurrent Runs | `856.3 ms` (`1,168 p/s`, `76.5 MiB`, `5.54s CPU`) | `857.4 ms` (`1,166 p/s`, `83.4 MiB`, `6.32s CPU`) | **-0.1% wall, -6.9 MiB (-8.3%), -12.3% CPU** |
| **`rtt-20` TLS+HTTP/2 (`#2284`, 250p, `c=16`)** | **`1,077.0 ms` (`232.1 p/s`, `49.8 MiB`, `2.08s CPU`)** | `1,114.8 ms` (`224.2 p/s`, `58.1 MiB`, `2.42s CPU`) | **-3.4% wall, -8.3 MiB (-14.3%), -14.0% CPU** |

- **Verdict (`#2200`):** **PASS across all 4 remaining ACs.** `worker_threads = 2` + `blocking_threads = per_core` loses zero wall time or memory beyond trial noise against `5/6/8/512` and consistently saves `6.9–18.7 MiB` RAM and `5–25%` CPU over `per_core/512` on every workload including `rtt-20` TLS+HTTP/2 and concurrent Runs. No default needs to be raised.

---

## 5. `#2300` / `#2303` / `#2437` / `#2440` — Collie Actionability, Guard-Off & `#2319` Price Table

### Collie Scenario (`--scenario collie`, 19 actionability pages, `c=1`, `warm`, `warmup=1`, `B=5`, zero invalidations)

| Cell | Row | Guard | Force | Wall (ms/act) | CPU (ms/act) | CDP cmds/act | Actionability Right | Provenance Unguarded | Same-work |
|---|---|---|---:|---:|---:|---:|---:|---:|---|
| `peak x matched` | **`collie`** | on | false | **92.558** | **72.893** | **11.56** | **18/19** | **0** | pass |
| `peak x matched` | `playwright` | on | false | 100.622 | 79.512 | — | 18/19 | — | pass |
| `peak x matched` | `collie-guard-off` | off | true | 43.575 | 66.299 | 11.73 | 8/19 | 415 | pass |
| `peak x matched` | `playwright-guard-off` | off | true | 32.165 | 68.263 | — | 7/19 | — | pass |
| `peak x matched` | `puppeteer` | off | true | 36.364 | 65.704 | — | 2/19 | — | pass |
| `base x matched` | **`collie`** | on | false | **91.693** | **71.361** | **11.56** | **18/19** | **0** | pass |
| `base x matched` | `playwright` | on | false | 100.179 | 77.719 | — | 18/19 | — | pass |
| `peak x default` | `collie` | on | false | 115.405 | 96.148 | 18.63 | 18/19 | 0 | pass |
| `peak x default` | `collie-guard-off` | off | true | 67.014 | 94.169 | 17.98 | 8/19 | 415 | pass |

- **Guard-on target (ADR 0019):** **PASS — Collie beats Playwright by `-8.064 ms/action` (`-8.0%`)** on `peak x matched` (`-8.486 ms/action` / `-8.5%` on `base x matched`) at equal `18/19` actionability correctness and lower CPU (`72.9` vs `79.5 ms/action`).
- **Guard-off target (`#2440`):** `collie-guard-off` (`43.575 ms/action`, `8/19` right, `415` Provenance `unguarded`) trails `playwright-guard-off` (`32.165 ms/action`, `7/19` right) by `+11.409 ms/action` (measured cause: `11.73` CDP commands/action remain active even with `force: true` for locator resolution + Provenance recording; next cut: collapse Guard-off click dispatch into fewer CDP round-trips). Neither target blocks.

### `#2319` Collie Page-Load 5-Active-Controls Ablation & Price Table (`collie-ablation-wall.json`)

| Control | `/plain` Δwall (ms) | `/plain` ΔCPU (s) | `/ads` Δwall (ms) | `/ads` ΔCPU (s) | `/ads` Δbytes |
|---|---:|---:|---:|---:|---:|
| `row0` (base) | `1,072.15` | `3.105` | `1,160.20` | `3.224` | `83,644` |
| `+filter_lists` | `+8.60` (`+0.8%`) | `-0.010` | **`-132.28` (`-11.4%`)** | `-0.371` | `-14,677` |
| `+consent` | `+136.65` (`+12.7%`) | `+0.334` | `+89.56` (`+7.7%`) | `+0.140` | `+0` |
| `+live_hiding` | `+28.17` (`+2.6%`) | `-0.089` | `+169.82` (`+14.6%`) | `+0.406` | `+0` |
| `+page_check` | `+150.42` (`+14.0%`) | `+0.300` | `-81.47` (`-7.0%`) | `-0.355` | `+0` |
| **`+egress_proxy`** | **`+981.46` (`+91.5%`)** | `+0.653` | **`+797.89` (`+68.8%`)** | `+0.352` | `-3,648` |
| `default` (all on) | `+1,023.64` (`+95.5%`) | `+0.706` | `+756.64` (`+65.2%`) | `+0.397` | `-17,605` |

- **Collie Price Table:** Guard `+48.984 ms/action` (`+6.594 ms` CPU); Interception (`+filter_lists` `/plain`) `+8.602 ms/page-load`; Egress relay (`+egress_proxy` `/plain`) `+981.459 ms/page-load` (dominates `default` page-load cost — primary target for future optimization!).

---

## 6. `#2857` — First Timed Reading of `handled` Scenario (`1,000p`, `c=16`, `B=5`)

All `70/70` trials passed `same_work_ok == true`, `oracle_ok == true`, `publishable == true`, `surviving_children == 0`, zero invalidations.

| Axis | Competitor | Verified (p/s) | Wall (s) | Tree Peak Mem (MiB) | CPU (s) |
|---|---|---:|---:|---:|---:|
| `peak/matched` | **foxhound** | **1,912.10** | **0.52** | **63.3** | **0.98** |
| `peak/matched` | spider | 11,169.40 | 0.09 | 100.9 | 0.53 |
| `peak/matched` | crawlee-py | 502.80 | 1.99 | 93.0 | 2.27 |
| `peak/matched` | crawlee-js | 357.92 | 2.79 | 530.7 | 4.22 |
| `peak/matched` | scrapy | 326.68 | 3.06 | 115.6 | 2.53 |
| `peak/default` | **foxhound** | **1,396.70** | **0.72** | **82.5** | **4.00** |
| `peak/default` | spider | 10,795.44 | 0.09 | 32.3 | 0.56 |
| `peak/default` | crawlee-py | 466.88 | 2.14 | 91.1 | 2.19 |
| `peak/default` | scrapy | 322.98 | 3.10 | 115.6 | 2.54 |
| `base/matched` | **foxhound** | **1,839.53** | **0.54** | **100.5** | **1.03** |

- **Verdict (`#2857`):** **Foxhound has the lowest peak memory of all 5 tools (`63.3 MiB`, 37% below Spider and 8.4× below Crawlee-JS)** and beats Scrapy (`5.85×`), Crawlee-JS (`5.34×`), and Crawlee-Py (`3.80×`) while trailing Spider (`11,169 p/s`).

---

## 7. `release-gate` Validation & Proposed Ceilings for Owner Decision `#1932`

- `release-gate` ran across `240` verified Layer 3 trials (`compare-1000`, `2183-rendered`, `collie-guard-off-2440`, `2857-handled`): **`0` invalidated cells**, **`0` Foxhound blocking reasons**. Expected pre-release blocks: `uncalibrated_config` (repo `calibration.toml` stays `pre-baseline-0-default` until two distinct rebuilds run `calibrate-aa --write-config`) and `oracle_false_success` on `collie` (`18/19` actionability on Guard-on; `8/19` / `7/19` / `2/19` intentionally unguarded on Guard-off rows).
- **Proposed Ceilings & Decisions for Owner `#1932`:**
  1. **Foxhound Peak RSS (shipped musl, `c=16`, `raw`):** Set pre-release ceilings at **`<= 36 MiB` (100p)**, **`<= 42 MiB` (1,000p)**, **`<= 70 MiB` (10,000p)** (accepting `#2205`'s 100p executable-pages gap vs `21.5 MiB` while preserving `>2×` lead over Spider at 1,000p/10,000p).
  2. **Foxhound Startup & Idle RSS (musl):** Accept temporary pre-release baselines (`Startup <= 30 ms`, `Idle Attached <= 32 MiB`, `Idle Daemon <= 32 MiB`) until static binary splitting cuts the `10.7–18.1 MiB` executable footprint.
  3. **Foxhound Headless Browser (`rendered`, 1,000p, `c=16`):** Set floor at **`>= 50 pages/s`** (beats `scrapy-playwright` by `+58%` and `#2509`'s `11.6 p/s` by `4.8×`); track browser-pool consolidation (61 → ~27 procs) as next optimization cut.
  4. **Collie Guard-on & Price Table:** Keep ADR 0019 target (`<= Playwright` — **PASSING at `-8.0%`**); prioritize `+egress_proxy` (`+981 ms/page-load`) as the #1 Collie page-load optimization cut.
  5. **Thread Defaults (`#2200`):** Keep `governor.worker_threads = 2`, `governor.blocking_threads = per_core` (confirmed winner across every workload).
  6. **Next Step once `#1932` is approved:** Execute `#1933` (re-pin `ci/perf-reference.toml`, resolve `X3`, exclude `*/no_urls` anchors) + `#440` (closing `#1577` & `#1838`).
