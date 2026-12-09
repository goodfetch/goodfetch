# 12 — Honest Verification Ledger, Cross-Model Arbitration (`100` Verdicts) & Review Protocol

> **Navigation:** [← Wiki Index](./index.md) · [01 Dimensions Matrix](./01-measurable-dimensions-matrix.md) · [05 Methodology & Stats](./05-scientific-methodology-and-statistics.md) · [09 OSS Catalog](./09-oss-tools-catalog.md) · [10 Cases & Agentic](./10-industrial-case-studies-and-agentic-perf.md) · [11 Playbooks & Crimes](./11-playbooks-disambiguations-and-crimes.md) · [13 Glossary →](./13-glossary.md) · [14 Primary Bibliography](./14-bibliography-and-sources.md) · [Cross-Model Review Kit](./cross-model-review-kit/README.md)

**Last Verified:** `2026-12-09` · **Epistemic Standard:** Raw factual counts only — zero cosmetic self-certification badges, zero AI author/co-author credit, and **Rule 0 (Primary Evidence Beats Consensus)** over model majority voting.

---

## 1. Honest Multi-Run Verification Ledger (Run A × Blind Run B × Phase 4 Arbitration)

This consolidated `26`-page engineering wiki is the product of **two completely independent, zero-shared-history blind builds** across two distinct frontier model families — **Run A (`Gemini 4 Neon XHigh`)** and **Run B (`GPT-6.2-Astra XHigh` via Codex CLI)** — followed by **Phase 4 Primary-Source Scientific Arbitration (`X1` + `X2` + `X3`)** resolving **`100` cross-model divergences** directly against live upstream GitHub APIs, raw source/`LICENSE` files, Crossref/OpenAlex/DataCite, published RFC/W3C/ISO specifications, vendor silicon manuals, and standalone Python proofs.

### 1.1 Run A (`Gemini 4 Neon XHigh`) — Internal `V1` / `V2` / `V3` Raw Counts

| Stage & Audit Axis | Scope Audited | Verified / Confirmed | Corrected / Patched | Hallucinations Removed | Residual / Retrospective Note |
| :--- | :--- | :---: | :---: | :---: | :--- |
| **`V1` Executable Python Formulas (`W1-F01`..`W12-F04`)** | `64` formula blocks | `59` initial (`64/64` exit `0` post-fix) | `5` (`W3-F10`, `W3-F12`, `W11-F03`, `W11-F05`, `W8-F04`) | `0` | Precision/edge refinements caught in Phase 4 (`X2-D03` `0/200` `1.82753%`, `X1-D06` peak-vs-sustained HBM label). |
| **`V1` Bibliographic Identifiers (DOIs + arXiv)** | `203` unique DOIs + `40` unique arXiv IDs | `238` initial (`243/243` resolved) | `5` (`W1-P18`/`F05`, `W2-P05`, `W9-P03`, `W12-P03`) | `0` | **Methodological defect caught in Phase 4 (`X2-D01`/`X2-D38`):** `83` DOIs fell back to `doi.org/api/handles` returning HTTP `200` with empty `title: ""` — allowing proceedings DOI `10.1145/3777884` to slip past `V1`/`V3` as an article DOI. Fixed in `X2-D01`. |
| **`V1` Live GitHub / Registry API Audit** | `268` unique GitHub repos + PyPI/npm | `268/268` HTTP `200` (`0` 404s) | `9` (releases, SPDX, archive, brotli sizes) | `3` (`NBomber v6.9`, `php-spx v0.5.12`, `php-meminfo v2.0.0`) | Unsorted `/tags` fallback picked legacy tags on select repos (`X3-32`); resolved in Phase 4. |
| **`V1` `[UNVERIFIED — MEMORY]` Queue** | `48` pre-audit inline tags | `27` confirmed live | `5` corrected | `2` removed | **`14` workload-dependent profiler-overhead disclosures preserved (`§1.4a`)**. |
| **`V2` Deduplication & Cross-Layer Closure** | `867` raw cards, `407` cross-ref occ., `82` `§9` Qs | `836` canonical IDs (`31` aliases, `19` seams) | `202/202` real cross-ref tokens mapped; `82/82` `§9` Qs closed | `0` | `0` unresolved (`160/160` baseline papers & `402/402` URLs preserved). |
| **`V3` Zero-History Blind Internal Adversarial Audit** | Full Phase 1 + `V1` + `V2` corpus (`456` matrices + `64` formulas) | `9` false alarms refuted (`V3-FA01`–`FA09`) | **`11` `CRITICAL_DEFECT`s (`V3-CD01`–`CD11`) + `10` `MODERATE_REFINEMENT`s (`V3-MR01`–`MR10`)** | `0` | `21/21` `V3` patches applied (`V3-CD01` K–J L3, `CD02` Spot renewal, `CD03` EVT cluster vs marginal, `CD04` Raft leader-mandatory, `CD05`–`CD09` support matrices & `10`-repo archive wall, `CD10` PQC `RFC 10024` / QUIC `3×`, `CD11` tie-breaks). |

### 1.2 Blind Run B (`GPT-6.2-Astra XHigh` via Codex CLI) — Independent Raw Counts

| Audit Stream | Scope Executed Independently | Raw Observed Counts | Key Strengths Surfaced for Phase 4 Fusion |
| :--- | :--- | :--- | :--- |
| **Independent Math Verification** | `66` formula IDs across **`112` comparison cases** (CPython 3.13.11, NumPy 2.4.3, SciPy 1.17.1) | `109` confirmed, `3` corrected (incl. dense KV `2×` payload fix `64 B/tok`, MLP `transaction·cycles`, `FDR` expectation vs pooled ratio) | Contributed **`17` net-new verified formulas** (`M/M/1`, `M/M/c`, `M/G/1`, Interactive Response, `HdrHistogram` synthetic CO loop, `WEAK-NULL` `25%` FPR, `CQR`, `Kaplan–Meier`, Gaussian partial pooling, Pearl Backdoor, `GPD` $\xi < 0$, `PELT` exact enum, `BEAM` exposure weighting `49/110`). |
| **Source & Component-License Forensics** | **`2,375` scoped source items**, **`377` pinned GitHub repos** (`385` canonical JSON repos), **`54` non-empty mixed-license locators**, `30` project-file grants, `71` `W11` license decisions | `2,287` confirmed, `78` corrected, `1` withdrawn (`10.1145/3777884` proceedings DOI), **`9` unresolved (`§1.4b`)** | Caught mixed-directory license carve-outs (`CUTLASS CuTeDSL` EULA, `AMD RGP v2.7.1` MIT + RGA EULA, `DynamoRIO` LGPL-2.1/3.0, `rr` GPL-2.0, `Jepsen` EPL-1.0, `NBomber 3.2`, `WebPageTest` `apache` branch, `LazyFS` badge conflict), `7` additional archived repos, `3` unarchived-retired/EOL traps, and `4` zero-license research repos. |
| **Two Pre-Committed Blind Internal Reviewers (`V3` + `V3B`)** | Two fresh native-family contexts sealed via SHA-256 prior to inspecting assigned material | `16` initial rulings + `4` follow-up disputes (`wrk2` default vs `-B` discriminator, PMU scaling ambiguity, license scope, vPMU visibility) | Neither internal context was counted toward external cross-family returns (`0/36` formal `review.mjs` cells prior to Phase 4). |
| **Executable Review Kit (`review.mjs`)** | Zero-dependency Node CLI (`prepare` / `collect` / `stage`), JSON Schema, `12` domain packets (`W01`–`W12`) | Synthetic dry-run exercised `36` intake cells, randomized `A`/`B`/`C` aliasing, SHA-256 receipt sealing & hash-checked staging | Adopted directly into [`./cross-model-review-kit/`](./cross-model-review-kit/README.md) alongside Run A's `4` thematic cluster prompts. |

---

### 1.3 Phase 4 Cross-Model Primary-Source Arbitration Ledger (`100` Adjudicated Divergences)

Three specialized primary-source arbitration tracks compared Run A (`Gemini 4 Neon XHigh`) and Run B (`GPT-6.2-Astra XHigh`) end-to-end on `2026-12-09` with **zero unresolved disputes**:

| Arbitration Track | Wiki Pages & Scope | `RUN_A_WINS` | `RUN_B_WINS` | `BOTH_REFINED_MERGED` | `BOTH_WRONG_CORRECTED` | Total Divergences |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| **`X1` — Silicon, GPU, OS, Net & Energy** | Pages `01`–`04` (`x1_verify_math.py`, 100k-trial Monte Carlo, kernel/vendor source) | `5` | `7` | `10` | `4` | **`26`** |
| **`X2` — Methodology, Stats, Languages & Ledger** | Pages `05`, `06-languages/*`, `12` (`x2_formula_cross_audit.py`, `10/10` exact proofs, Crossref/OpenAlex) | `5` | `18` | `18` | `1` | **`42`** |
| **`X3` — Frameworks, Blueprints, OSS & Playbooks** | Pages `07`–`11`, Master Report & Glossary (`diff_repos_licenses.py`, `182` shared repos, raw `LICENSE`/source) | `4` | `18` | `7` | `3` | **`32`** |
| **Total Phase 4 Adjudicated Divergences** | **All `24` Wiki Pages + `2` Consolidated Flagship Reports** | **`14`** | **`43`** | **`35`** | **`8`** | **`100`** |

#### All `8` `BOTH_WRONG_CORRECTED` Primary-Source Wins (Rule 0 Proof)

Every item below proves why live primary-source arbitration outperforms even 2-family independent consensus:

| ID | Track | Topic | Run A Gap / Error | Run B Gap / Error | Binding Primary-Source Ground Truth (`2026-12-09`) |
| :-: | :-: | :--- | :--- | :--- | :--- |
| **`X1-D01`** | `X1` | **Linux `SFrame` vs `unwind_user`** | Claimed Linux `6.19` merged in-kernel deferred `.sframe` user unwinding. | Omitted Linux `unwind_user` and `.sframe`/`.eh_frame` unwinder mechanics. | `torvalds/linux` `v6.17`–`v7.4-rc6` (`kernel/unwind/Makefile`, `unwind_user_types.h`) implements **`UNWIND_USER_TYPE_FP` only** (deferred FP); in-kernel `.sframe` is NOT merged mainline. `OTel eBPF Profiler` unwinds FP-less native ELF via **`.eh_frame`** in eBPF maps. |
| **`X1-D02`** | `X1` | **`OTEP 4719` Process Context Sharing** | Claimed `OTEP 4719` links per-request `trace_id`/`span_id` to eBPF samples. | Omitted `OTEP 4719`. | `open-telemetry/opentelemetry-specification#4719` (merged `2026-04-07`) shares **process-level resource attributes** (`service.name`, `service.version`, etc.) via anonymous `mmap` — NOT per-request `trace_id`/`span_id`. |
| **`X1-D03`** | `X1` | **`RDTSCP` Store Global Visibility** | Omitted global store visibility & A→B→A `TSC_AUX` round-trip blind spot. | Prescribed a *"store fence"* (`SFENCE`) for earlier stores. | Intel SDM Vol. 2 (`RDTSCP`) explicitly prescribes **`MFENCE; RDTSCP`** (not `SFENCE`) for global visibility of prior stores, plus thread pinning to eliminate A→B→A `TSC_AUX` aliasing. |
| **`X1-D04`** | `X1` | **`Binsec/Rel` vs `binsec/binsec 0.11.3`** | Cited stale `v0.11.0 (2026-01)` and missed unlicensed `rel_bench`. | Cited only historical `binsec/Rel` (`SP20` tag). | Active **`binsec/binsec 0.11.3`** (`2026-08-26`, `LGPL-2.1`) integrates `checkct`/RelSE directly; `binsec/Rel` is the S&P '20 artifact; `binsec/rel_bench` has zero root `LICENSE`. |
| **`X2-D01`** | `X2` | **ICPE 2026 Extreme-Tail EVT DOI** | Cited proceedings DOI `10.1145/3777884` as `"EVT Tail Latency Authors (2026)"`. | Caught proceedings DOI and withdrew attribution, but stopped short of locating the real paper. | Crossref + OpenAlex + Semantic Scholar locate the actual peer-reviewed ICPE 2026 EVT latency paper inside those proceedings: **Orangel Azuaje & Ana Aguiar (2026), *"Modeling Extreme End-to-End Delays for Availability Assessment on Latency Datasets"*, ICPE '26, pp. 162–169, `10.1145/3777884.3797817`** (CC-BY). Model-free `n >= 29,956` stays attributed to NIST / Davison & Smith (1990). |
| **`X3-06`** | `X3` | **`MemLab`, `fuite` & `Vue` Releases** | Cited stale `MemLab v2.0.6`, `fuite v5.0.4`, and unflagged `Vue 3.6`. | Returned `latestRelease: null` for `memlab`/`fuite`; omitted Vue versions. | Live upstream: `meta/memlab` = **`v2.0.7`**, `nolanlawson/fuite` = **`v5.0.9`**, `vuejs/core` stable = **`v3.5.47` (`2026-12-03`)** while `3.6` is pre-release **`v3.6.0-rc.18`**. |
| **`X3-31`** | `X3` | **`Apache Kafka` & Late-2026 Patch Tags** | Cited `Kafka 4.0`, `React 19.2`, `Next.js 16`, `Electron v45.6.2`, `HammerDB v6.0/6.1`, `Prisma 7`, `oha v1.16`. | Cited `Kafka 4.3` docs; omitted framework patch tags. | Live upstream (`2026-12-09`): **`Kafka 4.4.0`**, `React v19.3.1`, `Next.js v16.5.0`, `Angular v22.3.2`, `Electron v45.7.0`, `HammerDB v6.1.1`, `Prisma 7.10.1`, `oha v1.17.0`, `ghz v0.121.0`, `Browsertime v29.6.0`, `hyperfine v2.0.0`, `Flutter 3.50.2`, `Tauri v2.13.0`. |
| **`X3-32`** | `X3` | **Automated Release-Tag Collection Traps** | Unsorted `/tags` fallback picked legacy tags (`postgres release-6-3`, `golang weekly.2012-03-27`, `krun warmup_paper_draft`). | GraphQL `latestRelease`-only missed `30` tag-only repos (`jmh 1.37`, `memlab v2.0.7`, `fuite v5.0.9`, `dcgm v4.7.0`). | Binding rule: query `/releases/latest` (filtering cron/maintenance traps like `Wasmtime v48.0.11`, `OTP-28.5.0.10`, `DynamoRIO` cronbuild against registries), then fall back to semver-sorted tags or official package registries. |

#### Thematic Summary of `RUN_B_WINS` (`43`), `RUN_A_WINS` (`14`) & `BOTH_REFINED_MERGED` (`35`)

| Verdict Class | Count | Key Verified Contributions Absorbed Into Consolidated Wiki |
| :--- | :---: | :--- |
| **`RUN_B_WINS`** | **`43`** | **Forensic Licenses & Lifecycle:** `NBomber License Agreement 3.2` (removing erroneous `Apache-2.0`), `jepsen-io/jepsen` `EPL-1.0` core (`antithesis/` separate), `NVIDIA CUTLASS v4.9.0` `python/CuTeDSL` EULA + `skills/` dual license, `AMD RGP v2.7.1` `MIT` + `RGP_NOTICES` + separate RGA `EULA`, `Intel GPA 2025.1` EOL, `ROCm/rocm-systems` `therock-10.2` & `SQ_LDS_BANK_CONFLICT` stalled cycles, `DynamoRIO` `LGPL-2.1`/`LGPL-3.0`, `rr` `GPL-2.0` `zen-pmu-workaround`, `WebPageTest` `apache` branch, `LazyFS` badge conflict, `trex-core`/`goreplay`/`snipersim`/`FlameGraph` mixed subtrees, `4` zero-license research repos (`ctgrind`, `rel_bench`, `RTLF`, `SILENT` + `10.1007/978-3-032-38692-2_1`) + `wPerf` + `FBDetect` paper-only, `henrikingo/dsi` 2020 snapshot vs 404 `10gen/dsi`, `TechEmpower` archived `2026-03-24`, `microsoft/typescript-go` archived `2026-08-31` & npm `typescript@7.0.2` `bin.tsc`, `bestiejs/benchmark.js` archived & `Clinic.js` unmaintained.<br>**Source, Matrix & Stats Precision:** `BenchmarkDotNet v0.15.8` macOS CoreCLR disassembly rejection & Windows-only ETW `[HardwareCounters]`, `LLD --shuffle-sections` ELF-only, `Coz v0.2.5` macOS ARM64 `kperf` port & `BCOZ` Linux `5.3.7` floor, `KDE/heaptrack` macOS `HOST-ONLY` GUI/print, `wrk2` `src/wrk.c` `gettimeofday()` + default vs `-B` pipelining (`Samples ≠ Completions`), W3C `LoAF >= 50 ms` & `renderStart === 0`, `Playwright v1.65.2`, `Zig 0.17.1` (`debug`/`safe`/`fast`/`small`), `martinus/nanobench v4.6.0` (`2026-08-14` Active), `google/benchmark v1.10.0`, `OpenJDK 27.0.1.1`, `Go 1.27.5`, `Benchee 1.5.1`, `Node 24.24.0`/`26.15.0` (`configure.py#L896-906`), `V8` `Turboshaft` IR & `Array.prototype.fill` exception, `Scalene 2.0+` Windows memory profiling, `React Scan` → `React Doctor`, exact `0/200` Clopper–Pearson `1.82753%`, `FDR = E[V/max(R, 1)]`, `E-Divisive` $(\tau,\kappa)$ scan + negative `Q = -1`, `Krun` `7` VMs + `C/GCC`, `LBO` empirical `MDC`, Frigo FOCS '99 DOI `10.1109/SFFCS.1999.814600`, full Crossref metadata auditing. |
| **`RUN_A_WINS`** | **`14`** | Self-contained `24`-page wiki architecture (`X2-D39`); `THP defrag=defer+madvise` stall trap, `mTHP`, `cpu.max` `100 ms` math & 2D `EPT`/`NPT` (`X1-D21`); PQC TLS 1.3 `RFC 10024` & QUIC `3×` (`X1-D22`); `CVE-2024-28956` `ITS` & mitigation Amdahl regime model (`X1-D23`); Monte-Carlo-verified stateful Spot renewal `W11-F03` & FinOps/SRE burn-rate/tail-sampling formulas (`X1-D24`); Cortex-M CoreSight/`orbuculum` & on-device Edge ML (`X1-D25`); continuous-time event-endpoint `MMU(w)` (`X2-D41`); all-`9` Hyndman–Fan bidirectional percentile-averaging proof (`X2-D42`); systems & dynamic archived-tool quarantines (`X2-D20`, `X2-D35`); `BP-09` Games/3D/Audio blueprint (`X3-25`); Vector DB / Filtered-ANN / Hybrid Search / Multimodal / `SWDM v4` stack (`X3-26`); `28` industrial cases + `14` skill families + `12` MCPs + `23` agentic benchmarks + `9` METR guardrails (`X3-27`); and `4` Mermaid diagnostic trees + `42` base disambiguations + `76` benchmarking crimes (`X3-28`). |
| **`BOTH_REFINED_MERGED`** | **`35`** | KV-cache Llama-3.1-70B sizing + PagedAttention block slack (`64 B/tok`, `512`/`768`/`256 B`, `X1-D05`); H100/H200/B200 (`281.25 FLOP/B`) peak-vs-sustained bandwidth labeling (`X1-D06`); `MLP` pointer-chasing ceiling + `transaction·cycles` denominators (`X1-D07`); `Tintin` + `t_running == 0 → unavailable` (`X1-D08`); Arm Spec `109542/02` + AMD uProf `6.0` + Intel TMA (`X1-D09`); `OpenXLA XProf` GitHub `v2.23.2`/PyPI `2.24.3` + Bare-Metal `PARTIAL` (`X1-D14`); `QEMU` optional `qemu-vmsr-helper` virtual RAPL + `W3-F03` gross vs incremental energy (`X1-D20`); Armitage et al. (1969) exact Gaussian peeking curve (`8.31/14.17/19.33/24.79%`, `X2-D05`); `HdrHistogram` synthetic CO post-stall drain gap (`p90 = 1.5 vs 500.5 ms`, `X2-D06`); `GPD` $\xi < 0$ endpoint `140 ms` (`X2-D07`); `WEAK-NULL` `25%` FPR (`X2-D08`); `Netflix` KDD '22 + `arXiv:2210.08589` split (`X2-D02`); `Huang OSDI '22` `21` body vs `22` abstract provenance (`X2-D10`); `17` net-new Run B formulas folded into Pages `05`–`06`; `.NET 11.0.1`; `15`-tool load-generator clock crosswalk (`X3-02`); `13` framework probes & explicit disclaimer that `BP-01`–`BP-09` are proposed experimental designs (`X3-24`); `17` archived GitHub repos (`16` quarantine families) + `3` EOL warnings (`X3-19`); `14 + 9 = 23` unified `[UNVERIFIED — MEMORY]` ledger (`X2-D40`); and the unified `./cross-model-review-kit/` (`X2-D37`). |

---

### 1.4 Unified Honest `[UNVERIFIED — MEMORY]` & Unresolved-Upstream Disclosures (`14 + 9 = 23` Items)

Per `X2-D40`, this wiki combines Run A's `14` workload-dependent profiler-overhead disclosures and Run B's `9` unresolved source-license / historical-path units into one transparent `23`-item registry — zero fabricated constants and zero guessed SPDX strings.

#### 1.4a Workload-Dependent Profiler Overhead Figures (`14` Items — Measure Empirically on Target Workload)

| # | Card ID | Tagged Claim | Why It Remains `[UNVERIFIED — MEMORY]` |
| :-: | :-: | :--- | :--- |
| 1 | `W1-M01` | Serialized `RDTSC` `~20–40` cycles; `CPUID` `~100–250` cycles | Microarchitecture-specific across x86-64 generations (Paoloni 2010 / `uops.info`). |
| 2 | `W1-T19` | `DynamoRIO` `~1.2×–10×`; `QEMU TCG` `~5×–30×` | Client- and workload-dependent (`0–30%` base SPEC for DynamoRIO; `3×` to `>30×` for TCG). |
| 3 | `W5-M09` | `.NET` `GCVerbose` EventPipe exact `%` ceiling | Allocation-rate-dependent; no universal published ceiling. |
| 4 | `W5-M12` | Erlang/OTP `msacc` exact `%` ceiling | Scheduler-load-dependent; no universal published ceiling. |
| 5 | `W6-M03` | Node.js `--heap-prof` exact `%` overhead | Allocation-rate-dependent; no universal constant. |
| 6 | `W6-M08` | CPython `-X importtime` exact `%` overhead | Module-graph-dependent; no universal constant. |
| 7 | `W6-M09` | `Scalene` OSDI '23 exact geometric-mean `%` | Primary paper/docs report `~10%–35%` across workloads rather than one universal SPEC geomean. |
| 8 | `W6-M11` | `Vernier` GVL hook exact `%` overhead | Thread/GVL contention-dependent; no universal published constant. |
| 9 | `W6-T19` | `StackProf` `1 kHz` exact `%` overhead | Workload-dependent; no universal constant. |
| 10 | `W6-A13` | `Xdebug` exact PHP `8.4`/`8.5` slowdown multiplier | Call-density- and mode-dependent; no universal single multiplier. |
| 11 | `W7-M06` | Chrome DevTools trace capture `~2–8%` overhead | Trace-category- and workload-dependent; no single Chromium guarantee. |
| 12 | `W8-M02` | Android Macrobenchmark Perfetto `~1–3%` overhead | Official Android docs describe capture as low-overhead without a universal `%`. |
| 13 | `W8-M11` | `PresentMon`/`MangoHud` headless logging `< 1%` | Hardware- and logging-interval-dependent; no single primary `%` spec. |
| 14 | `W8-T08` | `Flashlight` adb polling `~1–2%` | Device- and polling-interval-dependent; no single primary `%` spec. |

#### 1.4b Unresolved Source-License Grants & Absent Historical Local Paths (`9` Items — Run B `source-ledger.md`)

| # | Evidence Unit Kind | Item / Locator | Honest Unresolved Disclosure (`2026-12-09`) |
| :-: | :--- | :--- | :--- |
| 15 | Repository license scope | **`agl/ctgrind`** | `[UNVERIFIED — MEMORY]` Zero license files found in the pinned 6-file GitHub tree (historical Valgrind patch). |
| 16 | Repository input | **`facebookincubator/fbdetect`** (`Meta FBDetect`) | `[UNVERIFIED — MEMORY]` Verified SOSP '24 paper (`10.1145/3694715.3695977`); zero verified public source repository or license grant. |
| 17 | Repository license scope | **`binsec/rel_bench`** | `[UNVERIFIED — MEMORY]` Zero root `LICENSE` located for this benchmark collection (imported benchmarks carry heterogeneous terms). |
| 18 | Repository license scope | **`tls-attacker/RTLF`** | `[UNVERIFIED — MEMORY]` Zero root project license file at pinned commit (`pushed 2025-04-23`); software reuse terms unresolved. |
| 19 | Repository license scope | **`tls-attacker/SILENT`** | `[UNVERIFIED — MEMORY]` Zero root project license file at pinned commit (`pushed 2026-11-02`); Springer paper DOI `10.1007/978-3-032-38692-2_1` verified separately. |
| 20 | Inherited local path | `G-1408` (`xtask/compare-collie`) | `[UNVERIFIED — MEMORY]` Historical Goodfetch local path absent at the `2026-12-09` checked revision. |
| 21 | Inherited local path | `G-1431` (`bench/adapters/playwright`) | `[UNVERIFIED — MEMORY]` Historical Goodfetch local path absent at the `2026-12-09` checked revision. |
| 22 | Inherited local path | `G-1432` (`bench/node_modules`) | `[UNVERIFIED — MEMORY]` Historical Goodfetch local path absent at the `2026-12-09` checked revision. |
| 23 | Inherited local path | `G-1538` (`rnd/research/2026-12-02-oss-competitors-landscape.md`) | `[UNVERIFIED — MEMORY]` Historical Goodfetch local research path absent at the `2026-12-09` checked revision. |

*(Also note `OSUSysLab/wPerf` has zero root `LICENSE` file — only `MODULE_LICENSE("GPL")` inside `module/ioctl_perf.c` — documented in [Page 09 §1.2b](./09-oss-tools-catalog.md).)*

### 1.5 Mandatory Bibliographic Verification Standard (`X2-D38`)

An HTTP `200` from `doi.org/api/handles` or a live URL establishes only that an identifier resolves — NEVER that it identifies a peer-reviewed article supporting the cited claim. Every automated bibliographic audit MUST verify:
1. **Crossref `type` + `title` + `author` + `year`** (or DataCite / OpenAlex / arXiv XML metadata) — rejecting any empty-title Handle fallback (`X2-D01`, `10.1145/3777884` proceedings vs `10.1145/3777884.3797817` Azuaje & Aguiar 2026).
2. **Exact DOI spelling** (`10.1109/SFFCS.1999.814600` Frigo et al. FOCS '99, NOT HTTP-404 `10.1109/SFCS.1999.814600`, `X3-29`).
3. **Component-specific license inspection** (`LICENSE`, `NOTICE`, subdirectory `EULA.txt`, `project.clj`, `appdata.xml`) rather than trusting GitHub's single top-level SPDX field (`X3-11`–`X3-18`).

---

## 2. Empirically Proved Cross-Model Blind-Spot Map (`20` High-Drift 2024–2026 Zones)

Synthesized from the `2026-12-04` triangulation, Run A `V1`–`V3`, Run B blind audits, and the `100`-divergence Phase-4 **Gemini 4 Neon × GPT-6.2-Astra** diff — capturing the `20` technical zones where frontier LLM families most frequently diverge or hallucinate:

| # | High-Drift Technical Zone | Common Stale / Divergent Model Claim | Primary-Verified Ground Truth (`2026-12-09`) | Wiki Reference |
| :-: | :--- | :--- | :--- | :--- |
| 1 | **Linux `unwind_user` vs `SFrame` & `OTEP 4719` (`X1-D01`/`D02`)** | Claims Linux `6.19` merged in-kernel `.sframe` unwinding, or that `OTEP 4719` shares `trace_id`/`span_id`. | `torvalds/linux` `v6.19`–`v7.4-rc6` merges **`UNWIND_USER_TYPE_FP` only** (deferred FP; zero upstream in-kernel `.sframe` yet); `OTel eBPF Profiler` unwinds FP-less ELF via **`.eh_frame`** in eBPF maps; **`OTEP 4719`** shares **process resource attributes** (`service.name`, etc.) via anonymous `mmap`. | [01 Matrix](./01-measurable-dimensions-matrix.md), [04 OS/Obs](./04-memory-caches-os-io-network-energy.md) |
| 2 | **`RDTSCP` Store Visibility & `LLD` Format Scope (`X1-D03`/`D15`)** | Uses `SFENCE` or bare `RDTSCP` for store visibility; claims `LLD --shuffle-sections` works on macOS/Windows. | Intel SDM Vol. 2 prescribes **`MFENCE; RDTSCP`** for global visibility of earlier stores (plus pinning against A→B→A `TSC_AUX`); `LLD --shuffle-sections` / `--randomize-section-padding` exist **ONLY in `lld/ELF`** (`llvmorg-23.1.7`). | [02 Silicon & Binary](./02-silicon-binary-compiler-formal.md) |
| 3 | **ICPE 2026 EVT DOI & Bibliographic Audits (`X2-D01`/`X3-29`)** | Cites `10.1145/3777884` as an EVT article or `10.1109/SFCS.1999.814600` (404); trusts Handle HTTP `200`. | `10.1145/3777884` is strictly proceedings; actual ICPE '26 EVT paper is **Azuaje & Aguiar (2026), `10.1145/3777884.3797817`**; Frigo FOCS '99 is **`10.1109/SFFCS.1999.814600`** (`FF`). | [05 Stats](./05-scientific-methodology-and-statistics.md), [11 Playbooks](./11-playbooks-disambiguations-and-crimes.md) |
| 4 | **CPython `3.10`–`3.16` & `pymalloc` (`X2-D32`/`D33`)** | Claims `16 KiB` pools began in `3.12+`; ignores `WITH_PYMALLOC_RADIX_TREE`; marks `Scalene` Windows memory broken. | `16 KiB` pools began in **`v3.10.0+`** (with `WITH_PYMALLOC_RADIX_TREE` guard); `PEP 744` frozen `2026-06-05`, `PEP 836` withdrawn `2026-10-19` (`v3.16.0a2`/`main` still hold `Python/jit.c`); `3.14.5` reverted incremental GC; **`Scalene 2.0+`** supports full Windows memory profiling. | [06 Dynamic Scripting](./06-languages/dynamic-scripting.md) |
| 5 | **`TypeScript 7.0.2` (`bin.tsc`), V8 & Node `24`/`26` (`X2-D29`–`D31`)** | Calls shipped TS 7 `tsgo`; lists `Turboshaft` as a 5th tier; claims V8 elements-kind is strictly downward; claims Node enables Pointer Compression. | **`microsoft/typescript-go` is archived (`2026-08-31`)**; npm **`typescript@7.0.2`** ships **`bin.tsc`** (`tsgo` preview-only); `Turboshaft` is an IR; `Array.prototype.fill` is a documented elements-kind exception; `Node 24.24.0`/`26.15.0` disable Pointer Compression (`configure.py#L896-906,L2331`); `ELU` ≠ CPU; `--log-ic` (not `--trace-ic`). | [06 Dynamic Scripting](./06-languages/dynamic-scripting.md) |
| 6 | **`BenchmarkDotNet v0.15.8` & Managed Runtimes (`X2-D21`–`D27`)** | Marks macOS CoreCLR Disasm `FULL` or Linux `[HardwareCounters]` supported; stops at JDK `26` / Go `1.26` / `.NET 10`; defines `LBO` vs "zero-GC". | `DisassemblyDiagnoser.cs` rejects macOS CoreCLR; `[HardwareCounters]` is **Windows 8+ Admin ETW ONLY**; live ceilings are **`OpenJDK 27.0.1.1`**, **`.NET 11.0.1`**, **`Go 1.27.5`**, **`Benchee 1.5.1`**, **`OTP-29.2`**; `LBO` uses empirical `MDC = min_g(C_g - E_g)`; `Krun` tested `7` VMs + `C/GCC`. | [06 Managed JIT/GC](./06-languages/managed-jit-gc.md) |
| 7 | **Systems Releases (`Zig 0.17.1`, `nanobench`, `Heaptrack`, `Coz`) (`X2-D12`–`D17`, `X1-D16`)** | Uses `Zig ReleaseFast`; marks `martinus/nanobench` `2023-08-14 Slow-Maintenance`; marks `Heaptrack` & `Coz` macOS `UNSUPPORTED`. | **`Zig 0.17.1`** (`2026-11-02`) renamed modes to **`debug`/`safe`/`fast`/`small`**; `martinus/nanobench v4.6.0` released **`2026-08-14` Active**; `google/benchmark v1.10.0`; `KDE/heaptrack` macOS is **`HOST-ONLY`** GUI/print; `Coz v0.2.5` has macOS ARM64 `kperf` port (`perf_macos.cpp`); `BCOZ` pinned to modified Linux `5.3.7`. | [06 Systems](./06-languages/systems.md), [09 OSS Catalog](./09-oss-tools-catalog.md) |
| 8 | **W3C `LoAF`, `Playwright`, `Vue`, `MemLab`, `fuite` (`X3-04`–`06`, `X3-22`)** | Writes `LoAF > 50 ms`; cites nonexistent `Playwright v1.65.3` or unflagged `Vue 3.6`; omits `React Doctor`. | W3C `WD-long-animation-frames-20260428`: **`>= 50 ms` inclusive** & `renderStart === 0`; **`Playwright v1.65.2`**; **`MemLab v2.0.7`**, **`fuite v5.0.9`**; **`Vue v3.5.47` stable** (`v3.6.0-rc.18` RC); `React Scan` recommends **`React Doctor`**. | [07 Frontend Web](./07-frameworks/frontend-web.md), [09 OSS Catalog](./09-oss-tools-catalog.md) |
| 9 | **`wrk2` Pipelining, Load-Gen Clocks & `TFB` Archival (`X3-01`–`03`)** | Equates `wrk2` samples with completions; ignores per-worker `-q`/`--rps` traps; treats `TechEmpower` as active. | `wrk2` (`src/wrk.c@44a94c17`) uses `gettimeofday()`, records every pipelined response by default vs `-B` final response only (`Samples ≠ Completions`); `hey -q`/`Nighthawk --rps`/`h2load --rps` are per-worker/client; `Artillery http.response_time` = TTFB; **`TechEmpower/FrameworkBenchmarks` archived `2026-03-24`**. | [07 Backend & Edge](./07-frameworks/backend-distributed-edge.md), [11 Playbooks](./11-playbooks-disambiguations-and-crimes.md) |
| 10 | **GPU / Accelerator Lifecycles & Peak-vs-Sustained BW (`X1-D05`–`D14`)** | Labels `3.35`/`4.80 TB/s` "sustained"; lists `Intel GPA` active; cites stale `ROCm 7.0.2`; claims `CUTLASS` is `100% BSD-3-Clause` or `AMD RGP` proprietary EULA. | `3.35`/`4.80`/`8.0 TB/s` are **peak datasheet** BW (`B200` dense BF16 `2,250 TFLOP/s` → `281.25 FLOP/B`); **`Intel GPA 2025.1` EOL**; **`ROCm/rocm-systems` `therock-10.2`** (`SQ_LDS_BANK_CONFLICT` = stalled cycles); **`CUTLASS v4.9.0`** `python/CuTeDSL` NVIDIA EULA; **`AMD RGP v2.7.1`** `MIT` root + separate RGA `EULA`; `XProf` GitHub `v2.23.2` / PyPI `2.24.3`; Apple Metal `.atStageBoundary` only. | [03 GPU/NPU/AI HW](./03-gpu-npu-graphics-ai.md), [09 OSS Catalog](./09-oss-tools-catalog.md) |
| 11 | **Mixed-Directory Licenses & Zero-License Repos (`X3-11`–`18`)** | Calls `NBomber` `Apache-2.0`, `Jepsen` `EPL-2.0`, `DynamoRIO` pure `BSD`, `rr` pure `MIT`; guesses SPDX on unlicensed research repos. | **`NBomber License Agreement 3.2`**; `Jepsen` **`EPL-1.0`** core; `DynamoRIO` `LGPL-2.1`/`LGPL-3.0`; `rr` `GPL-2.0` `zen-pmu-workaround`; `WebPageTest` `apache` branch; `LazyFS` badge conflict; `trex-core`/`goreplay`/`snipersim`/`FlameGraph` mixed trees; `4` zero-license repos (`ctgrind`, `rel_bench`, `RTLF`, `SILENT`) + `wPerf` + `FBDetect` paper-only. | [09 OSS Catalog](./09-oss-tools-catalog.md) |
| 12 | **Expanded `17`-Repo Archived + `3` Retired/EOL Quarantine (`X3-19`)** | Misses `TechEmpower`, `typescript-go`, `benchmark.js`, `ROCm/rocprofiler*`, `hs-gauge`, `tideways`, `deoptexplorer-vscode`, `twiggy`, `tachometer`, `kayenta`, `kineto`, or trusts `archived: false` on `Clinic.js`/`rocprofiler-compute`. | Enforce full **`17`-repo archived Quarantine Wall (`§1.1`) + `3` unarchived-retired/EOL warnings (`§1.1b`)** in [09 OSS Catalog](./09-oss-tools-catalog.md) and `D12` in [11 Playbooks](./11-playbooks-disambiguations-and-crimes.md). | [09 OSS Catalog](./09-oss-tools-catalog.md), [11 Playbooks](./11-playbooks-disambiguations-and-crimes.md) |
| 13 | **AMD `IBS` / Zen 5, Intel `TMAM`/`JCC` & Arm `109542/02` (`X1-D09`)** | Treats AMD `IBS` like `PEBS`; puts `FP Assists` under `Bad Speculation`; sums 2 SMT threads; equates Arm Stage 1/2 with Intel 4-level TMA. | AMD `IBS` splits `ibs_fetch`/`ibs_op`; `FP Assists` → **`Retiring → Microcode Sequencer`**; `JCC Erratum` uses `-mbranches-within-32B-boundaries`; Arm Spec `109542` Issue `02` uses Stage 1/Stage 2; `AMD uProf 6.0` (`57368`). | [02 Silicon & Binary](./02-silicon-binary-compiler-formal.md) |
| 14 | **Linux `EEVDF`, `THP`/`mTHP`, `PSI` & `QEMU` Virtual `RAPL` (`X1-D20`/`D21`)** | Prescribes `THP defrag=defer+madvise`; monitors `/proc/pressure/cpu full`; says `KVM RAPL` is universally impossible. | Ban `defrag=defer+madvise` (use `defer` or `never`; `never` on Valkey `fork()`); system `/proc/pressure/cpu full == 0` since `5.13`; public cloud KVM masks `RAPL`, while self-hosted QEMU offers optional Intel `qemu-vmsr-helper` (separate series) + gross vs incremental `W3-F03`. | [04 Memory/OS/Net/Energy](./04-memory-caches-os-io-network-energy.md) |
| 15 | **Statistics, `FDR`, `EVT`, `mSPRT`, `E-Divisive` & `BOCPD` (`X2-D03`–`D09`)** | Claims `MWU` tests medians; pools `E[V]/E[R]` for `FDR`; rounds `0/200` to `1.8276%`; omits `E-Divisive` $\kappa$ scan & `HdrHistogram` drain gap; uses `BOCPD` $P(r_t=0)$. | Exact `FDR = E[V/max(R, 1)]` (`0.5` vs `0.1`); exact `0/200` `1.82753%`; Armitage Gaussian peeking (`8.31/14.17/19.33/24.79%`); `WEAK-NULL` `25%` FPR; `E-Divisive` $(\tau,\kappa)$ scan + negative `Q`; `GPD` $\xi < 0$ endpoint & marginal vs cluster split; `HdrHistogram` synthetic CO `p90 = 1.5 vs 500.5 ms`; `BOCPD` $P(r_t=1)$; scale-invariant $t$-e-process for small $n$. | [05 Methodology & Stats](./05-scientific-methodology-and-statistics.md) |
| 16 | **Ruby `4.0` `ZJIT` & PHP `8.4`/`8.5` Defaults (`X2-D34`)** | Credits `Ruby 4.0.0` launch with late-2026 Shopify `ZJIT` wins; ignores `--rjit` removal and PHP `opcache.jit=disable`/`64M`/`enable_cli=0`. | `Ruby 4.0.0` removed `--rjit` and launched initial `ZJIT` slower than `YJIT`; late-2026 Shopify *Rails at Scale* `ZJIT` cut JIT RAM `125→101 MiB` at YJIT parity; PHP `8.4`/`8.5` default `opcache.jit=disable`, `jit_buffer_size=64M`, `enable_cli=0`; `FrankenPHP v1.14.1`, `Swoole v6.3.1`, `php-spx v0.4.22`. | [06 Dynamic Scripting](./06-languages/dynamic-scripting.md) |
| 17 | **Industrial Harnesses, Raft Quorums & `DSI` Provenance (`X3-20`/`X2-D10`)** | Links 404 `10gen/dsi`; claims `8.12 ms` is Raft `p99`; omits `Huang OSDI '22` `21` vs `22` case count; equates ClickHouse `q99` with client `p99`. | `henrikingo/dsi` (`2020-05-12`) is a historical snapshot; 3-node leader-mandatory Raft `p99 = 80.96 ms` (`8.12 ms` is symmetric `2`-of-`3`); `Huang OSDI '22` analyzes `21` cases in body/Table 1 (`22` in abstract); ClickHouse `q99` is permutation median-diff quantile. | [10 Cases & Agentic](./10-industrial-case-studies-and-agentic-perf.md), [07 Backend & Edge](./07-frameworks/backend-distributed-edge.md) |
| 18 | **Storage (`SNIA PTS`) & Load (`CO`) (`X2-D06`/`X1-D21`)** | Writes `SNIA PTS` as `±20%`; runs `SNIA PTS` on cloud EBS; trusts closed-loop saturation. | `SNIA PTS 2.0.2` requires `max - min <= 20%` of mean AND slope `<= 10%`, blind on cloud block volumes; open-loop arrival & schedule-lag guards mandatory. | [04 Memory/OS/Net/Energy](./04-memory-caches-os-io-network-energy.md), [05 Methodology & Stats](./05-scientific-methodology-and-statistics.md) |
| 19 | **PQC `RFC 10024`, QUIC `3×` & `SWDM v4` (`X1-D22`/`V3-CD10`)** | Rejects `RFC 10024` (Aug 2026) as fabricated; reverses QUIC `3×` 2-packet Initial budget; confuses `SWDM v3`/`v4`. | `RFC 10024` (Aug 2026): client `1,216 B` (`ML-KEM-768 \|\| X25519` reversed!), server `1,120 B`, `SecP256r1MLKEM768` `1,249 B`; `RFC 9000 §8.1` 2-packet Initial expands budget to `~7,200 B` (stalls on packet loss or `> 3,600 B` vs 1-packet Initial); `SWDM v4` = `0.300 kWh/GB` (`494 gCO2e/kWh`). | [04 Memory/OS/Net/Energy](./04-memory-caches-os-io-network-energy.md), [07 Frontend Web](./07-frameworks/frontend-web.md) |
| 20 | **Virtualization, Privilege Walls & Agentic Unit Mixing (`X1-D26`/`X3-27`)** | Marks privileged host DaemonSets `Containers/K8s = FULL`; claims `powermetrics` works without `sudo`; mixes `Speedup Ratio`/`Opt@K`/`fast_p`/`CGRE`. | Privileged DaemonSets (`Kepler`, `Parca`, `OTel eBPF`, `OBI`, `Coroot`, `Rover`, `DCGM`) = `PARTIAL(requires privileged host DaemonSet ...)`; `powermetrics` requires `sudo` & is within-device only (iOS `26+` Power Profiler reports `0` while charging); enforce METR `9` anti-reward-hacking guardrails and segregated native units. | [01 Matrix](./01-measurable-dimensions-matrix.md), [10 Cases & Agentic](./10-industrial-case-studies-and-agentic-perf.md) |

---

## 3. Unified Cross-Model Review Protocol & Ready 3rd-Family Execution (`./cross-model-review-kit/`)

Two frontier families (**Gemini 4 Neon XHigh** and **GPT-6.2-Astra XHigh**) have completed full blind generation and `100`-divergence primary-source arbitration. The unified companion kit at [`./cross-model-review-kit/`](./cross-model-review-kit/README.md) is ready to add a **3rd independent frontier model family (e.g., Claude)** — or rerun a fresh 3-family campaign — with zero manual copy-paste fragility.

### 3.1 Unified Companion Review Kit Contents

| Component | Path | Role & Operational Scope |
| :--- | :--- | :--- |
| **Unified Kit Entry Point** | [`./cross-model-review-kit/README.md`](./cross-model-review-kit/README.md) | Full blind isolation rules, live 2-family status, `node review.mjs` CLI runbook, and empirically proved failure-mode defenses. |
| **Executable Blind-Intake CLI** | [`./cross-model-review-kit/review.mjs`](./cross-model-review-kit/review.mjs) | Zero-dependency Node CLI (`prepare` / `collect` / `stage`) with per-domain randomized `A`/`B`/`C` blind aliases, JSON Schema validation, session-reuse rejection, tamper-evident SHA-256 receipt sealing, and hash-checked non-mutating staging. |
| **`12` Domain Packets & Schemas** | [`packets/W01.md`](./cross-model-review-kit/packets/W01.md)–[`W12.md`](./cross-model-review-kit/packets/W12.md), [`domains.json`](./cross-model-review-kit/domains.json), [`return.schema.json`](./cross-model-review-kit/return.schema.json), [`receipt.template.json`](./cross-model-review-kit/receipt.template.json), [`decisions.template.json`](./cross-model-review-kit/decisions.template.json) | `36` targeted adversarial questions (`12` domains × `3` questions) designed for `3` families (`36` cells / `108` assessments). |
| **`4` Thematic Full-Page Prompts** | [`prompt-01`](./cross-model-review-kit/prompt-01-hardware-systems-energy.md), [`prompt-02`](./cross-model-review-kit/prompt-02-methodology-statistics-cpd.md), [`prompt-03`](./cross-model-review-kit/prompt-03-languages-runtimes.md), [`prompt-04`](./cross-model-review-kit/prompt-04-frameworks-ai-blueprints-oss.md) | Deep full-page adversarial critique prompts updated to post-Phase-4 `2026-12-09` ground truth for 3rd-family full-wiki sweeps. |
| **Arbitration Log, Status & Rubrics** | [`arbitration-log.md`](./cross-model-review-kit/arbitration-log.md), [`observed-status.json`](./cross-model-review-kit/observed-status.json), [`arbitration.md`](./cross-model-review-kit/arbitration.md), [`arbitration-rubric-and-ledger.md`](./cross-model-review-kit/arbitration-rubric-and-ledger.md) | Records the completed `100`-verdict Gemini × Astra arbitration (`0/36` formal `review.mjs` cells), Rule-0 Tie-Breaker Hierarchy (`Tier 1A`–`3`), and working templates. |

### 3.2 Blind 3-Family Execution & Primary-Source Arbitration Workflow

```mermaid
flowchart LR
    S["Consolidated Wiki Snapshot (24 Pages, 2026-12-09)"] --> P0["node review.mjs prepare CAMPAIGN (12 Packets + Random A/B/C Key)"]
    P0 --> G["Fresh Gemini Blind Sessions (W01..W12)"]
    P0 --> O["Fresh Codex/GPT Blind Sessions (W01..W12)"]
    P0 --> C["Fresh Claude (3rd Family) Blind Sessions (W01..W12)"]
    G --> COL["node review.mjs collect (Schema + Session Uniqueness + SHA-256 Seals)"]
    O --> COL
    C --> COL
    COL --> ARB["Blind Adjudication on grouped.json (Rule 0: Tier-1 Primary Proof Beats Majority)"]
    ARB --> STG["node review.mjs stage CAMPAIGN WIKI (Hash-Checked Staged Copies + Pages JSON)"]
```

### 3.3 Durable CI Wiki Governance & Expanded `errata_guards` Contract (`X2 §5.5`)

Maintain this wiki under git with scheduled freshness checks and an automated `errata_guards` CI regex gate enforcing:
1. **`review_ttl_days` Cadence:** `30` days for fast-moving AI/GPU/runtime pages (`03`, `06-languages/*`, `07-frameworks/ai-llm-serving.md`), `90` days for frameworks/blueprints/OSS catalog (`07`–`09`), and `180` days for silicon/statistical foundations (`02`, `05`).
2. **Automated `errata_guards` Blocking Regexes:**
   - `10\.1145/3777884\b(?!\.)` cited as an article DOI (must use `10.1145/3777884.3797817` for Azuaje & Aguiar 2026)
   - `10\.1109/SFCS\.1999\.814600` (HTTP-404 single `F`; must be `10.1109/SFFCS.1999.814600`)
   - `Linux 6\.19.*in-kernel.*SFrame` or `OTEP 4719.*trace_id`
   - `tsgo` described as the shipped `TypeScript 7.0+` npm CLI command (must be `bin.tsc`)
   - `BenchmarkDotNet` macOS CoreCLR `DisassemblyDiagnoser` or Linux `[HardwareCounters]` claimed supported
   - `LoAF.*>\s*50\s*ms` (must be `>= 50 ms`) · `Playwright.*v1\.65\.3` (must be `v1.65.2`) · `NBomber.*Apache-2\.0` (must be `NBomber License Agreement 3.2`)
   - `pymalloc.*16 KiB.*3\.12` · `defrag=defer\+madvise` recommended · parenthesized-FULL support-matrix cells · `--trace-ic` · `989\.5\s*TFLOP` · `RR/TR` · unresolved cross-reference placeholders · any of the `17` archived repos or `3` retired/EOL tools recommended in active tables · cosmetic approval badges · AI authorship trailers.
3. **Periodic Live-API & Formula Verification:** Re-verify GitHub `archived` flags, component `LICENSE` hashes, `24`-page relative link integrity (`0` broken links), and executable Python formula suites (`64` Run A + `66` Run B + `X1`/`X2` proof scripts).

---

## Cross-Links & Navigation

- [← Wiki Index](./index.md)
- [01 Unified Measurable Dimensions Matrix & Environment Walls](./01-measurable-dimensions-matrix.md)
- [05 Scientific Methodology & Statistics](./05-scientific-methodology-and-statistics.md)
- [09 Master OSS Tools Catalog & Expanded Quarantine](./09-oss-tools-catalog.md)
- [10 Industrial Case Studies & Agentic Performance Engineering](./10-industrial-case-studies-and-agentic-perf.md)
- [11 Playbooks, Disambiguations & Benchmarking Crimes](./11-playbooks-disambiguations-and-crimes.md)
- [Unified Cross-Model Review Kit README](./cross-model-review-kit/README.md) · [Arbitration Log](./cross-model-review-kit/arbitration-log.md) · [Executable Runner (`review.mjs`)](./cross-model-review-kit/review.mjs)
