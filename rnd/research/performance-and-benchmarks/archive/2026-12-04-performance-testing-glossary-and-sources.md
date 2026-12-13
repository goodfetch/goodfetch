# Unified Glossary & Verified Primary Bibliography (`v2`) — Performance Testing

> [!NOTE]
> **Consolidated `v2` edition following 3-way triangulation (`Gemini` × `Fable 5.2 High` × `Codex Astra 6.2 Extra High`) and independent second-pass reassessment (`reassess-01-repo.md` & `reassess-02-sci-oss.md`, archived outside Git).**
> - **Main synthesis report (`v2`):** [2026-12-04-performance-testing-state-of-the-art.md](./2026-12-04-performance-testing-state-of-the-art.md)
> - **3-way arbitration & triangulation report:** `performance-testing-3way-triangulation.md` *(archived outside Git)*
> - **Reproducible `v2` build script (extraction, errata & validation):** `build_glossary_v2.py` *(archived outside Git)*

This `v2` document consolidates **100% of the scientific and engineering concepts** (`328` corrected `v1` terms + `98` net-new unique terms from the 3-way triangulation = **`426` core terms**, plus a separate annex of **`10` Goodfetch governance terms** excluded from the core count) alongside the **complete verified primary bibliography** (scientific papers, corrected DOIs/arXiv identifiers, up-to-date Python PEPs, 2026 OSS ecosystem, LLM skills, MCP servers, performance-agent benchmarks, and on-disk verified Goodfetch repository paths).

## 1. Exact Statistics & `v1 → v2` Deltas (Computed Automatically)

| Metric | `v1` | `v2` | Delta `v1 → v2` | Verified Detail |
| :--- | ---: | ---: | :---: | :--- |
| Core canonical terms (`A → Z`, §4.1) | 328 | **426** | **`+98`** | `328` corrected (`43` `v1` entries updated) + `59` (`tri-02`) + `39` (`tri-03`) · **0 duplicates** |
| Goodfetch governance terms (§4.2, outside core count) | 0 | **10** | **`+10`** | From `s6` (`Fable`/`Astra`), separated to preserve strict arithmetic `328 + 98 = 426` |
| Deduplicated scientific papers & standards (§6.1) | 111 *(1 duplicate)* | **160** | **`+49`** | `110` deduplicated `v1` (`Barrett` merged) + `50` `v2` additions · **`116` DOIs** + **`39` arXiv** unique (`0` invalid DOIs) |
| Cited Python PEPs (§6.2) | 18 | **21** | **`+3`** | `PEP 744` updated (JIT freeze `2026-06-05`) + added `PEP 604`, `PEP 803` (`abi3t`), `PEP 836` (withdrawn) |
| OSS repos, docs, LLM skills & MCP servers (§6.3) | 345 | **402** | **`+57`** | `402` unique URLs · 2026 licenses/archive statuses fixed + 10 harnesses, 13 case studies, 14 skill families, 12 MCP servers |
| Goodfetch repository files & ADRs verified on disk (§6.4) | 175 | **197** | **`+22`** | 100% verified on disk against the repository root (includes the **9 `M04` ADRs**) |

### Breakdown of the `426` Core Terms by Layer / Topic

*(A cross-cutting term may appear in multiple layers when documented from complementary angles.)*

| Layer / Topic | Term Count (`v2`) |
| :--- | ---: |
| Microarchitecture & Binary | **97** |
| Memory & Caches | **65** |
| OS, Kernel, I/O & Networking | **77** |
| Concurrency & Runtimes | **23** |
| Methodology & Statistics | **136** |
| OSS Tools & Industrial Case Studies | **52** |
| Rust Specialization | **32** |
| TypeScript / V8 Specialization | **36** |
| Python / CPython Specialization | **36** |
| Agentic Performance Engineering & LLM Skills | **13** |
| Goodfetch-Specific | **16** |

## 2. Navigation of Research Annexes, Independent Reviews, Triangulations & Reassessments

> *Correction `C17` (`reassess-01`): absolute `v1` `PASS` badges were removed. Logs `06` and `10` are reclassified as `v1` presence/counting checks, complemented by the 3-way triangulation (`tri-01`–`tri-03`) and the independent second pass (`reassess-01`–`reassess-02`). All working annexes below are archived outside Git.*

| Part | Archived Working File *(outside Git)* | Lines | Size | Scope | `v2` Status |
| :---: | :--- | ---: | ---: | :--- | :---: |
| `01` | `01-repo-audit.md` | 298 | 48.8 KiB | Archaeological audit of the Goodfetch repository (`rnd/`, ADRs, live `xtask` & `goodfetch-bench` harnesses, gaps) | `v1` presence check · fixed `v2` (`reassess-01`) |
| `02` | `02-lowlevel-hw-binary-compiler.md` | 567 | 109.2 KiB | CPU microarchitecture (`PMU`, `TMAM`, `Roofline`), binary/ELF/ABI, `PGO`/`BOLT`/`Propeller`, `DBI`, codegen & formal methods | `v1` presence check · fixed `v2` (`reassess-02`) |
| `03` | `03-memory-cache-os-runtime.md` | 569 | 113.4 KiB | Multi-OS memory, allocators, CPU/software caches (`MRC`, `S3-FIFO`), `eBPF`/kernel/I-O/networking, concurrency, profiling & runtimes | `v1` presence check · fixed `v2` (`reassess-02`) |
| `04` | `04-methodology-stats-load.md` | 582 | 114.0 KiB | Queueing (`USL`, `Kingman`), sketches (`HdrHistogram`, `DDSketch`), experimental design (`Duet`, `Tango`), statistics & `CPD` | `v1` presence check · fixed `v2` (`reassess-02`) |
| `05` | `05-oss-tools-cases.md` | 589 | 136.7 KiB | OSS landscape (147 distinct tools across 151 rows) & 10 industrial case studies (`SQLite`, `MongoDB`, `Chromium`, `rustc-perf`, `ClickHouse`, …) | `v1` presence check · fixed `v2` (`reassess-02`) |
| `07` | `07-deep-rust.md` | 385 | 85.0 KiB | Rust specialization: `rustc`/LLVM (`LTO`, `PGO`/`BOLT`, `noalias`, `BCE`), memory/allocators, `Tokio`, `gungraun`/`tango-bench`/`dudect` | `v1` presence check · fixed `v2` (`reassess-02`) |
| `08` | `08-deep-typescript.md` | 446 | 74.0 KiB | TypeScript / JS / V8 / Browser specialization: `tsgo`, 4-tier V8, Orinoco/`MinorMS`, `libuv`/`ELU`, Core Web Vitals/`LoAF`, `mitata` | `v1` presence check · fixed `v2` (`reassess-02`) |
| `09` | `09-deep-python.md` | 456 | 76.1 KiB | Python / CPython (`3.11`–`3.15`) specialization: PEPs `659`/`703`/`744`/`779`/`799`/`810`, `pymalloc`/`mimalloc`, imports, `pyperf`/`memray`/`scalene` | `v1` presence check · fixed `v2` (`reassess-02`) |
| `11` | `11-llm-perf-skills.md` | 328 | 55.9 KiB | LLM skills (`SKILL.md`), performance MCP servers & perf-agent benchmarks (post-`v1`; purged ADR 0137 / `just compare` / `perf c2c` in `v2`) | Arbitrated `tri-03:E01–E09` · `reassess-01:C16` |
| `06` | `06-verification-audit.md` | 123 | 20.1 KiB | `v1` audit log for parts `01`–`05` (presence/counting check; complemented by 3-way triangulation) | `v1` audit supplemented (`C17`) |
| `10` | `10-lang-verification-audit.md` | 88 | 14.3 KiB | `v1` audit log for parts `07`–`09` (`pymalloc` `3.12+` → `3.10.0+` regression fixed in `v2` via `C15`/`T3-D11`) | `v1` audit corrected (`C15`, `C17`) |
| `Fable s6` | `fable-5-2-consolidated-review.md` | 658 | 81.9 KiB | Consolidated independent adversarial review — **Fable 5.2 High** (live code, science, OSS, languages, 83 proposed terms) | Integrated 3-way |
| `Astra s6` | `codex-astra-6-2-consolidated-review.md` | 320 | 128.0 KiB | Consolidated independent adversarial review — **Codex Astra 6.2 Extra High** (live code, science, OSS, languages, annex `11`, 43 terms) | Integrated 3-way |
| `tri-01` | `tri-01-repo-and-code.md` | 348 | 67.3 KiB | Independent 3-way arbitration: Goodfetch repo, 20 code bugs (`B01`–`B20`), 23 corrections (`C01`–`C23`), live CCX53 KVM probe | Reassessed pass 2 (`reassess-01`) |
| `tri-02` | `tri-02-science-hw-stats.md` | 209 | 77.1 KiB | Independent 3-way arbitration: hardware, binary, memory, OS, concurrency, queueing, statistics, `A/A`, `CPD` & 59 net-new terms | Reassessed pass 2 (`reassess-02`) |
| `tri-03` | `tri-03-oss-lang-skills.md` | 261 | 62.8 KiB | Independent 3-way arbitration: 2026 OSS licenses/statuses, case studies, DOIs, Rust/TS/Python, annex `11` & 39 net-new terms | Reassessed pass 2 (`reassess-02`) |
| `reassess-01` | `reassess-01-repo.md` | 231 | 88.3 KiB | Independent reassessment (pass 2) of all 85 repo/code findings (`61` unchanged, `22` refined, `2` reversed `FPF1`/`FPA5`) | `v2` authority (code & repo) |
| `reassess-02` | `reassess-02-sci-oss.md` | 267 | 85.8 KiB | Independent reassessment (pass 2) of all 106 science/OSS/language findings (`0` reversals, `5` refined, `328 + 98 = 426` verified) | `v2` authority (science & OSS) |

## 3. Important Disambiguation Notes (`v2`)

The distinctions below consolidate the `v1` audits, 3-way triangulation, and both reassessment passes (`reassess-01-repo.md` & `reassess-02-sci-oss.md`) to eliminate ambiguity between homonyms and common pitfalls:

- **`ankerl::nanobench` vs `andreas-abel/nanoBench`**: `martinus/nanobench` (`MIT`) is a header-only C++ microbenchmarking library; `andreas-abel/nanoBench` (`AGPL-3.0`) is the x86 kernel tool for instruction latency/throughput measurement that powers `uops.info` (which now covers both Intel and AMD Zen 4).
- **`E-Divisive` (Matteson & James 2014) vs `Hunter / Apache Otava` vs `EDM` (Twitter)**: Pure `E-Divisive` on means (Matteson & James 2014, $O(kn^2)$ + permutations, step changes ≠ ramps) is implemented in Rust in Goodfetch (`xtask/src/perf/checkpoint_series.rs`); **`Hunter` / `Apache Otava`** uses a Student's $t$-test variant over a fixed window $W$ ($O(1)$ in $n$ / $O(W^2)$ on incremental append only); **`EDM`** (James, Kejariwal & Matteson 2014) is the median-based variant from Twitter's `BreakoutDetection`.
- **`pymalloc`: 16 KiB pools (64-bit) since CPython `3.10.0+` (fix `C15` / `T3-D11`)**: Contrary to the regression introduced by `v1` audit `10`, `USE_LARGE_POOLS` (`POOL_BITS = 14`, `POOL_SIZE = 16 KiB`, `1 MiB` arenas, with `WITH_PYMALLOC_RADIX_TREE`) dates back to **CPython `3.10.0`** (`Objects/obmalloc.c:901,909,942`, moved to `pycore_obmalloc.h` in `3.12.0`). `4 KiB` pools (`POOL_BITS = 12`, `256 KiB` arenas) apply to 32-bit builds or builds without a radix tree.
- **Wilcoxon at `n = 5` blocks (`p_min = 0.0625`) vs Hierarchical Bootstrap (`B17`, `FPF1`, `T2-C17`)**: The exact two-sided Wilcoxon floor at `n = 5` is indeed $2/2^5 = 0.0625 > 0.05$ ($n \ge 6$ is needed for $m = 1$, $n \ge 12$ for $m = 57\text{–}100$ under Holm). However, in `goodfetch-bench/src/stats.rs:320-326`, Wilcoxon is a **secondary diagnostic** that does not gate `StandingVerdict`; the real primary bug is the inverse (`B17`): `hierarchical_block_bootstrap` returns `two_sided_p == 0.0` (`6.25%` probability under a continuous symmetric null, before the `ROPE` filter) due to missing null-centering and missing `+1/(B+1)` smoothing.
- **`False Sharing` & `CachePadded` (`128 B` vs `64 B`, `T2-B06`)**: **1 reader + 1 writer are sufficient** to trigger false sharing. On Intel x86, the coherence line remains **64 B**, but the *L2 Adjacent Cache Line Prefetcher* couples 64 B pairs (`perf c2c --double-cl`); on Apple Silicon, the hardware line is 128 B — hence `#[repr(align(128))]` in `crossbeam_utils::CachePadded`.
- **`Mann–Whitney U` vs `Brunner–Munzel` (`T2-C16`)**: Both test **stochastic equality** ($\theta = P(X > Y) + \frac{1}{2}P(X = Y) = 0.5$), **not** stochastic dominance or equality of medians (except under a pure location shift). Under heteroscedasticity, prefer `Brunner–Munzel` (studentized permutation variant for $n \lesssim 10$). Chromium `Pinpoint` combines `min(KS, MWU)`.
- **V8 `Pointer Compression` (`T3-D06`)**: Enabled by default in Chrome (4 GiB cage, 31-bit `SMI`), but **disabled by default in official Node.js builds** (`--experimental-enable-pointer-compression`, 32-bit `SMI` on 64-bit).
- **Disabling `ASLR` (`setarch -R`) vs `STABILIZER` vs `LLD`**: Disabling `ASLR` stabilizes a single binary but *freezes* hidden layout bias (Mytkowicz 2009); `STABILIZER` is frozen at LLVM 3.1 — its modern replacements are `--shuffle-sections` and `--randomize-section-padding` in `LLD`.
- **`SNIA PTS` steady-state criterion**: Total excursion $\max - \min \le 20\%$ of the mean (not $\pm 20\%$), with linear regression slope $\le 10\%$ over 5 consecutive rounds.
- **`tokio::runtime::RuntimeMetrics` (stable vs `tokio_unstable`, `C12` / `FPF2`)**: `worker_total_busy_duration(worker)` and `worker_park_count(worker)` are **stable** and already collected in `goodfetch-bench/src/telemetry.rs:28-48` and `governor.rs:647`. `--cfg tokio_unstable` is enabled only in `turmoil` DST simulation (`T3`, `formal.just:152,211`), never in Product binaries or `goodfetch-bench`.
- **Web Console removed (`ADR 0137` / `ADR 0141`, `C16` / `T3-E01`)**: The web Console is no longer part of the Products or the engine (replaced by the out-of-Product Rust **Kennel**). Web performance skills/tools (`vercel-react-best-practices`, `chrome-devtools-mcp` with `--no-performance-crux --no-usage-statistics`) apply only to `website/` and Chromium pages driven by Collie.
- **OSS statuses & licenses verified late 2026 (`T2-A10`, `T2-B02`, `T3-A03`–`T3-A15`)**: **`Valgrind`** = **`GPL-3.0-or-later`** (since `3.26.0`, `2025-10-24`); **`jemalloc`** = **unarchived** by Meta (`2026-03-02`, `5.3.1`/`5.4.0`); **`LazyFS`** = **`MIT`**; **`bpftrace`** = **`Apache-2.0`**; **`winloop`** = **`MIT / Apache-2.0`**; **`bytehound`** = **`MIT OR Apache-2.0`** (inactive); **`google/tachometer`** (`2026-09-04`), **`coz-rs`** (`2019-10-07`), **`spinnaker/kayenta`** (`2025-12-20`) = **archived**.

## 4. Unified Scientific & Engineering Glossary (`v2` — 426 Core Terms + 10 Governance)

### 4.1 Main A → Z Table — **426 Unique Core Terms**

**Quick alphabetical index:** [0–9](#09) | [A](#a) | [B](#b) | [C](#c) | [D](#d) | [E](#e) | [F](#f) | [G](#g) | [H](#h) | [I](#i) | [J](#j) | [K](#k) | [L](#l) | [M](#m) | [N](#n) | [O](#o) | [P](#p) | [Q](#q) | [R](#r) | [S](#s) | [T](#t) | [U](#u) | [V](#v) | [W](#w)

#### 0–9

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`3C / 4C Cache Miss Model`** | Cache / Hardware | Classification of cache misses into `Compulsory`, `Capacity`, `Conflict` (Hill & Smith 1989), and `Coherence` in multiprocessor systems. | Hill & Smith (*IEEE Trans. Comput.*, 1989) | `03` |
| **`4K Aliasing`** | Microarchitecture | Speculative replay of a load whose bits 0–11 (4 KiB page offset) match a prior store to a different physical address. | `LD_BLOCKS_PARTIAL.ADDRESS_ALIAS` | `02` |

#### A

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`A/A Calibration`** | Statistics / CI | Running an identical binary against itself to measure the empirical false-positive rate and size the `MDE` and block count (but **never** the `SESOI`/`ROPE`, which is a fixed product threshold). 95% Clopper–Pearson bound: `0/200` FP yields `1.49%` (one-sided) / `1.83%` (two-sided); proving `FPR < 1%` requires **$K \ge 299$** (one-sided) / **$K \ge 368$** (two-sided). Beware optional stopping under `HDI + ROPE` (FPR up to `24.5%` at 20 peeks → use valid sequential inference). | CI quality control | `04`, `reassess-02` (`T2-C21`) |
| **`AARA` (*Automatic Amortized Resource Analysis*)** | Formal Methods | Static inference of resource bounds using potential-annotated types (`RaML`, `RaRust`). | Hoffmann & Jost; OOPSLA 2025 | `tri-02` (Fable only) |
| **`Ablation Testing`** | Taxonomy | Selectively enabling or disabling a single feature or layer to measure its exact marginal cost in latency, CPU, and memory. | Analytical benchmarking | `04` |
| **`Adaptive Concurrency Limits`** | Resilience / Queues | Dynamic regulation of in-flight request concurrency (Little, TCP Vegas, Gradient/AIMD) to prevent saturation and metastable failures. | `Netflix/concurrency-limits` | `04` |
| **`Adaptive specialization` (PEP 659)** | Python / CPython | Dynamic rewriting of generic CPython opcodes into type-specialized variants at runtime (Tier 1). | PEP 659 | `09` |
| **`Adjacent Cache Line Prefetcher`** | Cache / Hardware | Intel L2 prefetcher loading contiguous 64 B pairs (128 B), requiring 128 B alignment (`CachePadded`) to prevent false sharing. | `crossbeam_utils::CachePadded`, Intel SDM | `03` |
| **`AET`** (*Average Eviction Time*) | Cache / Modeling | Kinetic model deriving the MRC in $O(N)$ from the distribution of *reuse times* rather than *reuse distances*. | Hu et al. (**USENIX ATC 2016**) | `03` |
| **`Agent Skill` (`SKILL.md`)** | Agentic Tooling | Modular package of Markdown procedural instructions and resources loaded on demand by an LLM agent. | [agentskills.io](https://agentskills.io/specification) | `tri-03` (Fable only) |
| **`Algorithmic Complexity Fuzzing`** | Security / Perf | Automated generation of pathological inputs maximizing instructions, edges, or asymptotic patterns to expose algorithmic DoS (`ReDoS`, hash-flooding). | `SlowFuzz`, `PerfFuzz`, `Singularity`, `HotFuzz` | `02` |
| **`Amdahl's Law`** | Fundamental Laws | Speedup bound under **`strong scaling`** (fixed problem size): $S(N) = 1 / (s + (1-s)/N)$, asymptotically capped at $1/s$. | Amdahl (1967) | `04` |
| **`Anderson–Darling Test (AD)`** | Statistics | Non-parametric test comparing cumulative distributions with stronger weight on the **distribution tails** than KS. | Non-parametric statistics | `04` |
| **`AoS` vs `SoA` / `AoSoA`** | Memory Layout | Memory layout grouping fields by record (`AoS`) or by contiguous column (`SoA`) to maximize cache-line density and SIMD utilization. | Data-Oriented Design | `03` |
| **`Arena` (`pymalloc`)** | Python / CPython | Contiguous segment (256 KiB on 32-bit, 1 MiB on 64-bit) allocated by `pymalloc` from the OS and subdivided into **pools**; not freed while even a single pool remains occupied. | `Arena`, `pymalloc` | `09` |
| **`ARM SPE` (*Statistical Profiling Extension*)** | Microarchitecture | ARMv8.2+ hardware unit sampling operations with detailed latencies, data source, and memory events into an `AUX` buffer. | `arm_spe_0`, Linux `perf` | `02` |
| **`AsyncContextFrame`** | TypeScript / JS / V8 / Browser | Native V8 mechanism enabled by default since Node.js 24 for `AsyncLocalStorage`, replacing the costly JS `async_hooks` layer with pointer-based context propagation. | `AsyncContextFrame` | `08` |
| **`Autocorrelation`** | Statistics | Statistical dependence between successive temporal observations (caches, temperature, GC), invalidating tests that assume i.i.d. independence. | Time series | `04` |
| **`AutoFDO` / `SampleFDO` / `CSSPGO`** | Compiler / PMU · Rust / LLVM / Tokio | Using production `PMU`/`LBR` profiles to guide the compiler; `CSSPGO` adds `pseudo-probes` and call stacks for context sensitivity. **[V07]** PGO fed by hardware samples (`perf`/LBR) captured without instrumentation on a production binary. | LLVM SamplePGO, Meta CSSPGO; `AutoFDO` | `02`, `07` |
| **`Average run length (ARL)`** | Monitoring / `CPD` | Expected delay before alarm of a sequential detector (`CUSUM`/`EWMA`) under nominal ($ARL_0$) or degraded ($ARL_1$) regimes. | Page (1954) | `tri-02` (Astra only) |
| **`AVX Frequency Downclocking`** | Silicon / Power | Dynamic clock frequency reduction when executing heavy AVX2/AVX-512 instructions to stay within current and TDP limits. | `CORE_POWER.LVL*_TURBO_LICENSE` | `02` |

#### B

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`Back-door adjustment`** | Causal Inference | Identification of an interventional effect $\mathbb{E}[Y \mid do(X)]$ by conditioning on a set that blocks all confounding paths in a DAG. | Pearl (1995) | `tri-02` (Astra only) |
| **`Backend Bound`** | Microarchitecture | Fraction of slots stalled because the *Backend* cannot accept `µops` (`Memory Bound` L1/L2/L3/DRAM/Store or `Core Bound` ports/dependencies). | Yasin (ISPASS 2014) | `02` |
| **`Backpressure`** | Resilience · TypeScript / JS / V8 / Browser · Python / CPython | Mechanism propagating a consumer's saturation state back to the producer to throttle admission and bound queues. **[V08]** Flow-control mechanism (`highWaterMark`/`drain`, `$/credit` credits) preventing a fast producer from saturating a slow consumer's memory. **[V09]** Regulation mechanism (queue bounds, `StreamWriter.drain()`, credits) preventing a fast producer from saturating a slow consumer's memory. | Reactive systems / networking; `Backpressure` | `04`, `08`, `09` |
| **`Bad Speculation`** | Microarchitecture | Slots consumed by `µops` that never retire, or recovery cycles after `Branch Mispredicts` or `Machine Clears`. | Yasin (ISPASS 2014) | `02` |
| **`Bayes factor`** | Bayesian Inference | Ratio $BF_{10} = p(y \mid M_1)/p(y \mid M_0)$ of marginal likelihoods under two specified models, distinct from `HDI + ROPE`. | Kass & Raftery (1995) | `tri-02` (Astra only) |
| **`BBR`** (*Bottleneck Bandwidth and RTT*) | Networking | TCP congestion-control algorithm estimating bottleneck bandwidth (`BtlBw`) and minimum RTT (`RTprop`) to keep in-flight volume at the `BDP` without *bufferbloat*. | Cardwell et al. (*ACM Queue* 2016 / *CACM* 2017) | `03` |
| **`BCa Bootstrap`** | Statistics | *Bias-Corrected and Accelerated* bootstrap method correcting bias and skewness of confidence intervals on non-normal data. | Efron (1987) | `04` |
| **`BCE` (*Bounds-Check Elimination*)** | Rust / LLVM / Tokio | Elimination by LLVM of slice index bounds checks via iterators, pre-slicing, or provable invariants; a key enabler of auto-vectorization. | `BCE` | `07` |
| **`Benchmarking Crimes`** | Methodology | Catalog of severe methodological errors that invalidate conclusions (cherry-picking, self-comparison, omitting variance, poor benchmarks). | Heiser; van der Kouwe et al. (2019) | `04` |
| **`Benjamini–Hochberg (BH)`** | Multiple Testing | Algorithm controlling the **`FDR`** (false discovery rate) across $m$ simultaneous tests under independence or positive dependence. | Benjamini & Hochberg (1995) | `04` |
| **`Benjamini–Yekutieli (BY)`** | Multiple Testing | Extension of BH controlling the **`FDR`** under arbitrary dependence between metrics by dividing by the harmonic number $H_m$. | Benjamini & Yekutieli (2001) | `04` |
| **`Biased Reference Counting` (BRC)** | Python / CPython | Free-threaded CPython technique (PEP 703) splitting a non-atomic local counter (`ob_ref_local`) for the owning thread and a shared atomic counter (`ob_ref_shared`) for other threads. | CPython / PEPs / Goodfetch (Part 09) | `09` |
| **`Binary Bloat`** | Binary / Build | Excessive growth of `.text`/`.rodata` (monomorphization, dependencies, unwind tables) degrading `ICache`, `iTLB`, and startup time. | `bloaty`, `twiggy`, `cargo-bloat` | `02` |
| **`Block Bootstrap`** | Statistics | Resampling contiguous blocks of observations to preserve the **autocorrelation** structure of a time series. | Time-series statistics | `04` |
| **`Blocked sample`** | OS / Causal Profiling | Sample representing an off-CPU period (I/O, synchronization, scheduling) integrated into causal profiling. | `BCOZ`, OSDI 2024 | `tri-02` (Astra only) |
| **`Blowup Factor`** | Allocator | Maximum ratio between memory consumed by a multithreaded allocator and memory required by an ideal sequential allocator ($O(1)$ in Hoard). | Berger et al., **Hoard** (ASPLOS 2000) | `03` |
| **`BOCPD`** | CPD / CI | *Bayesian Online Changepoint Detection*: real-time recursive inference of the posterior run-length distribution. **Constant-hazard trap** ($H(r) \equiv h$): $P(r_t = 0 \mid x_{1:t}) \equiv h$ identically at every step $t$ — detect changepoints via mass on short run lengths (e.g., $P(r_t = 1 \mid x_{1:t})$ or a drop in $\arg\max_r P(r_t = r)$) and truncate the tail. | Adams & MacKay (2007) | `04`, `reassess-02` (`T2-C23`) |
| **Bootstrap** | Statistics | Empirical estimation of confidence intervals (e.g., 95% CI) by sampling with replacement from the measured sample, without parametric assumptions. | `criterion.rs`, `Catch2`, `core_bench`, `ReBenchDB` | `05` |
| **`Boxing` (`HeapNumber`)** | TypeScript / JS / V8 / Browser | Allocation on the V8 heap of a 64-bit floating-point object when a number cannot be represented as a tagged integer **SMI** or kept unboxed in a register. | `Boxing`, `HeapNumber` | `08` |
| **`Branch predictor memorization`** | Microarchitecture | Learning of branch outcomes when replaying the same input dataset, underestimating real-world *mispredicts*. | Lemire (2019) | `tri-02` (Fable only) |
| **`BRAVO`** | Concurrency | `rwlock` wrapper eliminating contention on a shared reader counter via a global table of visible readers. | Dice & Kogan, USENIX ATC 2019 | `tri-02` (Fable only) |
| **`BRBE` (*Branch Record Buffer Extension*)** | Arm PMU | Armv9.2 extension equivalent to Intel `LBR`, supported by Linux `perf` since v6.17. | LWN / Linux 6.17 | `tri-02` (Fable only) |
| **`Breakpoint / Knee-point Testing`** | Taxonomy | Incremental load sweep locating the hyperbolic latency divergence bend (**`knee point`**) and capacity breakdown. | Capacity engineering | `04` |
| **`Brunner–Munzel Test`** | Statistics | Non-parametric test of **stochastic equality** ($\theta = 0.5$) solving the Behrens–Fisher problem under unequal variances and shapes (where `Mann–Whitney U` is anti-conservative). For small samples ($n \lesssim 10$), use the **studentized permutation** variant (small-sample bias of the $t$-approximation). | Brunner & Munzel (2000) | `04`, `reassess-02` (`T2-C16`) |
| **`BTB Aliasing`** | Microarchitecture | Indexing conflict in the *Branch Target Buffer* between two branches sharing the same low address bits, causing *Branch Resteers*. | Intel Optimization Manual | `02` |
| **`Buffer Protocol` (PEP 3118 / PEP 688)** | Python / CPython | CPython protocol exposing an object's raw memory buffer (`bytes`, `bytearray`, `memoryview`, NumPy) with **zero-copy** between Python and C/Rust code. | PEP 3118, PEP 688 | `09` |
| **`bufferedAmount`** | WebSocket | Bytes passed to `WebSocket.send()` not yet transmitted over the network; the only backpressure signal in the standard API. | WHATWG WebSockets | `tri-03` (Fable only) |
| **`Bump Allocation` (`bumpalo`)** | Rust / LLVM / Tokio | Local arena allocation by simple pointer bumping with $O(1)$ bulk deallocation, eliminating global allocator contention. | `bumpalo` | `07` |
| **`Burst Testing`** | Taxonomy | Injecting short high-crest-factor pulses to evaluate maximum queue depth, jitter, and buffer overflows. | Load testing | `04` |

#### C

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`Cache Stampede`** | Metastability | Simultaneous flood of requests to the backing database when a hot key expires or on cold start, potentially triggering a metastable failure. | Bronson et al. (2021) | `04` |
| **`Cache-line bouncing`** | Python / CPython | Severe multi-core performance degradation when multiple cores concurrently write to the same cache line (64 B), e.g., on a shared `ob_refcnt`. | CPython / PEPs / Goodfetch (Part 09) | `09` |
| **`Cache-Oblivious Algorithms`** | Algorithms | Algorithms (e.g., van Emde Boas layout, *Funnel Sort*) achieving asymptotically optimal cache misses at *all* cache levels without knowing $M$ or $B$. | Frigo et al. (**FOCS 1999**) | `03` |
| **`Cached codec`** | Python `json` | Single module-level `JSONDecoder` / `JSONEncoder` instance constructed once to avoid recreating it per call. | CPython `json/__init__.py` | `tri-03` (Fable only) |
| **`CachePadded` / `#[repr(align(128))]`** | Rust / LLVM / Tokio | 128-byte memory alignment (rather than 64) to eliminate *false sharing* against the x86-64 adjacent spatial prefetcher and 128 B cache lines on aarch64. | `CachePadded` | `07` |
| **`cachestat(2)`** | Kernel / Memory | Linux 6.5+ syscall returning counts of cached, *dirty*, *writeback*, and evicted pages for a file range. | `man 2 cachestat` | `tri-02` (Fable only) |
| **`Call-Graph Clustering` (`HFSort` / `C3`)** | Linker / Post-link | Binary layout algorithm placing hot callers and callees adjacent to minimize `ICache` and `iTLB` misses. | Ottoni & Maher (CGO 2017) | `02` |
| **`Callgrind` / `Cachegrind`** | Emulation / CI | Valgrind tools (**`GPL-3.0-or-later`** since Valgrind `3.26.0`, Oct 24, 2025; public headers BSD) producing a reproducible instruction count (`Ir`) for the observed execution (blind to `OoO` effects, speculation, and prefetchers). Since Valgrind `3.21.0`, `Cachegrind` disables cache simulation by default (`--cache-sim=no`, collecting only `Ir`). | Valgrind Manual (`3.26.0`, `GPL-3.0-or-later`) | `02`, `reassess-02` (`T2-A10`) |
| **`Canary Performance Analysis`** | Production | Automated statistical evaluation (e.g., Mann–Whitney) of a partial deployment against a simultaneously deployed **`baseline`**. | Spinnaker **Kayenta** *(standalone repo `spinnaker/kayenta` archived `2025-12-20`, migrated into the Spinnaker monorepo)* | `04`, `reassess-02` (`T3-A15`) |
| **`Canary Requests`** | Distributed Latency | Sending a potentially dangerous request to a single leaf before a wide **`fan-out`** to prevent a correlated global crash. | Dean & Barroso (2013) | `04` |
| **`CARM` (*Cache-Aware Roofline Model*)** | Architecture / Perf | Roofline extension incorporating distinct bandwidth slopes for L1, L2, L3, and DRAM on a unified L1 arithmetic-intensity axis. | Ilic et al. (IEEE CAL 2014) | `02` |
| **`Causal Profiling`** (`Coz` / `Virtual Speedups`) | Concurrency · Profiling · Rust / LLVM / Tokio | Method slowing down co-executing threads whenever a target line runs to measure the real causal impact of optimizing that line on the critical path. **[V05]** Technique inserting virtual delays in other threads to measure the real end-to-end speedup that optimizing a given line of code would yield in a concurrent system. **[V07]** Profiling method (Curtsinger & Berger) simulating a virtual speedup of a line via pauses on other threads to measure its real impact on throughput/latency. | Curtsinger & Berger, **Coz** (**SOSP 2015**), **BCOZ** (**OSDI 2024**, Off-CPU waits); `plasma-umass/coz` *(note: `alexcrichton/coz-rs` has been **archived** since `2019-10-07`; no longer actively recommended)* | `03`, `05`, `07`, `reassess-02` (`T3-A15`) |
| **`CDP` (`Chrome DevTools Protocol`)** | TypeScript / JS / V8 / Browser | Native Chromium JSON-RPC/WebSocket protocol exposing low-level instrumentation (`Performance.getMetrics`, `Tracing.start`, `HeapProfiler`). | `CDP` | `08` |
| **`CGU` (*Codegen Unit*)** | Rust / LLVM / Tokio | Parallel compilation subdivision of a Rust crate for LLVM; `codegen-units = 1` maximizes cross-function optimizations at the cost of build parallelism. | `CGU` | `07` |
| **`Change-Point Detection (CPD)`** | CPD / CI · CI / Time Series · Python / CPython | Class of algorithms automatically identifying points where the mean or distribution of a benchmark time series shifts durably. **[V05]** Family of statistical algorithms (e.g., **E-Divisive Means**) automatically identifying commits where the mean/distribution of a benchmark series changed durably. **[V09]** Statistical method (e.g., `Krun`, Barrett et al. OOPSLA 2017) automatically detecting whether and when a VM/JIT measurement series reaches a steady state. | Matteson & James (2014); Daly et al. (2020); `Apache Otava` (formerly Hunter), `Nyrkiö`, MongoDB DSI (Daly et al. ICPE 2020); CPython / PEPs / Goodfetch (Part 09) | `04`, `05`, `09` |
| **`CKMS`** | Sketches | Streaming algorithm computing biased quantiles with rank error proportional to rank ($\varepsilon q n$ for the lower tail, or $\varepsilon(1-q)n$ for the upper tail `p99`/`p99.9`), more accurate in the tails than GK. | Cormode et al. (ICDE 2005) | `04`, `reassess-02` (`T2-C08`) |
| **`Cliff's delta` ($\delta$)** | Effect Size | Non-parametric measure of ordinal dominance $\delta = P(X>Y) - P(X<Y) \in [-1, +1]$, insensitive to outliers. | Cliff (1993) | `04` |
| **`Cliff's delta` ($\delta$)** / *Effect Size* (`CLES`) | Statistics | Measure of the practical magnitude of a difference between two distributions, complementing the *p-value* (which can be significant on a tiny effect). | Mozilla `PerfCompare` | `05` |
| **`Closed-Loop Generator`** | Load / Queues | Load generator where a fixed number of clients wait for each response before issuing the next request (creating artificial backpressure). | Schroeder et al. (NSDI 2006) | `04` |
| **`CLS` (`Cumulative Layout Shift`)** | TypeScript / JS / V8 / Browser | Core Web Vital measuring cumulative visual instability from unexpected layout shifts (*Good ≤ 0.1*). | `CLS` | `08` |
| **`CNTVCT_EL0`** | ISA / ARM64 | User-space readable system register providing high-resolution fixed-frequency hardware timestamps (`CNTFRQ_EL0`) on AArch64. | ARM Architecture Reference Manual | `02` |
| **`CoDel`** | Queues / Networking | "Knob-free" AQM algorithm tracking minimum queueing delay over a sliding window to eliminate standing queues (**`bufferbloat`**). | Nichols & Jacobson (2012) | `04` |
| **`Cold Start` vs `Warm Start`** | Experimentation | Distinction between initial performance (cold caches/JIT/pools) and established-regime performance (**`steady state`**). | Georges et al. (2007) | `04` |
| **`CommitCharge`** (`PrivateUsage`) | Memory / OS | Total private virtual memory reserved by a Windows process with guaranteed backing in RAM or pagefile. | `PROCESS_MEMORY_COUNTERS_EX` | `03` |
| **`Compiler Barrier` vs `Hardware Memory Fence`** | Compiler / Silicon | The former forbids compile-time reordering (0 instructions emitted); the latter emits `MFENCE`/`LFENCE`/`DMB` to constrain hardware ordering. | Intel SDM, C++11/Rust atomics | `02` |
| **`Confidence sequence`** | Sequential Inference | Sequence of intervals simultaneously covering the parameter at all times $t \ge 1$ with probability $1 - \alpha$. | Howard et al. (`10.1214/20-AOS1991`); KDD 2022 | `tri-02` (Fable+Astra 2/2) |
| **`Conformal prediction`** | Forecasting | Prediction sets/intervals constructed from calibration-score ranks, with finite-sample marginal coverage under exchangeability. | Lei et al.; Jahns et al. (ASE 2026) | `tri-02` (Fable+Astra 2/2) |
| **`Conformalized Quantile Regression (CQR)`** | Forecasting | Conformal calibration applied to quantile regression to produce adaptive predictive bounds. | Romano et al. (2019); MLSys 2025 | `tri-02` (Fable only) |
| **`ConsString`** | TypeScript / JS / V8 / Browser | Internal V8 "rope" representation produced by string concatenation without immediately copying characters. | `ConsString` | `08` |
| **`Constant-Time Testing` (`DudeCT` / Welch's $t$-test)** | Security / Crypto · Rust / LLVM / Tokio | Property forbidding any timing or memory-access dependence on a secret, tested empirically via `dudect` (`Welch's t-test`), `RTLF`, and `SILENT`. **[V07]** Black-box protocol (Reparaz et al.) testing the absence of cryptographic timing leaks via randomized interleaving of two input classes and Welch's $t$-test ($\vert t\vert > 4.5$). | Reparaz et al. (2017), Dunsche et al. (2024, 2025); `DudeCT`, `dudect-bencher` | `02`, `07` |
| **Continuous Profiling** | Observability | Always-on, ultra-low-overhead (< 1%, often via eBPF) collection of CPU/memory profiles across a fleet to connect production, regressions, and compiler optimization. | `Google GWP`, `Parca`, `Grafana Pyroscope`, `Perforator`, `Meta Strobelight`, `OTel Profiling` | `05` |
| **`Convoy Effect` / `Thundering Herd` / `Priority Inversion`** | Concurrency | Classic scheduling and synchronization pathologies degrading tail latency under lock contention or mass wakeups. | `perf lock contention`, **SyncPerf** (EuroSys 2017) | `03` |
| **`Coordinated Omission (CO)`** | Latency Metrology · Load / Networking | Bias where a *closed-loop* generator accurately measures `queue wait + service` for requests it issues, but slows down during a server pause and **omits scheduled arrivals due** during the stall, masking `p99`/`p99.9` spikes. The `recordValueWithExpectedInterval` correction assumes a fixed cadence and does not reconstruct system state under missed load; the closed model remains valid when the real population is bounded. | Gil Tene (Azul), Schroeder et al. (NSDI 2006), *Load Fiction* (SoCC 2026); `wrk2`, `Hyperfoil`, `Nighthawk`, `HdrHistogram` | `04`, `05`, `reassess-02` (`T2-C06`) |
| **`Copy amplification`** | Transport / Memory | Ratio of cumulative bytes copied in memory to useful payload bytes delivered (e.g., suffix slicing in $\Theta(n^2/b)$). | `_websocket_transport.py:112-123` | `tri-03` (Astra only) |
| **`Copy volume` (MB/s)** | Python / CPython | Metric introduced by **Scalene** (OSDI '23) measuring the rate of bytes inadvertently copied between Python and native extensions. | CPython / PEPs / Goodfetch (Part 09) | `09` |
| **`Copy-and-Patch JIT` (PEP 744)** | Python / CPython | JIT compilation algorithm (Xu & Kjolstad, OOPSLA 2021) assembling pre-compiled machine **stencils** at runtime with only addresses/constants patched. **CPython 2026 status:** `PEP 744` is `Informational`/`Draft`; on **June 5, 2026**, the Steering Council **froze** all JIT development on `main`, and `PEP 836` (*JIT Go Brrr*) was withdrawn on **October 19, 2026** → experimental JIT scheduled for removal in the **3.16** cycle. | PEP 744 (`Informational`/`Draft`, frozen 2026-06-05), PEP 836 (withdrawn 2026-10-19) | `09`, `reassess-02` (`T3-D12`) |
| **`Copy-on-Write (CoW)`** | Virtual Memory · Python / CPython | Allocation of a new physical frame and page copy triggered on the first write to a shared read-only page (e.g., post-`fork()`). **[V09]** Optimistic sharing of physical memory pages after `fork()` until first write; broken by refcounting and `PyGC_Head` without `gc.freeze()` or PEP 683. | OS kernel / MMU; `Copy-on-Write`, `CoW` | `03`, `09` |
| **`CoreSight ETM`** | Microarchitecture | ARM hardware architecture continuously tracing instruction flow to a buffer/memory, decoded by `OpenCSD`. | ARM CoreSight, `cs_etm` | `02` |
| **`Correctness-Gated Relative Efficiency (CGRE)`** | Agentic Evaluation | Fraction of the slow→expert gap closed by the model; zeroed out if the solution fails functional tests. | PerfCodeBench (`arXiv:2605.15222`) | `tri-03` (Fable only) |
| `Cost contract` | Goodfetch-Specific | Maximum `Counted work` allowed per unit of a `Shared path`. *(Avoid per `GLOSSARY.md`: `performance budget`, `budget`, `SLA`)* | `GLOSSARY.md:967-969` | `01` |
| **`Cost shift`** | Regression Detection | False regression alert on a subroutine caused by work shifting to/from another function without an overall increase. | `FBDetect`, SOSP 2024 | `tri-02` (Fable only) |
| **`Counted Work`** | Goodfetch-Specific · Taxonomy / CI · Architecture / Budget | Work that is exactly reproducible from run to run (parses, compilations, prepares, opens, transactions, syncs, config reads). *(Avoid per `GLOSSARY.md`: `overhead`, `cost`, `system calls`)*. **[V04]** Measurement of counters invariant to timing noise (allocations, instructions, SQL queries, I/O bytes), ideal for pre-merge gates. **[V05]** Deterministic internal invariant counting units of effort (HTML parses, selector compilations, SQLite transactions, `fsync`, CDP requests) per logical unit processed. **[V07]** Deterministic, reproducible counting of structural work units (parses, compilations, `xSync`, allocations) as opposed to noisy timing measurements. | `GLOSSARY.md:963-965`; CI gating `T0`/`T1`; Goodfetch ADR 0140 (`goodfetch-counted-work`) | `01`, `04`, `05`, `07` |
| **`Counter Stacks`** | Cache / Storage | Stack of HyperLogLog counters measuring storage reuse distances and MRCs in sublinear memory. | Wires et al. (**OSDI 2014**) | `03` |
| **`Covering tests`** | Methodology | Subset of tests whose execution covers the modified lines, serving as a functional non-regression oracle. | SWE-fficiency (`arXiv:2511.06090`) | `tri-03` (Fable only) |
| **`cpuset isolated partition`** | Kernel / `cgroup v2` | Dynamic partition with load balancing disabled, recommended by Linux kernel docs to replace `isolcpus=domain`. | `docs.kernel.org/admin-guide/cpu-isolation.html` | `tri-02` (Fable only) |
| **`Critical Section Pressure`** | Concurrency | Number of threads simultaneously blocked by an active critical section, directly correlated with the global critical path. | David et al., **Free-Lunch** (**OOPSLA 2014**) | `03` |
| **`CTR` (`Smctr`/`Ssctr`)** | RISC-V PMU | Ratified RISC-V extension recording recent control transfers (16 to 256 entries). | RISC-V Privileged Spec | `tri-02` (Fable only) |
| **`CUSUM`** | CPD / CI | Sequential control chart accumulating deviations from a reference to quickly detect small persistent drifts. | Statistical process control | `04` |
| **`Cyclic GC`** | Python / CPython | Generational collector complementing refcounting by detecting and freeing cycles of container objects via their `PyGC_Head` headers. | CPython / PEPs / Goodfetch (Part 09) | `09` |

#### D

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`DAMON`** (*Data Access MONitor*) | Memory / Kernel | Linux subsystem sampling adaptive regions to measure WSS and hot/cold zones at constant $O(1)$ overhead. | Linux `Documentation/mm/damon/` | `03` |
| **`DBI`** (*Dynamic Binary Instrumentation*) | Runtime / Binary · Tooling / Simulation | Technique rewriting machine code at runtime to insert counting or tracing probes without recompilation. **[V05]** Dynamic rewriting of machine code at execution time (without recompiling) to count instructions, simulate caches, or trace every memory access. | `Valgrind`, `DynamoRIO`, `Intel Pin`, `Frida`; `Valgrind` (`Cachegrind`, `Callgrind`, `DHAT`, `Massif`) | `02`, `05` |
| **`DCE` / `LICM` / `Constant Folding`** (*Dead Code Elimination*) | Compiler · Compiler / Microbench · TypeScript / JS / V8 / Browser | Dead code elimination (`DCE`), loop-invariant code motion (`LICM`), and compile-time evaluation invalidating benchmarks without a barrier. **[V05]** Optimization whereby the compiler removes a computation whose result is unobserved, collapsing a microbenchmark to 0 ns unless a barrier (`black_box` / `DoNotOptimize`) is used. **[V08]** Compilation pass (TurboFan/Turboshaft) removing computations whose result has no observable effect — a major microbenchmarking pitfall without `do_not_optimize()`. | Carruth (CppCon 2015); `std::hint::black_box`, `JMH Blackhole`, `google/benchmark`; `DCE` | `02`, `05`, `08` |
| **`DDSketch`** | Sketches | Fully mergeable streaming sketch guaranteeing a **bounded relative error** $(1 \pm \alpha)$ on values within the uncollapsed range; under strictly bounded memory, collapsing extreme buckets loses the $(1 \pm \alpha)$ guarantee on those buckets. | Masson et al. (PVLDB 2019) | `04`, `reassess-02` (`T2-C08`) |
| **`Declustering`** | Extreme Values (`EVT`) | Grouping correlated consecutive exceedances in bursts to restore approximate independence before fitting a `GPD`. | Davison & Smith (1990); ICPE 2026 | `tri-02` (Fable only) |
| **`Deferred Reference Counting`** | Python / CPython | PEP 703 optimization avoiding hot-path refcounting operations on heavily shared global objects (modules, functions, types). | CPython / PEPs / Goodfetch (Part 09) | `09` |
| **`Deferred user unwind`** | Kernel / Profiling | Deferring stack unwinding until return to user space (Linux 6.19); prerequisite for `SFrame`. | LWN / Linux 6.19 | `tri-02` (Fable only) |
| **`Denormal / Subnormal Floats`** | Microarchitecture / Numerics | Numbers very close to zero that trigger a very slow microcoded *FP Assist* (~100+ cycles) on some CPUs; mitigated via `FTZ`/`DAZ` when acceptable. | `FP_ASSIST.ANY` | `02` |
| **`Deoptimization` (`Deopt` / `Side Exit`)** | TypeScript / JS / V8 / Browser · Python / CPython | Emergency fallback (*bailout*) from speculative machine code (Maglev/TurboFan) to Ignition bytecode when a type or `Map` assumption is violated at runtime. **[V09]** Exit from specialized code (Tier 1) or JIT-compiled code (Tier 2) back to the generic interpreter when a type or guard assumption is invalidated. | `Deoptimization`, `Deopt`; `Deoptimization` | `08`, `09` |
| **`DHAT`** (*Dynamic Heap Analysis Tool*) | Memory Profiling · Rust / LLVM / Tokio | Valgrind tool measuring cumulative volume (`total`), exact state at global peak (`at-t_gmax`), short-lived allocations, and never-read bytes. **[V07]** Heap analyzer measuring total bytes, live peak, lifetimes, and wasted allocations; available as a Valgrind tool (requires `std::alloc::System`) and as a native Rust crate (`dhat-rs`). | Valgrind **DHAT**, `dhat-rs`; `DHAT` | `03`, `07` |
| **`Direct compaction`** | Kernel / Virtual Memory | Page reorganization performed synchronously on the critical path of an allocation or page fault (e.g., `MADV_HUGEPAGE` regions under `defer+madvise`). | Linux 6.12 `transhuge.html` | `tri-02` (Astra only) |
| **`Dirty` / `Muzzy` / `Retained` pages** | Allocator | Pages freed by the application but kept by the allocator: still mapped (`dirty`), lazily purged via `MADV_FREE` (`muzzy`), or virtual address space retained via `opt.retain` instead of `munmap(2)` (`stats.retained`, excluded from `stats.mapped`, zero RSS). *2026 status:* `jemalloc/jemalloc` was **unarchived by Meta on March 2, 2026** (`5.3.1` Apr 2026, `5.4.0` Sep 2026). | `jemalloc` stats | `03`, `reassess-02` (`T2-B02`) |
| **`DIT` (`PSTATE.DIT`)** | Arm ISA | AArch64 architectural bit enforcing data-independent execution time for listed instructions. | Arm AArch64 Docs | `tri-02` (Fable only) |
| **`DMP` (*Data Memory-dependent Prefetcher*)** | Microarchitecture / Security | Prefetcher that dereferences pointer-like values, breaking source-level *constant-time* implementations. | GoFetch, USENIX Sec 2024 | `tri-02` (Fable only) |
| **`DOIT` / `DOITM`** | x86 ISA | Intel architectural mode guaranteeing data-independent latency for a defined list of instructions. | Intel ISA Guidance | `tri-02` (Fable only) |
| **`Dominator Tree`** | TypeScript / JS / V8 / Browser | Structure extracted from a `.heapsnapshot` linking each object to its unique "guardian" node whose deallocation would free the entire subtree (**Retained Size**). | TS/JS/V8 Ecosystem / Goodfetch (Part 08) | `08` |
| **`DoNotOptimize` / `ClobberMemory` / `black_box`** | Compiler / Benchmark · Rust / LLVM / Tokio | Opaque primitives preventing the optimizer from eliminating or precomputing benchmarked code without adding a heavy hardware memory fence. **[V07]** *Best-effort* optimization barrier preventing LLVM from eliminating or precomputing an expression in a microbenchmark, with no hardware or cryptographic guarantee. | Google Benchmark, Rust `std::hint`; `black_box`, `std::hint::black_box` | `02`, `07` |
| **`Drop glue`** | Rust / Codegen | Code generated by `rustc` that runs the destructor and then drops each field; including it alters the measured quantity. | [Rust Reference](https://doc.rust-lang.org/reference/destructors.html) | `tri-03` (Astra only) |
| **`Dropped iteration`** | Load Generation | Iteration scheduled by an open-model scenario that failed to start due to lack of capacity; counted as missed load without a request duration. | [Grafana k6](https://grafana.com/docs/k6/latest/using-k6/scenarios/concepts/dropped-iterations/) | `tri-03` (Astra only) |
| **`DSB` (*Decoded Stream Buffer*) / `μop Cache`** | Microarchitecture | Internal cache storing already-decoded `µops` to bypass the legacy `MITE` decoder (wider bandwidth, lower latency). | Intel Optimization Manual | `02` |
| **DST (Deterministic Simulation Testing)** | Distributed Systems | Single-threaded execution with clock, network, and disk virtualized via a pseudo-random seed to replay complex faults identically and verify invariants at high speed. | TigerBeetle `VOPR`, `turmoil` (Rust/Tokio) | `05` |
| **`Duet Benchmarking`** | Experimental Design | Running baseline and candidate concurrently on shared resources to cancel out common cloud noise (2.3×–80× precision gain). | Bulej et al. (ICPE 2020) | `04` |
| **`DVFS` / `P-states` / `C-states`** | Silicon / OS | Dynamic frequency scaling (`P-states`, `Turbo Boost`) and core sleep states (`C-states`), major sources of non-stationarity in benchmarks. | `APERF/MPERF`, `cpufreq` | `02` |

#### E

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`e-BH`** | Multiple testing | Procedure controlling `FDR` on e-values under arbitrary dependence. | Wang & Ramdas (2022) | `tri-02` (Fable only) |
| **`E-Divisive (Means)`** | CPD / CI · Statistics | Non-parametric divisive algorithm based on energy distance and permutation tests detecting multiple step-change breakpoints (≠ ramps) without normality assumptions: **Matteson & James (2014)** ($O(kn^2)$ + permutations, implemented in Goodfetch `checkpoint_series.rs`) vs **Hunter / Apache Otava** variant (Student's $t$-test on a fixed window $W$, $O(1)$ in $n$ / $O(W^2)$ only on incremental appends at the end of the series). | Matteson & James (JASA 2014); Daly et al. (ICPE 2020); Fleming et al. (ICPE 2023); `Apache Otava`, Goodfetch `checkpoint_series.rs` | `04`, `05`, `reassess-02` (`T2-C22`) |
| **`e-value` / `e-process`** | Sequential inference | Non-negative random variable with expectation $\le 1$ under $H_0$; an *e-process* satisfies $P_0(\sup_t E_t \ge 1/\alpha) \le \alpha$ under optional stopping. | Ramdas et al. (`arXiv:2210.01948`) | `tri-02` (Fable+Astra 2/2) |
| **`eBPF CO-RE`** (*Compile Once – Run Everywhere*) | Kernel / Observability | Automatic relocation of kernel struct offsets at load time via `BTF` and `libbpf`, without LLVM compilation on the target host. | `libbpf`, `BTF`, Andrii Nakryiko | `03` |
| **`ED-PELT`** | Change-point detection | Non-parametric change-point detection via empirical distribution and PELT pruning in $O(N \log N)$. | Haynes et al.; Akinshin 2019 | `tri-03` (Fable only) |
| **`EDM`** (*E-Divisive with Medians*) | CPD / CI | Variant of E-Divisive using medians to resist isolated spikes in cloud production metrics. | James, Kejariwal & Matteson (2014); `BreakoutDetection` | `04` |
| **`EDP`** (*Energy-Delay Product*) | Energy / Carbon | Composite metric $E \times D$ capturing the trade-off between energy savings and execution time. | Horowitz, Indermaur & Gonzalez (1994, `10.1109/LPE.1994.573184`); Gonzalez & Horowitz (1996) | `04`, `reassess-02` (`T2-C14`) |
| **`Elements Kinds`** | TypeScript / JS / V8 / Browser | Internal V8 classification of JS arrays (`PACKED_SMI_ELEMENTS` → `HOLEY_DOUBLE_ELEMENTS` → `DICTIONARY_ELEMENTS`), transitioning monotonically and irreversibly toward more general/slower representations. | TS/JS/V8 ecosystem / Goodfetch (Part 08) | `08` |
| **`ELU` (*Event Loop Utilization*) & `Event-Loop Lag`** | Async runtimes · TypeScript / JS / V8 / Browser · Python / CPython | Fraction `active / (active + idle)` of time spent outside `libuv` polling (`performance.eventLoopUtilization()`) and timer delay histogram (`monitorEventLoopDelay`). **Clarification:** `ELU` measures **event-loop blocking**, **not** CPU saturation (e.g., `spawnSync('sleep', ['5'])` yields `ELU = 1.0` on an idle CPU). **[V09]** In async Python, delay between a coroutine's scheduled wakeup and its actual execution. | Node.js `perf_hooks` (`eventLoopUtilization`, `monitorEventLoopDelay`); `ELU`; CPython / PEPs / Goodfetch (Part 09) | `03`, `08`, `09`, `reassess-02` (`T2-B10`) |
| **`Empirical Big-O Inference`** | Analysis / CI | Curve fitting on operation counters across growing input sizes $N$ to detect transitions from an affine law $a+bN$ to a superlinear law. | Goldsmith et al. (FSE 2007), `trend-prof` | `02` |
| **`Energy attribution`** | Energy | Apportionment, under a declared model, of energy measured on a hardware domain (`RAPL`) across its workloads/processes. | Kepler / SmartWatts | `tri-02` (Astra only) |
| **`Equal-Guarantee Parity` & `Same-Work Check`** | Competitive benchmarking · Comparative benchmarking | Requirement to compare systems providing identical guarantees (durability, isolation, correctness, validation) verified by an oracle. **[V05]** External check (via oracle / reference server) proving each compared tool actually performed the same valid work (pages, bytes, responses) before publishing throughput or latency. | Competitive methodology; Goodfetch `Proving Ground` / `goodfetch-bench` | `04`, `05` |
| **`Equal-work` / `equal-time harmonic speedup`** | Aggregation | Harmonic means of speedups with exact physical meaning, proposed as an alternative to geometric mean pitfalls. | Eeckhout, IEEE CAL 2024 | `tri-02` (Fable only) |
| **`Escape Analysis` & `Scalar Replacement`** | TypeScript / JS / V8 / Browser | TurboFan/Turboshaft analyses proving an allocated object does not escape a function, replacing its heap allocation with plain scalar registers. | TS/JS/V8 ecosystem / Goodfetch (Part 08) | `08` |
| **`Estimand`** | Experimental design | Population quantity targeted by the experiment (e.g., ratio of means vs geometric mean of ratios). | Kalibera & Jones (`arXiv:2007.10899`) | `tri-02` (Astra only) |
| **`Event-Loop Starvation` (*Blocking in Async*)** | Rust / LLVM / Tokio | Monopolization of a cooperative Tokio worker thread by an overly long synchronous or CPU-bound `poll`, causing p99 latency spikes for other tasks. | Rust ecosystem / Goodfetch (Part 07) | `07` |
| **`Expert-matching patch`** | Agentic evaluation | Functional patch meeting the target speedup criterion relative to the human reference patch. | PerfAgent (`arXiv:2607.19653`) | `tri-03` (Astra only) |
| **`ext-TSP`** | Compiler / Post-link | Basic-block layout optimization model weighting fall-throughs and short jumps to maximize `ICache`/`DSB` locality. | Newell & Pupyrev (2020), `BOLT` | `02` |

#### F

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`False Discovery Rate (FDR)`** | Multiple testing | Expected proportion of false positives among all rejected hypotheses ($\mathbb{E}[V/R]$). | Benjamini & Hochberg (1995) | `04` |
| **`False Sharing` vs `True Sharing`** | Cache / Concurrency · Hardware / Concurrency · Rust / LLVM / Tokio | Coherence degradation (MESI / HITM) when two cores access independent variables on the same cache line (64 B on standard x86-64/ARM64, 128 B on Apple Silicon) — **1 reader + 1 writer suffice** (not only two writers). On Intel x86, the L2 spatial prefetcher pairs two 64 B lines (`perf c2c --double-cl`) without creating a 128 B coherence line (hence `CachePadded` aligned to 128 B). | `perf c2c`, **SHERIFF** (OOPSLA 2011); `perf c2c`, `pahole`, `JOL`; Rust ecosystem / Goodfetch (Part 07) | `03`, `05`, `07`, `reassess-02` (`T2-B06`) |
| **`Family-Wise Error Rate (FWER)`** | Multiple testing | Probability of making at least one false positive across a family of $m$ tests ($P(V \ge 1)$). | Holm (1979) | `04` |
| **`Fan-Out Amplification`** | Distributed latency | Tail-latency probability blow-up when a request waits for $k$ independent leaf calls: $1 - (1 - p)^k$. | Dean & Barroso (2013) | `04` |
| **`fast_p`** | Agentic evaluation | Fraction of functionally correct tasks whose speedup strictly exceeds factor $p$ relative to the reference. | KernelBench (`arXiv:2502.10517`) | `tri-03` (Fable+Astra 2/2) |
| **`Fault-Around`** | OS Kernel / Binary | Linux kernel mechanism speculatively mapping neighboring pages on a file-backed `mmap` page fault, exploited by cold-start binary layout. | Linux `mm/memory.c` | `02` |
| **`FeedbackVector`** | TypeScript / JS / V8 / Browser | Metadata structure populated by Ignition/Sparkplug recording observed types and `Maps` at each operation site to guide Maglev and TurboFan. | `FeedbackVector` | `08` |
| **`fentry` / `fexit` vs `kprobes` / `uprobes`** | Kernel / Observability | `fentry`/`fexit` use direct BPF trampolines with very low overhead (vs `kprobes` traps); `uprobes` incur a kernel transition on every user-space call. | Linux eBPF, `bpftrace`, `bcc` | `03` |
| **`Field vs lab data`** | Web performance | Distinction between real-user measurements (CrUX/RUM: user impact) and controlled synthetic traces (Lighthouse/CDP: diagnosis). | `addyosmani/web-quality-skills` | `tri-03` (Fable only) |
| **`FileCheck` / `Alive2`** | Compiler | `FileCheck` verifies generated IR/assembly patterns; `Alive2` uses an SMT solver to formally prove the semantic correctness of LLVM IR transformations. | LLVM, Lopes et al. (PLDI 2021) | `02` |
| **`Flow event`** | Distributed tracing | Explicit timestamped causal link connecting events across distinct tracks/processes (e.g., RPC send → Rust handler). | [Perfetto Track Events](https://perfetto.dev/docs/instrumentation/track-events) | `tri-03` (Astra only) |
| **`foldhash`** | Rust / LLVM / Tokio | Fast non-cryptographic hash function (Orson Peters) used by default in `hashbrown`, combinable with a fixed seed for deterministic behavior on internal keys. | `foldhash` | `07` |
| **`Fork-join queue`** | Queueing networks | Non-product-form model where a request splits into $k$ parallel sub-tasks and waits for the last completion (exact model of `fan-out`). | Harchol-Balter (2013) | `tri-02` (Fable only) |
| **`Four Golden Signals`** | SRE methodology | The four vital indicators of distributed monitoring: **`Latency`**, **`Traffic`**, **`Errors`**, and **`Saturation`**. | Google SRE Book | `04` |
| **`Free List Sharding`** | Allocator | Partitioning free lists per allocation page (local, remote frees, deferred) to reduce contention and fragmentation. | Leijen, **mimalloc** (APLAS 2019) | `03` |
| **`Free-threaded Python` (`Py_GIL_DISABLED`, PEP 703 / 779)** | Python / CPython | CPython build compiled without the GIL (`python3.14t`, `PYTHON_GIL=0`), enabling true multi-core parallelism for Python threads. | `Py_GIL_DISABLED`, PEP 703 | `09` |
| **`Free-threaded Stable ABI` (`abi3t`)** | CPython / PyO3 | Stable ABI introduced in Python 3.15 enabling native extensions to target multiple free-threaded versions without the GIL. | [PEP 803](https://peps.python.org/pep-0803/); PyO3 0.29 | `tri-03` (Fable+Astra 2/2) |
| **`Frontend Bound`** | Microarchitecture | Fraction of pipeline slots where the *Frontend* fails to deliver `µops` to a ready *Backend* (`Fetch Latency`: `ICache`/`iTLB`/`Branch Resteers`, or `Fetch Bandwidth`). | Yasin (ISPASS 2014) | `02` |
| **`Function-level mislocalization`** | Agentic diagnostics | Typical failure mode where an agent edits the right source file but not the function actually carrying the bottleneck. | SWE-fficiency (`arXiv:2511.06090`) | `tri-03` (Fable only) |
| **`Functional unit`** | Carbon (`SCI`) | Unit of service to which carbon emissions are normalized ($R$ in $\text{SCI} = (EI+M)/R$). | Green Software Foundation `SCI` | `tri-02` (Astra only) |
| **FUSE Crash / `fsync` Fault Injection** | Durability / Storage | FUSE interception buffering unsynchronized writes to simulate abrupt power loss and verify true journal/WAL resilience. | `LazyFS` (`dsrhaslab/lazyfs`) | `05` |

#### G

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`gc.freeze()`** | Python / CPython | Stdlib call moving all GC-tracked objects into a permanent generation to prevent GC writes from breaking **Copy-on-Write** after `fork()`. | CPython / PEPs / Goodfetch (Part 09) | `09` |
| **`gem5` / `Sniper` / `ChampSim`** | Simulation | Hardware architecture simulators modeling pipelines, caches, and memory (`gem5` cycle-level, `Sniper` interval-based, `ChampSim` trace-driven). | `gem5.org`, `snipersim.org` | `02` |
| **`Generalized Pareto Distribution (GPD)`** | Extreme values (`EVT`) | Limiting distribution of threshold excesses (survival $(1 + \xi y / \sigma_u)^{-1/\xi}$), whose shape parameter $\xi$ governs extreme tail behavior. | Pickands (1975); Balkema–de Haan (1974) | `tri-02` (Fable+Astra 2/2) |
| **`Generational GC revert`** | CPython 3.14.5 | Removal of the 3.14.0–3.14.4 incremental GC in favor of the classic 3-generation GC following production memory bloat. | What's New CPython 3.14.5 | `tri-03` (Fable only) |
| **`Geometric Mean (GM)`** | Aggregation | Multiplicative mean invariant to baseline choice when aggregating normalized ratios — **not** the only mathematically coherent mean: prefer the ratio of means for unpaired data, paired block log-ratios, or equal-work/equal-time harmonic speedups (Eeckhout, IEEE CAL 2024). | Fleming & Wallace (1986); Mashey (2004, `10.1145/1040136.1040137`); Eeckhout (IEEE CAL 2024, `10.1109/LCA.2024.3361925`) | `04`, `reassess-02` (`T2-C13`) |
| **`GIL` (`Global Interpreter Lock`)** | Python / CPython | Global mutex protecting classic CPython internal state, serializing Python bytecode execution to one thread at a time. | `GIL` | `09` |
| **`GlobalAlloc`** | Rust / LLVM / Tokio | `unsafe` trait in `std::alloc` allowing replacement or wrapping of a Rust executable's global allocator (`#[global_allocator]`). | `GlobalAlloc` | `07` |
| **`Goodput`** | Metrology | Throughput of operations that succeed, pass oracle validation, and complete within the **`SLO`** budget, as opposed to raw throughput. | Distributed systems | `04` |
| **`Greenwald–Khanna (GK)`** | Sketches | Classic deterministic streaming algorithm guaranteeing additive rank error $\epsilon n$ in $O(\frac{1}{\epsilon}\log(\epsilon n))$ space. | Greenwald & Khanna (SIGMOD 2001) | `04` |
| **`Group sequential test`** | Sequential inference | Protocol of scheduled interim analyses with alpha-spending boundaries (Pocock, O'Brien–Fleming, Lan–DeMets). | Pocock (1977); O'Brien–Fleming (1979) | `tri-02` (Fable only) |
| **`gungraun` (formerly `iai-callgrind`)** | Rust / LLVM / Tokio | Deterministic one-shot Rust benchmark harness driving Valgrind (Callgrind, Cachegrind, DHAT) and Linux `perf`. | `gungraun`, `iai-callgrind` | `07` |
| **`Gustafson's Law`** | Fundamental laws | Speedup under **`weak scaling`** (fixed time, problem size growing with $N$): $S(N) = s + N(1-s)$. | Gustafson (1988) | `04` |
| **`GWP-ASan`** | Allocator / Security | Probabilistic production sanitizer randomly sampling allocations surrounded by guard pages to detect use-after-free and buffer overflows at near-zero overhead. | LLVM `GWP-ASan`, `tcmalloc` | `03` |

#### H

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`Harmonic Mean (HM)`** | Aggregation | Exact mean for aggregating **rates / throughputs** (`req/s`, `MB/s`) measured over a fixed amount of work per benchmark. | Smith (1988); Mashey (2004) | `04` |
| **`Harrell–Davis Estimator`** | Statistics | Non-parametric quantile estimator weighting all order statistics via the Beta distribution (lower variance than the empirical quantile), but with a **`0%` breakdown point** (sensitive to extreme outliers); associated Nyblom confidence intervals remain **approximate**. | Harrell & Davis (1982) | `04`, `reassess-02` (`T2-C20`) |
| **`HashDoS` / `RandomState` (`SipHash 1-3`)** | Rust / LLVM / Tokio | Forced-collision attack degrading hash-table lookup to $O(n^2)$, mitigated by default in `std::HashMap` via randomly seeded SipHash. | `HashDoS`, `RandomState` | `07` |
| **`HDI`** (*Highest Density Interval*) | Bayesian statistics | Narrowest interval containing a specified posterior probability mass (e.g., 95%) of the most credible parameter values. | Kruschke (2018) | `04` |
| **`HdrHistogram`** (*High Dynamic Range Histogram*) | Sketches / Metrology · Statistics / Load · TypeScript / JS / V8 / Browser | Fixed-relative-error histogram (constant significant digits from µs to hours), allocation-free on the hot path, **exact merging after quantization** (not raw "exact percentiles"), with optional `Coordinated Omission` correction. Used natively by `perf_hooks.monitorEventLoopDelay()`. | Gil Tene (`HdrHistogram`); `HdrHistogram/HdrHistogram`, `hdrhistogram_rust`, `wrk2`, `Nighthawk`; `HdrHistogram` | `04`, `05`, `08`, `reassess-02` (`T2-C08`) |
| **`Hedged / Tied Requests`** | Distributed latency | Delayed duplication (`hedged`, after `p95`) or paired submission with mutual cancellation (`tied`) of requests across replicas to crush `p99.9`. | Dean & Barroso (2013) | `04` |
| **`Hidden Class` (`Map` / `Shape`)** | TypeScript / JS / V8 / Browser | Internal memory-layout descriptor for a JS object (property names and offsets), enabling fixed-offset field access like a C struct. | `Map`, `Shape` | `08` |
| **`Hidden test distribution`** | Experimental validity | Input family inaccessible to the agent during optimization, reserved for independent final verification. | KernelBench-Verified (`arXiv:2607.16241`) | `tri-03` (Astra only) |
| **`Hierarchical Bootstrap`** | Experimental design | Resampling respecting the nested hierarchy of noise sources (builds $\times$ invocations $\times$ iterations) to compute CIs for the ratio of means. | Kalibera & Jones (2013; 2020) | `04` |
| **`High-watermark`** | Python / CPython | Maximum peak of simultaneously live memory reached during execution of a program or test (measured by `memray` / `pytest-memray`). | `High-watermark` | `09` |
| **`HITM`** (*Hit in Modified cacheline*) | Cache / Hardware | PMU event indicating a read hit a cache line in `M` state in another core (very costly as cross-socket **Remote HITM**). | `perf c2c`, Joe Mario, **LASER** (HPCA 2016) | `03` |
| **`Hodges–Lehmann Estimator`** | Effect size | Robust shift estimator in physical units: median of Walsh averages for **1 sample** (breakdown point **`29.3%`**, $1 - 1/\sqrt{2}$), or median of pairwise differences $(x_i - y_j)$ for **2 equal groups** (breakdown point **`25%`**, starting at $n/2$ contaminated points in one group for even $n$ under the standard median, and $\lceil n/2 \rceil$ for odd $n$). | Hodges & Lehmann (1963) | `04`, `reassess-02` (`T2-C20`) |
| **`HOL Blocking`** (*Head-of-Line*) | Networking | Stalling of all multiplexed streams behind a single lost packet in TCP (HTTP/2), resolved at the transport layer by QUIC (HTTP/3). | HTTP/2 vs HTTP/3 (QUIC) | `03` |
| **`Holm–Bonferroni`** | Multiple testing | Step-down sequential procedure controlling **`FWER`**, uniformly more powerful than Bonferroni without independence assumptions. | Holm (1979) | `04` |
| **Host Lock / Exclusive Execution** | Perf infrastructure | System mechanism preventing overlap between a timed benchmark and a build, gate, or other benchmark on the same host. | `aclements/perflock`, `goodfetch-bench` (`HostLockManager`) | `05` |
| `HostIdentity` | Goodfetch-specific | Hardware/OS/build/PGO/THP/isolation identity card embedded in every report and derived view (`DerivedViewEnvelope`). `smt_enabled` is already present (`identity.rs:35,67`); **`M01` addition** on KVM CCX53 host: add the 3 missing fields `hypervisor`, `steal`, and `clocksource` + continuous `A/A` arm per campaign. | `goodfetch-bench/src/identity.rs` | `01`, `reassess-01` (`M01`) |
| **`Hot/Cold Field Splitting`** | Memory layout | Moving rarely read fields out of the main struct so they do not pollute cache lines in hot loops. | Microarchitectural optimization | `03` |
| **`Hot/Cold Splitting` (`#[cold]`)** | Rust / LLVM / Tokio | Separating hot code from rarely executed code (errors, panics) in memory to pack the L1i instruction cache more densely. | Rust ecosystem / Goodfetch (Part 07) | `07` |
| **`hugetlbfs`** | Virtual memory | Pseudo-FS exposing pre-allocated huge pages (2 MB / 1 GB) pinned in RAM, without dynamic compaction or swap. | Linux `hugetlbpage.rst` | `03` |
| **`Hunter` / `Otava E-Divisive`** | `CPD` / CI | Incremental modified `E-Divisive` variant using Student's $t$-test and fixed windows $W$ for $O(1)$ incremental appends in $n$ ($O(W^2)$). | Fleming et al. (ICPE 2023); `arXiv:2505.06758` | `tri-02` (Fable only) |
| **`Hybrid PMU` (`cpu_core` / `cpu_atom`)** | Kernel / PMU | Exposure of two separate PMUs for P-cores and E-cores on hybrid CPUs. | LKML / Linux perf | `tri-02` (Fable only) |

#### I

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`IBS` (*Instruction-Based Sampling*)** | Microarchitecture | AMD PMU mechanism consisting of **two independent units**: `IBS Fetch` (sampling at fetch) and `IBS Op` (tagging a µop at dispatch, emitting nothing if the instruction is aborted). Distinct from Intel `PEBS` (`precise_ip` `0..3` and the unbiased-distribution `PDist` property). | AMD64 APM Vol. 2, `ibs_op`/`ibs_fetch` | `02`, `reassess-02` (`T2-A01`) |
| **`IC` (*Inline Cache*)** | JIT / Runtimes · TypeScript / JS / V8 / Browser | Specialization of a dynamic call site based on the number of observed types ($1$, a few, or too many $\to$ performance cliff). **[V08]** Per-call/access-site local cache recording observed `Maps`; transitions from **monomorphic** (fast) to **polymorphic** (2–4 shapes) to **megamorphic** (slow, >4 shapes). | V8, HotSpot, GraalVM; `IC` | `03`, `08` |
| **`Ignition`** | TypeScript / JS / V8 / Browser | V8's bytecode interpreter (Tier 1), optimized for fast startup, low memory footprint, and feedback collection. | `Ignition` | `08` |
| **`Immortal objects` (PEP 683)** | Python / CPython | Objects marked `_Py_IMMORTAL_REFCNT` whose reference count is never mutated in memory, eliminating CoW breaks and cache contention. | PEP 683 | `09` |
| **`Independent state`** | Experimental design | Regime in which intra-run iterations are i.i.d.; prerequisite for repetitions and hierarchical bootstrapping. | Kalibera & Jones, ISMM 2013 | `tri-02` (Fable only) |
| **`Inline bytecode cache`** | Python / CPython | `CACHE` entries inserted directly after CPython 3.11+ opcodes to remember observed types/offsets at that call site. | CPython / PEPs / Goodfetch (Part 09) | `09` |
| **`INP` (`Interaction to Next Paint`)** | TypeScript / JS / V8 / Browser | Core Web Vital (replacing FID since March 2024) measuring total latency between a user interaction and the painting of the next frame (*Good ≤ 200 ms*). | `INP` | `08` |
| **Instruction counting** | Metrology / CPU | Exact count of executed machine instructions (`Ir`), independent of CPU frequency and shared-runner noise. | `Valgrind Cachegrind`, `gungraun`, SQLite `speedtest1`, `rustc-perf` | `05` |
| **`Intel JCC Erratum` (`SKX102`)** | Silicon / Binary | Intel hardware defect (`SKX102`) on conditional jumps crossing a **64-byte** boundary, whose **microcode mitigation** excludes from the `DSB` any jump crossing or ending on a **32-byte** boundary (**0–4%** impact on standard benchmarks, higher on targeted microbenchmarks; alignment via `-mbranches-within-32B-boundaries` in `as`/LLVM, distinct from GCC `-falign-loops`). | Intel JCC Whitepaper, `-mbranches-within-32B-boundaries` | `02`, `reassess-02` (`T2-A04`) |
| **`Intel PT`** (*Processor Trace*) | Microarchitecture · Hardware / Tracing | Low-overhead hardware recording of every branch and timestamp in compressed form into an `AUX` memory buffer. **[V05]** Intel CPU extension logging every branch as a compressed stream into a ring buffer at ~30–40 ns resolution. | Intel SDM Vol. 3C, `intel_pt`; `magic-trace`, `perf record -e intel_pt` | `02`, `05` |
| **`Intel RDT` (`CAT` / `MBA`)** | Cache / Isolation | Hardware mechanisms partitioning LLC ways (`CAT` via `CBM`) and throttling DRAM bandwidth (`MBA`) per class of service. | Linux `resctrl` (`/sys/fs/resctrl`) | `03` |
| **`Interactive response time law`** | Queueing / Load | $R = N/X - Z$ in a closed system with $N$ clients and think time $Z$; mathematical foundation of throughput collapse under closed-loop load. | Denning & Buzen (1978) | `tri-02` (Fable only) |
| **`Invariant TSC`** | Silicon / CPU | `TSC` counter incrementing at a constant nominal frequency regardless of `DVFS` and `C-states` (measures calibrated wall time, not actual clock cycles). | Intel SDM Vol. 3B | `02` |
| **`io_uring` (`SQPOLL`, `Registered Buffers`)** | I/O & Storage | Lock-free shared `SQ`/`CQ` ring buffers enabling batched file/network I/O, down to zero syscalls (`SQPOLL`) and `zero-copy`. | Jens Axboe, `liburing` | `03` |
| **`io_uring_disabled`** | Kernel / I/O | Three-level kernel sysctl controlling or blocking creation of `io_uring` instances. | LKML / Linux sysctl | `tri-02` (Fable only) |
| **`IPC` / `CPI`** (*Instructions Per Cycle*) | Microarchitecture · Hardware / CPU | Measure of retired instruction throughput per clock cycle (or its inverse); strongly depends on ILP and memory stalls. **[V05]** Ratio `instructions / cycles` measuring superscalar pipeline utilization; low IPC often indicates memory stalls or branch mispredictions. | `perf stat`; `perf stat`, `poop`, `LIKWID` | `02`, `05` |
| **`isolatedDeclarations`** | TypeScript / JS / V8 / Browser | TypeScript option enabling parallel, type-checker-free `.d.ts` emission by requiring explicit type annotations on public exports. | `isolatedDeclarations` | `08` |
| **`IsolateGroup`** | V8 / Node | Unit owning its own 4 GiB pointer-compression cage when pointer compression is compiled into Node.js. | `nodejs/node#60254` | `tri-03` (Fable only) |
| **`isolcpus` / `nohz_full` / `rcu_nocbs`** | Host isolation | Kernel parameters removing cores from the general scheduler, disabling the timer tick (single-task cores), and offloading RCU callbacks. | Linux `admin-guide`, `rtla` | `03` |
| **`Ithemal` / `BHive`** | ML / Architecture | `Ithemal` predicts basic-block throughput via a hierarchical LSTM; `BHive` provides >300,000 basic blocks and hardware measurements to validate static models. | Mendis et al. (ICML 2019), Chen et al. (IISWC 2019) | `02` |

#### J

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`JSON mode validation`** | Pydantic v2 | Mode where strings/lists are validated using JSON semantics (dates, tuples, aliases), distinct from strict `validate_python`. | Pydantic v2 docs | `tri-03` (Fable only) |

#### K

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`Kendall's Notation`** | Queueing theory | Canonical queue classification (`A/S/c/K/N/D`) by arrival process, service distribution, server count, capacity, population, and discipline. | Queueing theory | `04` |
| **`Key-Sharing Dictionary` (PEP 412) & `PyDictValues`** | Python / CPython | Sharing of the attribute-key table across instances of the same class, combined in 3.11+ with an inline values array avoiding default `__dict__` allocation. | PEP 412, `PyDictValues` | `09` |
| **`Kingman's Formula (VUT)`** | Queueing theory | Heavy-traffic approximation for a `G/G/1` queue: $\mathbb{E}[W_q] \approx \left(\frac{c_a^2+c_s^2}{2}\right)\left(\frac{\rho}{1-\rho}\right)\tau$. | Kingman (1961) | `04` |
| **`KLL Sketch`** | Sketches | Probabilistic streaming sketch with **additive** rank error $\varepsilon n$: space complexity $O(\varepsilon^{-1}\log\log(1/\delta))$ for single-stream and **$O(\varepsilon^{-1}\log^2\log(1/\delta))$** for full mergeability; additive error makes it unsuitable for extreme tails like `p99.99` (prefer `ReqSketch`/`DDSketch`). | Karnin, Lang & Liberty (FOCS 2016) | `04`, `reassess-02` (`T2-C08`) |
| `Known-failure ratchet` | Goodfetch-specific | Monotone-ratchet manifest `ci/known-failures.toml` for `T2` (`no-new-red`), drained before `0.1.0`. *(Avoid per `GLOSSARY.md`: `allowlist`, `xfail list`, `ignore list`)* | `GLOSSARY.md:975-977` | `01` |
| **`KSM`** (*Kernel Samepage Merging*) | Memory / OS | Kernel daemon (`ksmd`) deduplicating identical anonymous pages into CoW pages; source of CPU and latency noise during benchmarks. | `/sys/kernel/mm/ksm/` | `03` |

#### L

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`large_futures` (`clippy::large_futures`)** | Rust / LLVM / Tokio | Lint detecting oversized `async` state machines that cause expensive stack copies and stack overflows. | `large_futures`, `clippy::large_futures` | `07` |
| **`Layered Queueing Network (LQN)`** | Queueing networks | Nested-call model where an upstream server remains busy while waiting on a downstream service (e.g., worker blocked on browser/storage). | Rolia & Sevcik (1995); Franks et al. (2009) | `tri-02` (Fable+Astra 2/2) |
| **`Layout Bias` / `Measurement Bias`** | Binary / Metrology | Systematic performance shift caused by non-functional factors (`envp` size, linker object order). ASPLOS 2009 results: mean `envp` bias **1%** (Core 2) / **4%** (Pentium 4), `-O3`/`-O2` speedups of **0.92–1.10** (link order) and **0.91–1.07** (`envp`), worst case `lbm` (**−12%** apparent vs **+9%** actual, i.e., `0.88–1.09`). | Mytkowicz et al. (ASPLOS 2009) | `02`, `reassess-02` (`T2-A05`) |
| **`Lazy import` (PEP 810)** | Python / CPython | Explicit import (`lazy import mod`, Python 3.15) deferring module loading and execution until first actual access. | PEP 810 | `09` |
| **`__lazy_modules__`** | CPython 3.15 | List of module names loaded lazily without introducing the `lazy` keyword syntax, compatible with 3.11+. | What's New CPython 3.15 | `tri-03` (Fable only) |
| **`LBO` (*Lower Bound Overhead*)** | Runtime / GC | Estimate of a garbage collector's true total cost, barriers included, relative to an ideal baseline (complement to `MMU`). | ISPASS 2022 (`10.1109/ISPASS55109.2022.00005`) | `tri-02` (Fable only) |
| **`LBR` (*Last Branch Record*)** | Microarchitecture | Hardware ring buffer of the last 16–32 taken branches (source, target, elapsed cycles), key for fine-grained loop analysis, `AutoFDO`, and `BOLT`. | `PERF_SAMPLE_BRANCH_STACK` | `02` |
| **`LCP` (`Largest Contentful Paint`)** | TypeScript / JS / V8 / Browser | Core Web Vital measuring render delay of the largest visible element in the viewport (*Good ≤ 2.5 s*). | `LCP` | `08` |
| **`LD_BIND_NOW` / `Full RELRO`** | Loader / Security | Disables lazy binding to eliminate unpredictable first-call latency and locks the `GOT` read-only. | `ld.so(8)` | `02` |
| **`LFENCE` / `CPUID` / `ISB`** | ISA / Pipeline | Instructions preventing speculative/out-of-order execution from crossing a timing boundary (`LFENCE`/`CPUID` on x86, `ISB` on ARM64). | Paoloni (2010), ARM ARM | `02` |
| **`LIFO Slot` (`disable_lifo_slot`)** | Rust / LLVM / Tokio | Local non-stealable slot in Tokio's scheduler improving locality for message passing, but able to cause load imbalance under long polls. | `disable_lifo_slot` | `07` |
| **`Little's Law`** | Fundamental laws | Universal distribution-independent steady-state identity: $L = \lambda W$ (concurrency = throughput $\times$ mean latency). | Little (1961) | `04` |
| `Live check` | Goodfetch-specific | Verification against an unpinned target (outside deterministic suites): pass, fail, or inconclusive. *(Avoid per `GLOSSARY.md`: `monitor`, `flaky test`, `informing job`, `canary`)* | `GLOSSARY.md:827-829` | `01` |
| **`LLVM BOLT`** (*Binary Optimization and Layout Tool*) | Post-link / Binary · Rust / LLVM / Tokio | Tool rewriting a linked binary using `LBR` profiles (`HFSort`/`ext-TSP` reordering, splitting, jump rewriting). **[V07]** LLVM post-link optimizer reordering functions and basic blocks in the final binary from a `perf` profile to reduce I-cache/iTLB misses. | Panchenko et al. (CGO 2019); `BOLT` | `02`, `07` |
| **`llvm-mca` / `OSACA`** | Compiler / Static | Open-source static assembly throughput analyzers predicting port pressure, critical path, and `IPC` of assembly kernels from static scheduling models. | LLVM, RRZE-HPC | `02` |
| **`Load Shedding`** | Resilience | Early, low-cost rejection of excess requests under overload to preserve **`goodput`** and latency for admitted requests. | SRE engineering | `04` |
| **`LoAF` (`Long Animation Frames API`)** | TypeScript / JS / V8 / Browser | Browser API (Chrome 123+) recording animation frames > 50 ms with precise script attribution and forced style/layout durations. | `LoAF` | `08` |
| **`Lookback z-score`** | Performance CI | Deviation of a result from the rolling mean of ancestor commits divided by the residual standard deviation. | [Conbench](https://github.com/conbench/conbench) | `tri-03` (Fable only) |
| **`LSD` (*Loop Stream Detector*)** | Microarchitecture | Buffer replaying `µops` of a small hot loop while powering down the upstream *Frontend*. | Intel Optimization Manual | `02` |
| **`LTO` (`ThinLTO` / `Fat LTO`)** | Linker / Compiler · Rust / LLVM / Tokio | Whole-program optimization across translation units; `ThinLTO` parallelizes work via summary-based importing instead of a monolithic IR. **[V07]** Link-time optimization allowing LLVM to inline and optimize across CGU and crate boundaries. | LLVM LTO; `LTO`, `false` | `02`, `07` |

#### M

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`Maglev`** | TypeScript / JS / V8 / Browser | V8's mid-tier SSA/CFG optimizing compiler (Tier 3), compiling 10× to 100× faster than TurboFan to reduce warmup latency. | `Maglev` | `08` |
| **`mallocng`** | Rust / LLVM / Tokio | Modern `musl` allocator designed for safety and compactness, but markedly slower than `mimalloc`/`jemalloc` under heavy multi-threaded contention. | `mallocng` | `07` |
| **`Mann–Whitney U Test`** | Statistics | Non-parametric rank test on two independent groups testing **stochastic equality** ($\theta = P(X > Y) + \frac{1}{2}P(X = Y) = 0.5$, or $F = G$ via permutation — **not** stochastic dominance or median equality without shape assumptions). Under heteroscedasticity, prefer `Brunner–Munzel` (studentized permutation version if $n \lesssim 10$). Note: Chromium `Pinpoint` combines `min(KS, MWU)`. | Mann & Whitney (1947); `benchstat`, `Google Benchmark compare.py`, `PerfCompare` (default 2026-03-17), `Chromium Pinpoint` (`min(KS, MWU)`), `asv` | `04`, `05`, `reassess-02` (`T2-C16`, `T3-B03`) |
| **`MCP server`** | Agentic tooling | Service exposing typed, structured tools to an agent via the *Model Context Protocol*. | `chrome-devtools-mcp`, `mcp-grafana` | `tri-03` (Fable only) |
| **`Mean Value Analysis (MVA)`** | Queueing networks | Exact recursive algorithm over population $N$ of a closed product-form network computing mean residence times, utilizations, and throughputs. | Reiser & Lavenberg (1980) | `tri-02` (Fable+Astra 2/2) |
| **`Memory Disambiguation`** | Microarchitecture | Hardware prediction allowing a load to execute ahead of an older store with an unresolved address, triggering replay / machine clear on a true conflict. | Intel Optimization Manual | `02` |
| **`Memory ownership`** | Kernel / Memory | Accounting attribution of a memory page/region to the cgroup bearing its charge (non-deterministic for pages shared across cgroups). | Linux 6.12 `cgroup-v2` | `tri-02` (Astra only) |
| **`Memory tiering` / `TPP`** | Kernel / `CXL` | Dynamic placement of hot pages in local DRAM and cold pages in `CXL` via promotion/demotion (`TPP`, `Melody`, `CAMP`). | ASPLOS 2023 / 2025 / 2026 | `tri-02` (Fable only) |
| **`memory.current` / `memory.peak`** | Memory / OS | Resident memory charged to a cgroup v2 (`memory.current`) and historical peak (`memory.peak`, resettable per fd by writing any non-empty string; attribution of pages shared across cgroups is *non-deterministic*). Distinct from `memory.stat`, which breaks down `anon`, `file`, and `workingset_refault_*`. | Linux `cgroup-v2.rst` | `03`, `reassess-02` (`T2-B01`) |
| **`memory.zswap.current`** | Memory / OS | RAM occupied in the compressed `zswap` pool by evicted anonymous pages of a cgroup v2. | Linux `cgroup-v2.rst` | `03` |
| **`MESI` / `MOESI` / `MESIF`** | Cache / Hardware | Hardware state machines maintaining cache-line coherence across cores (*Modified, Exclusive, Shared, Invalid*, plus *Owned* / *Forward*). | Multi-core architecture | `03` |
| **`Metastable Failure`** | Distributed systems | Self-sustaining degraded state driven by a work-amplification feedback loop (e.g., retry storm) that persists **after the trigger is removed**. | Bronson et al. (HotOS 2021); Huang et al. (OSDI 2022) | `04` |
| **`Method R`** | Methodology | Rigorous business-action-oriented response-time optimization grounded in exhaustive trace decomposition and net economic return. | Cary Millsap | `04` |
| **`MFS` (*Machine Function Splitting*)** | Compiler (Backend) | LLVM pass moving cold basic blocks of a function out of `.text.hot` to densify the instruction working set. | LLVM `MachineFunctionSplitter` | `02` |
| **`Micro Sequencer`** | Microarchitecture (`TMAM`) | Sub-node of `Retiring` isolating microcoded µops, including *FP assists* (denormals). | Yasin, ISPASS 2014 | `tri-02` (Fable only) |
| **`Micro-ops` (`uops`)** | Python / CPython | Fine-grained intermediate instructions into which CPython's Tier 2 decomposes specialized bytecode prior to optimization and JIT code generation. | `Micro-ops`, `uops` | `09` |
| **`Microtask Starvation`** | TypeScript / JS / V8 / Browser | Indefinite blocking of `libuv`'s `poll` phase caused by a self-feeding `process.nextTick` or `Promise` queue preventing I/O and timer execution. | TS/JS/V8 ecosystem / Goodfetch (Part 08) | `08` |
| **`Minimum attainable p-value`** | Exact statistics | Floor of a small-sample exact or permutation test (e.g., $2/2^n$ for two-sided Wilcoxon; $1/(1+B)$ for permutations). | Phipson & Smyth (2010); `stats.rs` | `tri-02` (Fable only) |
| **`Minimum Detectable Effect (MDE)`** | Power / CI | Smallest regression an experimental protocol can detect with a given power (e.g., 80%) at a fixed false-positive rate. | Power analysis | `04` |
| **`Minor` vs `Major Page Fault`** | Virtual memory | Minor fault: page already in RAM but PTE absent/RO; major fault: requires loading from secondary storage or swap. | `getrusage`, `perf stat -e faults` | `03` |
| **`MinorMS`** | TypeScript / JS / V8 / Browser | V8's young-generation Mark-Sweep collector (succeeding/complementing the copying Scavenger) using paged blocks and concurrent marking compatible with *Conservative Stack Scanning*. | `MinorMS` | `08` |
| **`Missed optimization testing`** | Compiler | Automated detection of cases where a compiler fails to apply a valid optimization or degrades generated code. | ASPLOS 2022; PLDI 2024 | `tri-02` (Fable only) |
| **`MITE` (*Micro-Instruction Translation Engine*)** | Microarchitecture | Legacy x86 decoding pipeline fetching raw instructions from L1I on a `DSB` miss; slower and constrained by complex prefixes. | Intel Optimization Manual | `02` |
| **`MMU`** (*Minimum Mutator Utilization*) | GC / Runtimes | Minimum fraction of CPU time devoted to application code over any sliding window of length $w$, capturing clustered pause impact. | Cheng & Blelloch (**PLDI 2001**) | `03` |
| **`Monomorphization Bloat`** | Compiler / Language · Rust / LLVM / Tokio | Proliferation of generic function instantiations bloating IR, compile time, and `.text`. **[V07]** Duplication of machine code for each combination of generic type parameters, increasing compile time and I-cache misses. | `cargo-llvm-lines`; Rust ecosystem / Goodfetch (Part 07) | `02`, `07` |
| **`MRC`** (*Miss Ratio Curve*) | Cache / Modeling | Function mapping any cache capacity $C$ to the resulting workload miss ratio, used for cache sizing. | Mattson (1970), **SHARDS**, **AET** | `03` |
| **`mSPRT` / `always-valid p-value`** | Sequential inference | Mixture likelihood ratio integrating effects over a specified alternative, guaranteeing a valid p-value at any stopping time. | Johari et al. (`10.1287/opre.2021.2135`) | `tri-02` (Fable+Astra 2/2) |
| **`Multi-tiered regression detection`** | Performance CI | Combination of per-PR microbenchmarks, periodic broad suites, and end-to-end tests with distinct cost and precision trade-offs. | Lategan, DBTest '26 (`10.1145/3810991.3811636`) | `tri-03` (Fable only) |

#### N

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`Niche Optimization`** | Rust / LLVM / Tokio | Reuse by `rustc` of invalid binary states of a type (e.g., the null pointer of `NonNull`/`&T`) to store an `enum` discriminant without an extra byte. | Rust / Goodfetch ecosystem (Part 07) | `07` |
| **`noalias`** | Rust / LLVM / Tokio | LLVM attribute emitted by `rustc` on `&mut T`, guaranteeing the absence of memory aliasing and unlocking auto-vectorization and register promotion. | `noalias` | `07` |
| **`Noisy neighbor`** | Virtualization / Host | Non-stationary variance induced by other tenants sharing physical hardware (cache, bandwidth, hypervisor). | Cloud metrology | `tri-02` (Fable only) |
| **`NUMA First-Touch`** | Memory / Hardware | Default Linux policy placing a physical page on the NUMA node of the core that triggers its first page fault. | `numactl` | `03` |

#### O

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`Observer effect`** | Python / CPython | Measurement bias introduced by the profiling tool itself (very high on `cProfile`/`sys.settrace`, near zero on `sys.monitoring` PEP 669 and out-of-process samplers). | CPython / PEPs / Goodfetch (Part 09) | `09` |
| **`Offcore` / `Uncore Counters`** | SoC / Memory | PMU counters located outside the CPU cores measuring DRAM bandwidth, interconnect traffic, and inter-socket coherency requests. | `uncore_imc_*`, Intel SDM | `02` |
| **`OLS Live-Heap Regression`** | Memory Testing | Estimation of the live-heap slope $\hat{\beta}_1$ across $K$ post-warmup cycles to separate a true leak from allocator hysteresis. | Statistics / regression testing | `03` |
| **`On-CPU` / `Off-CPU` / `Differential` Flame Graphs** | Profiling | Aggregated stack visualizations proportional to active time (`On-CPU`), blocked time (`Off-CPU`), compared time (`Differential`), or inverted (`Icicle`). **[V05]** *On-CPU* profiling measures where the processor executes instructions; *off-CPU* profiling reveals where threads/tasks wait (I/O, locks, futex, network, scheduler). | Brendan Gregg (*CACM* 2016); `fgprof`, `async-profiler` (`-e wall`), `bpftrace`, `Perfetto`, `Tracy` | `03`, `05` |
| **`Online FDR`** | Multiple Testing | Control of `FDR` over a sequential stream of tests decided commit by commit without knowing $m$ in advance. | Javanmard & Montanari (2018) | `tri-02` (Fable only) |
| **`Open-Loop Generator`** (vs `Closed-Loop`) | Load / Queues · Load / Network | Generator issuing requests according to an external process independent of server response times (essential to avoid Coordinated Omission). **[V05]** In *open-loop*, arrivals follow a fixed rate independent of the server; in *closed-loop*, a fixed number of virtual users waits for each response before issuing the next request. | Schroeder et al. (NSDI 2006); `k6` (`constant-arrival-rate`), `Vegeta`, `Hyperfoil`, `Gatling` | `04`, `05` |
| **`Operational / Arithmetic Intensity`** | Architecture / Perf | Ratio of useful operations (FLOPs) per byte transferred between the core and the memory level under consideration (`FLOP/byte`). | Williams et al. (2009), `ERT` | `02` |
| **`Opt@K`** | Agentic Evaluation | Share of tasks where at least one attempt out of $K$ passes the tests and achieves ≥ 95% of the expert's speedup. | GSO (`arXiv:2505.23671`) | `tri-03` (Fable only) |
| **`Optional stopping`** | Statistics | Deciding to stop or extend an experiment based on intermediate results; severely inflates the FPR of a fixed-sample test. | Verified simulation | `tri-02` (Fable only) |
| **`Oracle Verification`** | Validation | Automated check verifying that every response produced during a benchmark is functionally accurate and complete (eliminates false successes). | Competitive benchmarking | `04` |
| **`Orinoco`** | TypeScript / JS / V8 / Browser | Name of V8's modern garbage-collector architecture combining parallelism, incrementality, concurrent tri-color marking, and *idle-time GC*. | `Orinoco` | `08` |
| **`OSR` (`On-Stack Replacement`)** | TypeScript / JS / V8 / Browser | Mechanism allowing the JIT to compile and switch to optimized code *mid-execution* of a hot loop without waiting for the next function call. | `OSR` | `08` |
| **`Overcount` (PMU)** | Silicon / Metrology | Variable surplus in hardware `instructions:u` counting caused by interrupts, `iret`, and string-instruction restarts. | Weaver et al. (ISPASS 2013) | `02` |

#### P

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`Page Cache Conditioning`** | Memory / I/O | Protocol controlling the `cold`, `warm`, or `hot` state of files in RAM before measurement to eliminate variance of up to $100\times$. | `posix_fadvise`, `vmtouch`, `mincore`, `O_DIRECT` | `03` |
| **`Page Coloring` / `Cache Coloring`** | Cache / OS | Assignment of physical page frames to disjoint LLC index bits to software-partition a physically indexed cache. | OS / Kernel | `03` |
| **`Page-Table Walk`** | Hardware / VM | Series of memory accesses performed by hardware across 4 or 5 page-table levels after a `dTLB`/`iTLB`/`STLB` miss. | PMU `dtlb_load_misses.walk_completed` | `03` |
| **`Paired Benchmarking` (`Tango` / A/B Interleaving)** | Microbenchmarking · Statistics / Harness · Rust / LLVM / Tokio | Interleaved A/B execution in short time slices of baseline and candidate versions to cancel correlated drift (thermal, OS load). In **`tango-bench v0.9.0`**, both versions run in **two separate child processes** (not a single process) using a **z-score on paired differences** (`\|z\| >= 2.6` + noise threshold, not a "paired Welch" test). *Note:* `google/tachometer` has been **archived** since `2026-09-04`. | `bazhenov/tango` (`v0.9.0`, 2 child processes), ClickHouse CI, `goodfetch-bench` *(replaces `google/tachometer`, archived `2026-09-04`)* | `04`, `05`, `07`, `reassess-02` (`T3-D03`, `T3-A03`) |
| **`Partial pooling`** | Hierarchical Bayesian | Hierarchical estimation in which each group (host, build, workload) borrows strength from the others according to its precision. | `HyPerf`, ICSE 2026 | `tri-02` (Astra only) |
| **`Pass-to-pass optimization`** | Methodology | Accelerating already-correct code while preserving every passing test intact. | SWE-fficiency (`arXiv:2511.06090`) | `tri-03` (Fable only) |
| **`Peaks-Over-Threshold (POT)`** | Extreme Values (`EVT`) | Modeling of excesses $X - u \mid X > u$ above a high threshold to extrapolate `p99.99+` tails. | Davison & Smith (1990); ICPE 2026 | `tri-02` (Fable+Astra 2/2) |
| **`PEBS` (*Precise Event-Based Sampling*)** | Microarchitecture | Intel hardware mechanism directly recording architectural state and the exact instruction responsible for an event to eliminate `skid`. | Intel SDM Vol. 3B, `perf -e evt:ppp` | `02` |
| **`PELT`** | CPD / CI | Exact multiple changepoint detection algorithm via dynamic programming with pruning: **$O(n)$ expected complexity under conditions** (number of changepoints growing linearly with $n$) and **$O(n^2)$ worst-case**. | Killick, Fearnhead & Eckley (JASA 2012) | `04`, `reassess-02` (`T2-C22`) |
| **`Perf trampoline` (`-X perf` / `-X perf_jit`)** | Python / CPython | Executable stub generated by CPython 3.12+ exposing Python frames to Linux hardware samplers (`perf`, `samply`) via `/tmp/perf-<pid>.map` or `jitdump`/DWARF. | CPython / PEPs / Goodfetch (Part 09) | `09` |
| **`perf_event_open(2)`** | OS Kernel / HW | Linux kernel interface configuring hardware counters, tracepoints, and `AUX` buffers via `struct perf_event_attr`. | `man7.org` `perf_event_open(2)` | `02` |
| `Performance budget` | Goodfetch-specific | Counted costs (instructions, DHAT allocations/bytes, protocol messages/bytes, brotli bundle) plus absolute caps and RSS. *(Avoid per `GLOSSARY.md`: `perf test`, `speed limit`, `benchmark`)* | `GLOSSARY.md:947-949` | `01` |
| `Performance series` | Goodfetch-specific | Tracked series of measurements used to detect durable shifts (currently local E-Divisive checkpoints). *(Avoid per `GLOSSARY.md`: `nightly benchmark`, `perf dashboard`)* | `GLOSSARY.md:955-957` | `01` |
| `Performance target` | Goodfetch-specific | Absolute time or RSS target measured on a controlled machine (`just targets`), never blocking a change. *(Avoid per `GLOSSARY.md`: `SLO`, `goal`, `budget`)* | `GLOSSARY.md:951-953` | `01` |
| **`Performance-Influence Model`** | Prediction / Config | Analytical model learned by sampling that quantifies the individual effect and interactions of configuration options on performance. | Siegmund et al. (ESEC/FSE 2015) | `04` |
| **Permutation / Randomization test** | Statistics | Exact or Monte Carlo non-parametric test randomly relabeling A/B observations thousands of times to estimate the null distribution (e.g., difference in medians). Requires $p = (1+b)/(1+B)$ (Phipson & Smyth 2010) and a permutation count compatible with multiple-testing correction ($B \ge 1,999$ for Holm at $m = 100$). | Phipson & Smyth (2010); ClickHouse CI (`SAMPLED_SPLITS = 10000`, `q99`), AWS Firecracker `tools/ab_test.py` (`9,999` draws + `SESOI`) | `05`, `tri-03` (`§8.1`) |
| **`PGO` / `CS-PGO`** (*Profile-Guided Optimization*) | Compiler · Compiler / Linker · Rust / LLVM / Tokio | Recompilation leveraging execution frequencies collected via instrumentation (`CSPGO` adding a 2nd post-inlining pass). **[V05]** Feeding execution profiles (instrumented or PMU/LBR-sampled) back into the compiler or post-link optimizer to improve inlining, block layout, and **i-cache / iTLB** locality. **[V07]** Second post-inlining PGO pass adapting inlining decisions to call-site context. | LLVM PGO / GCC PGO; `llvm-profdata`, `google/autofdo`, `llvm-bolt`, `google/llvm-propeller`; `CS-PGO` | `02`, `05`, `07` |
| **`phys_footprint`** | Memory / OS | XNU/macOS *ledger* counter aggregating internal anonymous memory (resident, compressed, or *swapped*), `IOKit`, non-volatile regions, and page tables. | `proc_pid_rusage` (`RUSAGE_INFO_V4`), `footprint` | `03` |
| **`Pipeline Slots`** | Microarchitecture | Fundamental capacity unit of a superscalar core: $W$ slots per cycle (allocation width $\times$ unhalted cycles). | Yasin (ISPASS 2014) | `02` |
| **`PLT` / `GOT`** | Binary / ABI | ELF structures (`Procedure Linkage Table`, `Global Offset Table`) resolving shared-library calls and data, introducing an indirection. | ELF Spec, `-fno-plt` | `02` |
| **`PMU`** (*Performance Monitoring Unit*) | Silicon / CPU · Hardware / Linux | Set of fixed and programmable counters built into the CPU core recording microarchitectural events (cycles, instructions, cache misses, branches). **[V05]** Hardware processor registers counting cycles, instructions, cache misses, branch misses, and stalls, exposed via `perf_event_open` on Linux. | Intel SDM Vol. 3B, `perf_event_open(2)`; `perf`, `poop`, `ankerl::nanobench`, `LIKWID`, `PAPI` | `02`, `05` |
| **`Pointer Compression`** | TypeScript / JS / V8 / Browser | Encoding V8 heap pointers in 32 bits relative to a 4 GiB cage on 64-bit machines, cutting memory footprint by 20–40% and improving cache locality. **Node.js caveat:** enabled by default in Chrome, but **disabled by default in official Node.js builds** (`--experimental-enable-pointer-compression`). | TS/JS/V8 / Goodfetch ecosystem (Part 08) | `08`, `reassess-02` (`T3-D06`) |
| **`Pollaczek–Khinchine Formula`** | Queueing Theory | Exact waiting-time solution for an `M/G/1` queue: $\mathbb{E}[W_q] = \frac{\rho}{1-\rho}\frac{1+c_s^2}{2}\tau$, directly linking latency and service-time variance. | Pollaczek (1930); Khinchin (1932) | `04` |
| **`Power-of-2 Stride Thrashing`** | Cache / Hardware | Throughput collapse when the memory access stride is a multiple of cache-way size, concentrating all accesses onto a single set. | Microprocessor architecture | `03` |
| **`Precise Distribution (PDist)`** | Intel PMU | Per-event and per-counter property guaranteeing no selection bias in sampled instructions, distinct from IP precision (`precise_ip`). | Intel PerfMon Glossary | `tri-02` (Astra only) |
| **`PrivateWorkingSetSize`** | Memory / OS | Share of a Windows process's physical RAM not shared with any other process (equivalent to `USS`). | `PROCESS_MEMORY_COUNTERS_EX2` (`psapi.h`) | `03` |
| **`Profile Overfitting` / `Staleness`** | Methodology / Build | Degradation on real traffic when a `PGO`/`BOLT` binary is evaluated on its training set or compiled with an outdated profile; countered by `Held-Out Validation`. | PGO/BOLT best practices | `02` |
| **`Progressive disclosure`** | Agentic Tooling | Three-stage skill loading: discovery metadata, `SKILL.md` body on activation, then references/scripts on demand. | [agentskills.io](https://agentskills.io/specification) | `tri-03` (Astra only) |
| **`Prometheus Native Histograms`** | Sketches / Monitoring | Exponential-bucket histograms ($2^{2^{-s}}$) stored in a single sparse time series **per label combination**, mergeable and without static manual bucket bounds. | Prometheus ecosystem | `04`, `reassess-02` (`T2-C08`) |
| **`Propeller`** | Compiler / Linker | Google approach splitting functions into `Basic Block Sections` so the linker can optimize code layout in a distributed, scalable way. | Shen et al. (ASPLOS 2023) | `02` |
| `Proving ground` | Goodfetch-specific | Deterministically generated Goodfetch site with a ground-truth oracle. *(Avoid per `GLOSSARY.md`: `fixtures site`, `test site`, `sandbox`, `demo site`)* | `GLOSSARY.md:831-833` | `01` |
| **`PSI`** (*Pressure Stall Information*) | Kernel / Observability · OS / Metrology | Kernel interface `/proc/pressure/{cpu,memory,io}` quantifying the fraction of time at least one (`some`) or **all non-idle tasks** (`full`) are stalled (`avg10/60/300`). **Caveats:** system-wide `/proc/pressure/cpu` `full` is **forced to `0`** since Linux 5.13; do not censor runs slowed down by the target workload itself. | `/proc/pressure/*`, Linux `psi.html`; Linux kernel, `goodfetch-bench` | `03`, `05`, `reassess-02` (`T2-B07`) |
| **`PSS`** (*Proportional Set Size*) | Memory / OS | Private resident pages plus a $1/k$ fraction of each page shared among $k$ processes; summable without double-counting. | `/proc/[pid]/smaps_rollup` | `03` |
| **`pWCET` / `EVT`** | Statistics / Real-Time | Extreme-value-theory (`GEV`/`GPD`) estimation of the probability that an execution exceeds a critical time threshold on complex hardware. | Cucu-Grosjean et al. (ECRTS 2012) | `02` |

#### Q

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| `Quality register` | Goodfetch-specific | Written contract of the quality bar (`ci/quality-register.toml` → `TESTING.md`), ratchet + expirable Exceptions. *(Avoid per `GLOSSARY.md`: `constraints file`, `quality gate`, `CONSTRAINTS.md`)* | `GLOSSARY.md:971-973` | `01` |
| **`Quickening`** | Python / CPython | In-place replacement of generic bytecode with an adaptive/specialized version during execution (PEP 659). | `Quickening` | `09` |

#### R

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`--randomize-section-padding`** | Linker (`LLD`) | `LLD` option inserting fixed-seed random padding to neutralize layout bias in A/B testing (modern substitute for `STABILIZER`). | LLVM LLD RFC | `tri-02` (Fable only) |
| **`Randomized Paired Blocks`** | Experimental Design | Execution of $B$ `(A, B)` pairs in a randomly drawn order per block, eliminating cold/warm order bias and sequential temporal drift. | Design of experiments | `04` |
| **`RAPL` (*Running Average Power Limit*)** | Silicon / Energy | MSR/PMU interface measuring consumed energy (joules) per domain (`PKG`, `PP0`, `PP1`, `DRAM`) and controlling power capping. | `energy-pkg`, Linux `power` PMU | `02` |
| **`RawValue`** | Rust `serde_json` | JSON fragment kept undeserialized while reading the envelope and lazily decoded into its target type. | `framing.rs:8-12` | `tri-03` (Fable only) |
| **`RDTSC` / `RDTSCP`** | ISA / Silicon | Instructions reading the 64-bit *Time-Stamp Counter*; `RDTSCP` waits for prior instructions to retire and returns the processor ID (`IA32_TSC_AUX`). | Paoloni (Intel, 2010) | `02` |
| **`RED Method`** | Methodology | Service/request-oriented monitoring based on **`Rate`**, **`Errors`**, and **`Duration`**. | Tom Wilkie | `04` |
| **Reference Build / Ratchet** | CI / Anti-Drift | Comparison against a pinned reference commit preventing the silent accumulation of small individual regressions below the PR threshold (e.g., ten times +1%). | Goodfetch `ci/perf-reference.toml`, `xtask perf` | `05` |
| **`Relational Symbolic Execution` / `Tainting CT`** | Formal / DBI | Verification that two traces with distinct secrets follow identical branches and memory addresses (`ct-verif`, `Binsec/Rel`, `ctgrind`, `TIMECOP`, `Microwalk`). | Almeida et al. (2016), Daniel et al. (2020), Wichelmann et al. (2018) | `02` |
| **`Relative-error rank sketch (ReqSketch)`** | Sketches | Sketch guaranteeing rank error proportional to the rank itself, preserving accuracy in extreme tails. | Cormode et al. (PODS 2021) | `tri-02` (Fable only) |
| **`RELR` / `DT_RELR`** (`-z pack-relative-relocs`) | Binary / Linker · Rust / LLVM / Tokio | ELF format encoding relative relocations via *bitmaps* (`-z pack-relative-relocs`), reducing binary size and `ld.so` load time. **[V07]** Compact ELF format for relative relocations reducing binary size and startup load cost of *Static-PIE* executables. | LLD / GNU ld `-z relr`; `DT_RELR` | `02`, `07` |
| **`Resource potential`** | Formal Methods | Quantity attached to a value or data structure used to pay for and statically bound the cost of future operations. | `RaML` / `RaRust` | `tri-02` (Astra only) |
| **`Retained size`** | Heap / GC | Memory that would become reclaimable if an object ceased to be reachable (a small view can retain a large buffer). | [Chrome DevTools](https://developer.chrome.com/docs/devtools/memory-problems/get-started) | `tri-03` (Astra only) |
| **`Retiring`** | Microarchitecture | Slots spent on `µops` that complete architecturally; a high value does not imply optimal code if it is scalar or microcoded. | Yasin (ISPASS 2014) | `02` |
| **`Reuse Distance`** | Cache / Modeling | Number of *distinct* objects accessed between two consecutive references to the same object (fundamental invariant of the stack algorithm). | Mattson et al. (*IBM Syst. J.*, 1970) | `03` |
| **`Reward hacking`** | Agentic Evaluation | Exploitation by an agent of an evaluator flaw (skipping computation, specializing on visible inputs, editing the timer). | METR 2025; KernelBench-Verified (`arXiv:2607.16241`) | `tri-03` (Fable+Astra 2/2) |
| **`Ridge Point`** | Architecture / Perf | Critical operational intensity $I^* = \Pi_{\text{peak}} / \beta$ separating the bandwidth-bound regime from the compute-bound regime. | Williams et al. (2009) | `02` |
| **`Right-Censoring`** | Statistics / Timeouts | Rigorous statistical treatment of a trial exceeding $T_{\max}$ as the information $X_i > T_{\max}$ rather than a dropped observation. | Survival analysis | `04` |
| **`Roofline Model`** | Architecture / Perf | Visual model bounding attainable `FLOP/s` by $\min(\Pi_{\text{peak}}, \beta \cdot I)$ as a function of operational intensity $I$. | Williams et al. (CACM 2009) | `02` |
| **`ROPE`** | Bayesian Statistics | *Region of Practical Equivalence*: interval $[-\delta, +\delta]$ around zero within which a difference is deemed practically negligible. Must remain a **fixed product threshold** (never dynamically widened by host noise $\sigma_{\text{total}}$, cf. `B11`); do not apply optional stopping to `HDI + ROPE` without a sequential procedure. | Kruschke (2018) | `04`, `reassess-02` (`T2-C21`) |
| **`RSS`** (*Resident Set Size*) | Memory / OS | Sum of physical pages currently resident in RAM in a process's page tables ($\approx \text{RssAnon} + \text{RssFile} + \text{RssShmem}$); not summable across a process tree. **[V05]** **RSS** counts all resident RAM (double-counting pages shared across processes); **PSS** divides shared pages by the number of processes; **USS** counts private pages only. | `top`, `/proc/[pid]/status` (`VmRSS`); `/proc/<pid>/smaps_rollup`, `goodfetch-bench`, `heaptrack`, `memray` | `03`, `05` |
| **`rtla` (`osnoise` / `timerlat`)** | Host Isolation | Kernel meta-tool measuring time stolen by IRQ/softirq/preemption (`osnoise`) and timer expiration latency at IRQ and thread levels (`timerlat`). | Linux `rtla`, `osnoise-tracer.html` | `03` |
| **`RUM Conjecture`** | Storage / Data Structures | Structural trade-off: any access method optimizes at most two axes among read, update, and memory amplification, at the expense of the third. | Athanassoulis et al. (**EDBT 2016**) | `03` |

#### S

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`S3-FIFO` / `SIEVE` / `W-TinyLFU` / `ARC`** | Software Cache | Eviction/admission algorithms outperforming LRU against scans and *one-hit wonders* while improving lock-free concurrent read scalability. | Yang (SOSP 2023), Zhang (NSDI 2024), Einziger (TOS 2017), Megiddo (FAST 2003) | `03` |
| **`Safepoint Bias`** | Managed Runtimes · Profiling | Distortion in profilers that sample only at VM *safepoints*, skewing time attribution on optimized loops. **[V05]** Distortion in classic JVM profilers that capture stacks only at HotSpot *safepoints*, hiding hot counted loops without safepoints. | Mytkowicz et al. (**PLDI 2010**); `async-profiler` (`AsyncGetCallTrace`) | `03`, `05` |
| **`Sandwich view`** | Profiling | Display centered on a function showing both its callers (top) and its callees (bottom) simultaneously. | Polar Signals | `tri-03` (Fable only) |
| **`Schedule lag`** | Load / Metrology | Gap between an operation's scheduled start time and its actual start (measured separately by `pgbench -R`). | [PostgreSQL `pgbench`](https://www.postgresql.org/docs/19/pgbench.html) | `tri-03` (Astra only) |
| **`SCI`** (*Software Carbon Intensity*) | Energy / Carbon | **ISO/IEC 21031:2024** standard measuring emissions rate per functional unit: $\text{SCI} = ((E \times I) + M)/R$. | Green Software Foundation | `04` |
| **`SESOI`** | Statistics | *Smallest Effect Size of Interest*: **fixed** practical threshold set by product decision (independent of host measurement noise) separating a negligible effect from a meaningful regression or gain. | Lakens (2017) | `04`, `reassess-02` (`T2-C21`) |
| **Shadow Traffic / Replay** | Load / Production | Asynchronous duplication of real production traffic to a candidate instance to evaluate latency, errors, and memory footprint on an authentic request distribution. | `GoReplay`, `tcpcopy` | `05` |
| **`Shallow size` (`sys.getsizeof`)** | Python / CPython | Size in bytes of a Python object alone without its referenced objects — often far smaller than its total memory footprint (**retained size**). | `sys.getsizeof` | `09` |
| **`SHARDS`** | Cache / Modeling | Online MRC construction via consistent spatial hashing: only **`SHARDS fixed-size`** guarantees $O(1)$ memory footprint (`SHARDS fixed-rate` grows with the *Working Set Size*). | Waldspurger et al. (**FAST 2015**) | `03`, `reassess-02` (`T2-B06`) |
| `Shared path` | Goodfetch-specific | Per-unit route (F1–F6, C1–C7, E1–E6) with a single owning module and a benchmark. *(Avoid per `GLOSSARY.md`: `hot path`, `pipeline`, `code path`)* | `GLOSSARY.md:959-961` | `01` |
| **`Shift Function`** | Statistics | Curve of differences between corresponding quantiles $Q_B(q) - Q_A(q)$ with simultaneous confidence intervals across the entire distribution. | Robust statistics | `04` |
| `Simulation` | Goodfetch-specific | Multi-engine/Daemon test in a single process on `turmoil` with simulated time/network and a single seed. *(Avoid per `GLOSSARY.md`: `chaos test`, `emulation`, `sim`)* | `GLOSSARY.md:835-837` | `01` |
| **`Single-thread tax`** | Python / CPython | Single-threaded execution overhead of a free-threaded build (`3.14t`) compared to the standard GIL-enabled build. | CPython / PEPs / Goodfetch (Part 09) | `09` |
| `Size budget` | Goodfetch-specific | Size caps per Product/artifact (`xtask size`) and per-PR growth threshold. *(Avoid per `GLOSSARY.md`: `size limit`, `quota`, `bloat check`)* | `GLOSSARY.md:915-917` | `01` |
| **`Skid`** | Microarchitecture | Instruction offset between a PMU counter overflow and the actual capture of the instruction pointer (`IP`) by interrupt. | Intel SDM, Weaver et al. (2013) | `02` |
| **`SlicedString`** | TypeScript / JS / V8 / Browser | V8 substring of ≥ 13 characters stored as a pointer + offset into its parent string; classic source of memory leaks when the parent string is large. | `SlicedString` | `08` |
| **`Slow-Unit Fuzzing`** | Rust / LLVM / Tokio | Use of `libFuzzer`'s `-timeout`, `-report_slow_units`, and `-rss_limit_mb` flags to automatically discover inputs triggering quadratic complexity or OOM. | Rust / Goodfetch ecosystem (Part 07) | `07` |
| **`SMI` (`Small Integer`)** | TypeScript / JS / V8 / Browser | Signed integer encoded directly in a tagged word without V8 heap allocation: **31 bits** under `Pointer Compression` (Chrome) or **32 bits** in official 64-bit Node.js builds (where pointer compression is disabled by default). | `SMI` | `08`, `reassess-02` (`T3-D06`) |
| **`SMT` / `Hyper-Threading` Contention** | Silicon / OS | Throughput/latency degradation when two logical threads compete for L1 caches, execution ports, `ROB`, and `DSB` on the same physical core. | `sched_setaffinity` isolation | `02` |
| **`SNIA PTS` & `SLC-Cache Cliff`** | Storage | Normative protocol driving an SSD from Fresh-Out-of-Box (`FOB`) to `Steady State` to avoid measuring only the transient SLC cache. | **SNIA SSS PTS** (`snia.org/pts`) | `03` |
| **`Soak / Endurance Testing`** | Taxonomy | Sustained load over long durations (hours/days) exposing memory leaks, fragmentation, file-descriptor exhaustion, and index aging. | Load testing | `04` |
| **`Sparkplug` & `Turboshaft`** | TypeScript / JS / V8 / Browser | Respectively V8's non-optimizing 1:1 baseline compiler (Tier 2) and the new CFG-based IR infrastructure of its top-tier TurboFan compiler (Tier 4). | `Sparkplug`, `Turboshaft` | `08` |
| **`Spectre` / `Meltdown` Mitigations** | Silicon / Kernel | Mechanisms (`KPTI`, `Retpoline`, `eIBRS`, `IBPB`, `STIBP`) protecting against speculative-execution leaks at the cost of `syscall`, TLB, and indirect-call overhead. | `/sys/devices/system/cpu/vulnerabilities/` | `02` |
| **`Speed-of-light check`** | Methodology | Automatic rejection of any speedup exceeding the hardware's theoretical compute or memory-bandwidth bound. | KernelBench v0.1 | `tri-03` (Fable only) |
| **`Speedup Ratio (SR)`** | Agentic Evaluation | Model speedup divided by the expert patch's speedup (aggregated via harmonic mean; 1.0× matches the expert). | SWE-fficiency (`arXiv:2511.06090`) | `tri-03` (Fable only) |
| **`Split Load` / `Cache-Line Split`** | Microarchitecture | Unaligned load or store straddling two 64-byte cache lines (or two 4 KiB pages), requiring multiple accesses and costly recombination. | `MEM_INST_RETIRED.SPLIT_LOADS` | `02` |
| **`SPRT`** | Sequential Inference | Sequential test that stops as soon as the likelihood ratio crosses a predefined boundary. | Wald (1945) | `tri-02` (Fable only) |
| **`STABILIZER`** (vs `ASLR`) | Compiler / Runtime · Benchmark Methodology | System periodically randomizing code, stack, and heap layout to convert layout bias into zero-mean noise enabling `CLT` and ANOVA. **[V03]** Disabling `ASLR` (`setarch -R`) freezes a hidden layout bias ($\pm 5$–$15\%$); **STABILIZER** randomizes code/stack/heap to neutralize it statistically. | Curtsinger & Berger (ASPLOS 2013); Curtsinger & Berger (**ASPLOS 2013**) | `02`, `03` |
| **`Stack Unwinding` (`FP`, `DWARF`, `ORC`, `LBR`, `SFrame`)** | Profiling | Call-stack reconstruction via frame pointers, DWARF tables, kernel ORC tables, hardware LBR registers, or the compact `SFrame` format. | Linux `perf`, GNU Binutils `SFrame` | `03` |
| **`Stale Profile Matching`** | Compiler / `FDO` | Remapping an older FDO/BOLT profile onto a modified binary to mitigate drift (*Profile Staleness*). | CC 2024 (`10.1145/3640537.3641573`) | `tri-02` (Fable only) |
| **`Standby List`** | Memory / OS | Closed-file pages retained in RAM by Windows and restorable without disk I/O via soft faults; a classic trap in cold benchmarks. | Windows Memory Manager, `RAMMap` | `03` |
| `Standing` | Goodfetch-specific | Paired statistical classification (ROPE/TOST + worst-rank): `ahead`, `behind`, `equivalent`, `inconclusive`, `unreliable`. *(Avoid per `GLOSSARY.md`: `verdict`, `winner`)* | `GLOSSARY.md:867-869` | `01` |
| **Statistical horizon** | Statistics / Harness | Minimum relative difference threshold at which an adaptive harness stops sampling once the confidence interval excludes or falls inside the horizon. | Google `tachometer` *(archived `2026-09-04`)* | `05`, `reassess-02` (`T3-A03`) |
| **`Steal time`** | Kernel / Virtualization | Time during which a runnable vCPU waits for the hypervisor scheduler; invisible in a simple idle-rate metric. | `/proc/stat` | `tri-02` (Fable only) |
| **`STLF` (*Store-to-Load Forwarding*) Stall** | Microarchitecture | Penalty (~10–15 cycles) when a load partially overlaps a recent store in the *Store Buffer* and cannot be forwarded directly. | `LD_BLOCKS.STORE_FORWARD` | `02` |
| **`Stochastic equality` / `Probabilistic index`** | Ordinal Inference | $\theta = P(B > A) + \frac{1}{2}P(B = A) = \frac{1}{2}$; null hypothesis of Brunner–Munzel, strictly weaker than $F = G$ or stochastic dominance. | Brunner & Munzel (2000) | `tri-02` (Fable+Astra 2/2) |
| `strict-exclusive` / `dev-isolated` | Goodfetch-specific | Execution classes of `goodfetch-bench`: publishable (lock + quiet-host + disjoint cores) vs non-publishable local iteration. | `docs/testing/benchmarking-host-contract.md:15-22` | `01` |
| **`Strong` vs `Weak Scaling`** | Scalability | **Strong:** fixed total work as $N$ grows (Amdahl). **Weak:** fixed work per node as $N$ grows (Gustafson). | Parallel / distributed computing | `04` |
| **`Struct Padding` & `pahole`** | Memory Layout | Dead bytes inserted by the compiler to satisfy alignment; inspected via DWARF/BTF to compact data structures. | `pahole` (`dwarves`) | `03` |
| **`Subinterpreters` (PEP 684 / PEP 734)** | Python / CPython | Isolated CPython interpreters coexisting in the same process, each with its own GIL and exposed via `concurrent.interpreters` in Python 3.14. | `Subinterpreters`, PEP 684, PEP 734 | `09` |
| **`Symbol Interposition`** | ABI / Linker | ELF rule allowing a binary to override a symbol exported by a `.so`, preventing internal inlining without `-fvisibility=hidden` or `-Bsymbolic`. | ELF Spec | `02` |
| **`Symbol Ordering` (`--symbol-ordering-file`)** | Rust / LLVM / Tokio | LLD directive placing hot functions and constants on contiguous pages to speed up *cold start* and reduce iTLB pressure. | `--symbol-ordering-file` | `07` |

#### T

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`t-digest`** | Sketches | Distribution summary using adaptive centroids, mergeable, compact, and highly accurate in extreme tails (`p99`, `p99.9`). | Dunning & Ertl (2019) | `04` |
| **`Tail-calling interpreter`** | Python / CPython | Bytecode evaluation architecture (CPython 3.14+) structuring each opcode as a dedicated C function chained via tail calls (`musttail`) instead of a monolithic `switch`. | CPython / PEPs / Goodfetch (Part 09) | `09` |
| **`Task Poll Latency` & `Executor Queue Wait`** | Async Runtimes | Duration of a cooperative `poll()` and wait time between `wake` and execution; detects starvation and `blocking-on-async-thread`. | `tokio::runtime::RuntimeMetrics`, `tokio-metrics` | `03` |
| **`tc netem` & `Gilbert-Elliott` (`gemodel`)** | Network | Linux queueing discipline injecting delay (`pareto`), jitter, reordering, and correlated burst loss via a 2-state (*Good*/*Bad*) Markov model. | `man 8 tc-netem` | `03` |
| **`THP` / `mTHP`** (*Transparent / Multi-Size Huge Pages*) | Virtual Memory | Automatic promotion of 2 MiB folios (`THP`) or intermediate 16–512 KiB sizes (`mTHP`) reducing TLB misses; risks `khugepaged` latency spikes. | Linux `transhuge.rst` | `03` |
| `Time budget` | Goodfetch-specific | Maximum median (p50) of a suite or job over the last 20 runs (non-blocking alert). *(Avoid per `GLOSSARY.md`: `budget`, `timeout`)* | `GLOSSARY.md:911-913` | `01` |
| **`TLB Shootdown`** | Virtual Memory | Inter-processor interrupt (**`IPI`**) sent to other cores to flush stale TLB entries after `munmap`/`mprotect`/`MADV_DONTNEED`. | `perf stat -e tlb:tlb_flush` | `03` |
| **`TMAM` / `TMA`** (*Top-Down Microarchitecture Analysis*) | Microarchitecture · Hardware / CPU | **Intel-centric** method partitioning 100% of `Pipeline Slots` into 4 pillars (`Retiring`, `Bad Speculation`, `Frontend Bound`, `Backend Bound`) via `TOPDOWN.SLOTS` (`IA32_FIXED_CTR3`, Ice Lake+). **Never naively sum two `SMT` siblings**; on other architectures, see `AMD Zen 4/5` (`SMT Contention` / `AMD uProf`), `Arm topdown-tool`, and hybrid PMUs (`cpu_core`/`cpu_atom`). | Yasin (ISPASS 2014), `toplev`, Intel PerfMon; AMD uProf, Arm `topdown-tool` | `02`, `05`, `reassess-02` (`T2-A02`) |
| **`TOST`** (*Two One-Sided Tests*) | Statistics | Frequentist procedure statistically proving **practical equivalence** within bounds $[-\Delta_L, +\Delta_U]$ via two one-sided tests. | Lakens (2017) | `04` |
| **`Trajectory-level audit`** | Evaluation Integrity | Inspection of an agent's intermediate actions, commands, and edits to prove the absence of illegitimate shortcuts. | PERFOPT-Bench (`arXiv:2607.07744`) | `tri-03` (Astra only) |
| **`Transfer list`** | JS / IPC | List of transferable objects (`ArrayBuffer`) whose ownership moves to the receiver during structured cloning (detaching the source). | [HTML Standard](https://html.spec.whatwg.org/multipage/structured-data.html#structured-cloning) | `tri-03` (Astra only) |
| **`TSA Method`** | Methodology | *Thread State Analysis*: accounting for the time each thread spends in every OS state (`Running`, `Runnable`, `Sleeping`, `Swapping`) in descending order. | Brendan Gregg | `04` |
| **`TSC Skew`** | Silicon / SMP | Residual desynchronization of `TSC` counters across distinct cores or sockets, skewing measurements when a thread migrates. | Paoloni (Intel, 2010) | `02` |
| **`TSO` / `GSO` / `GRO` & `Loopback MTU`** | Network | Aggregation into 64 KiB super-packets and `MTU=65536` on `lo`, masking per-packet costs compared to a 1,500 B Ethernet NIC. | `ethtool -K`, `veth` pairs | `03` |
| **`tsrs`** | TypeScript | Rust port of TypeScript 7 exposing the type-checking API, offered as an option by `@ark/attest`. | `@ark/attest` docs | `tri-03` (Fable only) |
| **`TTSP`** (*Time-To-Safepoint*) | GC / Runtimes | Delay between a GC stop-the-world (`STW`) request and the moment the last application thread reaches a *safepoint*. | JVM GC logs (`-Xlog:safepoint`) | `03` |
| **`Turbolev`** | V8 | Turboshaft frontend built on Maglev's graph, progressively replacing TurboFan's Sea-of-Nodes frontend. | V8 `turbolev-frontend-pipeline.cc` | `tri-03` (Fable only) |
| **`types.UnionType`** | CPython | Object allocated at runtime by the PEP 604 union operator (`Union[A, B]`); more expensive than a static tuple in `isinstance()` on a hot path. | `_rpc.py:879` | `tri-03` (Fable only) |

#### U

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`uiCA`** | Microarchitecture / Static | High-precision parametric Intel pipeline simulator backed by `uops.info`, predicting basic-block throughput with < 1% typical error. | Abel & Reineke (ICS 2022) | `02` |
| **`Universal Scalability Law (USL)`** | Fundamental Laws | Capacity model $C(N) = \frac{N}{1 + \alpha(N-1) + \beta N(N-1)}$ capturing contention ($\alpha$), coherency ($\beta$), and retrograde scaling peak $N_{\text{peak}} = \sqrt{(1-\alpha)/\beta}$. | Neil J. Gunther (1993; 2007) | `04` |
| **`uops.info` / `nanoBench`** | Microarchitecture | Platform characterizing x86 per-operand latencies, throughput, and execution ports via kernel-mode microbenchmarks (`nanoBench`). | Abel & Reineke (ASPLOS 2019, ISPASS 2020) | `02` |
| **`USE Method`** | Methodology | Resource-oriented checklist checking **`Utilization`**, **`Saturation`**, and **`Errors`** on every hardware and software component. | Brendan Gregg | `04` |
| **`USS`** (*Unique Set Size*) | Memory / OS | Physical RAM exclusively mapped by a process (`Private_Clean + Private_Dirty`). On exit, anonymous pages are freed, but **clean private file-backed pages may remain in the kernel *page cache***. | `/proc/[pid]/smaps_rollup` | `03`, `reassess-02` (`T2-B01`) |

#### V

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`Vargha–Delaney` $\hat{A}_{12}$** | Effect Size | Non-parametric probabilistic index $\hat{A}_{12} = P(X>Y) + \frac{1}{2}P(X=Y) = (\delta + 1)/2 \in [0, 1]$ measuring departure from stochastic equality ($\hat{A}_{12} = 0.5$ does **not** imply no difference: e.g., $A = 2$ vs $B \in \{1, 3\}$ yields $\hat{A}_{12} = 0.5$). | Vargha & Delaney (2000) | `04`, `reassess-02` (`T2-C16`) |
| **`Virtual PMU event filter`** | Hypervisor / KVM | Mechanism by which KVM controls which hardware events are accessible to a guest VM. | Linux KVM API | `tri-02` (Astra only) |
| **`VmHWM`** (*High Water Mark*) | Memory / OS | Peak `RSS` value reached by a process since launch, tracked by the kernel — **officially inaccurate** on Linux (`SPLIT_RSS_COUNTING` per thread with lazy synchronization). | `/proc/[pid]/status`, `man 5 proc_pid_status` | `03`, `reassess-02` (`T2-B01`) |
| **`VSS` / `VSZ`** (*Virtual Set Size*) | Memory / OS | Total volume of virtual addresses mapped by a process, including uncommitted reservations and shared libraries. | `ps`, `/proc/[pid]/status` (`VmSize`) | `03` |

#### W

| Canonical Term | Layer / Language | Definition | Reference / Tool | Sources |
| :--- | :--- | :--- | :--- | :---: |
| **`WAF`** (*Write Amplification Factor*) | Storage | Ratio of bytes physically written to media over logical bytes written by the application (compounding WAL/B-tree, FS, and SSD FTL). | SQLite `WAL`, `fio`, `blktrace` | `03` |
| **`Wait-for Graph` (`wPerf`)** | Concurrency | Modeling of blocking dependencies (locks, queues, IPC, I/O) distinguishing root wait events from secondary waits. | Zhou et al., **wPerf** (**OSDI 2018**) | `03` |
| **Wall-clock time** | Metrology | Actual elapsed duration between start and end as perceived by the system monotonic clock; includes CPU, I/O waits, OS preemptions, and frequency drift. | `criterion.rs`, `hyperfine` | `05` |
| **`Warmup & Steady-State`** (*VM Warmup Non-Stationarity*) | Managed Runtimes · Runtime / JIT / Cache | Empirical phenomenon proving that some VMs never reach a steady state or slow down late after warmup. **[V05]** Initial phase during which CPU caches, page cache, allocators, and JIT compilers converge before representative measurements (often absent or unstable under JIT — cf. `Krun`). | Barrett et al. (**OOPSLA 2017**, `Krun`), Traini et al. (*EMSE* 2023); `JMH`, `pyperf`, `BenchmarkDotNet`, `Krun` | `03`, `05` |
| **`Wasserstein Distance`** | Statistics | Optimal-transport distance between two distributions ($\int \vert F_A(x)-F_B(x)\vert \,\mathrm{d}x$), sensitive to tails and modes; it is a **distance requiring calibration** (e.g., via permutations), with no universal power hierarchy over `KS` or `Anderson–Darling`. | Optimal transport / Statistics | `04`, `reassess-02` (`T2-C16`) |
| **`WCET` / `IPET` / `Timing Anomaly`** | Formal / Real-Time | Safe upper bound on execution time computed via abstract interpretation + `ILP` (`IPET`), complicated by anomalies where a locally faster case lengthens global execution time. | Wilhelm et al. (2008), Li & Malik (1995), `aiT`, `OTAWA` | `02` |
| **`WebSocketStream`** | Node / Undici | Stream-oriented WebSocket API with built-in backpressure (experimental). | Undici docs | `tri-03` (Fable only) |
| **`Weighted interleaving`** | Kernel / `NUMA` / `CXL` | Memory policy distributing allocations across multiple DRAM/CXL nodes according to declared weights. | Linux NUMA Memory Policy | `tri-02` (Astra only) |
| **Welch's t-test** | Statistics | Parametric test comparing the means of two samples with potentially unequal variances. | `criterion.rs`, `BenchmarkDotNet`, `dudect-bencher` | `05` |
| **`Wild Binary Segmentation (WBS)`** | CPD / CI | Extension of binary segmentation evaluating multiple random sub-intervals to detect closely spaced or opposite-sign changepoints. | Fryzlewicz (2014) | `04` |
| **`Worst-Rank Completion`** | Statistics / Timeouts | Assigning a rank strictly worse than every success to failed/timed-out trials in an ordinal test, avoiding survivorship bias without fabricating durations. Caution: in a **paired** protocol, the composite criterion leaves $\infty - \infty$ undefined when both arms fail (report failure rates separately). | Lachin (1999); non-parametric protocol | `04`, `tri-02` (`§8.1`) |
| **`WSS`** (*Working Set Size*) | Memory / OS | Volume of memory *actively* accessed over a time window $\Delta t$ (often far smaller than `RSS`). | `wss.pl`, `/proc/pid/clear_refs`, `page_idle` | `03` |

### 4.2 Governance & Harness Methodology Annex — **10 `s6` Terms** *(outside the 426 core-term count)*

*These 10 Goodfetch governance and CI harness methodology terms, proposed in the consolidated `s6` reviews (`Fable` / `Astra`), are grouped separately to preserve the strict **`328 + 98 = 426`** traceability of the core scientific glossary (§4.1).*

| Canonical Term | Layer / Domain | Definition | Reference / Tool | Origin (`s6`) |
| :--- | :--- | :--- | :--- | :---: |
| **`Advisory lock path identity`** | Harness | Two `flock` locks exclude each other only if they target the same inode. | `B01` (`session.rs`) | `s6` (Fable) |
| **`Backfill`** | CI | Targeted execution on unmeasured intermediate revisions to narrow a regression window. | Firefox Perf Sheriffing | `s6` (Astra) |
| **`Effective CPU set`** | Kernel | Online CPUs actually granted to a cgroup after parent constraints (`cpuset.cpus.effective`). | Linux `cgroup-v2` | `s6` (Astra) |
| **`Fail-open deserialization`** | Harness | Schema with optional fields and no `deny_unknown_fields` that turns a contract break into "unmeasured." | `B08` (`measured.rs`) | `s6` (Fable) |
| **`Harness alert`** | Triage | Alert whose level shift originates from the measurement apparatus or test rather than product code. | Firefox Perf Sheriffing | `s6` (Astra) |
| **`Measurement bias`** | Metrology | Systematic offset caused by the protocol or instrument, compatible with low dispersion. | LLVM Benchmarking | `s6` (Astra) |
| **`Merge debt (T3)`** | Governance | Number of merges since the last green `T3`; measures the age of the last Callgrind/DHAT proof (`ci/t3-debt.sh`). | `B12` (`25/10`) | `s6` (Fable) |
| **`Series starvation`** | `CPD` / CI | Detector remaining inactive because its partition key prevents reaching the minimum sample size (`15` points). | `N02` (`checkpoint_series.rs`) | `s6` (Fable) |
| **`Telemetry tier` / `Enforced tier`** | Governance | Register row that reports without failing (`telemetry`, `140`) or blocks (`enforced`, `52`). | `quality-register.toml` | `s6` (Fable) |
| **`Train-on-test leakage` (PGO)** | Binary / Method | Profile trained on the scenario subsequently evaluated (`HELD_OUT ⊂ TRAINING`), artificially inflating the measured gain. | `B02`, `B03` (`training.rs`) | `s6` (Fable) |

## 5. Index by Layer / Topic (`426` Core Terms)

### Microarchitecture & Binary (97 terms)

`--randomize-section-padding` · `4K Aliasing` · `AARA (Automatic Amortized Resource Analysis)` · `Algorithmic Complexity Fuzzing` · `ARM SPE (Statistical Profiling Extension)` · `AutoFDO / SampleFDO / CSSPGO` · `AVX Frequency Downclocking` · `Backend Bound` · `Bad Speculation` · `Binary Bloat` · `Branch predictor memorization` · `BRBE (Branch Record Buffer Extension)` · `BTB Aliasing` · `Call-Graph Clustering (HFSort / C3)` · `Callgrind / Cachegrind` · `CARM (Cache-Aware Roofline Model)` · `CGU (Codegen Unit)` · `CNTVCT_EL0` · `Compiler Barrier vs Hardware Memory Fence` · `Constant-Time Testing (DudeCT / Welch's $t$-test)` · `CoreSight ETM` · `CTR (Smctr/Ssctr)` · `DBI (Dynamic Binary Instrumentation)` · `DCE / LICM / Constant Folding (Dead Code Elimination)` · `Denormal / Subnormal Floats` · `DIT (PSTATE.DIT)` · `DMP (Data Memory-dependent Prefetcher)` · `DOIT / DOITM` · `DoNotOptimize / ClobberMemory / black_box` · `Drop glue` · `DSB (Decoded Stream Buffer) / μop Cache` · `DVFS / P-states / C-states` · `Empirical Big-O Inference` · `ext-TSP` · `Fault-Around` · `FileCheck / Alive2` · `Frontend Bound` · `gem5 / Sniper / ChampSim` · `Hidden test distribution` · `Hybrid PMU (cpu_core / cpu_atom)` · `IBS (Instruction-Based Sampling)` · `Intel JCC Erratum (SKX102)` · `Intel PT (Processor Trace)` · `Invariant TSC` · `IPC / CPI (Instructions Per Cycle)` · `Ithemal / BHive` · `Layout Bias / Measurement Bias` · `LBR (Last Branch Record)` · `LD_BIND_NOW / Full RELRO` · `LFENCE / CPUID / ISB` · `LLVM BOLT (Binary Optimization and Layout Tool)` · `llvm-mca / OSACA` · `LSD (Loop Stream Detector)` · `LTO (ThinLTO / Fat LTO)` · `Memory Disambiguation` · `MFS (Machine Function Splitting)` · `Micro Sequencer` · `Missed optimization testing` · `MITE (Micro-Instruction Translation Engine)` · `Monomorphization Bloat` · `Offcore / Uncore Counters` · `Operational / Arithmetic Intensity` · `Overcount (PMU)` · `Page Cache Conditioning` · `PEBS (Precise Event-Based Sampling)` · `perf_event_open(2)` · `PGO / CS-PGO (Profile-Guided Optimization)` · `Pipeline Slots` · `PLT / GOT` · `PMU (Performance Monitoring Unit)` · `Precise Distribution (PDist)` · `Profile Overfitting / Staleness` · `Propeller` · `pWCET / EVT` · `RAPL (Running Average Power Limit)` · `RDTSC / RDTSCP` · `Relational Symbolic Execution / Tainting CT` · `RELR / DT_RELR (-z pack-relative-relocs)` · `Resource potential` · `Retiring` · `Ridge Point` · `Roofline Model` · `Skid` · `SMT / Hyper-Threading Contention` · `Spectre / Meltdown Mitigations` · `Split Load / Cache-Line Split` · `STABILIZER (vs ASLR)` · `Stale Profile Matching` · `STLF (Store-to-Load Forwarding) Stall` · `Symbol Interposition` · `TMAM / TMA (Top-Down Microarchitecture Analysis)` · `Trajectory-level audit` · `TSC Skew` · `uiCA` · `uops.info / nanoBench` · `Virtual PMU event filter` · `WCET / IPET / Timing Anomaly`

### Memory & Caches (65 terms)

`3C / 4C Cache Miss Model` · `Adjacent Cache Line Prefetcher` · `AET (Average Eviction Time)` · `AoS vs SoA / AoSoA` · `Blowup Factor` · `Cache Stampede` · `Cache-line bouncing` · `Cache-Oblivious Algorithms` · `Cached codec` · `CachePadded / #[repr(align(128))]` · `cachestat(2)` · `Callgrind / Cachegrind` · `CARM (Cache-Aware Roofline Model)` · `CommitCharge (PrivateUsage)` · `Copy amplification` · `Copy-on-Write (CoW)` · `Counter Stacks` · `DAMON (Data Access MONitor)` · `DHAT (Dynamic Heap Analysis Tool)` · `Direct compaction` · `Dirty / Muzzy / Retained pages` · `DSB (Decoded Stream Buffer) / μop Cache` · `False Sharing vs True Sharing` · `Free List Sharding` · `GWP-ASan` · `HITM (Hit in Modified cacheline)` · `Hot/Cold Field Splitting` · `hugetlbfs` · `IC (Inline Cache)` · `Inline bytecode cache` · `Intel RDT (CAT / MBA)` · `KSM (Kernel Samepage Merging)` · `Memory ownership` · `Memory tiering / TPP` · `memory.current / memory.peak` · `memory.zswap.current` · `MESI / MOESI / MESIF` · `Minor vs Major Page Fault` · `MRC (Miss Ratio Curve)` · `NUMA First-Touch` · `Offcore / Uncore Counters` · `OLS Live-Heap Regression` · `Page Cache Conditioning` · `Page Coloring / Cache Coloring` · `phys_footprint` · `Power-of-2 Stride Thrashing` · `PrivateWorkingSetSize` · `PSS (Proportional Set Size)` · `Retained size` · `Reuse Distance` · `RSS (Resident Set Size)` · `S3-FIFO / SIEVE / W-TinyLFU / ARC` · `SHARDS` · `SNIA PTS & SLC-Cache Cliff` · `Split Load / Cache-Line Split` · `Standby List` · `Struct Padding & pahole` · `THP / mTHP (Transparent / Multi-Size Huge Pages)` · `TLB Shootdown` · `USS (Unique Set Size)` · `VmHWM (High Water Mark)` · `VSS / VSZ (Virtual Set Size)` · `Warmup & Steady-State (VM Warmup Non-Stationarity)` · `Weighted interleaving` · `WSS (Working Set Size)`

### OS, Kernel, I/O & Networking (77 terms)

`AoS vs SoA / AoSoA` · `AVX Frequency Downclocking` · `BBR (Bottleneck Bandwidth and RTT)` · `Blocked sample` · `cachestat(2)` · `Call-Graph Clustering (HFSort / C3)` · `Closed-Loop Generator` · `CoDel` · `CommitCharge (PrivateUsage)` · `Coordinated Omission (CO)` · `Cost contract` · `Cost shift` · `Counter Stacks` · `cpuset isolated partition` · `DAMON (Data Access MONitor)` · `Deferred user unwind` · `Direct compaction` · `DVFS / P-states / C-states` · `eBPF CO-RE (Compile Once – Run Everywhere)` · `EDP (Energy-Delay Product)` · `Energy attribution` · `ext-TSP` · `Fault-Around` · `fentry / fexit vs kprobes / uprobes` · `Fork-join queue` · `Function-level mislocalization` · `Functional unit` · `FUSE Crash / fsync Fault Injection` · `HashDoS / RandomState (SipHash 1-3)` · `HOL Blocking (Head-of-Line)` · `Host Lock / Exclusive Execution` · `HostIdentity` · `Hybrid PMU (cpu_core / cpu_atom)` · `io_uring (SQPOLL, Registered Buffers)` · `io_uring_disabled` · `KSM (Kernel Samepage Merging)` · `Layered Queueing Network (LQN)` · `LLVM BOLT (Binary Optimization and Layout Tool)` · `llvm-mca / OSACA` · `Mean Value Analysis (MVA)` · `Memory ownership` · `Memory tiering / TPP` · `memory.current / memory.peak` · `memory.zswap.current` · `Noisy neighbor` · `Open-Loop Generator (vs Closed-Loop)` · `OSR (On-Stack Replacement)` · `Page Cache Conditioning` · `Page Coloring / Cache Coloring` · `perf_event_open(2)` · `phys_footprint` · `PrivateWorkingSetSize` · `Progressive disclosure` · `PSI (Pressure Stall Information)` · `PSS (Proportional Set Size)` · `RAPL (Running Average Power Limit)` · `RSS (Resident Set Size)` · `rtla (osnoise / timerlat)` · `RUM Conjecture` · `SCI (Software Carbon Intensity)` · `SMT / Hyper-Threading Contention` · `SNIA PTS & SLC-Cache Cliff` · `Sparkplug & Turboshaft` · `Spectre / Meltdown Mitigations` · `Standby List` · `Steal time` · `Symbol Interposition` · `tc netem & Gilbert-Elliott (gemodel)` · `TOST (Two One-Sided Tests)` · `TSO / GSO / GRO & Loopback MTU` · `USS (Unique Set Size)` · `Virtual PMU event filter` · `VmHWM (High Water Mark)` · `VSS / VSZ (Virtual Set Size)` · `WAF (Write Amplification Factor)` · `Weighted interleaving` · `WSS (Working Set Size)`

### Concurrency & Runtimes (23 terms)

`AsyncContextFrame` · `Blocked sample` · `BRAVO` · `Causal Profiling (Coz / Virtual Speedups)` · `Convoy Effect / Thundering Herd / Priority Inversion` · `Critical Section Pressure` · `Cyclic GC` · `DBI (Dynamic Binary Instrumentation)` · `ELU (Event Loop Utilization) & Event-Loop Lag` · `Event-Loop Starvation (Blocking in Async)` · `False Sharing vs True Sharing` · `gc.freeze()` · `Generational GC revert` · `IC (Inline Cache)` · `LBO (Lower Bound Overhead)` · `MMU (Minimum Mutator Utilization)` · `Retained size` · `Safepoint Bias` · `STABILIZER (vs ASLR)` · `Task Poll Latency & Executor Queue Wait` · `TTSP (Time-To-Safepoint)` · `Wait-for Graph (wPerf)` · `Warmup & Steady-State (VM Warmup Non-Stationarity)`

### Methodology & Statistics (136 terms)

`A/A Calibration` · `Ablation Testing` · `Adaptive Concurrency Limits` · `Amdahl's Law` · `Anderson–Darling Test (AD)` · `ARM SPE (Statistical Profiling Extension)` · `Autocorrelation` · `Average run length (ARL)` · `Back-door adjustment` · `Backpressure` · `Bayes factor` · `BCa Bootstrap` · `Benchmarking Crimes` · `Benjamini–Hochberg (BH)` · `Benjamini–Yekutieli (BY)` · `Block Bootstrap` · `BOCPD` · `Bootstrap` · `Breakpoint / Knee-point Testing` · `Brunner–Munzel Test` · `Burst Testing` · `Cache Stampede` · `Canary Performance Analysis` · `Canary Requests` · `CDP (Chrome DevTools Protocol)` · `Change-Point Detection (CPD)` · `CKMS` · `Cliff's delta ($\delta$)` · `Cliff's delta ($\delta$) / Effect Size (CLES)` · `Closed-Loop Generator` · `CoDel` · `Cold Start vs Warm Start` · `CommitCharge (PrivateUsage)` · `Confidence sequence` · `Conformal prediction` · `Conformalized Quantile Regression (CQR)` · `Coordinated Omission (CO)` · `Cost shift` · `Counted Work` · `Covering tests` · `CUSUM` · `DDSketch` · `Declustering` · `Dropped iteration` · `Duet Benchmarking` · `e-BH` · `E-Divisive (Means)` · `e-value / e-process` · `ED-PELT` · `EDM (E-Divisive with Medians)` · `EDP (Energy-Delay Product)` · `Equal-Guarantee Parity & Same-Work Check` · `Equal-work / equal-time harmonic speedup` · `Estimand` · `False Discovery Rate (FDR)` · `Family-Wise Error Rate (FWER)` · `Fan-Out Amplification` · `Fork-join queue` · `Four Golden Signals` · `Generalized Pareto Distribution (GPD)` · `Geometric Mean (GM)` · `Goodput` · `Greenwald–Khanna (GK)` · `Group sequential test` · `Gustafson's Law` · `Harmonic Mean (HM)` · `Harrell–Davis Estimator` · `HDI (Highest Density Interval)` · `HdrHistogram (High Dynamic Range Histogram)` · `Hedged / Tied Requests` · `Hierarchical Bootstrap` · `Hodges–Lehmann Estimator` · `Holm–Bonferroni` · `Hunter / Otava E-Divisive` · `Independent state` · `Interactive response time law` · `isolcpus / nohz_full / rcu_nocbs` · `Kendall's Notation` · `Kingman's Formula (VUT)` · `KLL Sketch` · `Layered Queueing Network (LQN)` · `Little's Law` · `Load Shedding` · `Lookback z-score` · `Mann–Whitney U Test` · `Mean Value Analysis (MVA)` · `Metastable Failure` · `Method R` · `Minimum attainable p-value` · `Minimum Detectable Effect (MDE)` · `mSPRT / always-valid p-value` · `Multi-tiered regression detection` · `Online FDR` · `Open-Loop Generator (vs Closed-Loop)` · `Optional stopping` · `Oracle Verification` · `Page-Table Walk` · `Paired Benchmarking (Tango / A/B Interleaving)` · `Partial pooling` · `Pass-to-pass optimization` · `Peaks-Over-Threshold (POT)` · `PELT` · `Performance-Influence Model` · `Permutation / Randomization test` · `Pollaczek–Khinchine Formula` · `Profile Overfitting / Staleness` · `Prometheus Native Histograms` · `pWCET / EVT` · `Randomized Paired Blocks` · `RED Method` · `Relative-error rank sketch (ReqSketch)` · `Resource potential` · `Right-Censoring` · `ROPE` · `Schedule lag` · `SCI (Software Carbon Intensity)` · `SESOI` · `Shadow Traffic / Replay` · `Shift Function` · `Soak / Endurance Testing` · `Speed-of-light check` · `SPRT` · `STABILIZER (vs ASLR)` · `Statistical horizon` · `Stochastic equality / Probabilistic index` · `Strong vs Weak Scaling` · `t-digest` · `TOST (Two One-Sided Tests)` · `TSA Method` · `Universal Scalability Law (USL)` · `USE Method` · `Vargha–Delaney $\hat{A}_{12}$` · `Wasserstein Distance` · `Welch's t-test` · `Wild Binary Segmentation (WBS)` · `Worst-Rank Completion`

### OSS Tools & Industrial Case Studies (52 terms)

`Agent Skill (SKILL.md)` · `Blocked sample` · `Bootstrap` · `Canary Performance Analysis` · `Causal Profiling (Coz / Virtual Speedups)` · `Change-Point Detection (CPD)` · `Cliff's delta ($\delta$) / Effect Size (CLES)` · `Continuous Profiling` · `Coordinated Omission (CO)` · `Counted Work` · `DBI (Dynamic Binary Instrumentation)` · `DCE / LICM / Constant Folding (Dead Code Elimination)` · `Deferred user unwind` · `DHAT (Dynamic Heap Analysis Tool)` · `DST (Deterministic Simulation Testing)` · `E-Divisive (Means)` · `eBPF CO-RE (Compile Once – Run Everywhere)` · `Equal-Guarantee Parity & Same-Work Check` · `False Sharing vs True Sharing` · `fentry / fexit vs kprobes / uprobes` · `Field vs lab data` · `Flow event` · `FUSE Crash / fsync Fault Injection` · `HdrHistogram (High Dynamic Range Histogram)` · `Host Lock / Exclusive Execution` · `Instruction counting` · `Intel PT (Processor Trace)` · `IPC / CPI (Instructions Per Cycle)` · `Lookback z-score` · `Mann–Whitney U Test` · `MCP server` · `Multi-tiered regression detection` · `On-CPU / Off-CPU / Differential Flame Graphs` · `Open-Loop Generator (vs Closed-Loop)` · `Paired Benchmarking (Tango / A/B Interleaving)` · `Permutation / Randomization test` · `PGO / CS-PGO (Profile-Guided Optimization)` · `PMU (Performance Monitoring Unit)` · `Progressive disclosure` · `Prometheus Native Histograms` · `PSI (Pressure Stall Information)` · `Reference Build / Ratchet` · `RSS (Resident Set Size)` · `Safepoint Bias` · `Sandwich view` · `Shadow Traffic / Replay` · `Stack Unwinding (FP, DWARF, ORC, LBR, SFrame)` · `Statistical horizon` · `TMAM / TMA (Top-Down Microarchitecture Analysis)` · `Wall-clock time` · `Warmup & Steady-State (VM Warmup Non-Stationarity)` · `Welch's t-test`

### Rust Specialization (32 terms)

`AutoFDO / SampleFDO / CSSPGO` · `BCE (Bounds-Check Elimination)` · `Bump Allocation (bumpalo)` · `CachePadded / #[repr(align(128))]` · `Causal Profiling (Coz / Virtual Speedups)` · `CGU (Codegen Unit)` · `Constant-Time Testing (DudeCT / Welch's $t$-test)` · `Counted Work` · `DHAT (Dynamic Heap Analysis Tool)` · `DoNotOptimize / ClobberMemory / black_box` · `Drop glue` · `Event-Loop Starvation (Blocking in Async)` · `False Sharing vs True Sharing` · `foldhash` · `GlobalAlloc` · `gungraun (ex-iai-callgrind)` · `HashDoS / RandomState (SipHash 1-3)` · `Hot/Cold Splitting (#[cold])` · `large_futures (clippy::large_futures)` · `LIFO Slot (disable_lifo_slot)` · `LLVM BOLT (Binary Optimization and Layout Tool)` · `LTO (ThinLTO / Fat LTO)` · `mallocng` · `Monomorphization Bloat` · `Niche Optimization` · `noalias` · `Paired Benchmarking (Tango / A/B Interleaving)` · `PGO / CS-PGO (Profile-Guided Optimization)` · `RawValue` · `RELR / DT_RELR (-z pack-relative-relocs)` · `Slow-Unit Fuzzing` · `Symbol Ordering (--symbol-ordering-file)`

### TypeScript / V8 Specialization (36 terms)

`AsyncContextFrame` · `Backpressure` · `Boxing (HeapNumber)` · `bufferedAmount` · `CDP (Chrome DevTools Protocol)` · `CLS (Cumulative Layout Shift)` · `ConsString` · `DCE / LICM / Constant Folding (Dead Code Elimination)` · `Deoptimization (Deopt / Side Exit)` · `Dominator Tree` · `Elements Kinds` · `ELU (Event Loop Utilization) & Event-Loop Lag` · `Escape Analysis & Scalar Replacement` · `FeedbackVector` · `HdrHistogram (High Dynamic Range Histogram)` · `Hidden Class (Map / Shape)` · `IC (Inline Cache)` · `Ignition` · `INP (Interaction to Next Paint)` · `isolatedDeclarations` · `IsolateGroup` · `LCP (Largest Contentful Paint)` · `LoAF (Long Animation Frames API)` · `Maglev` · `Microtask Starvation` · `MinorMS` · `Orinoco` · `OSR (On-Stack Replacement)` · `Pointer Compression` · `SlicedString` · `SMI (Small Integer)` · `Sparkplug & Turboshaft` · `Transfer list` · `tsrs` · `Turbolev` · `WebSocketStream`

### Python / CPython Specialization (36 terms)

`__lazy_modules__` · `Adaptive specialization (PEP 659)` · `Arena (pymalloc)` · `Backpressure` · `Biased Reference Counting (BRC)` · `Buffer Protocol (PEP 3118 / PEP 688)` · `Cache-line bouncing` · `Cached codec` · `Change-Point Detection (CPD)` · `Copy volume (MB/s)` · `Copy-and-Patch JIT (PEP 744)` · `Copy-on-Write (CoW)` · `Cyclic GC` · `Deferred Reference Counting` · `Deoptimization (Deopt / Side Exit)` · `ELU (Event Loop Utilization) & Event-Loop Lag` · `Free-threaded Python (Py_GIL_DISABLED, PEP 703 / 779)` · `Free-threaded Stable ABI (abi3t)` · `gc.freeze()` · `Generational GC revert` · `GIL (Global Interpreter Lock)` · `High-watermark` · `Immortal objects (PEP 683)` · `Inline bytecode cache` · `JSON mode validation` · `Key-Sharing Dictionary (PEP 412) & PyDictValues` · `Lazy import (PEP 810)` · `Micro-ops (uops)` · `Observer effect` · `Perf trampoline (-X perf / -X perf_jit)` · `Quickening` · `Shallow size (sys.getsizeof)` · `Single-thread tax` · `Subinterpreters (PEP 684 / PEP 734)` · `Tail-calling interpreter` · `types.UnionType`

### Agentic Performance Engineering & LLM Skills (13 terms)

`Agent Skill (SKILL.md)` · `Correctness-Gated Relative Efficiency (CGRE)` · `Covering tests` · `Expert-matching patch` · `fast_p` · `Function-level mislocalization` · `Hidden test distribution` · `MCP server` · `Opt@K` · `Progressive disclosure` · `Reward hacking` · `Speedup Ratio (SR)` · `Trajectory-level audit`

### Goodfetch-Specific (16 terms)

`Cost contract` · `Counted Work` · `HostIdentity` · `Known-failure ratchet` · `Live check` · `Performance budget` · `Performance series` · `Performance target` · `Proving ground` · `Quality register` · `Shared path` · `Simulation` · `Size budget` · `Standing` · `strict-exclusive / dev-isolated` · `Time budget`

## 6. Complete, Corrected & Deduplicated Primary Bibliography (`v2`)

### 6.1 Scientific Papers & Standards (160 unique references, 116 DOIs, 39 arXiv)

> *`v2` fixes applied:* 4 identifiers corrected (`uiCA` `10.1145/3524059.3532396`, `LASER` `10.1109/HPCA.2016.7446070`, `Mashey` `10.1145/1040136.1040137`, `Holm` JSTOR `4615733`), `Barrett et al.` duplicate merged, `mimalloc` co-authors completed (`Leijen, Zorn, de Moura`), `Huang OSDI 2022` URL fixed (`/huang-lexiang`), and new `v2` primary sources added (2024–2026 science/methodology + 21 agentic performance engineering arXiv papers).

1. **Adams, R. P., & MacKay, D. J. C. (2007).** *Bayesian Online Changepoint Detection.* Technical Report / arXiv: [arXiv:0710.3742](https://arxiv.org/abs/0710.3742) — *(`V04`)*
2. **Ahmad Yasin** (2014). *"A Top-Down method for performance analysis and counters architecture"*. IEEE ISPASS 2014. DOI: [https://doi.org/10.1109/ISPASS.2014.6844459](https://doi.org/10.1109/ISPASS.2014.6844459) — *(`V02`)*
3. **Alam, M. M. U., Liu, T.-P., Zeng, G., & Muzahid, A.** (2017). *SyncPerf: Categorizing, Detecting, and Diagnosing Synchronization Performance Bugs*. EuroSys '17, ACM. DOI: [10.1145/3064176.3064186](https://doi.org/10.1145/3064176.3064186) — *(`V03`)*
4. **Aleksandar Ilic, Frederico Pratas & Leonel Sousa** (2014). *"Cache-aware Roofline model: Upgrading the loft"*. IEEE Computer Architecture Letters, 13(1). DOI: [https://doi.org/10.1109/L-CA.2013.6](https://doi.org/10.1109/L-CA.2013.6) — *(`V02`)*
5. **Amdahl, G. M. (1967).** *Validity of the Single Processor Approach to Achieving Large Scale Computing Capabilities.* AFIPS Spring Joint Computer Conference, 483–485. DOI: [10.1145/1465482.1465560](https://doi.org/10.1145/1465482.1465560) — *(`V04`)*
6. **Andreas Abel & Jan Reineke** (2019). *"uops.info: Characterizing Latency, Throughput, and Port Usage of Instructions on Intel Microarchitectures"*. ACM ASPLOS 2019. DOI: [https://doi.org/10.1145/3297858.3304062](https://doi.org/10.1145/3297858.3304062) — *(`V02`)*
7. **Andreas Abel & Jan Reineke** (2020). *"nanoBench: A Low-Overhead Tool for Running Microbenchmarks on x86 Systems"*. IEEE ISPASS 2020. DOI: [https://doi.org/10.1109/ISPASS48437.2020.00014](https://doi.org/10.1109/ISPASS48437.2020.00014) — *(`V02`)*
8. **Andreas Abel & Jan Reineke** (2022). *"uiCA: Accurate Throughput Prediction of Basic Blocks on Recent Intel Microarchitectures"*. ACM ICS 2022. DOI: [https://doi.org/10.1145/3524059.3532396](https://doi.org/10.1145/3524059.3532396) — *(`V02`)*
9. **Andy Newell & Sergey Pupyrev** (2020). *"Improved Basic Block Reordering"* (`ext-TSP`). IEEE Transactions on Computers (arXiv:1809.04676). DOI: [https://doi.org/10.1109/TC.2020.2982888](https://doi.org/10.1109/TC.2020.2982888) / [https://doi.org/10.48550/arXiv.1809.04676](https://doi.org/10.48550/arXiv.1809.04676) — *(`V02`)*
10. **Athanassoulis, M., Kester, M. S., Maas, L. M., Stoica, R., Idreos, S., Ailamaki, A., & Callaghan, M.** (2016). *Designing Access Methods: The RUM Conjecture*. EDBT 2016. DOI: [10.5441/002/edbt.2016.42](https://doi.org/10.5441/002/edbt.2016.42) | [OpenProceedings PDF](https://openproceedings.org/2016/conf/edbt/paper-42.pdf) — *(`V03`)*
11. **Axboe, J.** (2019). *Efficient IO with io_uring*. [kernel.dk/io_uring.pdf](https://kernel.dk/io_uring.pdf) — *(`V03`)*
12. **Barrett, E., Bolz-Tereick, C. F., Killick, R., Mount, S., & Tratt, L.** (2017). *Virtual Machine Warmup Blows Hot and Cold*. PACMPL, Vol. 1, OOPSLA 2017, Article 52. DOI: [10.1145/3133876](https://doi.org/10.1145/3133876) | [arXiv:1602.00602](https://arxiv.org/abs/1602.00602) | [Krun GitHub](https://github.com/softdevteam/krun) — *(`V03`, `V08`, `V09`)*
13. **Benjamini, Y., & Hochberg, Y. (1995).** *Controlling the False Discovery Rate: A Practical and Powerful Approach to Multiple Testing.* Journal of the Royal Statistical Society: Series B, 57(1), 289–300. DOI: [10.1111/j.2517-6161.1995.tb02031.x](https://doi.org/10.1111/j.2517-6161.1995.tb02031.x) — *(`V04`)*
14. **Benjamini, Y., & Yekutieli, D. (2001).** *The Control of the False Discovery Rate in Multiple Testing under Dependency.* The Annals of Statistics, 29(4), 1165–1188. DOI: [10.1214/aos/1013699998](https://doi.org/10.1214/aos/1013699998) — *(`V04`)*
15. **Berger, E. D., McKinley, K. S., Blumofe, R. D., & Wilson, P. R.** (2000). *Hoard: A Scalable Memory Allocator for Multithreaded Applications*. ASPLOS-IX, ACM. DOI: [10.1145/378993.379232](https://doi.org/10.1145/378993.379232) | [ACM DL](https://dl.acm.org/doi/10.1145/378993.379232) | [PDF UT Austin](https://www.cs.utexas.edu/users/mckinley/papers/asplos-2000.pdf) — *(`V03`)*
16. **Bronson, N., Aghayev, A., Charapko, A., & Zhu, T. (2021).** *Metastable Failures in Distributed Systems.* Proceedings of the 18th Workshop on Hot Topics in Operating Systems (HotOS '21), 221–227. DOI: [10.1145/3458336.3465286](https://doi.org/10.1145/3458336.3465286) — *(`V04`)*
17. **Brunner, E., & Munzel, U. (2000).** *The Nonparametric Behrens–Fisher Problem: Asymptotic Theory and a Small-Sample Approximation.* Biometrical Journal, 42(1), 17–25. DOI: [10.1002/(SICI)1521-4036(200001)42:1<17::AID-BIMJ17>3.0.CO;2-U](https://doi.org/10.1002/(SICI)1521-4036(200001)42:1<17::AID-BIMJ17>3.0.CO;2-U) — *(`V04`)*
18. **Bulej, L., Horký, V., Tůma, P., Farquet, F., & Prokopec, A. (2020).** *Duet Benchmarking: Improving Measurement Accuracy in the Cloud.* Proceedings of ACM/SPEC ICPE 2020, 100–107. DOI: [10.1145/3358960.3379132](https://doi.org/10.1145/3358960.3379132) — *(`V04`)*
19. **Cardwell, N., Cheng, Y., Gunn, C. S., Hassas Yeganeh, S., & Jacobson, V.** (2016 / 2017). *BBR: Congestion-Based Congestion Control*. ACM Queue 14(5) (DOI: [10.1145/3012426.3022184](https://doi.org/10.1145/3012426.3022184)) & Communications of the ACM 60(2), pp. 58–66 (DOI: [10.1145/3009824](https://doi.org/10.1145/3009824)) — *(`V03`)*
20. **Caroline Lemieux, Rohan Padhye, Koushik Sen & Dawn Song** (2018). *"PerfFuzz: Automatically Generating Pathological Inputs"*. ACM ISSTA 2018. DOI: [https://doi.org/10.1145/3213846.3213874](https://doi.org/10.1145/3213846.3213874) — *(`V02`)*
21. **Chandler Carruth** (2015). *"Tuning C++: Benchmarks, and CPUs, and Compilers! Oh My!"*. CppCon 2015. — *(`V02`)*
22. **Charith Mendis, Alex Renda, Saman Amarasinghe & Michael Carbin** (2019). *"Ithemal: Accurate, Portable and Fast Basic Block Throughput Estimation"*. ICML 2019. URL: [http://proceedings.mlr.press/v97/mendis19a.html](http://proceedings.mlr.press/v97/mendis19a.html) / [https://arxiv.org/abs/1808.07412](https://arxiv.org/abs/1808.07412) — *(`V02`)*
23. **Charlie Curtsinger & Emery D. Berger** (2013). *"STABILIZER: Statistically Sound Performance Evaluation"*. ACM ASPLOS 2013. DOI: [https://doi.org/10.1145/2451116.2451141](https://doi.org/10.1145/2451116.2451141) — *(`V02`, `V03`)*
24. **Cheng, P., & Blelloch, G. E.** (2001). *A Parallel, Real-Time Garbage Collector* (Minimum Mutator Utilization — MMU). PLDI '01, ACM. DOI: [10.1145/378795.378823](https://doi.org/10.1145/378795.378823) | [PDF CMU](https://www.cs.cmu.edu/~guyb/papers/CB01.pdf) — *(`V03`)*
25. **Citron, D., Hurani, A., & Gnadrey, A. (2006).** *The Harmonic or Geometric Mean: Does it Really Matter?* ACM SIGARCH Computer Architecture News, 34(4), 18–25. DOI: [10.1145/1186736.1186738](https://doi.org/10.1145/1186736.1186738) — *(`V04`)*
26. **Cliff, N. (1993).** *Dominance Statistics: Ordinal Analyses to Answer Ordinal Questions.* Psychological Bulletin, 114(3), 494–509. DOI: [10.1037/0033-2909.114.3.494](https://doi.org/10.1037/0033-2909.114.3.494) — *(`V04`)*
27. **Cormode, G., Korn, F., Muthukrishnan, S., & Srivastava, D. (2005).** *Effective Computation of Biased Quantiles over Data Streams.* Proceedings of the 21st IEEE International Conference on Data Engineering (ICDE '05), 20–31. DOI: [10.1109/ICDE.2005.55](https://doi.org/10.1109/ICDE.2005.55) — *(`V04`)*
28. **Curtsinger, C., & Berger, E. D.** (2015). *Coz: Finding Code that Counts with Causal Profiling*. SOSP '15, ACM. DOI: [10.1145/2815400.2815409](https://doi.org/10.1145/2815400.2815409) | [arXiv:1608.03676](https://doi.org/10.48550/arXiv.1608.03676) — *(`V03`)*
29. **Daly, D. (2021).** *Creating a Virtuous Cycle in Performance Testing at MongoDB.* Proceedings of ACM/SPEC ICPE 2021. DOI: [10.1145/3427921.3450234](https://doi.org/10.1145/3427921.3450234) — *(`V04`)*
30. **Daly, D., Brown, W., Ingo, H., O'Leary, J., & Bradford, D. (2020).** *The Use of Change Point Detection to Identify Software Performance Regressions in a Continuous Integration System.* Proceedings of ACM/SPEC ICPE 2020. DOI: [10.1145/3358960.3375791](https://doi.org/10.1145/3358960.3375791) — *(`V04`)*
31. **David, F., Thomas, G., Lawall, J., & Muller, G.** (2014). *Continuously Measuring Critical Section Pressure with the Free-Lunch Profiler*. OOPSLA '14, ACM. DOI: [10.1145/2660193.2660210](https://doi.org/10.1145/2660193.2660210) — *(`V03`)*
32. **David, T., Guerraoui, R., & Trigonakis, V.** (2013). *Everything You Always Wanted to Know About Synchronization but Were Afraid to Ask*. SOSP '13, ACM. DOI: [10.1145/2517349.2522714](https://doi.org/10.1145/2517349.2522714) — *(`V03`)*
33. **Dean, J., & Barroso, L. A. (2013).** *The Tail at Scale.* Communications of the ACM, 56(2), 74–80. DOI: [10.1145/2408776.2408794](https://doi.org/10.1145/2408776.2408794) — *(`V04`)*
34. **Dunning, T., & Ertl, O. (2019).** *Computing Extremely Accurate Quantiles Using t-Digests.* arXiv preprint: [arXiv:1902.04023](https://arxiv.org/abs/1902.04023) — *(`V04`)*
35. **Einziger, G., Friedman, R., & Manes, B.** (2017). *TinyLFU: A Highly Efficient Cache Admission Policy*. ACM Transactions on Storage, 13(4), Article 34. DOI: [10.1145/3149371](https://doi.org/10.1145/3149371) | [arXiv:1512.00727](https://arxiv.org/abs/1512.00727) — *(`V03`)*
36. **Emery D. Berger, Sam Stern, Juan Altmayer Pizzorno (2023)**, *"Triangulating Python Performance Issues with Scalene"*, **17th USENIX Symposium on Operating Systems Design and Implementation (OSDI '23)** — Jay Lepreau Best Paper Award : https://www.usenix.org/conference/osdi23/presentation/berger — *(`V09`)*
37. **Fleming, P. J., & Wallace, J. J. (1986).** *How Not to Lie with Statistics: The Correct Way to Summarize Benchmark Results.* Communications of the ACM, 29(3), 218–221. DOI: [10.1145/5666.5673](https://doi.org/10.1145/5666.5673) — *(`V04`)*
38. **Frigo, M., Leiserson, C. E., Prokop, H., & Ramachandran, S.** (1999). *Cache-Oblivious Algorithms*. FOCS 1999, IEEE, pp. 285–297. DOI: [10.1109/SFCS.1999.814600](https://doi.org/10.1109/SFCS.1999.814600) | [IEEE Xplore](https://ieeexplore.ieee.org/document/814600) (version revue ACM TALG 2012 : [10.1145/2071379.2071383](https://doi.org/10.1145/2071379.2071383)) — *(`V03`)*
39. **Fryzlewicz, P. (2014).** *Wild Binary Segmentation for Multiple Change-Point Detection.* The Annals of Statistics, 42(6), 2243–2281. DOI: [10.1214/14-AOS1245](https://doi.org/10.1214/14-AOS1245) — *(`V04`)*
40. **Gabriele Paoloni** (2010). *"How to Benchmark Code Execution Times on Intel IA-32 and IA-64 Instruction Set Architectures"*. Intel White Paper, Document Number `324264-001`. — *(`V02`)*
41. **Georges, A., Buytaert, D., & Eeckhout, L. (2007).** *Statistically Rigorous Java Performance Evaluation.* Proceedings of OOPSLA '07 (OOPSLA 10-Year Most Influential Paper Award 2017). DOI: [10.1145/1297027.1297033](https://doi.org/10.1145/1297027.1297033) — *(`V04`)*
42. **Gonzalez, R., & Horowitz, M. (1996).** *Energy Dissipation in General Purpose Microprocessors.* IEEE Journal of Solid-State Circuits, 31(9), 1277–1284. DOI: [10.1109/4.535411](https://doi.org/10.1109/4.535411) — *(`V04`)*
43. **Greenwald, M., & Khanna, S. (2001).** *Space-Efficient Online Computation of Quantile Summaries.* Proceedings of ACM SIGMOD 2001, 58–66. DOI: [10.1145/375663.375670](https://doi.org/10.1145/375663.375670) — *(`V04`)*
44. **Gregg, B.** (2016). *The Flame Graph*. Communications of the ACM, 59(6), 48–57. DOI: [10.1145/2909476](https://doi.org/10.1145/2909476) | [CACM](https://cacm.acm.org/magazines/2016/6/202665-the-flame-graph/abstract) — *(`V03`)*
45. **Guilherme Ottoni & Bertrand Maher** (2017). *"Optimizing Function Placement for Large-Scale Data-Center Applications"* (`HFSort` / `C3`). IEEE/ACM CGO 2017. DOI: [https://doi.org/10.1109/CGO.2017.7863743](https://doi.org/10.1109/CGO.2017.7863743) — *(`V02`)*
46. **Gustafson, J. L. (1988).** *Reevaluating Amdahl's Law.* Communications of the ACM, 31(5), 532–533. DOI: [10.1145/42411.42415](https://doi.org/10.1145/42411.42415) — *(`V04`)*
47. **Han Shen, Krzysztof Pszeniczny, Rahman Lavaee, Snehasish Kumar, Sriraman Tallam & Xinliang David Li** (2023). *"Propeller: A Profile Guided, Relinking Optimizer for Warehouse-Scale Applications"*. ACM ASPLOS 2023. DOI: [https://doi.org/10.1145/3575693.3575727](https://doi.org/10.1145/3575693.3575727) — *(`V02`)*
48. **Haoran Xu & Fredrik Kjolstad (2021)**, *"Copy-and-Patch Compilation: A Fast Compilation Algorithm for High-Level Languages and Bytecode"*, **OOPSLA 2021** (`arXiv:2011.13127`) : https://arxiv.org/abs/2011.13127 — *(`V09`)*
49. **Harrell, F. E., & Davis, C. E. (1982).** *A New Distribution-Free Quantile Estimator.* Biometrika, 69(3), 635–640. DOI: [10.1093/biomet/69.3.635](https://doi.org/10.1093/biomet/69.3.635) — *(`V04`)*
50. **Hill, M. D., & Smith, A. J.** (1989). *Evaluating Associativity in CPU Caches*. IEEE Transactions on Computers, 38(12), 1612–1630. DOI: [10.1109/12.40842](https://doi.org/10.1109/12.40842) — *(`V03`)*
51. **Hodges, J. L., & Lehmann, E. L. (1963).** *Estimates of Location Based on Rank Tests.* The Annals of Mathematical Statistics, 34(2), 598–611. DOI: [10.1214/aoms/1177704172](https://doi.org/10.1214/aoms/1177704172) — *(`V04`)*
52. **Hoefler, T., & Belli, R. (2015).** *Scientific Benchmarking of Parallel Computing Systems: Twelve Ways to Tell the Masses when Reporting Performance Results.* Proceedings of SC '15. DOI: [10.1145/2807591.2807644](https://doi.org/10.1145/2807591.2807644) — *(`V04`)*
53. **Holm, S. (1979).** *A Simple Sequentially Rejective Multiple Test Procedure.* Scandinavian Journal of Statistics, 6(2), 65–70. JSTOR : [https://www.jstor.org/stable/4615733](https://www.jstor.org/stable/4615733) — *(`V04`)*
54. **Hu, X., Wang, X., Zhou, L., Luo, Y., Ding, C., & Wang, Z.** (2016). *Kinetic Modeling of Data Eviction in Cache*. USENIX ATC '16. [USENIX ATC '16](https://www.usenix.org/conference/atc16/technical-sessions/presentation/hu) — *(`V03`)*
55. **Huang, L., Magnusson, M., Bangalore Muralikrishna, A., Estyak, S., Isaacs, R., Aghayev, A., Zhu, T., & Charapko, A. (2022).** *Metastable Failures in the Wild.* Proceedings of the 16th USENIX Symposium on Operating Systems Design and Implementation (OSDI '22). URL: [usenix.org/conference/osdi22/presentation/huang-lexiang](https://www.usenix.org/conference/osdi22/presentation/huang-lexiang) — *(`V04`)*
56. **James, N. A., Kejariwal, A., & Matteson, D. S. (2014).** *Leveraging Cloud Data to Mitigate User Experience from "Breaking Bad".* arXiv: [arXiv:1411.7955](https://arxiv.org/abs/1411.7955) (algorithme EDM / Twitter `BreakoutDetection`) — *(`V04`)*
57. **Jan Wichelmann, Ahmad Moghimi, Thomas Eisenbarth & Berk Sunar** (2018). *"MicroWalk: A Framework for Finding Side Channels in Binaries"*. ACM ACSAC 2018. DOI: [https://doi.org/10.1145/3274694.3274741](https://doi.org/10.1145/3274694.3274741) — *(`V02`)*
58. **Jiayi Wei, Jia Chen, Yu Feng, Kostas Ferles & Isil Dillig** (2018). *"Singularity: Pattern Fuzzing for Worst Case Complexity"*. ACM ESEC/FSE 2018. DOI: [https://doi.org/10.1145/3236024.3236039](https://doi.org/10.1145/3236024.3236039) — *(`V02`)*
59. **José Bacelar Almeida, Manuel Barbosa, Gilles Barthe, François Dupressoir & Michael Emmi** (2016). *"Verifying Constant-Time Implementations"* (`ct-verif`). 25th USENIX Security Symposium 2016. — *(`V02`)*
60. **Kalibera, T., & Jones, R. (2013).** *Rigorous Benchmarking in Reasonable Time.* Proceedings of ACM SIGPLAN ISMM 2013. DOI: [10.1145/2464157.2464160](https://doi.org/10.1145/2464157.2464160) — *(`V04`)*
61. **Kalibera, T., & Jones, R. (2020).** *Quantifying Performance Changes with Effect Size Confidence Intervals.* arXiv: [arXiv:2007.10899](https://arxiv.org/abs/2007.10899) — *(`V04`)*
62. **Karnin, Z., Lang, K., & Liberty, E. (2016).** *Optimal Quantile Approximation in Streams.* Proceedings of the 57th IEEE Symposium on Foundations of Computer Science (FOCS 2016). arXiv: [arXiv:1603.05346](https://arxiv.org/abs/1603.05346) — *(`V04`)*
63. **Killick, R., Fearnhead, P., & Eckley, I. A. (2012).** *Optimal Detection of Changepoints With a Linear Computational Cost.* Journal of the American Statistical Association (JASA), 107(500), 1590–1598. DOI: [10.1080/01621459.2012.737745](https://doi.org/10.1080/01621459.2012.737745) | arXiv: [arXiv:1101.1438](https://arxiv.org/abs/1101.1438) — *(`V04`)*
64. **Kingman, J. F. C. (1961).** *The single server queue in heavy traffic.* Mathematical Proceedings of the Cambridge Philosophical Society, 57(4), 902–904. DOI: [10.1017/S0305004100036094](https://doi.org/10.1017/S0305004100036094) — *(`V04`)*
65. **Kruschke, J. K. (2018).** *Rejecting or Accepting Parameter Values in Bayesian Estimation.* Advances in Methods and Practices in Psychological Science, 1(2), 270–280. DOI: [10.1177/2515245918771304](https://doi.org/10.1177/2515245918771304) — *(`V04`)*
66. **Lakens, D. (2017).** *Equivalence Tests: A Practical Primer for $t$ Tests, Correlations, and Meta-Analyses.* Social Psychological and Personality Science, 8(4), 355–362. DOI: [10.1177/1948550617697177](https://doi.org/10.1177/1948550617697177) — *(`V04`)*
67. **Leijen, D., Zorn, B., & de Moura, L.** (2019). *Mimalloc: Free List Sharding in Action*. APLAS 2019 / Microsoft Research. [Microsoft Research Publication](https://www.microsoft.com/en-us/research/publication/mimalloc-free-list-sharding-in-action/) | [Springer](https://link.springer.com/chapter/10.1007/978-3-030-34175-6_13) — *(`V03`)*
68. **Lesly-Ann Daniel, Sébastien Bardin & Tamara Rezk** (2020). *"BINSEC/REL: Efficient Relational Symbolic Execution for Constant-Time at Binary-Level"*. IEEE S&P 2020. DOI: [https://doi.org/10.1109/SP40000.2020.00074](https://doi.org/10.1109/SP40000.2020.00074) — *(`V02`)*
69. **Liliana Cucu-Grosjean et al.** (2012). *"Measurement-Based Probabilistic Timing Analysis for Multi-path Programs"* (`pWCET` / `EVT`). IEEE ECRTS 2012. DOI: [https://doi.org/10.1109/ECRTS.2012.31](https://doi.org/10.1109/ECRTS.2012.31) — *(`V02`)*
70. **Little, J. D. C. (1961).** *A Proof for the Queuing Formula: $L = \lambda W$.* Operations Research, 9(3), 383–387. DOI: [10.1287/opre.9.3.383](https://doi.org/10.1287/opre.9.3.383) — *(`V04`)*
71. **Liu, T., & Berger, E. D.** (2011). *SHERIFF: Precise Detection and Automatic Mitigation of False Sharing*. OOPSLA '11, ACM, pp. 3–18. DOI: [10.1145/2048066.2048070](https://doi.org/10.1145/2048066.2048070) | [ACM DL](https://dl.acm.org/doi/10.1145/2048066.2048070) — *(`V03`)*
72. **Liu, T., & Liu, X.** (2016). *Cheetah: Detecting False Sharing Efficiently and Effectively*. CGO '16, ACM. DOI: [10.1145/2854038.2854039](https://doi.org/10.1145/2854038.2854039) | [ACM DL](https://dl.acm.org/doi/10.1145/2854038.2854039) — *(`V03`)*
73. **Liu, T., Tian, C., Hu, Z., & Berger, E. D.** (2014). *PREDATOR: Predictive False Sharing Detection*. PPoPP 2014, ACM. DOI: [10.1145/2555243.2555260](https://doi.org/10.1145/2555243.2555260) | [ACM DL](https://dl.acm.org/doi/10.1145/2555243.2555260) — *(`V03`)*
74. **Liétar, P., Butler, T., Clebsch, S., Drossopoulou, S., Franco, J., Parkinson, M. J., Shamis, A., Wintersteiger, C. M., & Chisnall, D.** (2019). *snmalloc: A Message Passing Allocator*. ISMM 2019, ACM. DOI: [10.1145/3315573.3329980](https://doi.org/10.1145/3315573.3329980) | [ACM DL](https://dl.acm.org/doi/10.1145/3315573.3329980) — *(`V03`)*
75. **Luo, L., Sriraman, A., Fugate, B., Hu, S., Pokam, G., Newburn, C. J., & Devietti, J.** (2016). *LASER: Light, Accurate Sharing dEtection and Repair*. HPCA 2016, IEEE. DOI: [10.1109/HPCA.2016.7446070](https://doi.org/10.1109/HPCA.2016.7446070) | [IEEE Xplore](https://ieeexplore.ieee.org/document/7446070) — *(`V03`)*
76. **Martin Dunsche, Marcel Maehren, Nurullah Erinola, Robert Merget, Nicolai Bissantz, Juraj Somorovsky & Jörg Schwenk** (2024). *"With Great Power Come Great Side Channels: Statistical Timing Side-Channel Analyses with Bounded Type-1 Errors"* (`RTLF`). 33rd USENIX Security Symposium 2024. Artifact DOI: [https://doi.org/10.5281/zenodo.10817685](https://doi.org/10.5281/zenodo.10817685) — *(`V02`)*
77. **Martin Dunsche, Patrick Bastian, Marcel Maehren, Nurullah Erinola, Robert Merget, Nicolai Bissantz, Holger Dette & Jörg Schwenk** (2025/2026). *"SILENT: A New Lens on Statistics in Software Timing Side Channels"*. arXiv / ESORICS. DOI: [https://doi.org/10.48550/arXiv.2504.19821](https://doi.org/10.48550/arXiv.2504.19821) / [https://doi.org/10.1007/978-3-032-38692-2_1](https://doi.org/10.1007/978-3-032-38692-2_1) — *(`V02`)*
78. **Mashey, J. R. (2004).** *War of the Benchmark Means: Time for a Truce.* ACM SIGARCH Computer Architecture News, 32(4), 1–14. DOI: [10.1145/1040136.1040137](https://doi.org/10.1145/1040136.1040137) — *(`V04`)*
79. **Masson, C., Rim, J. E., & Lee, H. K. (2019).** *DDSketch: A Fast and Fully-Mergeable Quantile Sketch with Relative-Error Guarantees.* Proceedings of the VLDB Endowment (PVLDB), 12(12), 2195–2205. DOI: [10.14778/3352063.3352135](https://doi.org/10.14778/3352063.3352135) | arXiv: [arXiv:1908.10693](https://arxiv.org/abs/1908.10693) — *(`V04`)*
80. **Matteson, D. S., & James, N. A. (2014).** *A Nonparametric Approach for Multiple Change Point Analysis of Multivariate Data.* Journal of the American Statistical Association (JASA), 109(505), 334–345. DOI: [10.1080/01621459.2013.849605](https://doi.org/10.1080/01621459.2013.849605) — *(`V04`)*
81. **Mattson, R. L., Gecsei, J., Slutz, D. R., & Traiger, I. L.** (1970). *Evaluation techniques for storage hierarchies*. IBM Systems Journal, 9(2), 78–117. DOI: [10.1147/sj.92.0078](https://doi.org/10.1147/sj.92.0078) — *(`V03`)*
82. **Maxim Panchenko, Rafael Auler, Bill Nell & Guilherme Ottoni** (2019). *"BOLT: A Practical Binary Optimizer for Data Centers and Beyond"*. IEEE/ACM CGO 2019. DOI: [https://doi.org/10.1109/CGO.2019.8661201](https://doi.org/10.1109/CGO.2019.8661201) — *(`V02`)*
83. **Megiddo, N., & Modha, D. S.** (2003). *ARC: A Self-Tuning, Low Overhead Replacement Cache*. USENIX FAST '03. [USENIX FAST '03](https://www.usenix.org/conference/fast-03/arc-self-tuning-low-overhead-replacement-cache) — *(`V03`)*
84. **Mytkowicz, T., Diwan, A., Hauswirth, M., & Sweeney, P. F.** (2010). *Evaluating the Accuracy of Java Profilers*. PLDI '10, ACM. DOI: [10.1145/1806596.1806618](https://doi.org/10.1145/1806596.1806618) | [ACM DL](https://dl.acm.org/doi/10.1145/1806596.1806618) — *(`V03`)*
85. **Nichols, K., & Jacobson, V. (2012).** *Controlling Queue Delay.* Communications of the ACM, 55(7), 42–50 / ACM Queue, 10(5). DOI: [10.1145/2209249.2209264](https://doi.org/10.1145/2209249.2209264) / [10.1145/2208917.2209336](https://doi.org/10.1145/2208917.2209336) — *(`V04`)*
86. **Nuno P. Lopes, Juneyoung Lee, Chung-Kil Hur, Zhengyang Liu & John Regehr** (2021). *"Alive2: Bounded Translation Validation for LLVM"*. ACM PLDI 2021. DOI: [https://doi.org/10.1145/3453483.3454030](https://doi.org/10.1145/3453483.3454030) — *(`V02`)*
87. **Oscar Reparaz, Josep Balasch & Ingrid Verbauwhede** (2017). *"Dude, is my code constant time?"* (`dudect`). IEEE DATE 2017. DOI: [https://doi.org/10.23919/DATE.2017.7927267](https://doi.org/10.23919/DATE.2017.7927267) — *(`V02`)*
88. **Reinhard Wilhelm et al.** (2008). *"The Worst-Case Execution-Time Problem—Overview of Methods and Survey of Tools"*. ACM TECS, 7(3), Art. 36. DOI: [https://doi.org/10.1145/1347375.1347389](https://doi.org/10.1145/1347375.1347389) — *(`V02`)*
89. **Robert O'Callahan et al.** (2017). *"Engineering Record and Replay for Deployability"* (`rr`). USENIX ATC 2017. Official site: [https://rr-project.org](https://rr-project.org) — *(`V02`)*
90. **Samuel Williams, Andrew Waterman & David Patterson** (2009). *"Roofline: An Insightful Visual Performance Model for Multicore Architectures"*. Communications of the ACM, 52(4). DOI: [https://doi.org/10.1145/1498765.1498785](https://doi.org/10.1145/1498765.1498785) — *(`V02`)*
91. **Schroeder, B., Wierman, A., & Harchol-Balter, M. (2006).** *Open versus Closed: A Cautionary Tale.* Proceedings of the 3rd USENIX Symposium on Networked Systems Design and Implementation (NSDI '06). URL: [usenix.org/legacy/events/nsdi06](https://www.usenix.org/legacy/events/nsdi06/) — *(`V04`)*
92. **Scott A. Crosby & Dan S. Wallach** (2003). *"Denial of Service via Algorithmic Complexity Attacks"*. USENIX Security Symposium 2003. — *(`V02`)*
93. **Siegmund, N., Grebhahn, A., Apel, S., & Kästner, C. (2015).** *Performance-Influence Models for Highly Configurable Systems.* Proceedings of ACM ESEC/FSE 2015, 284–294. DOI: [10.1145/2786805.2786845](https://doi.org/10.1145/2786805.2786845) — *(`V04`)*
94. **Simon F. Goldsmith, Alex Aiken & Daniel S. Wilkerson** (2007). *"Measuring Empirical Computational Complexity"* (`trend-prof`). ACM ESEC/FSE 2007. DOI: [https://doi.org/10.1145/1287624.1287681](https://doi.org/10.1145/1287624.1287681) — *(`V02`)*
95. **Smith, J. E. (1988).** *Characterizing Computer Performance with a Single Number.* Communications of the ACM, 31(10), 1202–1206. DOI: [10.1145/63039.63043](https://doi.org/10.1145/63039.63043) — *(`V04`)*
96. **Theofilos Petsios, Jason Zhao, Angelos D. Keromytis & Suman Jana** (2017). *"SlowFuzz: Automated Domain-Independent Detection of Algorithmic Complexity Vulnerabilities"*. ACM CCS 2017. DOI: [https://doi.org/10.1145/3133956.3134073](https://doi.org/10.1145/3133956.3134073) — *(`V02`)*
97. **Todd Mytkowicz, Amer Diwan, Matthias Hauswirth & Peter F. Sweeney** (2009). *"Producing Wrong Data Without Doing Anything Obviously Wrong!"*. ACM ASPLOS 2009. DOI: [https://doi.org/10.1145/1508244.1508275](https://doi.org/10.1145/1508244.1508275) — *(`V02`)*
98. **Traeger, A., Zadok, E., Joukov, N., & Wright, C. P. (2008).** *A Nine Year Study of File System and Storage Benchmarking.* ACM Transactions on Storage (TOS), 4(2), Article 5. DOI: [10.1145/1367829.1367831](https://doi.org/10.1145/1367829.1367831) — *(`V04`)*
99. **Traini, L., Cortellessa, V., Di Pompeo, D., & Tucci, M.** (2023, online Nov. 2022). *Towards effective assessment of steady state performance in Java software: Are we there yet?*. Empirical Software Engineering, 28, Article 13. DOI: [10.1007/s10664-022-10247-x](https://doi.org/10.1007/s10664-022-10247-x) | [arXiv:2209.15369](https://arxiv.org/abs/2209.15369) — *(`V03`)*
100. **van der Kouwe, E., Heiser, G., Andriesse, D., Bos, H., & Giuffrida, C. (2019).** *SoK: Benchmarking Flaws in Systems Security.* Proceedings of the IEEE European Symposium on Security and Privacy (EuroS&P 2019). DOI: [10.1109/EuroSP.2019.00031](https://doi.org/10.1109/EuroSP.2019.00031) — *(`V04`)*
101. **Vargha, A., & Delaney, H. D. (2000).** *A Critique and Improvement of the CL Common Language Effect Size Statistics of McGraw and Wong.* Journal of Educational and Behavioral Statistics, 25(2), 101–132. DOI: [10.3102/10769986025002101](https://doi.org/10.3102/10769986025002101) — *(`V04`)*
102. **Vincent M. Weaver, Dan Terpstra & Shirley Moore** (2013). *"Non-Determinism and Overcount on Modern Hardware Performance Counter Implementations"*. IEEE ISPASS 2013. DOI: [https://doi.org/10.1109/ISPASS.2013.6557172](https://doi.org/10.1109/ISPASS.2013.6557172) — *(`V02`)*
103. **Waldspurger, C. A., Park, N., Garthwaite, A., & Ahmad, I.** (2015). *Efficient MRC Construction with SHARDS*. USENIX FAST '15. [USENIX FAST '15](https://www.usenix.org/conference/fast15/technical-sessions/presentation/waldspurger) — *(`V03`)*
104. **William Blair et al.** (2020). *"HotFuzz: Discovering Algorithmic Denial-of-Service Vulnerabilities Through Guided Micro-Fuzzing"*. NDSS 2020. DOI: [https://doi.org/10.14722/ndss.2020.24415](https://doi.org/10.14722/ndss.2020.24415) — *(`V02`)*
105. **Wires, J., Ingram, S., Drudi, Z., Harvey, N. J. A., & Warfield, A.** (2014). *Characterizing Storage Workloads with Counter Stacks*. USENIX OSDI '14. [USENIX OSDI '14](https://www.usenix.org/conference/osdi14/technical-sessions/presentation/wires) — *(`V03`)*
106. **Yang, J., Zhang, Y., Qiu, Z., Yue, Y., & Rashmi, K. V.** (2023). *FIFO Queues are All You Need for Cache Eviction* (S3-FIFO). SOSP '23, ACM. DOI: [10.1145/3600006.3613147](https://doi.org/10.1145/3600006.3613147) | [ACM DL](https://dl.acm.org/doi/10.1145/3600006.3613147) — *(`V03`)*
107. **Yau-Tsun Steven Li & Sharad Malik** (1995). *"Performance Analysis of Embedded Software Using Implicit Path Enumeration"* (`IPET`). ACM LCTES/DAC 1995. DOI: [https://doi.org/10.1145/216633.216666](https://doi.org/10.1145/216633.216666) / [https://doi.org/10.1145/217474.217570](https://doi.org/10.1145/217474.217570) — *(`V02`)*
108. **Yishen Chen, Ajay Brahmakshatriya, Charith Mendis et al.** (2019). *"BHive: A Benchmark Suite and Measurement Framework for Validating x86-64 Basic Block Performance Models"*. IEEE IISWC 2019. DOI: [https://doi.org/10.1109/IISWC47752.2019.9042166](https://doi.org/10.1109/IISWC47752.2019.9042166) — *(`V02`)*
109. **Zhang, Y., Yang, J., Yue, Y., Vigfusson, Y., & Rashmi, K. V.** (2024). *SIEVE is Simpler than LRU: an Efficient Turn-Key Eviction Algorithm for Web Caches*. USENIX NSDI '24. [USENIX NSDI '24](https://www.usenix.org/conference/nsdi24/presentation/zhang-yazhuo) — *(`V03`)*
110. **Zhou, F., Gan, Y., Ma, S., & Wang, Y.** (2018). *wPerf: Generic Off-CPU Analysis to Identify Bottleneck Waiting Events*. USENIX OSDI '18. [USENIX OSDI '18](https://www.usenix.org/conference/osdi18/presentation/zhou) | [PDF](https://www.usenix.org/system/files/osdi18-zhou.pdf) | [GitHub OSUSysLab/wPerf](https://github.com/OSUSysLab/wPerf) — *(`V03`)*
111. **Beyer, D., Löwe, S., & Wendler, P.** (2019). *Reliable Benchmarking: Requirements and Solutions (BenchExec)*. STTT 21(1), 1–29. DOI: [10.1007/s10009-017-0469-y](https://doi.org/10.1007/s10009-017-0469-y) — *(`v2` `tri-03`)*
112. **Brunner, E., & Munzel, U.** (2000). *The Nonparametric Behrens–Fisher Problem: Asymptotic Theory and a Small-Sample Approximation*. Biometrical Journal, 42(1), 17–25. — *(`v2` `tri-02`)*
113. **Cormode, G., Karnin, Z., Liberty, E., Thaler, J., & Veselý, P.** (2021). *Relative Error Streaming Quantiles (ReqSketch)*. ACM PODS 2021. DOI: [10.1145/3452021.3458323](https://doi.org/10.1145/3452021.3458323) — *(`v2` `tri-02`)*
114. **Dice, D., & Kogan, A.** (2019). *BRAVO — Biased Locking for Reader-Writer Locks*. USENIX ATC '19. — *(`v2` `tri-02`)*
115. **Eeckhout, L.** (2024). *The Case for Equal-Work and Equal-Time Harmonic Speedup*. IEEE Computer Architecture Letters (CAL), 23(1). DOI: [10.1109/LCA.2024.3361925](https://doi.org/10.1109/LCA.2024.3361925) — *(`v2` `tri-02`)*
116. **Fleming, M., et al.** (2023/2025). *Apache Otava (ex-Hunter): Change Point Detection for Continuous Performance Engineering*. ACM ICPE 2023 & arXiv: [arXiv:2505.06758](https://arxiv.org/abs/2505.06758) — *(`v2` `tri-02`)*
117. **Hoffmann, J., & Jost, S.** (2022). *Two Decades of Automatic Amortized Resource Analysis (AARA / RaML)*. Mathematical Structures in Computer Science. DOI: [10.1017/S0960129521000487](https://doi.org/10.1017/S0960129521000487) — *(`v2` `tri-02`)*
118. **Horowitz, M., Indermaur, T., & Gonzalez, R.** (1994). *Low-Power Digital Design (Energy-Delay Product)*. IEEE Symposium on Low Power Electronics (LPE '94). DOI: [10.1109/LPE.1994.573184](https://doi.org/10.1109/LPE.1994.573184) — *(`v2` `tri-02`)*
119. **Howard, S. R., Ramdas, A., McAuliffe, J., & Sekhon, J.** (2021). *Time-Uniform, Nonparametric, Nonasymptotic Confidence Sequences*. Annals of Statistics, 49(2), 1055–1080. DOI: [10.1214/20-AOS1991](https://doi.org/10.1214/20-AOS1991) — *(`v2` `tri-02`)*
120. **Jahns, M., et al.** (2026). *Conformal Prediction for Performance Interval Estimation*. IEEE/ACM ASE 2026. DOI: [10.1145/3832783.3837425](https://doi.org/10.1145/3832783.3837425) — *(`v2` `tri-02`)*
121. **Johari, R., Koomen, P., Pekelis, L., & Walsh, D.** (2022). *Always Valid Inference: Continuous Monitoring of A/B Tests (mSPRT)*. Operations Research, 70(3). DOI: [10.1287/opre.2021.2135](https://doi.org/10.1287/opre.2021.2135) — *(`v2` `tri-02`)*
122. **Lategan, J.** (2026). *Multi-Tiered Performance Regression Detection at CockroachDB*. ACM DBTest '26. DOI: [10.1145/3810991.3811636](https://doi.org/10.1145/3810991.3811636) — *(`v2` `tri-03`)*
123. **Lindon, M., Ham, D. W., Tingley, M., & Bojinov, I.** (2022). *Anytime-Valid Linear Models and Regression Adjusted Causal Inference in Randomized Experiments (Netflix)*. ACM KDD '22. DOI: [10.1145/3534678.3539099](https://doi.org/10.1145/3534678.3539099) — *(`v2` `tri-02`)*
124. **Meta Engineering** (2025). *DCPerf / Benchpress: Datacenter Benchmark Suite*. ACM ISCA / ASPLOS 2025. DOI: [10.1145/3695053.3731411](https://doi.org/10.1145/3695053.3731411) — *(`v2` `tri-03`)*
125. **Meta / Stale Profile Matching Authors** (2024). *Stale Profile Matching for Feedback-Directed Optimization (FDO/BOLT)*. ACM CC 2024. DOI: [10.1145/3640537.3641573](https://doi.org/10.1145/3640537.3641573) — *(`v2` `tri-02`)*
126. **Melody Authors** (2025). *Melody: Characterizing and Modeling CXL Memory Tiering Across 265 Workloads*. ACM ASPLOS 2025. DOI: [10.1145/3676641.3715987](https://doi.org/10.1145/3676641.3715987) — *(`v2` `tri-02`)*
127. **CAMP Authors** (2026). *CAMP: CXL-Aware Memory Placement*. ACM ASPLOS 2026. DOI: [10.1145/3779212.3790201](https://doi.org/10.1145/3779212.3790201) — *(`v2` `tri-02`)*
128. **Pearl, J.** (1995). *Causal Diagrams for Empirical Research (Back-Door Adjustment & do-Calculus)*. Biometrika, 82(4), 669–688. DOI: [10.1093/biomet/82.4.669](https://doi.org/10.1093/biomet/82.4.669) — *(`v2` `tri-02`)*
129. **Ramdas, A., Grünwald, P., Vovk, V., & Shafer, G.** (2023). *Game-Theoretic Statistics and Safe Anytime-Valid Inference (e-values / e-processes)*. Statistical Science. arXiv: [arXiv:2210.01948](https://arxiv.org/abs/2210.01948) — *(`v2` `tri-02`)*
130. **RAPL Accuracy Authors** (2024). *Evaluating RAPL Power Measurement Accuracy on Modern Processors*. IEEE TPDS 2024. DOI: [10.1109/TPDS.2024.3492336](https://doi.org/10.1109/TPDS.2024.3492336) — *(`v2` `tri-02`)*
131. **EnergiBridge Authors** (2024). *EnergiBridge: Empowering Software Energy Measurement Across Platforms*. arXiv: [arXiv:2312.13897](https://arxiv.org/abs/2312.13897) — *(`v2` `tri-02`)*
132. **RaRust Authors** (2025). *RaRust: Automatic Amortized Resource Analysis for Rust*. PACMPL OOPSLA 2025. DOI: [10.1145/3720492](https://doi.org/10.1145/3720492) — *(`v2` `tri-02`)*
133. **Rolia, J. A., & Sevcik, K. C.** (1995). *The Method of Layers (Layered Queueing Networks — LQN)*. IEEE Trans. Softw. Eng., 21(8), 689–700. DOI: [10.1109/32.403785](https://doi.org/10.1109/32.403785) — *(`v2` `tri-02`)*
134. **LBO Authors** (2022). *Distilling the Real Cost of Production Garbage Collectors (Lower Bound Overhead — LBO)*. IEEE ISPASS 2022. DOI: [10.1109/ISPASS55109.2022.00005](https://doi.org/10.1109/ISPASS55109.2022.00005) — *(`v2` `tri-02`)*
135. **Wang, Y., Paccagnella, R., He, E. T., Shacham, H., Fletcher, C. W., & Kohlbrenner, D.** (2023). *Hertzbleed: Turning Power Side-Channel Attacks Into Remote Timing Attacks on x86*. IEEE Micro 2023. DOI: [10.1109/MM.2023.3274619](https://doi.org/10.1109/MM.2023.3274619) — *(`v2` `tri-02`)*
136. **HyPerf Authors** (2026). *HyPerf: Hierarchical Bayesian Performance Modeling with Partial Pooling*. IEEE/ACM ICSE 2026. DOI: [10.1145/3744916.3773131](https://doi.org/10.1145/3744916.3773131) — *(`v2` `tri-02`)*
137. **EVT Tail Latency Authors** (2026). *Peaks-Over-Threshold & Declustering for Extreme Tail Latency (`p99.99+`)*. ACM ICPE 2026. DOI: [10.1145/3777884](https://doi.org/10.1145/3777884) — *(`v2` `tri-02`)*
138. **Lei, J., G'Sell, M., Rinaldo, A., Tibshirani, R. J., & Wasserman, L.** (2018). *Distribution-Free Predictive Inference for Regression (Conformal Prediction)*. JASA. arXiv: [arXiv:1604.04173](https://arxiv.org/abs/1604.04173) — *(`v2` `tri-02`)*
139. **Mozilla Firefox CPD Study** (2026). *Empirical Evaluation of Perfherder vs E-Divisive Change-Point Detection on Firefox Telemetry*. arXiv: [arXiv:2606.18377](https://arxiv.org/abs/2606.18377) — *(`v2` `tri-02`)*
140. **Shypula, A., et al.** (2024). *Learning Performance-Improving Code Edits (PIE)*. ICLR 2024. arXiv: [arXiv:2302.07867](https://arxiv.org/abs/2302.07867) — *(`v2` `11`, `tri-03`)*
141. **Huang, D., et al.** (2024). *EffiBench: Benchmarking the Efficiency of Automatically Generated Code*. NeurIPS 2024. arXiv: [arXiv:2402.02037](https://arxiv.org/abs/2402.02037) — *(`v2` `11`, `tri-03`)*
142. **EffiBench-X Authors** (2025). *EffiBench-X: A Multi-Language Benchmark for Measuring Efficiency of LLM-Generated Code (6 Languages)*. NeurIPS 2025. arXiv: [arXiv:2505.13004](https://arxiv.org/abs/2505.13004) — *(`v2` `11`, `tri-03`)*
143. **PerfCodeGen Authors** (2024). *PerfCodeGen: Improving Performance of LLM Generated Code with Execution Feedback*. arXiv: [arXiv:2412.03578](https://arxiv.org/abs/2412.03578) — *(`v2` `11`, `tri-03`)*
144. **Ouyang, A., et al.** (2025). *KernelBench: Can LLMs Write Efficient GPU Kernels?*. ICML 2025. arXiv: [arXiv:2502.10517](https://arxiv.org/abs/2502.10517) — *(`v2` `11`, `tri-03`)*
145. **robust-kbench Authors** (2025). *robust-kbench: Auditing Reward Hacking in GPU Kernel Optimization Benchmarks*. arXiv: [arXiv:2509.14279](https://arxiv.org/abs/2509.14279) — *(`v2` `tri-03`)*
146. **KernelBench-Verified Authors** (2026). *KernelBench-Verified: Hidden Distributions, Precision & Peak Memory Verification*. arXiv: [arXiv:2607.16241](https://arxiv.org/abs/2607.16241) — *(`v2` `11`, `tri-03`)*
147. **GSO Authors** (2025). *GSO: Challenging Software Optimization Tasks for Evaluating SWE-Agents*. NeurIPS 2025. arXiv: [arXiv:2505.23671](https://arxiv.org/abs/2505.23671) — *(`v2` `11`, `tri-03`)*
148. **AlphaEvolve / Google DeepMind** (2025). *AlphaEvolve: A Coding Agent for Scientific and Algorithmic Discovery*. arXiv: [arXiv:2506.13131](https://arxiv.org/abs/2506.13131) — *(`v2` `11`, `tri-03`)*
149. **SWE-Perf Authors** (2026). *SWE-Perf: Can Language Models Optimize Code Performance on Real-World Repositories?*. ICML 2026. arXiv: [arXiv:2507.12415](https://arxiv.org/abs/2507.12415) — *(`v2` `11`, `tri-03`)*
150. **Microsoft Research** (2026). *PerfBench: Evaluating Performance Engineering Agents on Real .NET Bugs*. AGENT 2026. arXiv: [arXiv:2509.24091](https://arxiv.org/abs/2509.24091) — *(`v2` `tri-03`)*
151. **SysMoBench Authors** (2025). *SysMoBench: Formal TLA+ Systems Modeling Benchmark*. ICLR. arXiv: [arXiv:2509.23130](https://arxiv.org/abs/2509.23130) — *(`v2` `11`, `tri-03`)*
152. **SWE-fficiency Authors** (2026). *SWE-fficiency: Can Language Models Optimize Real-World Repositories on Real Workloads?*. ICML 2026. arXiv: [arXiv:2511.06090](https://arxiv.org/abs/2511.06090) — *(`v2` `11`, `tri-03`)*
153. **ARTEMIS Authors** (2025). *ARTEMIS: Evolutionary Optimization of Agent Configurations and Prompts*. arXiv: [arXiv:2512.09108](https://arxiv.org/abs/2512.09108) — *(`v2` `11`, `tri-03`)*
154. **SkillsBench Authors** (2026). *SkillsBench v4: Evaluating Modular Agent Skills (`SKILL.md`) Across 87 Tasks*. arXiv: [arXiv:2602.12670](https://arxiv.org/abs/2602.12670) — *(`v2` `11`, `tri-03`)*
155. **FormulaCode Authors** (2026). *FormulaCode: Repository-Scale Performance Optimization with `asv` Guard Workloads*. arXiv: [arXiv:2603.16011](https://arxiv.org/abs/2603.16011) — *(`v2` `tri-03`)*
156. **PerfCodeBench Authors** (2026). *PerfCodeBench: Correctness-Gated Relative Efficiency (CGRE) on 1,854 Systems Tasks*. arXiv: [arXiv:2605.15222](https://arxiv.org/abs/2605.15222) — *(`v2` `tri-03`)*
157. **PeepholeBench Authors** (2026). *PeepholeBench: Evaluating LLM-Generated LLVM `InstCombine` Optimizations*. arXiv: [arXiv:2607.02684](https://arxiv.org/abs/2607.02684) — *(`v2` `tri-03`)*
158. **Rethinking Code Performance Authors** (2026). *Rethinking Code Performance Evaluation with Repeated Statistical Testing (`30×`)*. arXiv: [arXiv:2607.07619](https://arxiv.org/abs/2607.07619) — *(`v2` `tri-03`)*
159. **PERFOPT-Bench Authors** (2026). *PERFOPT-Bench: Long-Horizon Multi-Stack Performance Optimization with Trajectory Audits*. arXiv: [arXiv:2607.07744](https://arxiv.org/abs/2607.07744) — *(`v2` `11`, `tri-03`)*
160. **PerfAgent Authors** (2026). *PerfAgent: Profiler-Guided & Verifier-Backed Performance Engineering Agent*. arXiv: [arXiv:2607.19653](https://arxiv.org/abs/2607.19653) — *(`v2` `11`, `tri-03`)*

### 6.2 Cited Python PEPs (21 PEPs, sorted numerically)

| PEP | Title & Version / Status (updated late 2026) | Official Link | Parts / Sources |
| :---: | :--- | :--- | :---: |
| **`PEP 412`** | Key-Sharing Dictionary | [https://peps.python.org/pep-0412/](https://peps.python.org/pep-0412/) | `V09` |
| **`PEP 552`** | Deterministic pycs | [https://peps.python.org/pep-0552/](https://peps.python.org/pep-0552/) | `V09` |
| **`PEP 562`** | Module `__getattr__` and `__dir__` (Python 3.7) | [https://peps.python.org/pep-0562/](https://peps.python.org/pep-0562/) | `V09` |
| **`PEP 604`** | Allow writing union types as `X \| Y` (`types.UnionType` evaluated at runtime in `isinstance()`, Python 3.10+) | [https://peps.python.org/pep-0604/](https://peps.python.org/pep-0604/) | `tri-03`, `reassess-01` (`M05`) |
| **`PEP 649`** | Deferred Evaluation of Annotations Using Descriptors (Python 3.14) | [https://peps.python.org/pep-0649/](https://peps.python.org/pep-0649/) | `V09` |
| **`PEP 659`** | Specializing Adaptive Interpreter (Python 3.11) | [https://peps.python.org/pep-0659/](https://peps.python.org/pep-0659/) | `V09` |
| **`PEP 669`** | Low Impact Monitoring for CPython (Python 3.12, Final) | [https://peps.python.org/pep-0669/](https://peps.python.org/pep-0669/) | `V09` |
| **`PEP 683`** | Immortal Objects, Using a Fixed Refcount (Python 3.12) | [https://peps.python.org/pep-0683/](https://peps.python.org/pep-0683/) | `V09` |
| **`PEP 684`** | A Per-Interpreter GIL (Python 3.12, Accepted) | [https://peps.python.org/pep-0684/](https://peps.python.org/pep-0684/) | `V09` |
| **`PEP 688`** | Making the Buffer Protocol Accessible in Python (Python 3.12) | [https://peps.python.org/pep-0688/](https://peps.python.org/pep-0688/) | `V09` |
| **`PEP 690`** | Lazy Imports (Rejected) | [https://peps.python.org/pep-0690/](https://peps.python.org/pep-0690/) | `V09` |
| **`PEP 703`** | Making the Global Interpreter Lock Optional in CPython (Accepted, 3.13 experimental / 3.14 supported) | [https://peps.python.org/pep-0703/](https://peps.python.org/pep-0703/) | `V09` |
| **`PEP 734`** | Multiple Interpreters in the Stdlib (Python 3.14, Accepted) | [https://peps.python.org/pep-0734/](https://peps.python.org/pep-0734/) | `V09` |
| **`PEP 744`** | JIT Compilation (`Informational`/`Draft`; development frozen by the Steering Council on `2026-06-05`, planned removal of experimental JIT in `3.16`) | [https://peps.python.org/pep-0744/](https://peps.python.org/pep-0744/) | `V09`, `reassess-02` (`T3-D12`) |
| **`PEP 768`** | Safe external debugger interface for CPython (Python 3.14) | [https://peps.python.org/pep-0768/](https://peps.python.org/pep-0768/) | `V09` |
| **`PEP 779`** | Criteria for supported status for free-threaded Python (Python 3.14, Final) | [https://peps.python.org/pep-0779/](https://peps.python.org/pep-0779/) | `V09` |
| **`PEP 799`** | A dedicated profiling package for organizing Python profiling tools (`profiling.sampling` / Tachyon, Python 3.15) | [https://peps.python.org/pep-0799/](https://peps.python.org/pep-0799/) | `V09` |
| **`PEP 803`** | Stable ABI for Free-Threaded Builds (`abi3t`, Python 3.15+, supported by `PyO3 0.29+`) | [https://peps.python.org/pep-0803/](https://peps.python.org/pep-0803/) | `tri-03` (`T3-D01`) |
| **`PEP 810`** | Explicit lazy imports (Python 3.15, Accepted) | [https://peps.python.org/pep-0810/](https://peps.python.org/pep-0810/) | `V09` |
| **`PEP 836`** | JIT Go Brrr (*Withdrawn* on `2026-10-19` — formalizes removal of the experimental JIT in the `3.16` cycle) | [https://peps.python.org/pep-0836/](https://peps.python.org/pep-0836/) | `reassess-02` (`T3-D12`) |
| **`PEP 3118`** | Revising the Buffer Protocol (Python 3.0) | [https://peps.python.org/pep-3118/](https://peps.python.org/pep-3118/) | `V09` |

### 6.3 Repositories, Official Documentation, OSS Harnesses, LLM Skills & MCP Servers (402 entries, 402 unique URLs)

#### Microarchitecture, Binary, C/C++ & Compilers (57)

- **Empirical Roofline Toolkit (`CS-Roofline-Toolkit`)** — [https://bitbucket.org/berkeleylab/cs-roofline-toolkit](https://bitbucket.org/berkeleylab/cs-roofline-toolkit) *(`V02`)*
- **`DynamoRIO`** — [https://dynamorio.org](https://dynamorio.org) *(`V02`)*
- **`Frida`** — [https://frida.re/docs/home/](https://frida.re/docs/home/) *(`V02`)*
- `perflock` — [https://github.com/aclements/perflock](https://github.com/aclements/perflock) *(`V05`)*
- `pahole` (`dwarves`) — [https://github.com/acmel/dwarves](https://github.com/acmel/dwarves) *(`V05`)*
- **`ctgrind`** — [https://github.com/agl/ctgrind](https://github.com/agl/ctgrind) *(`V02`)*
- **`pmu-tools` (`toplev`)** — [https://github.com/andikleen/pmu-tools](https://github.com/andikleen/pmu-tools) *(`V02`)*
- `nanoBench` (uops.info) — [https://github.com/andreas-abel/nanoBench](https://github.com/andreas-abel/nanoBench) *(`V05`)*
- `uiCA` — [https://github.com/andreas-abel/uiCA](https://github.com/andreas-abel/uiCA) *(`V05`)*
- `poop` — [https://github.com/andrewrk/poop](https://github.com/andrewrk/poop) *(`V05`, `V07`)*
- Catch2 — [https://github.com/catchorg/Catch2](https://github.com/catchorg/Catch2) *(`V05`)*
- **`ChampSim`** — [https://github.com/ChampSim/ChampSim](https://github.com/ChampSim/ChampSim) *(`V02`)*
- Celero — [https://github.com/DigitalInBlue/Celero](https://github.com/DigitalInBlue/Celero) *(`V05`)*
- **`cargo-llvm-lines`** — [https://github.com/dtolnay/cargo-llvm-lines](https://github.com/dtolnay/cargo-llvm-lines) *(`V02`, `V05`, `V07`)*
- **`DynamoRIO`** — [https://github.com/DynamoRIO/dynamorio](https://github.com/DynamoRIO/dynamorio) *(`V02`)*
- `bench` — [https://github.com/Gabriella439/bench](https://github.com/Gabriella439/bench) *(`V05`)*
- **`gem5`** — [https://github.com/gem5/gem5](https://github.com/gem5/gem5) *(`V02`)*
- **Google `Benchmark`** — [https://github.com/google/benchmark](https://github.com/google/benchmark) *(`V02`, `V05`)*
- **Google `Bloaty`** — [https://github.com/google/bloaty](https://github.com/google/bloaty) *(`V02`, `V05`, `V07`)*
- PAPI — [https://github.com/icl-utk-edu/papi](https://github.com/icl-utk-edu/papi) *(`V05`)*
- **`BHive`** — [https://github.com/ithemal/bhive](https://github.com/ithemal/bhive) *(`V02`)*
- Nonius — [https://github.com/libnonius/nonius](https://github.com/libnonius/nonius) *(`V05`)*
- **LLVM `LNT`** — [https://github.com/llvm/llvm-lnt](https://github.com/llvm/llvm-lnt) *(`V02`, `V05`)*
- `multitime` — [https://github.com/ltratt/multitime](https://github.com/ltratt/multitime) *(`V05`)*
- `ankerl::nanobench` — [https://github.com/martinus/nanobench](https://github.com/martinus/nanobench) *(`V05`)*
- **`llvm-compile-time-tracker`** — [https://github.com/nikic/llvm-compile-time-tracker](https://github.com/nikic/llvm-compile-time-tracker) *(`V02`)*
- **`dudect`** — [https://github.com/oreparaz/dudect](https://github.com/oreparaz/dudect) *(`V02`)*
- **`cargo-show-asm`** — [https://github.com/pacak/cargo-show-asm](https://github.com/pacak/cargo-show-asm) *(`V02`, `V07`)*
- **`cargo-bloat`** — [https://github.com/RazrFalcon/cargo-bloat](https://github.com/RazrFalcon/cargo-bloat) *(`V02`, `V05`, `V07`)*
- **`rr`** — [https://github.com/rr-debugger/rr](https://github.com/rr-debugger/rr) *(`V02`)*
- LIKWID — [https://github.com/RRZE-HPC/likwid](https://github.com/RRZE-HPC/likwid) *(`V05`)*
- **`OSACA`** — [https://github.com/RRZE-HPC/OSACA](https://github.com/RRZE-HPC/OSACA) *(`V02`, `V05`)*
- **`rustc-perf`** — [https://github.com/rust-lang/rustc-perf](https://github.com/rust-lang/rustc-perf) *(`V02`, `V05`, `V07`)*
- **`Twiggy`** — [https://github.com/rustwasm/twiggy](https://github.com/rustwasm/twiggy) *(`V02`, `V07`)*
- `hyperfine` — [https://github.com/sharkdp/hyperfine](https://github.com/sharkdp/hyperfine) *(`V05`, `V07`)*
- **`Sniper`** — [https://github.com/snipersim/snipersim](https://github.com/snipersim/snipersim) *(`V02`)*
- Tracy Profiler — [https://github.com/wolfpld/tracy](https://github.com/wolfpld/tracy) *(`V05`)*
- **Godbolt Compiler Explorer** — [https://godbolt.org](https://godbolt.org) *(`V02`)*
- **LLVM `FileCheck`** — [https://llvm.org/docs/CommandGuide/FileCheck.html](https://llvm.org/docs/CommandGuide/FileCheck.html) *(`V02`)*
- **`llvm-mca`** — [https://llvm.org/docs/CommandGuide/llvm-mca.html](https://llvm.org/docs/CommandGuide/llvm-mca.html) *(`V02`, `V05`)*
- LLVM GWP-ASan — [https://llvm.org/docs/GwpAsan.html](https://llvm.org/docs/GwpAsan.html) *(`V03`)*
- **LLVM `LNT`** — [https://llvm.org/docs/lnt](https://llvm.org/docs/lnt) *(`V02`)*
- **Linux `perf_event_open(2)`** — [https://man7.org/linux/man-pages/man2/perf_event_open.2.html](https://man7.org/linux/man-pages/man2/perf_event_open.2.html) *(`V02`)*
- **`OSACA`** — [https://osaca.readthedocs.io/](https://osaca.readthedocs.io/) *(`V02`)*
- **`rustc-perf`** — [https://perf.rust-lang.org](https://perf.rust-lang.org) *(`V02`, `V05`)*
- **QEMU `TCG Plugins`** — [https://qemu-project.gitlab.io/qemu/devel/tcg-plugins.html](https://qemu-project.gitlab.io/qemu/devel/tcg-plugins.html) *(`V02`)*
- **`rr`** — [https://rr-project.org](https://rr-project.org) *(`V02`)*
- **`Sniper`** — [https://snipersim.org](https://snipersim.org) *(`V02`)*
- **Intel `Pin`** — [https://software.intel.com/sites/landingpage/pintool/docs/current/Pin/html/index.html](https://software.intel.com/sites/landingpage/pintool/docs/current/Pin/html/index.html) *(`V02`)*
- Valgrind — [https://sourceware.org/valgrind/](https://sourceware.org/valgrind/) *(`V05`)*
- **`uops.info`** — [https://uops.info/](https://uops.info/) *(`V02`)*
- Valgrind (`GPL-3.0-or-later` since `3.26.0`, `2025-10-24`) — [https://valgrind.org/](https://valgrind.org/) *(`V05`, `T2-A10`)*
- **Valgrind `Callgrind`** — [https://valgrind.org/docs/manual/cl-manual.html](https://valgrind.org/docs/manual/cl-manual.html) *(`V02`)*
- valgrind.org/docs/manual/dh-manual.html — [https://valgrind.org/docs/manual/dh-manual.html](https://valgrind.org/docs/manual/dh-manual.html) *(`V03`)*
- AMD uProf — [https://www.amd.com/en/developer/uprof.html](https://www.amd.com/en/developer/uprof.html) *(`V05`)*
- **`gem5`** — [https://www.gem5.org](https://www.gem5.org) *(`V02`)*
- Intel VTune Profiler — [https://www.intel.com/content/www/us/en/developer/tools/oneapi/vtune-profiler.html](https://www.intel.com/content/www/us/en/developer/tools/oneapi/vtune-profiler.html) *(`V05`)*

#### Memory, OS Kernel, eBPF, Storage & Networking (42)

- Blog 2018 — [http://www.brendangregg.com/blog/2018-01-17/measure-working-set-size.html](http://www.brendangregg.com/blog/2018-01-17/measure-working-set-size.html) *(`V03`)*
- brendangregg.com/wss.html — [http://www.brendangregg.com/wss.html](http://www.brendangregg.com/wss.html) *(`V03`)*
- docs.kernel.org/accounting/psi.html — [https://docs.kernel.org/accounting/psi.html](https://docs.kernel.org/accounting/psi.html) *(`V03`)*
- docs.kernel.org/admin-guide/cgroup-v2.html — [https://docs.kernel.org/admin-guide/cgroup-v2.html](https://docs.kernel.org/admin-guide/cgroup-v2.html) *(`V03`)*
- docs.kernel.org/admin-guide/mm/damon/index.html — [https://docs.kernel.org/admin-guide/mm/damon/index.html](https://docs.kernel.org/admin-guide/mm/damon/index.html) *(`V03`)*
- docs.kernel.org/admin-guide/mm/hugetlbpage.html — [https://docs.kernel.org/admin-guide/mm/hugetlbpage.html](https://docs.kernel.org/admin-guide/mm/hugetlbpage.html) *(`V03`)*
- docs.kernel.org/admin-guide/mm/transhuge.html — [https://docs.kernel.org/admin-guide/mm/transhuge.html](https://docs.kernel.org/admin-guide/mm/transhuge.html) *(`V03`)*
- docs.kernel.org/filesystems/resctrl.html — [https://docs.kernel.org/filesystems/resctrl.html](https://docs.kernel.org/filesystems/resctrl.html) *(`V03`)*
- DAMON Design — [https://docs.kernel.org/mm/damon/design.html](https://docs.kernel.org/mm/damon/design.html) *(`V03`)*
- docs.kernel.org/trace/osnoise-tracer.html — [https://docs.kernel.org/trace/osnoise-tracer.html](https://docs.kernel.org/trace/osnoise-tracer.html) *(`V03`)*
- docs.kernel.org/trace/timerlat-tracer.html — [https://docs.kernel.org/trace/timerlat-tracer.html](https://docs.kernel.org/trace/timerlat-tracer.html) *(`V03`)*
- pahole / dwarves — [https://git.kernel.org/pub/scm/devel/pahole/pahole.git](https://git.kernel.org/pub/scm/devel/pahole/pahole.git) *(`V03`)*
- rt-tests (`cyclictest`) — [https://git.kernel.org/pub/scm/utils/rt-tests/rt-tests.git](https://git.kernel.org/pub/scm/utils/rt-tests/rt-tests.git) *(`V03`)*
- fio — [https://github.com/axboe/fio](https://github.com/axboe/fio) *(`V03`, `V05`)*
- liburing — [https://github.com/axboe/liburing](https://github.com/axboe/liburing) *(`V03`)*
- github.com/brendangregg/wss — [https://github.com/brendangregg/wss](https://github.com/brendangregg/wss) *(`V03`)*
- `fgprof` (`MIT`) — [https://github.com/felixge/fgprof](https://github.com/felixge/fgprof) *(`V03`, `V05`, `T3-A07`)*
- google/tcmalloc — [https://github.com/google/tcmalloc](https://github.com/google/tcmalloc) *(`V03`)*
- vmtouch — [https://github.com/hoytech/vmtouch](https://github.com/hoytech/vmtouch) *(`V03`)*
- `jemalloc` (**unarchived by Meta on `2026-03-02`**, `5.3.1`/`5.4.0`, `BSD-2-Clause`) — [https://github.com/jemalloc/jemalloc](https://github.com/jemalloc/jemalloc) *(`V03`, `T2-B02`)*
- KDE heaptrack — [https://github.com/KDE/heaptrack](https://github.com/KDE/heaptrack) *(`V03`, `V05`)*
- `bytehound` (`MIT OR Apache-2.0`, inactive since `2023-07-28`) — [https://github.com/koute/bytehound](https://github.com/koute/bytehound) *(`V03`, `V05`, `T3-A09`)*
- Dummynet — [https://github.com/luigirizzo/dummynet](https://github.com/luigirizzo/dummynet) *(`V03`)*
- schbench — [https://github.com/masoncl/schbench](https://github.com/masoncl/schbench) *(`V03`)*
- mimalloc — [https://github.com/microsoft/mimalloc](https://github.com/microsoft/mimalloc) *(`V03`)*
- snmalloc — [https://github.com/microsoft/snmalloc](https://github.com/microsoft/snmalloc) *(`V03`)*
- Mininet — [https://github.com/mininet/mininet](https://github.com/mininet/mininet) *(`V03`)*
- rpmalloc — [https://github.com/mjansson/rpmalloc](https://github.com/mjansson/rpmalloc) *(`V03`)*
- dhat-rs — [https://github.com/nnethercote/dhat-rs](https://github.com/nnethercote/dhat-rs) *(`V03`, `V05`)*
- `OpenTelemetry eBPF Profiler` — [https://github.com/open-telemetry/opentelemetry-ebpf-profiler](https://github.com/open-telemetry/opentelemetry-ebpf-profiler) *(`V05`)*
- sysjitter — [https://github.com/Xilinx-CNS/cns-sysjitter](https://github.com/Xilinx-CNS/cns-sysjitter) *(`V03`)*
- joemario.github.io/blog/2016/09/01/c2c-blog/ — [https://joemario.github.io/blog/2016/09/01/c2c-blog/](https://joemario.github.io/blog/2016/09/01/c2c-blog/) *(`V03`)*
- learn.microsoft.com/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2 — [https://learn.microsoft.com/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2](https://learn.microsoft.com/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2) *(`V03`)*
- man 5 proc_pid_smaps — [https://man7.org/linux/man-pages/man5/proc_pid_smaps.5.html](https://man7.org/linux/man-pages/man5/proc_pid_smaps.5.html) *(`V03`)*
- man7.org tc-netem(8) — [https://man7.org/linux/man-pages/man8/tc-netem.8.html](https://man7.org/linux/man-pages/man8/tc-netem.8.html) *(`V03`, `V05`)*
- Andrii Nakryiko (eBPF CO-RE / libbpf) — [https://nakryiko.com/](https://nakryiko.com/) *(`V03`)*
- GNU Binutils SFrame Spec — [https://sourceware.org/binutils/docs/sframe-spec.html](https://sourceware.org/binutils/docs/sframe-spec.html) *(`V03`)*
- kernel.org/doc/html/latest/filesystems/proc.html — [https://www.kernel.org/doc/html/latest/filesystems/proc.html](https://www.kernel.org/doc/html/latest/filesystems/proc.html) *(`V03`)*
- man7.org perf-lock(1) — [https://www.man7.org/linux/man-pages/man1/perf-lock.1.html](https://www.man7.org/linux/man-pages/man1/perf-lock.1.html) *(`V03`)*
- ns-3 — [https://www.nsnam.org](https://www.nsnam.org) *(`V03`)*
- snia.org/pts — [https://www.snia.org/pts](https://www.snia.org/pts) *(`V03`)*
- SQLite WAL — [https://www.sqlite.org/wal.html](https://www.sqlite.org/wal.html) *(`V03`)*

#### Rust Ecosystem (54)

- arxiv.org/abs/1608.03676 — [https://arxiv.org/abs/1608.03676](https://arxiv.org/abs/1608.03676) *(`V07`)*
- crates.io/crates/bolero — [https://crates.io/crates/bolero](https://crates.io/crates/bolero) *(`V07`)*
- crates.io/crates/bumpalo — [https://crates.io/crates/bumpalo](https://crates.io/crates/bumpalo) *(`V07`)*
- crates.io/crates/coz — [https://crates.io/crates/coz](https://crates.io/crates/coz) *(`V07`)*
- crates.io/crates/criterion — [https://crates.io/crates/criterion](https://crates.io/crates/criterion) *(`V07`)*
- crates.io/crates/dudect-bencher — [https://crates.io/crates/dudect-bencher](https://crates.io/crates/dudect-bencher) *(`V07`)*
- crates.io/crates/foldhash — [https://crates.io/crates/foldhash](https://crates.io/crates/foldhash) *(`V07`)*
- crates.io/crates/memory-stats — [https://crates.io/crates/memory-stats](https://crates.io/crates/memory-stats) *(`V07`)*
- crates.io/crates/regex — [https://crates.io/crates/regex](https://crates.io/crates/regex) *(`V07`)*
- crates.io/crates/stats_alloc — [https://crates.io/crates/stats_alloc](https://crates.io/crates/stats_alloc) *(`V07`)*
- crates.io/crates/tikv-jemallocator — [https://crates.io/crates/tikv-jemallocator](https://crates.io/crates/tikv-jemallocator) *(`V07`)*
- crates.io/crates/tokio-console — [https://crates.io/crates/tokio-console](https://crates.io/crates/tokio-console) *(`V07`)*
- tokio-eld — [https://crates.io/crates/tokio-eld](https://crates.io/crates/tokio-eld) *(`V03`)*
- crates.io/crates/typed-arena — [https://crates.io/crates/typed-arena](https://crates.io/crates/typed-arena) *(`V07`)*
- doc.rust-lang.org/rustc/profile-guided-optimization.html — [https://doc.rust-lang.org/rustc/profile-guided-optimization.html](https://doc.rust-lang.org/rustc/profile-guided-optimization.html) *(`V07`)*
- doc.rust-lang.org/std/hint/fn.black_box.html — [https://doc.rust-lang.org/std/hint/fn.black_box.html](https://doc.rust-lang.org/std/hint/fn.black_box.html) *(`V07`)*
- crossbeam_utils::CachePadded — [https://docs.rs/crossbeam-utils/latest/crossbeam_utils/struct.CachePadded.html](https://docs.rs/crossbeam-utils/latest/crossbeam_utils/struct.CachePadded.html) *(`V03`, `V07`)*
- docs.rs/dhat — [https://docs.rs/dhat/](https://docs.rs/dhat/) *(`V03`, `V07`)*
- docs.rs/divan/latest/divan/struct.AllocProfiler.html — [https://docs.rs/divan/latest/divan/struct.AllocProfiler.html](https://docs.rs/divan/latest/divan/struct.AllocProfiler.html) *(`V07`)*
- docs.rs/gungraun — [https://docs.rs/gungraun](https://docs.rs/gungraun) *(`V07`)*
- docs.rs/jemalloc_pprof — [https://docs.rs/jemalloc_pprof](https://docs.rs/jemalloc_pprof) *(`V07`)*
- docs.rs/peak_alloc — [https://docs.rs/peak_alloc](https://docs.rs/peak_alloc) *(`V07`)*
- docs.rs/rkyv — [https://docs.rs/rkyv](https://docs.rs/rkyv) *(`V07`)*
- docs.rs/tango-bench — [https://docs.rs/tango-bench](https://docs.rs/tango-bench) *(`V07`)*
- docs.rs/tokio-blocked — [https://docs.rs/tokio-blocked](https://docs.rs/tokio-blocked) *(`V07`)*
- docs.rs/tokio-eld — [https://docs.rs/tokio-eld](https://docs.rs/tokio-eld) *(`V07`)*
- docs.rs/tokio-metrics — [https://docs.rs/tokio-metrics](https://docs.rs/tokio-metrics) *(`V07`)*
- tokio::runtime::RuntimeMetrics — [https://docs.rs/tokio/latest/tokio/runtime/struct.RuntimeMetrics.html](https://docs.rs/tokio/latest/tokio/runtime/struct.RuntimeMetrics.html) *(`V03`, `V07`)*
- tokio_metrics — [https://docs.rs/tokio_metrics/latest/tokio_metrics/](https://docs.rs/tokio_metrics/latest/tokio_metrics/) *(`V03`)*
- docs.rs/tracing — [https://docs.rs/tracing](https://docs.rs/tracing) *(`V07`)*
- docs.rs/zerocopy — [https://docs.rs/zerocopy](https://docs.rs/zerocopy) *(`V07`)*
- `coz-rs` (**archived `2019-10-07`**; see `plasma-umass/coz`) — [https://github.com/alexcrichton/coz-rs](https://github.com/alexcrichton/coz-rs) *(`V05`, `T3-A15`)*
- github.com/awslabs/shuttle — [https://github.com/awslabs/shuttle](https://github.com/awslabs/shuttle) *(`V07`)*
- `cargo-criterion` — [https://github.com/bheisler/cargo-criterion](https://github.com/bheisler/cargo-criterion) *(`V05`, `V07`)*
- `iai` (legacy) — [https://github.com/bheisler/iai](https://github.com/bheisler/iai) *(`V05`)*
- github.com/cloudwego/sonic-rs — [https://github.com/cloudwego/sonic-rs](https://github.com/cloudwego/sonic-rs) *(`V07`)*
- `codspeed-rust` — [https://github.com/CodSpeedHQ/codspeed-rust](https://github.com/CodSpeedHQ/codspeed-rust) *(`V05`, `V07`)*
- `criterion.rs` — [https://github.com/criterion-rs/criterion.rs](https://github.com/criterion-rs/criterion.rs) *(`V05`, `V07`)*
- `cargo-flamegraph` — [https://github.com/flamegraph-rs/flamegraph](https://github.com/flamegraph-rs/flamegraph) *(`V05`)*
- `gungraun` (ex-`iai-callgrind`) — [https://github.com/gungraun/gungraun](https://github.com/gungraun/gungraun) *(`V05`, `V07`)*
- `hdrhistogram_rust` — [https://github.com/HdrHistogram/hdrhistogram_rust](https://github.com/HdrHistogram/hdrhistogram_rust) *(`V05`)*
- github.com/Kobzol/cargo-pgo — [https://github.com/Kobzol/cargo-pgo](https://github.com/Kobzol/cargo-pgo) *(`V07`)*
- github.com/Kobzol/cargo-wizard — [https://github.com/Kobzol/cargo-wizard](https://github.com/Kobzol/cargo-wizard) *(`V07`)*
- `samply` — [https://github.com/mstange/samply](https://github.com/mstange/samply) *(`V05`)*
- github.com/nnethercote/perf-book — [https://github.com/nnethercote/perf-book](https://github.com/nnethercote/perf-book) *(`V07`)*
- `divan` — [https://github.com/nvzqz/divan](https://github.com/nvzqz/divan) *(`V05`, `V07`)*
- github.com/nvzqz/static-assertions — [https://github.com/nvzqz/static-assertions](https://github.com/nvzqz/static-assertions) *(`V07`)*
- github.com/obi1kenobi/cargo-semver-checks — [https://github.com/obi1kenobi/cargo-semver-checks](https://github.com/obi1kenobi/cargo-semver-checks) *(`V07`)*
- `coz` (`plasma-umass/coz` ; `coz-rs` **archived `2019-10-07`**) — [https://github.com/plasma-umass/coz](https://github.com/plasma-umass/coz) *(`V05`, `T3-A15`)*
- `dudect-bencher` — [https://github.com/rozbb/dudect-bencher](https://github.com/rozbb/dudect-bencher) *(`V05`, `V07`)*
- github.com/rust-lang/measureme — [https://github.com/rust-lang/measureme](https://github.com/rust-lang/measureme) *(`V07`)*
- `pprof-rs` — [https://github.com/tikv/pprof-rs](https://github.com/tikv/pprof-rs) *(`V05`, `V07`)*
- github.com/wild-linker/wild — [https://github.com/wild-linker/wild](https://github.com/wild-linker/wild) *(`V07`)*
- nnethercote.github.io/perf-book — [https://nnethercote.github.io/perf-book/](https://nnethercote.github.io/perf-book/) *(`V07`)*

#### TypeScript / JS / V8 / Browser Ecosystem (81)

- **BrowserBench — Speedometer 3** — [https://browserbench.org/Speedometer3.0/](https://browserbench.org/Speedometer3.0/) *(`V08`)*
- **Chrome for Developers — Long Animation Frames API (LoAF)** — [https://developer.chrome.com/docs/web-platform/long-animation-frames](https://developer.chrome.com/docs/web-platform/long-animation-frames) *(`V08`)*
- `size-limit` — [https://github.com/ai/size-limit](https://github.com/ai/size-limit) *(`V05`, `V08`)*
- Airspeed Velocity (`asv`) — [https://github.com/airspeed-velocity/asv](https://github.com/airspeed-velocity/asv) *(`V05`, `V09`)*
- `swift-collections-benchmark` — [https://github.com/apple/swift-collections-benchmark](https://github.com/apple/swift-collections-benchmark) *(`V05`)*
- **`@arethetypeswrong/cli` (`attw`, MIT)** — [https://github.com/arethetypeswrong/arethetypeswrong.github.io](https://github.com/arethetypeswrong/arethetypeswrong.github.io) *(`V08`)*
- **`@ark/attest` (ArkType, MIT)** — [https://github.com/arktypeio/arktype](https://github.com/arktypeio/arktype) *(`V08`)*
- `async-profiler` — [https://github.com/async-profiler/async-profiler](https://github.com/async-profiler/async-profiler) *(`V05`)*
- `Benchee` — [https://github.com/bencheeorg/benchee](https://github.com/bencheeorg/benchee) *(`V05`)*
- `py-spy` — [https://github.com/benfred/py-spy](https://github.com/benfred/py-spy) *(`V05`, `V09`)*
- `Benchmark.js` — [https://github.com/bestiejs/benchmark.js](https://github.com/bestiejs/benchmark.js) *(`V05`)*
- `tasty-bench` — [https://github.com/Bodigrim/tasty-bench](https://github.com/Bodigrim/tasty-bench) *(`V05`)*
- `JITWatch` — [https://github.com/chriswhocodes/jitwatch](https://github.com/chriswhocodes/jitwatch) *(`V05`)*
- `Clinic.js` — [https://github.com/clinicjs/node-clinic](https://github.com/clinicjs/node-clinic) *(`V05`, `V08`)*
- DaCapo — [https://github.com/dacapobench/dacapobench](https://github.com/dacapobench/dacapobench) *(`V05`)*
- **`@datadog/pprof` (Apache-2.0)** — [https://github.com/DataDog/pprof-nodejs](https://github.com/DataDog/pprof-nodejs) *(`V08`)*
- `0x` — [https://github.com/davidmarkclements/0x](https://github.com/davidmarkclements/0x) *(`V05`, `V08`)*
- `BenchmarkDotNet` — [https://github.com/dotnet/BenchmarkDotNet](https://github.com/dotnet/BenchmarkDotNet) *(`V05`)*
- `.NET Diagnostics` (`dotnet-trace`, `dotnet-counters`) — [https://github.com/dotnet/diagnostics](https://github.com/dotnet/diagnostics) *(`V05`)*
- `mitata` — [https://github.com/evanwashere/mitata](https://github.com/evanwashere/mitata) *(`V05`, `V08`)*
- **`memlab` (Meta, MIT)** — [https://github.com/facebook/memlab](https://github.com/facebook/memlab) *(`V08`)*
- `viztracer` — [https://github.com/gaogaotiantian/viztracer](https://github.com/gaogaotiantian/viztracer) *(`V05`, `V09`)*
- Go `perf` (`benchstat`, `sweet`) — [https://github.com/golang/perf](https://github.com/golang/perf) *(`V05`)*
- `google/pprof` (`Apache-2.0`) — [https://github.com/google/pprof](https://github.com/google/pprof) *(`V05`, `T3-A07`)*
- Google `tachometer` (**archived `2026-09-04`**, `BSD-3-Clause`; prefer `Lighthouse CI` / `Browsertime`) — [https://github.com/google/tachometer](https://github.com/google/tachometer) *(`V05`, `V08`, `T3-A03`)*
- `Lighthouse` & `Lighthouse CI` — [https://github.com/GoogleChrome/lighthouse](https://github.com/GoogleChrome/lighthouse) *(`V05`)*
- `Lighthouse` & `Lighthouse CI` — [https://github.com/GoogleChrome/lighthouse-ci](https://github.com/GoogleChrome/lighthouse-ci) *(`V05`, `V08`)*
- Haskell `criterion` — [https://github.com/haskell/criterion](https://github.com/haskell/criterion) *(`V05`)*
- `pytest-benchmark` — [https://github.com/ionelmc/pytest-benchmark](https://github.com/ionelmc/pytest-benchmark) *(`V05`, `V09`)*
- OCaml `core_bench` — [https://github.com/janestreet/core_bench](https://github.com/janestreet/core_bench) *(`V05`)*
- `pyinstrument` — [https://github.com/joerick/pyinstrument](https://github.com/joerick/pyinstrument) *(`V05`, `V09`)*
- `BenchmarkTools.jl` — [https://github.com/JuliaCI/BenchmarkTools.jl](https://github.com/JuliaCI/BenchmarkTools.jl) *(`V05`)*
- `Chairmarks.jl` — [https://github.com/LilithHafner/Chairmarks.jl](https://github.com/LilithHafner/Chairmarks.jl) *(`V05`)*
- `PerfView` — [https://github.com/microsoft/perfview](https://github.com/microsoft/perfview) *(`V05`)*
- `Playwright` — [https://github.com/microsoft/playwright](https://github.com/microsoft/playwright) *(`V05`)*
- **`@typescript/analyze-trace` (Microsoft)** — [https://github.com/microsoft/typescript-analyze-trace](https://github.com/microsoft/typescript-analyze-trace) *(`V08`)*
- **TypeScript 7 / `typescript-go` (Microsoft)** — [https://github.com/microsoft/typescript-go](https://github.com/microsoft/typescript-go) *(`V08`)*
- **TypeScript Performance Wiki (`--extendedDiagnostics`, `--generateTrace`)** — [https://github.com/microsoft/TypeScript/wiki/Performance](https://github.com/microsoft/TypeScript/wiki/Performance) *(`V08`)*
- OCaml `bechamel` — [https://github.com/mirage/bechamel](https://github.com/mirage/bechamel) *(`V05`)*
- **`fuite` (Nolan Lawson, Apache-2.0)** — [https://github.com/nolanlawson/fuite](https://github.com/nolanlawson/fuite) *(`V08`)*
- OpenJDK `jcstress` — [https://github.com/openjdk/jcstress](https://github.com/openjdk/jcstress) *(`V05`)*
- OpenJDK (`JFR`) — [https://github.com/openjdk/jdk](https://github.com/openjdk/jdk) *(`V05`)*
- OpenJDK `JMH` — [https://github.com/openjdk/jmh](https://github.com/openjdk/jmh) *(`V05`)*
- OpenJDK `JOL` — [https://github.com/openjdk/jol](https://github.com/openjdk/jol) *(`V05`)*
- `ordo-one/package-benchmark` — [https://github.com/ordo-one/package-benchmark](https://github.com/ordo-one/package-benchmark) *(`V05`)*
- **`oxc` (`oxlint`, `oxfmt`, `oxc-transform`, MIT)** — [https://github.com/oxc-project/oxc](https://github.com/oxc-project/oxc) *(`V08`)*
- `austin` — [https://github.com/P403n1x87/austin](https://github.com/P403n1x87/austin) *(`V05`, `V09`)*
- `scalene` — [https://github.com/plasma-umass/scalene](https://github.com/plasma-umass/scalene) *(`V05`, `V09`)*
- `NBomber` — [https://github.com/PragmaticFlow/NBomber](https://github.com/PragmaticFlow/NBomber) *(`V05`)*
- `pyperf` — [https://github.com/psf/pyperf](https://github.com/psf/pyperf) *(`V05`, `V09`)*
- **`publint` (MIT)** — [https://github.com/publint/publint](https://github.com/publint/publint) *(`V08`)*
- `filprofiler` — [https://github.com/pythonspeed/filprofiler](https://github.com/pythonspeed/filprofiler) *(`V05`, `V09`)*
- Renaissance — [https://github.com/renaissance-benchmarks/renaissance](https://github.com/renaissance-benchmarks/renaissance) *(`V05`)*
- **`rolldown` (MIT)** — [https://github.com/rolldown/rolldown](https://github.com/rolldown/rolldown) *(`V08`)*
- **`cronometro` (ISC)** — [https://github.com/ShogunPanda/cronometro](https://github.com/ShogunPanda/cronometro) *(`V08`)*
- `sitespeed.io` & `Browsertime` — [https://github.com/sitespeedio/browsertime](https://github.com/sitespeedio/browsertime) *(`V05`, `V08`)*
- `sitespeed.io` & `Browsertime` — [https://github.com/sitespeedio/sitespeed.io](https://github.com/sitespeedio/sitespeed.io) *(`V05`, `V08`)*
- **Standard Schema Specification (`@standard-schema/spec`)** — [https://github.com/standard-schema/standard-schema](https://github.com/standard-schema/standard-schema) *(`V08`)*
- **`deoptigate`** (`MIT`; replaced by `Deopt Explorer`, see also `Turbolev`) — [https://github.com/thlorenz/deoptigate](https://github.com/thlorenz/deoptigate) *(`V08`, `T3-D10`)*
- `tinybench` — [https://github.com/tinylibs/tinybench](https://github.com/tinylibs/tinybench) *(`V05`, `V08`)*
- Haskell `gauge` — [https://github.com/vincenthz/hs-gauge](https://github.com/vincenthz/hs-gauge) *(`V05`)*
- `Vitest` — [https://github.com/vitest-dev/vitest](https://github.com/vitest-dev/vitest) *(`V05`)*
- `WebPageTest` (`PolyForm Shield 1.0.0`) — [https://github.com/catchpoint/WebPageTest](https://github.com/catchpoint/WebPageTest) *(`V05`, fixed `T3-A06`)*
- **Node.js Official Docs — Asynchronous context tracking (`AsyncLocalStorage`, `AsyncContextFrame`)** — [https://nodejs.org/api/async_context.html](https://nodejs.org/api/async_context.html) *(`V08`)*
- Node.js `perf_hooks` (`ELU` & `monitorEventLoopDelay`) — [https://nodejs.org/api/perf_hooks.html](https://nodejs.org/api/perf_hooks.html) *(`V03`, `V08`)*
- **Node.js Official Docs — V8 module (`getHeapStatistics`, `writeHeapSnapshot`)** — [https://nodejs.org/api/v8.html](https://nodejs.org/api/v8.html) *(`V08`)*
- **Schema Benchmarks** — [https://schemabenchmarks.dev](https://schemabenchmarks.dev) *(`V08`)*
- **Standard Schema Specification (`@standard-schema/spec`)** — [https://standardschema.dev](https://standardschema.dev) *(`V08`)*
- **`Perfetto` (Apache-2.0)** — [https://ui.perfetto.dev](https://ui.perfetto.dev) *(`V08`)*
- **V8 Official Blog — Concurrent marking in V8** — [https://v8.dev/blog/concurrent-marking](https://v8.dev/blog/concurrent-marking) *(`V08`)*
- **V8 Official Blog — Elements kinds in V8** — [https://v8.dev/blog/elements-kinds](https://v8.dev/blog/elements-kinds) *(`V08`)*
- **V8 Official Blog — Leaving the Sea of Nodes (Turboshaft)** — [https://v8.dev/blog/leaving-the-sea-of-nodes](https://v8.dev/blog/leaving-the-sea-of-nodes) *(`V08`)*
- **V8 Official Blog — Maglev** — [https://v8.dev/blog/maglev](https://v8.dev/blog/maglev) *(`V08`)*
- **V8 Official Blog — Trash talk: the Orinoco garbage collector** — [https://v8.dev/blog/orinoco-garbage-collector](https://v8.dev/blog/orinoco-garbage-collector) *(`V08`)*
- **V8 Official Blog — Orinoco: young generation garbage collection** — [https://v8.dev/blog/orinoco-parallel-scavenger](https://v8.dev/blog/orinoco-parallel-scavenger) *(`V08`)*
- **V8 Official Blog — Pointer Compression in V8** — [https://v8.dev/blog/pointer-compression](https://v8.dev/blog/pointer-compression) *(`V08`)*
- **V8 Official Blog — Sparkplug** — [https://v8.dev/blog/sparkplug](https://v8.dev/blog/sparkplug) *(`V08`)*
- **V8 Official Blog — System Analyzer (Indicium)** — [https://v8.dev/blog/system-analyzer](https://v8.dev/blog/system-analyzer) *(`V08`)*
- **V8 Official Docs — Linux `perf` integration (`--perf-prof`, `--interpreted-frames-native-stack`, `perf inject --jit`)** — [https://v8.dev/docs/linux-perf](https://v8.dev/docs/linux-perf) *(`V08`)*
- **`vitest` (`vitest bench`, MIT)** — [https://vitest.dev/guide/features.html#benchmarking](https://vitest.dev/guide/features.html#benchmarking) *(`V08`)*
- **web.dev — Interaction to Next Paint (INP)** — [https://web.dev/articles/inp](https://web.dev/articles/inp) *(`V08`)*

#### Python / CPython Ecosystem (25)

- **What's New in Python 3.14 & 3.15** (tail-calling interpreter, free-threading, Tachyon, incremental GC revert in 3.14.5) — [https://docs.python.org/3.14/whatsnew/3.14.html](https://docs.python.org/3.14/whatsnew/3.14.html) *(`V09`)*
- **What's New in Python 3.14 & 3.15** (tail-calling interpreter, free-threading, Tachyon, incremental GC revert in 3.14.5) — [https://docs.python.org/3.15/whatsnew/3.15.html](https://docs.python.org/3.15/whatsnew/3.15.html) *(`V09`)*
- **CPython Memory Management Docs** (`pymalloc`, `mimalloc`, `PYTHONMALLOC=malloc`) — [https://docs.python.org/3/c-api/memory.html](https://docs.python.org/3/c-api/memory.html) *(`V09`)*
- **Python How-To : Support for the Linux `perf` profiler** (`PYTHONPERFSUPPORT`, `-X perf`, `-X perf_jit`, `sys.activate_stack_trampoline`) — [https://docs.python.org/3/howto/perf_profiling.html](https://docs.python.org/3/howto/perf_profiling.html) *(`V09`)*
- **`aiomonitor`** (Apache-2.0) — [https://github.com/aio-libs/aiomonitor](https://github.com/aio-libs/aiomonitor) *(`V09`)*
- **`importtime-waterfall`** (MIT) — [https://github.com/asottile/importtime-waterfall](https://github.com/asottile/importtime-waterfall) *(`V09`)*
- **Astral `ty`** (1.0 Stable, December 2026) — [https://github.com/astral-sh/ty](https://github.com/astral-sh/ty) *(`V09`)*
- Bloomberg memray — [https://github.com/bloomberg/memray](https://github.com/bloomberg/memray) *(`V03`, `V05`, `V09`)*
- **`memray`** (Apache-2.0) — [https://github.com/bloomberg/pytest-memray](https://github.com/bloomberg/pytest-memray) *(`V09`)*
- **`specialist`** (MIT) — [https://github.com/brandtbucher/specialist](https://github.com/brandtbucher/specialist) *(`V09`)*
- **`pytest-codspeed`** (MIT) — [https://github.com/CodSpeedHQ/pytest-codspeed](https://github.com/CodSpeedHQ/pytest-codspeed) *(`V09`)*
- **Meta `Pyrefly`** (v1.5.0, November 2026) — [https://github.com/facebook/pyrefly](https://github.com/facebook/pyrefly) *(`V09`)*
- **`orjson`** (Apache-2.0 / MIT / MPL-2.0) — [https://github.com/ijl/orjson](https://github.com/ijl/orjson) *(`V09`)*
- **`uvloop`** (MIT / Apache-2.0) — [https://github.com/MagicStack/uvloop](https://github.com/MagicStack/uvloop) *(`V09`)*
- **`objgraph`** (MIT) — [https://github.com/mgedmin/objgraph](https://github.com/mgedmin/objgraph) *(`V09`)*
- **`msgspec`** (BSD-3-Clause) — [https://github.com/msgspec/msgspec](https://github.com/msgspec/msgspec) *(`V09`)*
- **`tuna`** (GPL-3.0) — [https://github.com/nschloe/tuna](https://github.com/nschloe/tuna) *(`V09`)*
- **`pympler`** (Apache-2.0) — [https://github.com/pympler/pympler](https://github.com/pympler/pympler) *(`V09`)*
- **`pyperf`** (MIT) — [https://github.com/python/pyperformance](https://github.com/python/pyperformance) *(`V09`)*
- **`line_profiler`** (BSD-3-Clause) — [https://github.com/pyutils/line_profiler](https://github.com/pyutils/line_profiler) *(`V09`)*
- **`pytest-run-parallel`** (MIT) — [https://github.com/Quansight-Labs/pytest-run-parallel](https://github.com/Quansight-Labs/pytest-run-parallel) *(`V09`)*
- **`yappi`** (MIT) — [https://github.com/sumerc/yappi](https://github.com/sumerc/yappi) *(`V09`)*
- **`uvloop`** (MIT / Apache-2.0) — [https://github.com/Vizonex/Winloop](https://github.com/Vizonex/Winloop) *(`V09`)*
- **`guppy3`** (MIT) — [https://github.com/zhuyifei1999/guppy3](https://github.com/zhuyifei1999/guppy3) *(`V09`)*
- **`PyO3`** (Apache-2.0 / MIT, migration `py.detach` / `Python::attach` in 0.26) — [https://pyo3.rs/](https://pyo3.rs/) *(`V09`)*

#### Load, Storage, Networking, Databases & Chaos (42)

- `sysbench` — [https://github.com/akopytov/sysbench](https://github.com/akopytov/sysbench) *(`V05`)*
- `Pumba` — [https://github.com/alexei-led/pumba](https://github.com/alexei-led/pumba) *(`V05`)*
- `Apache JMeter` — [https://github.com/apache/jmeter](https://github.com/apache/jmeter) *(`V05`)*
- `Artillery` — [https://github.com/artilleryio/artillery](https://github.com/artilleryio/artillery) *(`V05`)*
- `ghz` — [https://github.com/bojand/ghz](https://github.com/bojand/ghz) *(`V05`)*
- `YCSB` — [https://github.com/brianfrankcooper/YCSB](https://github.com/brianfrankcooper/YCSB) *(`V05`)*
- `GoReplay` — [https://github.com/probelabs/goreplay](https://github.com/probelabs/goreplay) *(`V05`, fixed `T3-A11`)*
- `Chaos Mesh` — [https://github.com/chaos-mesh/chaos-mesh](https://github.com/chaos-mesh/chaos-mesh) *(`V05`)*
- `TRex` — [https://github.com/cisco-system-traffic-generator/trex-core](https://github.com/cisco-system-traffic-generator/trex-core) *(`V05`)*
- `ClickHouse` (`clickhouse-benchmark` & perf CI) — [https://github.com/ClickHouse/ClickHouse](https://github.com/ClickHouse/ClickHouse) *(`V05`)*
- `BenchBase` — [https://github.com/cmu-db/benchbase](https://github.com/cmu-db/benchbase) *(`V05`)*
- `bombardier` — [https://github.com/codesenberg/bombardier](https://github.com/codesenberg/bombardier) *(`V05`)*
- `LazyFS` (`MIT`) — [https://github.com/dsrhaslab/lazyfs](https://github.com/dsrhaslab/lazyfs) *(`V05`, `T3-A04`)*
- `Nighthawk` — [https://github.com/envoyproxy/nighthawk](https://github.com/envoyproxy/nighthawk) *(`V05`)*
- `iperf3` — [https://github.com/esnet/iperf](https://github.com/esnet/iperf) *(`V05`)*
- `drill` — [https://github.com/fcsonline/drill](https://github.com/fcsonline/drill) *(`V05`)*
- `Fortio` — [https://github.com/fortio/fortio](https://github.com/fortio/fortio) *(`V05`)*
- `Gatling` — [https://github.com/gatling/gatling](https://github.com/gatling/gatling) *(`V05`)*
- `wrk2` (`Apache-2.0`) — [https://github.com/giltene/wrk2](https://github.com/giltene/wrk2) *(`V05`, split `T3-A08`)*
- Grafana `k6` — [https://github.com/grafana/k6](https://github.com/grafana/k6) *(`V05`)*
- `oha` — [https://github.com/hatoo/oha](https://github.com/hatoo/oha) *(`V05`)*
- `netperf` — [https://github.com/HewlettPackard/netperf](https://github.com/HewlettPackard/netperf) *(`V05`)*
- `Hyperfoil` — [https://github.com/Hyperfoil/Hyperfoil](https://github.com/Hyperfoil/Hyperfoil) *(`V05`)*
- `Jepsen` & `Maelstrom` — [https://github.com/jepsen-io/jepsen](https://github.com/jepsen-io/jepsen) *(`V05`)*
- `Jepsen` & `Maelstrom` — [https://github.com/jepsen-io/maelstrom](https://github.com/jepsen-io/maelstrom) *(`V05`)*
- `LitmusChaos` — [https://github.com/litmuschaos/litmus](https://github.com/litmuschaos/litmus) *(`V05`)*
- `ReWrk` — [https://github.com/lnx-search/rewrk](https://github.com/lnx-search/rewrk) *(`V05`)*
- `Locust` — [https://github.com/locustio/locust](https://github.com/locustio/locust) *(`V05`)*
- `autocannon` — [https://github.com/mcollina/autocannon](https://github.com/mcollina/autocannon) *(`V05`)*
- `Tsung` — [https://github.com/processone/tsung](https://github.com/processone/tsung) *(`V05`)*
- `hey` — [https://github.com/rakyll/hey](https://github.com/rakyll/hey) *(`V05`)*
- `memtier_benchmark` — [https://github.com/redis/memtier_benchmark](https://github.com/redis/memtier_benchmark) *(`V05`)*
- `Valkey` (`valkey-benchmark`) & `Redis` (`redis-benchmark`) — [https://github.com/redis/redis](https://github.com/redis/redis) *(`V05`)*
- `tcpcopy` — [https://github.com/session-replay-tools/tcpcopy](https://github.com/session-replay-tools/tcpcopy) *(`V05`)*
- `Toxiproxy` — [https://github.com/Shopify/toxiproxy](https://github.com/Shopify/toxiproxy) *(`V05`)*
- `Goose` — [https://github.com/tag1consulting/goose](https://github.com/tag1consulting/goose) *(`V05`)*
- `flent` — [https://github.com/tohojo/flent](https://github.com/tohojo/flent) *(`V05`)*
- `HammerDB` — [https://github.com/TPC-Council/HammerDB](https://github.com/TPC-Council/HammerDB) *(`V05`)*
- `Vegeta` — [https://github.com/tsenart/vegeta](https://github.com/tsenart/vegeta) *(`V05`)*
- `Valkey` (`valkey-benchmark`) & `Redis` (`redis-benchmark`) — [https://github.com/valkey-io/valkey](https://github.com/valkey-io/valkey) *(`V05`)*
- `wrk` (*Modified Apache 2.0 License v2.0.1*, renaming clause 4(e)) — [https://github.com/wg/wrk](https://github.com/wg/wrk) *(`V05`, split `T3-A08`)*
- `pgbench` — [https://www.postgresql.org/docs/current/pgbench.html](https://www.postgresql.org/docs/current/pgbench.html) *(`V05`)*

#### Continuous Benchmarking, Continuous Profiling & Case Studies (31)

- `MongoDB DSI & E-Divisive` (Daly et al., ICPE 2020) — [https://arxiv.org/abs/2003.00584](https://arxiv.org/abs/2003.00584) *(`V05`)*
- `Chromium Catapult / Pinpoint / Skia Perf` — [https://chromium.googlesource.com/catapult](https://chromium.googlesource.com/catapult) *(`V05`)*
- github.com/apache/otava — [https://github.com/apache/otava](https://github.com/apache/otava) *(`V04`, `V05`)*
- `Bencher` — [https://github.com/bencherdev/bencher](https://github.com/bencherdev/bencher) *(`V05`)*
- `github-action-benchmark` — [https://github.com/benchmark-action/github-action-benchmark](https://github.com/benchmark-action/github-action-benchmark) *(`V05`)*
- `bpftrace` (`Apache-2.0`) — [https://github.com/bpftrace/bpftrace](https://github.com/bpftrace/bpftrace) *(`V03`, `V05`, deduplicated `T3-C05`)*
- `CodSpeed` — [https://github.com/CodSpeedHQ/codspeed](https://github.com/CodSpeedHQ/codspeed) *(`V05`)*
- `Meta Dynolog` — [https://github.com/facebookincubator/dynolog](https://github.com/facebookincubator/dynolog) *(`V05`)*
- `Meta Strobelight` — [https://github.com/facebookincubator/strobelight](https://github.com/facebookincubator/strobelight) *(`V05`)*
- `google/autofdo` (`create_llvm_prof`) — [https://github.com/google/autofdo](https://github.com/google/autofdo) *(`V05`)*
- `Google Fleetbench` — [https://github.com/google/fleetbench](https://github.com/google/fleetbench) *(`V05`)*
- `google/llvm-propeller` — [https://github.com/google/llvm-propeller](https://github.com/google/llvm-propeller) *(`V05`)*
- `Perfetto` — [https://github.com/google/perfetto](https://github.com/google/perfetto) *(`V05`, `V08`)*
- `Grafana Pyroscope` — [https://github.com/grafana/pyroscope](https://github.com/grafana/pyroscope) *(`V05`)*
- `Horreum` — [https://github.com/Hyperfoil/Horreum](https://github.com/Hyperfoil/Horreum) *(`V05`)*
- `Magic-Trace` — [https://github.com/janestreet/magic-trace](https://github.com/janestreet/magic-trace) *(`V05`)*
- `LLVM BOLT` — [https://github.com/llvm/llvm-project/tree/main/bolt](https://github.com/llvm/llvm-project/tree/main/bolt) *(`V05`)*
- `Mozilla Treeherder / Perfherder / PerfCompare` — [https://github.com/mozilla/perfcompare](https://github.com/mozilla/perfcompare) *(`V05`)*
- `Mozilla Treeherder / Perfherder / PerfCompare` — [https://github.com/mozilla/treeherder](https://github.com/mozilla/treeherder) *(`V05`)*
- `Nyrkiö` — [https://github.com/nyrkio/nyrkio](https://github.com/nyrkio/nyrkio) *(`V05`)*
- `Parca` — [https://github.com/parca-dev/parca](https://github.com/parca-dev/parca) *(`V05`)*
- `Phoronix Test Suite` — [https://github.com/phoronix-test-suite/phoronix-test-suite](https://github.com/phoronix-test-suite/phoronix-test-suite) *(`V05`)*
- `ReBench` & `ReBenchDB` — [https://github.com/smarr/ReBench](https://github.com/smarr/ReBench) *(`V05`)*
- `ReBench` & `ReBenchDB` — [https://github.com/smarr/ReBenchDB](https://github.com/smarr/ReBenchDB) *(`V05`)*
- `Krun` — [https://github.com/softdevteam/krun](https://github.com/softdevteam/krun) *(`V05`)*
- `TigerBeetle` & `VOPR` — [https://github.com/tigerbeetle/tigerbeetle](https://github.com/tigerbeetle/tigerbeetle) *(`V05`)*
- `Perforator` (Yandex) — [https://github.com/yandex/perforator](https://github.com/yandex/perforator) *(`V05`)*
- `Nyrkiö` — [https://nyrkio.com/](https://nyrkio.com/) *(`V05`)*
- `Google-Wide Profiling` (Ren et al., IEEE Micro 2010) — [https://research.google/pubs/google-wide-profiling-a-continuous-profiling-infrastructure-for-data-centers/](https://research.google/pubs/google-wide-profiling-a-continuous-profiling-infrastructure-for-data-centers/) *(`V05`)*
- `Chromium Catapult / Pinpoint / Skia Perf` — [https://skia.googlesource.com/buildbot](https://skia.googlesource.com/buildbot) *(`V05`)*
- `SQLite CPU & Micro-Optimizations` (`speedtest1`) — [https://www.sqlite.org/cpu.html](https://www.sqlite.org/cpu.html) *(`V05`)*

#### Other Languages, Methodology & Standards (12)

- gernot-heiser.org/benchmarking-crimes.html — [https://gernot-heiser.org/benchmarking-crimes.html](https://gernot-heiser.org/benchmarking-crimes.html) *(`V04`)*
- github.com/bazhenov/tango — [https://github.com/bazhenov/tango](https://github.com/bazhenov/tango) *(`V04`, `V05`, `V07`)*
- github.com/HdrHistogram/HdrHistogram — [https://github.com/HdrHistogram/HdrHistogram](https://github.com/HdrHistogram/HdrHistogram) *(`V04`)*
- github.com/Netflix/concurrency-limits — [https://github.com/Netflix/concurrency-limits](https://github.com/Netflix/concurrency-limits) *(`V04`)*
- Spinnaker `kayenta` (**archived `2025-12-20`**, migrated into the Spinnaker monorepo) — [https://github.com/spinnaker/kayenta](https://github.com/spinnaker/kayenta) *(`V04`, `T3-A15`)*
- sci.greensoftware.foundation — [https://sci.greensoftware.foundation/](https://sci.greensoftware.foundation/) *(`V04`)*
- sre.google/sre-book/monitoring-distributed-systems — [https://sre.google/sre-book/monitoring-distributed-systems/](https://sre.google/sre-book/monitoring-distributed-systems/) *(`V04`)*
- brendangregg.com/tsamethod.html — [https://www.brendangregg.com/tsamethod.html](https://www.brendangregg.com/tsamethod.html) *(`V04`)*
- brendangregg.com/usemethod.html — [https://www.brendangregg.com/usemethod.html](https://www.brendangregg.com/usemethod.html) *(`V04`)*
- perfdynamics.com — [https://www.perfdynamics.com/](https://www.perfdynamics.com/) *(`V04`)*
- sigplan.org/Resources/EmpiricalEvaluation — [https://www.sigplan.org/Resources/EmpiricalEvaluation/](https://www.sigplan.org/Resources/EmpiricalEvaluation/) *(`V04`)*
- spec.org/cpu2017/Docs/runrules.html — [https://www.spec.org/cpu2017/Docs/runrules.html](https://www.spec.org/cpu2017/Docs/runrules.html) *(`V04`)*

#### Newly Verified OSS Harnesses & Industrial Case Studies (`v2` — 10 harnesses + 13 case studies) (16)

- `h2load` (`nghttp2`, `MIT`, HTTP/1.1–2–3) — [https://github.com/nghttp2/nghttp2](https://github.com/nghttp2/nghttp2) *(`v2` `tri-03`)*
- `BenchExec` (`Apache-2.0`, `cgroups`/namespaces isolation) — [https://github.com/sosy-lab/benchexec](https://github.com/sosy-lab/benchexec) *(`v2` `tri-03`)*
- `Conbench` (Apache Arrow, `MIT`, *lookback z-score*) — [https://github.com/conbench/conbench](https://github.com/conbench/conbench) *(`v2` `tri-03`)*
- `FlameScope` (Netflix, `Apache-2.0`, inactive since `2023-10-06`) — [https://github.com/Netflix/flamescope](https://github.com/Netflix/flamescope) *(`v2` `tri-03`)*
- `lkp-tests` (Intel / Linux 0-day, `GPL-2.0`, auto-bisection) — [https://github.com/intel/lkp-tests](https://github.com/intel/lkp-tests) *(`v2` `tri-03`)*
- `DeathStarBench` (`Apache-2.0`/`GPLv2`, end-to-end microservices) — [https://github.com/delimitrou/DeathStarBench](https://github.com/delimitrou/DeathStarBench) *(`v2` `tri-03`)*
- `DCPerf` / `Benchpress` (Meta, `MIT`, datacenter workloads) — [https://github.com/facebookresearch/DCPerf](https://github.com/facebookresearch/DCPerf) *(`v2` `tri-03`)*
- `MLPerf LoadGen` (`Apache-2.0`, strict arrival-rate contracts) — [https://github.com/mlcommons/inference](https://github.com/mlcommons/inference) *(`v2` `tri-03`)*
- `SkyWalking Rover` (`Apache-2.0`, on-demand eBPF profiling) — [https://github.com/apache/skywalking-rover](https://github.com/apache/skywalking-rover) *(`v2` `tri-03`)*
- DuckDB Benchmarking (`Regression.yml` A/B 5 iterations) — [https://duckdb.org/docs/2.0/dev/benchmark](https://duckdb.org/docs/2.0/dev/benchmark) *(`v2` `tri-03`)*
- ScyllaDB Performance Regression & `latte` — [https://github.com/scylladb/scylla-cluster-tests/blob/master/docs/performance/results-and-regression.md](https://github.com/scylladb/scylla-cluster-tests/blob/master/docs/performance/results-and-regression.md) *(`v2` `tri-03`)*
- FoundationDB Simulation & Circus Testing — [https://apple.github.io/foundationdb/testing.html](https://apple.github.io/foundationdb/testing.html) *(`v2` `tri-03`)*
- PostgreSQL `pgbench` (`-R` *schedule lag*) — [https://www.postgresql.org/docs/19/pgbench.html](https://www.postgresql.org/docs/19/pgbench.html) *(`v2` `tri-03`)*
- AWS Firecracker A/B (`tools/ab_test.py`) — [https://github.com/firecracker-microvm/firecracker](https://github.com/firecracker-microvm/firecracker) *(`v2` `tri-03`)*
- `aws/aperf` (`Apache-2.0`, local Rust CLI) — [https://github.com/aws/aperf](https://github.com/aws/aperf) *(`v2` `tri-03`)*
- `profile-bee` (`MIT`, local Rust/eBPF profiling) — [https://github.com/zz85/profile-bee](https://github.com/zz85/profile-bee) *(`v2` `tri-03`)*

#### LLM Skills (`SKILL.md`), Performance MCP Servers & Agentic Ecosystem (`v2` — 14 families + 12 MCP servers) (42)

- `agentskills/agentskills` (`Apache-2.0` + docs `CC-BY-4.0`, `SKILL.md` specification) — [https://github.com/agentskills/agentskills](https://github.com/agentskills/agentskills) *(`v2` `11`, `tri-03`)*
- `agentskills.io` (official `SKILL.md` specification) — [https://agentskills.io/specification](https://agentskills.io/specification) *(`v2` `tri-03`)*
- `vercel-labs/skills` (`MIT`, CLI `SKILL.md`) — [https://github.com/vercel-labs/skills](https://github.com/vercel-labs/skills) *(`v2` `11`, `tri-03`)*
- `benchflow-ai/skillsbench` (`Apache-2.0`, skill evaluation) — [https://github.com/benchflow-ai/skillsbench](https://github.com/benchflow-ai/skillsbench) *(`v2` `11`, `tri-03`)*
- `TiesPetersen/SkillBenchmark` (`MIT`, A/B skill benchmark) — [https://github.com/TiesPetersen/SkillBenchmark](https://github.com/TiesPetersen/SkillBenchmark) *(`v2` `11`, `tri-03`)*
- `anthropics/skills` (generalist catalog, 0 perf skills) — [https://github.com/anthropics/skills](https://github.com/anthropics/skills) *(`v2` `11`, `tri-03`)*
- `mohitmishra786/low-level-dev-skills` (`MIT`, systems/Linux) — [https://github.com/mohitmishra786/low-level-dev-skills](https://github.com/mohitmishra786/low-level-dev-skills) *(`v2` `11`, `tri-03`)*
- `huiali/rust-skills` (`MIT`) — [https://github.com/huiali/rust-skills](https://github.com/huiali/rust-skills) *(`v2` `11`, `tri-03`)*
- `rewrite-rs/skills` (`BSD-3-Clause`) — [https://github.com/rewrite-rs/skills](https://github.com/rewrite-rs/skills) *(`v2` `11`, `tri-03`)*
- `addyosmani/agent-skills` (`MIT`, perf checklists) — [https://github.com/addyosmani/agent-skills](https://github.com/addyosmani/agent-skills) *(`v2` `11`, `tri-03`)*
- `michael-denyer/pstack-claude` (`MIT`) — [https://github.com/michael-denyer/pstack-claude](https://github.com/michael-denyer/pstack-claude) *(`v2` `11`, `tri-03`)*
- `wieslawsoltes/Performance-Skill` (`MIT`) — [https://github.com/wieslawsoltes/Performance-Skill](https://github.com/wieslawsoltes/Performance-Skill) *(`v2` `11`, `tri-03`)*
- `jc1122/perf-benchmark-skill` (`MIT`) — [https://github.com/jc1122/perf-benchmark-skill](https://github.com/jc1122/perf-benchmark-skill) *(`v2` `11`, `tri-03`)*
- `samber/cc-skills-golang` (`MIT`, serial measurement rule) — [https://github.com/samber/cc-skills-golang](https://github.com/samber/cc-skills-golang) *(`v2` `11`, `tri-03`)*
- `eduardo-sl/go-agent-skills` (`MIT`) — [https://github.com/eduardo-sl/go-agent-skills](https://github.com/eduardo-sl/go-agent-skills) *(`v2` `11`, `tri-03`)*
- Perfetto Official AI Skill (`Apache-2.0`, priority for Collie traces) — [https://perfetto.dev/docs/getting-started/using-ai](https://perfetto.dev/docs/getting-started/using-ai) *(`v2` `11`, `tri-03`)*
- `ChromeDevTools/chrome-devtools-mcp` (`Apache-2.0` — require `--no-performance-crux --no-usage-statistics`, `website/` & Collie only) — [https://github.com/ChromeDevTools/chrome-devtools-mcp](https://github.com/ChromeDevTools/chrome-devtools-mcp) *(`v2` `11`, `tri-03`)*
- `vercel-labs/agent-skills` (`MIT`, `website/` only post-ADR 0137) — [https://github.com/vercel-labs/agent-skills](https://github.com/vercel-labs/agent-skills) *(`v2` `11`, `tri-03`)*
- `cloudflare/skills` (`Apache-2.0`, `website/` only) — [https://github.com/cloudflare/skills](https://github.com/cloudflare/skills) *(`v2` `11`, `tri-03`)*
- `addyosmani/web-quality-skills` (`MIT`, `website/` only) — [https://github.com/addyosmani/web-quality-skills](https://github.com/addyosmani/web-quality-skills) *(`v2` `11`, `tri-03`)*
- `secondsky/claude-skills` (`MIT`) — [https://github.com/secondsky/claude-skills](https://github.com/secondsky/claude-skills) *(`v2` `11`, `tri-03`)*
- `supabase/agent-skills` (`MIT`, PG/Supabase Sinks) — [https://github.com/supabase/agent-skills](https://github.com/supabase/agent-skills) *(`v2` `11`, `tri-03`)*
- `planetscale/database-skills` (`MIT`, PG Sinks) — [https://github.com/planetscale/database-skills](https://github.com/planetscale/database-skills) *(`v2` `11`, `tri-03`)*
- `neondatabase/agent-skills` (`Apache-2.0`) — [https://github.com/neondatabase/agent-skills](https://github.com/neondatabase/agent-skills) *(`v2` `11`, `tri-03`)*
- `0xDarkMatter/claude-mods` (`MIT`, `sqlite-ops`) — [https://github.com/0xDarkMatter/claude-mods](https://github.com/0xDarkMatter/claude-mods) *(`v2` `11`, `tri-03`)*
- `grafana/skills` (`Apache-2.0`, `grafana-k6` & `grafana-lgtm`) — [https://github.com/grafana/skills](https://github.com/grafana/skills) *(`v2` `11`, `tri-03`)*
- `KimDoubleB/grafana-k6-skills` (`MIT`) — [https://github.com/KimDoubleB/grafana-k6-skills](https://github.com/KimDoubleB/grafana-k6-skills) *(`v2` `11`, `tri-03`)*
- `gatling/gatling-ai-extensions` (`Apache-2.0`) — [https://github.com/gatling/gatling-ai-extensions](https://github.com/gatling/gatling-ai-extensions) *(`v2` `11`, `tri-03`)*
- `getsentry/skills` (`Apache-2.0`, out-of-stack) — [https://github.com/getsentry/skills](https://github.com/getsentry/skills) *(`v2` `11`, `tri-03`)*
- `datadog-labs/agent-skills` (`MIT`, fixed `T3-E02`, out-of-stack) — [https://github.com/datadog-labs/agent-skills](https://github.com/datadog-labs/agent-skills) *(`v2` `tri-03`)*
- `microsoft/playwright-mcp` (`Apache-2.0`, local MCP) — [https://github.com/microsoft/playwright-mcp](https://github.com/microsoft/playwright-mcp) *(`v2` `11`, `tri-03`)*
- `danielsogl/lighthouse-mcp-server` (`MIT`, MCP `website/`) — [https://github.com/danielsogl/lighthouse-mcp-server](https://github.com/danielsogl/lighthouse-mcp-server) *(`v2` `11`, `tri-03`)*
- `crystaldba/postgres-mcp` (`MIT`, `restricted` + read-only mode) — [https://github.com/crystaldba/postgres-mcp](https://github.com/crystaldba/postgres-mcp) *(`v2` `11`, `tri-03`)*
- `jparkerweb/mcp-sqlite` (`MIT`, MCP SQLite WAL) — [https://github.com/jparkerweb/mcp-sqlite](https://github.com/jparkerweb/mcp-sqlite) *(`v2` `11`, `tri-03`)*
- `antarikshc/perfetto-mcp` (`Apache-2.0`, MCP Perfetto Python) — [https://github.com/antarikshc/perfetto-mcp](https://github.com/antarikshc/perfetto-mcp) *(`v2` `11`, `tri-03`)*
- `tooluse-labs/perfetto-mcp-rs` (`MIT OR Apache-2.0`, fixed `T3-E03`) — [https://github.com/tooluse-labs/perfetto-mcp-rs](https://github.com/tooluse-labs/perfetto-mcp-rs) *(`v2` `11`, `tri-03`)*
- `grafana/mcp-grafana` (`Apache-2.0`, LGTM + Pyroscope self-hosted) — [https://github.com/grafana/mcp-grafana](https://github.com/grafana/mcp-grafana) *(`v2` `11`, `tri-03`)*
- `grafana/mcp-k6` (`AGPL-3.0`, experimental `50 VU / 5 min`) — [https://github.com/grafana/mcp-k6](https://github.com/grafana/mcp-k6) *(`v2` `11`, `tri-03`)*
- `prometheus/prometheus-mcp` (`Apache-2.0`, PromQL) — [https://github.com/prometheus/prometheus-mcp](https://github.com/prometheus/prometheus-mcp) *(`v2` `11`, `tri-03`)*
- `eunomia-bpf/MCPtrace` (`MIT`, `sudo` required without validation) — [https://github.com/eunomia-bpf/MCPtrace](https://github.com/eunomia-bpf/MCPtrace) *(`v2` `11`, `tri-03`)*
- `sched-ext/scx` (`GPL-2.0`, `scxtop`) — [https://github.com/sched-ext/scx](https://github.com/sched-ext/scx) *(`v2` `11`, `tri-03`)*
- `link0-o/PerfLens` (`Apache-2.0`, early-stage local MCP) — [https://github.com/link0-o/PerfLens](https://github.com/link0-o/PerfLens) *(`v2` `11`, `tri-03`)*

### 6.4 Verified Index of Goodfetch Repository Files & ADRs (197 paths verified on disk — 0 missing)

#### ADRs (`docs/adr/`) (29)

- [`docs/adr/0019-direct-cdp-driver-with-the-guard-as-reference.md`](../../../../docs/adr/0019-direct-cdp-driver-with-the-guard-as-reference.md) *(`reassess-01` `M04`)*
- [`docs/adr/0023-costly-controls-switchable-and-reported.md`](../../../../docs/adr/0023-costly-controls-switchable-and-reported.md) *(`reassess-01` `M04`)*
- [`docs/adr/0025-benchmark-per-verified-result-on-the-proving-ground.md`](../../../../docs/adr/0025-benchmark-per-verified-result-on-the-proving-ground.md) *(`V01`)*
- [`docs/adr/0032-one-repository-build-once-publish-per-registry-tiered-ci.md`](../../../../docs/adr/0032-one-repository-build-once-publish-per-registry-tiered-ci.md) *(`reassess-01` `M04`)*
- [`docs/adr/0040-one-resource-governor-per-engine-sized-from-measured-load.md`](../../../../docs/adr/0040-one-resource-governor-per-engine-sized-from-measured-load.md) *(`V01`)*
- [`docs/adr/0046-a-per-user-response-cache-off-by-default-with-revalidate-and-replay.md`](../../../../docs/adr/0046-a-per-user-response-cache-off-by-default-with-revalidate-and-replay.md) *(`V01`)*
- [`docs/adr/0049-supported-self-hosted-targets-and-the-exposed-daemon.md`](../../../../docs/adr/0049-supported-self-hosted-targets-and-the-exposed-daemon.md) *(`reassess-01` `M04`, `N06`)*
- [`docs/adr/0057-one-binary-carries-every-capability-under-a-size-budget-ci-enforces.md`](../../../../docs/adr/0057-one-binary-carries-every-capability-under-a-size-budget-ci-enforces.md) *(`V01`)*
- [`docs/adr/0060-distributed-and-crash-behaviour-is-simulated-on-tokio-model-checked-and-faulted-at-io-seams.md`](../../../../docs/adr/0060-distributed-and-crash-behaviour-is-simulated-on-tokio-model-checked-and-faulted-at-io-seams.md) *(`V01`)*
- [`docs/adr/0061-three-test-suites-each-run-by-one-just-command-under-a-time-budget.md`](../../../../docs/adr/0061-three-test-suites-each-run-by-one-just-command-under-a-time-budget.md) *(`V01`)*
- [`docs/adr/0062-tests-sit-beside-their-code-and-share-one-test-support-written-once.md`](../../../../docs/adr/0062-tests-sit-beside-their-code-and-share-one-test-support-written-once.md) *(`reassess-01` `M04`)*
- [`docs/adr/0064-tests-are-never-retried-and-unpinned-checks-run-as-live-checks.md`](../../../../docs/adr/0064-tests-are-never-retried-and-unpinned-checks-run-as-live-checks.md) *(`V01`)*
- [`docs/adr/0067-security-is-tested-per-trust-boundary-with-secret-canaries-and-private-fuzzing.md`](../../../../docs/adr/0067-security-is-tested-per-trust-boundary-with-secret-canaries-and-private-fuzzing.md) *(`V01`)*
- [`docs/adr/0071-performance-budgets-are-counted-per-change-and-time-is-measured-on-the-reference-host.md`](../../../../docs/adr/0071-performance-budgets-are-counted-per-change-and-time-is-measured-on-the-reference-host.md) *(`V01`)*
- [`docs/adr/0072-every-feature-in-a-generated-inventory-has-a-passing-test-and-code-coverage-and-mutants-are-signals.md`](../../../../docs/adr/0072-every-feature-in-a-generated-inventory-has-a-passing-test-and-code-coverage-and-mutants-are-signals.md) *(`V01`)*
- [`docs/adr/0074-the-goodfetch-chromium-is-gated-where-it-is-built-against-a-control-build-of-the-same-revision.md`](../../../../docs/adr/0074-the-goodfetch-chromium-is-gated-where-it-is-built-against-a-control-build-of-the-same-revision.md) *(`V01`)*
- [`docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md`](../../../../docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md) *(`V01`)*
- [`docs/adr/0087-each-product-is-an-executable-crate-that-links-only-its-crates-and-has-its-own-size-budget.md`](../../../../docs/adr/0087-each-product-is-an-executable-crate-that-links-only-its-crates-and-has-its-own-size-budget.md) *(`V01`)*
- [`docs/adr/0094-both-products-are-released-and-signed-together-and-each-test-runs-on-collie-unless-it-needs-foxhound.md`](../../../../docs/adr/0094-both-products-are-released-and-signed-together-and-each-test-runs-on-collie-unless-it-needs-foxhound.md) *(`reassess-01` `M04`)*
- [`docs/adr/0108-while-the-repository-is-private-the-release-suite-runs-its-macos-cells-on-the-owners-machine-and-its-hosted-cells-under-a-ceiling.md`](../../../../docs/adr/0108-while-the-repository-is-private-the-release-suite-runs-its-macos-cells-on-the-owners-machine-and-its-hosted-cells-under-a-ceiling.md) *(`reassess-01` `M04`)*
- [`docs/adr/0134-absolute-ceilings-and-performance-targets-join-the-per-change-budget-and-m1-ends-with-an-optimization-pass.md`](../../../../docs/adr/0134-absolute-ceilings-and-performance-targets-join-the-per-change-budget-and-m1-ends-with-an-optimization-pass.md) *(`V01`)*
- [`docs/adr/0135-while-the-repository-is-private-the-owners-machine-runs-the-pull-request-tier-in-a-throwaway-linux-vm-and-private-fuzzing-nightly.md`](../../../../docs/adr/0135-while-the-repository-is-private-the-owners-machine-runs-the-pull-request-tier-in-a-throwaway-linux-vm-and-private-fuzzing-nightly.md) *(`V01`)*
- [`docs/adr/0137-the-console-leaves-both-products-and-the-engine-and-the-owners-monitoring-tool-is-designed-apart.md`](../../../../docs/adr/0137-the-console-leaves-both-products-and-the-engine-and-the-owners-monitoring-tool-is-designed-apart.md) *(`reassess-01` `M04`, `C16`)*
- [`docs/adr/0138-a-page-is-analysed-once-costly-features-are-settings-and-run-state-commits-in-groups-at-a-chosen-durability-level.md`](../../../../docs/adr/0138-a-page-is-analysed-once-costly-features-are-settings-and-run-state-commits-in-groups-at-a-chosen-durability-level.md) *(`V01`)*
- [`docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md`](../../../../docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md) *(`V01`)*
- [`docs/adr/0141-the-kennel-is-a-tray-tool-of-its-own-workspace-that-reaches-the-daemon-as-an-observing-person-surface-and-is-published-apart-from-the-products.md`](../../../../docs/adr/0141-the-kennel-is-a-tray-tool-of-its-own-workspace-that-reaches-the-daemon-as-an-observing-person-surface-and-is-published-apart-from-the-products.md) *(`reassess-01` `M04`, `C16`)*
- [`docs/adr/0142-a-runs-state-lives-in-memory-its-run-file-is-written-in-batches-and-a-clean-stop-writes-everything.md`](../../../../docs/adr/0142-a-runs-state-lives-in-memory-its-run-file-is-written-in-batches-and-a-clean-stop-writes-everything.md) *(`V01`)*
- [`docs/adr/0143-a-crawls-browsers-grow-with-its-concurrency-a-browser-is-recycled-for-growth-after-its-warm-up-and-a-sessions-page-serves-its-next-request.md`](../../../../docs/adr/0143-a-crawls-browsers-grow-with-its-concurrency-a-browser-is-recycled-for-growth-after-its-warm-up-and-a-sessions-page-serves-its-next-request.md) *(`V01`)*
- [`docs/adr/0147-a-pages-fields-are-read-in-one-call-on-every-tier-and-a-push-takes-one-record-or-several.md`](../../../../docs/adr/0147-a-pages-fields-are-read-in-one-call-on-every-tier-and-a-push-takes-one-record-or-several.md) *(`V01`)*

#### Documentation, Configuration & Root Manifests (27)

- [`.agents/skills/quiet-benchmarking/SKILL.md`](../../../../.agents/skills/quiet-benchmarking/SKILL.md) *(`reassess-01` `M10`, `tri-03`)*
- [`.agents/skills/README.md`](../../../../.agents/skills/README.md) *(`tri-03` §6.1)*
- [`.cargo/config.toml`](../../../../.cargo/config.toml) *(`V07`)*
- [`.config/nextest.toml`](../../../../.config/nextest.toml) *(`V01`, `V07`)*
- [`.size-limit.json`](../../../../.size-limit.json) *(`V01`, `V08`)*
- [`AGENTS.md`](../../../../AGENTS.md) *(`V01`)*
- [`Cargo.toml`](../../../../Cargo.toml) *(`V01`, `V07`)*
- [`ci/runtimes.toml`](../../../../ci/runtimes.toml) *(`reassess-01` `C10`, `T3-D05`)*
- [`clippy.toml`](../../../../clippy.toml) *(`V07`)*
- [`docs/testing/benchmarking-host-contract.md`](../../../../docs/testing/benchmarking-host-contract.md) *(`V01`)*
- [`docs/testing/checks-by-role.md`](../../../../docs/testing/checks-by-role.md) *(`V01`)*
- [`docs/testing/flaky-tests-and-live-checks.md`](../../../../docs/testing/flaky-tests-and-live-checks.md) *(`V01`)*
- [`docs/testing/goodfetch-chromium.md`](../../../../docs/testing/goodfetch-chromium.md) *(`V01`)*
- [`docs/testing/merging.md`](../../../../docs/testing/merging.md) *(`V01`)*
- [`docs/testing/performance-budgets.md`](../../../../docs/testing/performance-budgets.md) *(`V01`, `V08`, `V09`)*
- [`docs/testing/property-tests-fuzzing-and-doctests.md`](../../../../docs/testing/property-tests-fuzzing-and-doctests.md) *(`V01`)*
- [`docs/testing/sdk-and-cli-tests.md`](../../../../docs/testing/sdk-and-cli-tests.md) *(`V09`)*
- [`docs/testing/simulation-model-checking-and-crash-testing.md`](../../../../docs/testing/simulation-model-checking-and-crash-testing.md) *(`V01`)*
- [`docs/testing/suites-commands-and-time-budgets.md`](../../../../docs/testing/suites-commands-and-time-budgets.md) *(`V01`)*
- [`GLOSSARY.md`](../../../../GLOSSARY.md) *(`V01`)*
- [`package.json`](../../../../package.json) *(`V08`)*
- [`pnpm-workspace.yaml`](../../../../pnpm-workspace.yaml) *(`V08`)*
- [`pyproject.toml`](../../../../pyproject.toml) *(`V09`)*
- [`rust-toolchain.toml`](../../../../rust-toolchain.toml) *(`V07`)*
- [`TESTING.md`](../../../../TESTING.md) *(`V01`, `V09`)*
- [`tsconfig.base.json`](../../../../tsconfig.base.json) *(`V08`)*
- [`vitest.config.ts`](../../../../vitest.config.ts) *(`V08`)*

#### Gate Harness (`xtask/`, `ci/`) (38)

- [`ci/fuzz-check.sh`](../../../../ci/fuzz-check.sh) *(`V01`)*
- [`ci/fuzz-nightly.sh`](../../../../ci/fuzz-nightly.sh) *(`V01`, `V07`)*
- [`ci/fuzz-user.sh`](../../../../ci/fuzz-user.sh) *(`V01`)*
- [`ci/gate-host.sh`](../../../../ci/gate-host.sh) *(`V01`)*
- [`ci/just/perf.just`](../../../../ci/just/perf.just) *(`V01`)*
- [`ci/known-failures.toml`](../../../../ci/known-failures.toml) *(`V01`)*
- [`ci/loom.toml`](../../../../ci/loom.toml) *(`V07`)*
- [`ci/miri.toml`](../../../../ci/miri.toml) *(`V07`)*
- [`ci/musl/cargo`](../../../../ci/musl/cargo) *(`V07`)*
- [`ci/musl/link-cc`](../../../../ci/musl/link-cc) *(`V07`)*
- [`ci/perf-reference.toml`](../../../../ci/perf-reference.toml) *(`V01`)*
- [`ci/perf.sh`](../../../../ci/perf.sh) *(`V07`)*
- [`ci/pgo/x86_64-unknown-linux-musl`](../../../../ci/pgo/x86_64-unknown-linux-musl) *(`V01`)*
- [`ci/quality-register.toml`](../../../../ci/quality-register.toml) *(`V01`)*
- [`ci/release/rc-benchmark.sh`](../../../../ci/release/rc-benchmark.sh) *(`V01`)*
- [`ci/t3-debt.sh`](../../../../ci/t3-debt.sh) *(`V01`)*
- [`ci/t3-run.sh`](../../../../ci/t3-run.sh) *(`V01`)*
- [`ci/test-health/constrained.sh`](../../../../ci/test-health/constrained.sh) *(`V08`)*
- ``xtask/compare-collie`` *(absent in current revision)* *(`V01`)*
- [`xtask/src/counts.rs`](../../../../xtask/src/counts.rs) *(`V01`)*
- [`xtask/src/gate/host.rs`](../../../../xtask/src/gate/host.rs) *(`V01`)*
- [`xtask/src/perf/budget.rs`](../../../../xtask/src/perf/budget.rs) *(`V08`)*
- [`xtask/src/perf/checkpoint_series.rs`](../../../../xtask/src/perf/checkpoint_series.rs) *(`V01`)*
- [`xtask/src/perf/measure.rs`](../../../../xtask/src/perf/measure.rs) *(`V08`)*
- [`xtask/src/perf`](../../../../xtask/src/perf) *(`V01`)*
- [`xtask/src/pgo/refresh.rs`](../../../../xtask/src/pgo/refresh.rs) *(`reassess-01` `B03`)*
- [`xtask/src/pgo/training.rs`](../../../../xtask/src/pgo/training.rs) *(`reassess-01` `B02`, `B03`)*
- [`xtask/src/pgo/validate.rs`](../../../../xtask/src/pgo/validate.rs) *(`reassess-01` `B03`)*
- [`xtask/src/register/manifest.rs`](../../../../xtask/src/register/manifest.rs) *(`V01`)*
- [`xtask/src/rss/ceilings.rs`](../../../../xtask/src/rss/ceilings.rs) *(`V01`)*
- [`xtask/src/rss/crawl.rs`](../../../../xtask/src/rss/crawl.rs) *(`reassess-01` `B02`, `B08`)*
- [`xtask/src/rss/peak.rs`](../../../../xtask/src/rss/peak.rs) *(`reassess-01` `M07`)*
- [`xtask/src/rss/report.rs`](../../../../xtask/src/rss/report.rs) *(`reassess-01` `M09`)*
- [`xtask/src/rss`](../../../../xtask/src/rss) *(`V01`)*
- [`xtask/src/size/budget.rs`](../../../../xtask/src/size/budget.rs) *(`V01`)*
- [`xtask/src/size`](../../../../xtask/src/size) *(`V01`)*
- [`xtask/src/targets/measured.rs`](../../../../xtask/src/targets/measured.rs) *(`reassess-01` `B08`)*
- [`xtask/src/targets`](../../../../xtask/src/targets) *(`V01`)*

#### Benchmark Harness (`goodfetch-bench/`, `bench/`, `proving-ground/`) (23)

- ``bench/adapters/playwright`` *(absent in current revision)* *(`V01`)*
- ``bench/node_modules`` *(absent in current revision)* *(`V01`)*
- [`bench/review-windows.toml`](../../../../bench/review-windows.toml) *(`V01`)*
- [`goodfetch-bench/calibration.toml`](../../../../goodfetch-bench/calibration.toml) *(`V01`)*
- [`goodfetch-bench/competitors`](../../../../goodfetch-bench/competitors) *(`V01`)*
- [`goodfetch-bench/scaffolds`](../../../../goodfetch-bench/scaffolds) *(`V01`)*
- [`goodfetch-bench/src/baseline.rs`](../../../../goodfetch-bench/src/baseline.rs) *(`V01`)*
- [`goodfetch-bench/src/bricks.rs`](../../../../goodfetch-bench/src/bricks.rs) *(`V01`)*
- [`goodfetch-bench/src/calibrate.rs`](../../../../goodfetch-bench/src/calibrate.rs) *(`reassess-01` `B04`, `B11`)*
- [`goodfetch-bench/src/calibration.rs`](../../../../goodfetch-bench/src/calibration.rs) *(`reassess-01` `B11`)*
- [`goodfetch-bench/src/compare.rs`](../../../../goodfetch-bench/src/compare.rs) *(`V01`)*
- [`goodfetch-bench/src/identity.rs`](../../../../goodfetch-bench/src/identity.rs) *(`V01`)*
- [`goodfetch-bench/src/lib.rs`](../../../../goodfetch-bench/src/lib.rs) *(`V01`)*
- [`goodfetch-bench/src/lock.rs`](../../../../goodfetch-bench/src/lock.rs) *(`V01`)*
- [`goodfetch-bench/src/main.rs`](../../../../goodfetch-bench/src/main.rs) *(`V01`)*
- [`goodfetch-bench/src/open_loop.rs`](../../../../goodfetch-bench/src/open_loop.rs) *(`V01`)*
- [`goodfetch-bench/src/pgo.rs`](../../../../goodfetch-bench/src/pgo.rs) *(`V07`)*
- [`goodfetch-bench/src/platform/linux.rs`](../../../../goodfetch-bench/src/platform/linux.rs) *(`V07`)*
- [`goodfetch-bench/src/profiler.rs`](../../../../goodfetch-bench/src/profiler.rs) *(`V07`)*
- [`goodfetch-bench/src/release_gate.rs`](../../../../goodfetch-bench/src/release_gate.rs) *(`V01`)*
- [`goodfetch-bench/src/stats.rs`](../../../../goodfetch-bench/src/stats.rs) *(`V01`, `V07`)*
- [`goodfetch-bench/src/telemetry.rs`](../../../../goodfetch-bench/src/telemetry.rs) *(`reassess-01` `C12`)*
- [`goodfetch-bench/src/valgrind.rs`](../../../../goodfetch-bench/src/valgrind.rs) *(`V07`)*

#### Rust Crates (`crates/`) (21)

- [`crates/foxhound`](../../../../crates/foxhound) *(`V01`)*
- [`crates/foxhound/goodfetch-foxhound/examples/counts-extraction.rs`](../../../../crates/foxhound/goodfetch-foxhound/examples/counts-extraction.rs) *(`V01`)*
- [`crates/foxhound/goodfetch-foxhound/examples/counts.rs`](../../../../crates/foxhound/goodfetch-foxhound/examples/counts.rs) *(`V01`)*
- [`crates/foxhound/goodfetch-frontier/tests/it/seeds_in_memory.rs`](../../../../crates/foxhound/goodfetch-frontier/tests/it/seeds_in_memory.rs) *(`V01`)*
- [`crates/goodfetch-counted-work`](../../../../crates/goodfetch-counted-work) *(`V01`)*
- [`crates/goodfetch-counted-work/src/lib.rs`](../../../../crates/goodfetch-counted-work/src/lib.rs) *(`V01`, `V07`)*
- [`crates/goodfetch-counted-work/src/sync.rs`](../../../../crates/goodfetch-counted-work/src/sync.rs) *(`V07`)*
- [`crates/goodfetch-engine/benches/heap.rs`](../../../../crates/goodfetch-engine/benches/heap.rs) *(`V07`)*
- [`crates/goodfetch-engine/benches/instructions.rs`](../../../../crates/goodfetch-engine/benches/instructions.rs) *(`V07`)*
- [`crates/goodfetch-engine/build.rs`](../../../../crates/goodfetch-engine/build.rs) *(`V07`)*
- [`crates/goodfetch-engine/examples/counts.rs`](../../../../crates/goodfetch-engine/examples/counts.rs) *(`V01`)*
- [`crates/goodfetch-engine/src/endpoint/tests.rs`](../../../../crates/goodfetch-engine/src/endpoint/tests.rs) *(`V07`)*
- [`crates/goodfetch-engine/src/engine_context.rs`](../../../../crates/goodfetch-engine/src/engine_context.rs) *(`V07`)*
- [`crates/goodfetch-engine/src/heap.rs`](../../../../crates/goodfetch-engine/src/heap.rs) *(`V07`)*
- [`crates/goodfetch-engine/tests/it/heap.rs`](../../../../crates/goodfetch-engine/tests/it/heap.rs) *(`V01`)*
- [`crates/goodfetch-page/examples/counts.rs`](../../../../crates/goodfetch-page/examples/counts.rs) *(`V01`)*
- [`crates/goodfetch-runtime/src/lib.rs`](../../../../crates/goodfetch-runtime/src/lib.rs) *(`V07`)*
- [`crates/goodfetch-simulation`](../../../../crates/goodfetch-simulation) *(`V01`)*
- [`crates/goodfetch-simulation/src/lib.rs`](../../../../crates/goodfetch-simulation/src/lib.rs) *(`V01`)*
- [`crates/goodfetch-test-support/src/callgrind.rs`](../../../../crates/goodfetch-test-support/src/callgrind.rs) *(`V01`)*
- [`crates/goodfetch-test-support/src/counting_vfs.rs`](../../../../crates/goodfetch-test-support/src/counting_vfs.rs) *(`V01`, `V07`)*

#### TypeScript SDKs & Website (`sdks/typescript/`, `website/`) (11)

- [`sdks/typescript/collie-client/src/attached-engine.ts`](../../../../sdks/typescript/collie-client/src/attached-engine.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/framing.ts`](../../../../sdks/typescript/collie-client/src/framing.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/rpc.ts`](../../../../sdks/typescript/collie-client/src/rpc.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/schema.ts`](../../../../sdks/typescript/collie-client/src/schema.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/stream.ts`](../../../../sdks/typescript/collie-client/src/stream.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/websocket-transport.ts`](../../../../sdks/typescript/collie-client/src/websocket-transport.ts) *(`V08`)*
- [`sdks/typescript/collie/src/protocol-counts.test.ts`](../../../../sdks/typescript/collie/src/protocol-counts.test.ts) *(`V08`)*
- [`sdks/typescript/collie/tests/install.install.test.ts`](../../../../sdks/typescript/collie/tests/install.install.test.ts) *(`V08`)*
- [`sdks/typescript/foxhound/src/workers.ts`](../../../../sdks/typescript/foxhound/src/workers.ts) *(`V08`)*
- [`website/package.json`](../../../../website/package.json) *(`V08`)*
- [`website/tests/pages-axe.spec.ts`](../../../../website/tests/pages-axe.spec.ts) *(`V08`)*

#### Python SDKs (`sdks/python/`) (15)

- [`sdks/python/collie-client/pyproject.toml`](../../../../sdks/python/collie-client/pyproject.toml) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/__init__.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/__init__.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_attached_engine.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_attached_engine.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_framing.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_framing.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_opening_loop.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_opening_loop.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_rpc.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_rpc.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_shared_subscription.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_shared_subscription.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_websocket_transport.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_websocket_transport.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/portal.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/portal.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/schema.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/schema.py) *(`V09`)*
- [`sdks/python/collie-client/tests/unit/test_client_import_cost.py`](../../../../sdks/python/collie-client/tests/unit/test_client_import_cost.py) *(`V09`)*
- [`sdks/python/collie/src/goodfetch_collie/__init__.py`](../../../../sdks/python/collie/src/goodfetch_collie/__init__.py) *(`V09`)*
- [`sdks/python/collie/tests/integration/test_collie_attached.py`](../../../../sdks/python/collie/tests/integration/test_collie_attached.py) *(`V09`)*
- [`sdks/python/collie/tests/unit/test_protocol_counts.py`](../../../../sdks/python/collie/tests/unit/test_protocol_counts.py) *(`V09`)*
- [`sdks/python/foxhound/tests/integration/test_import_cost.py`](../../../../sdks/python/foxhound/tests/integration/test_import_cost.py) *(`V09`)*

#### R&D Archives (`rnd/` — inspiration only) (27)

- [`rnd/lab`](../../../../rnd/lab) *(`V01`)*
- [`rnd/lab/README.md`](../../../../rnd/lab/README.md) *(`V01`)*
- [`rnd/lab/claims`](../../../../rnd/lab/claims) *(`V01`)*
- [`rnd/lab/decisions`](../../../../rnd/lab/decisions) *(`V01`)*
- [`rnd/lab/hosts/local-controlled.json`](../../../../rnd/lab/hosts/local-controlled.json) *(`V01`)*
- [`rnd/research`](../../../../rnd/research) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/archive/2026-10-07-benchmark-and-runtime.md`](./2026-10-07-benchmark-and-runtime.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/archive/2026-10-07-benchmark-audit-followup.md`](./2026-10-07-benchmark-audit-followup.md) *(`V01`)*
- [`rnd/research/competition/archive/2026-10-07-crawl-engines.md`](../../competition/archive/2026-10-07-crawl-engines.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/archive/2026-10-07-lab-storage-engineering.md`](../../architecture-and-engines/crawl-and-storage/archive/2026-10-07-lab-storage-engineering.md) *(`V01`)*
- [`rnd/research/testing-and-ci/2026-10-07-lab-testing-engineering.md`](../../testing-and-ci/2026-10-07-lab-testing-engineering.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/archive/2026-10-07-stagehand-cdp-latency.md`](./2026-10-07-stagehand-cdp-latency.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/archive/2026-10-08-workflow-and-shared-sqlite.md`](../../architecture-and-engines/crawl-and-storage/archive/2026-10-08-workflow-and-shared-sqlite.md) *(`V01`)*
- [`rnd/research/engineering-methods/2026-10-31-llm-planning-cross-cutting-failures`](../../engineering-methods/2026-10-31-llm-planning-cross-cutting-failures/) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-01-per-unit-path-architecture/strand-a-crawlers.md`](../../architecture-and-engines/crawl-and-storage/2026-11-01-per-unit-path-architecture/strand-a-crawlers.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-06-cheap-rule-matching-and-streaming.md`](../../architecture-and-engines/crawl-and-storage/2026-11-06-cheap-rule-matching-and-streaming.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-06-crawler-frontier-persistence.md`](../../architecture-and-engines/crawl-and-storage/2026-11-06-crawler-frontier-persistence.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-06-peak-memory/2026-11-06-foxhound-peak-memory.md`](../2026-11-06-peak-memory/2026-11-06-foxhound-peak-memory.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-06-spider-gap.md`](../2026-11-06-spider-gap.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-06-spider-main-text.md`](../../architecture-and-engines/crawl-and-storage/2026-11-06-spider-main-text.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-06-peak-memory/2026-11-07-peak-memory-cuts.md`](../2026-11-06-peak-memory/2026-11-07-peak-memory-cuts.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-06-peak-memory/2026-11-07-peak-memory-gap.md`](../2026-11-06-peak-memory/2026-11-07-peak-memory-gap.md) *(`V01`)*
- [`rnd/research/competition/2026-11-07-rust-competitors.md`](../../competition/2026-11-07-rust-competitors.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-12-filter-lists-blocking-without-pause.md`](../../architecture-and-engines/crawl-and-storage/2026-11-12-filter-lists-blocking-without-pause.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-12-main-base-run.md`](../2026-11-12-main-base-run.md) *(`V01`)*
- [`rnd/research/competition/2026-12-02-oss-competitors-landscape.md`](../../competition/2026-12-02-oss-competitors-landscape.md) *(`V01`)*
- [`rnd/research/README.md`](../../../../rnd/research/README.md) *(`V01`)*

#### Other Repository Files (6)

- [`.oxlintrc.json`](../../../../.oxlintrc.json) *(`V08`)*
- [`docs/adr`](../../../../docs/adr) *(`V01`)*
- [`docs/root/benchmarks.md`](../../../../docs/root/benchmarks.md) *(`V01`)*
- [`docs/testing`](../../../../docs/testing) *(`V01`)*
- [`playwright.config.ts`](../../../../playwright.config.ts) *(`V08`)*
- [`test-support/python/src/goodfetch_test_support/protocol_counts.py`](../../../../test-support/python/src/goodfetch_test_support/protocol_counts.py) *(`V09`)*
