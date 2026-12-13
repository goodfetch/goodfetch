# State of the Art in Performance Testing, Benchmarking & Metrology — Scientific Synthesis, Multi-Language Deep Dive, Live Goodfetch Audit & Agentic Ecosystem (`v2`)

> [!IMPORTANT]
> **Version:** **Consolidated `v2`** (supersedes `v1`, archived outside Git in the session scratch backup `scratch/v1-backup/performance-testing-sota-report.md`) · **Date:** `2026-12-05` · **Verified reference commit (strict read-only):** `b9186e5910adf3418033e45ff54d4f9affbae4a9` (`goodfetch` repository root, **0** repository files modified; local working tree carrying `M rnd/research/README.md` and `?? rnd/research/competition/2026-12-02-oss-competitors-landscape.md`, see `§1.1`).
> **Release status & budget framework:** `pre-release` ([AGENTS.md](../../../../AGENTS.md#L11-L20)) · **Financial policy:** **0 € additional spend** beyond the already authorized Hetzner Cloud CCX53 server (`1.017 €/h incl. VAT`, `500 GB` volume ~`25 €/month`, GitHub Actions cap `20 USD/month` — [ADR 0076](../../../../docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md#L28-L36)).
> **Verification status (honest, without self-validating `PASS` badges):** consolidated from **4 successive passes** — (1) initial `v1` drafting and presence/count self-audits `06` & `10` (*limitations documented in Part VI*), (2) **double blind adversarial review** (`Fable 5.2 High` `s1`–`s6` & `Astra 6.2 Extra High` `s1`–`s6`), (3) **independent 3-way arbitration** (`performance-testing-3way-triangulation.md`, archived outside Git, `191` raw points / `171` distinct), and (4) **second-pass independent reassessment** (`reassess-01-repo.md`, `85` items; `reassess-02-sci-oss.md`, `106` items — session scratch annexes archived outside Git).
> **Scope:** live audit of the Goodfetch repository (separating **20 real code bugs** `B01`–`B20` from documentation drifts), live hardware profile of the CCX53 KVM host, generalist scientific synthesis (silicon, binary, memory, OS, statistics, `16` 2024–2026 research fronts, `147` distinct OSS tools + `10` complementary harnesses, `10 + 13 = 23` industrial case studies), unified **LLM Skills (`SKILL.md`), `12` perf MCP servers & `23` agentic benchmarks** landscape, and specialized deep dives for **Rust (`1.99.0` pin / `1.100.1` upstream)**, **TypeScript `7.0.2` / `7.1 RC` / Node `26` LTS / V8**, and **Python / CPython (`3.11` → `3.15`)**.
> **Encyclopedic companion:** 100% deduplicated A → Z Glossary (**`426` unique canonical terms** = `328` `v1` + `98` net new terms with 0 duplicates, plus **`10` optional Goodfetch governance terms** in a separate sub-table), layer index, and verified primary bibliography in [2026-12-04-performance-testing-glossary-and-sources.md](./2026-12-04-performance-testing-glossary-and-sources.md).

---

## Table of Contents

- [Map of Annexes, Reviews & Companion](#map-of-annexes-reviews--companion)
- [0. Executive Summary](#0-executive-summary)
- [Part I — Archaeology, Current State, 20 Live Bugs & CCX53 Profile of Goodfetch](#part-i--archaeology-current-state-20-live-bugs--ccx53-profile-of-goodfetch)
  - [1.1 R&D Reports Already Present in `rnd/research/` & `rnd/lab/`](#11-rd-reports-already-present-in-rndresearch--rndlab)
  - [1.2 Key Architecture Decisions (29 ADRs)](#12-key-architecture-decisions-29-adrs)
  - [1.3 The Two Production Harnesses: Test Gates `T0`–`T4` vs `goodfetch-bench`](#13-the-two-production-harnesses-test-gates-t0t4-vs-goodfetch-bench)
  - [1.4 Unactivated Switches, Expanded Documentation Drifts & Tickets](#14-unactivated-switches-expanded-documentation-drifts--tickets)
  - [1.5 Real Bugs in Live Goodfetch Code (commit `b9186e5910` — 20 defects: 11 C, 7 M, 2 m)](#15-real-bugs-in-live-goodfetch-code-commit-b9186e5910--20-defects-11-c-7-m-2-m)
  - [1.6 Verified Live Hardware Profile of the CCX53 Host under KVM](#16-verified-live-hardware-profile-of-the-ccx53-host-under-kvm)
- [Part II — High Engineering & Fundamental Science (Generalist, All Languages)](#part-ii--high-engineering--fundamental-science-generalist-all-languages)
  - [2.1 Silicon, Microarchitecture, Binary, Hexadecimal, Compiler & Formal Methods Layer](#21-silicon-microarchitecture-binary-hexadecimal-compiler--formal-methods-layer)
  - [2.2 Memory, Caches, OS/Kernel, Storage, Network & Concurrency/Runtimes Layer](#22-memory-caches-oskernel-storage-network--concurrencyruntimes-layer)
  - [2.3 Scientific Methodology, Queueing Theory, Statistics, `CPD` & 2024–2026 Advances](#23-scientific-methodology-queueing-theory-statistics-cpd--20242026-advances)
  - [2.4 Multi-Language Open-Source Landscape & 23 Industrial Case Studies](#24-multi-language-open-source-landscape--23-industrial-case-studies)
  - [2.5 Unified Landscape: LLM Skills (`SKILL.md`), 12 Perf MCP Servers & 23 Agentic Benchmarks (2024–2026)](#25-unified-landscape-llm-skills-skillmd-12-perf-mcp-servers--23-agentic-benchmarks-20242026)
- [Part III — Specialized Deep Dive: Rust, TypeScript & Python — and Cross-Mapping with the Generalist Layer](#part-iii--specialized-deep-dive-rust-typescript--python--and-cross-mapping-with-the-generalist-layer)
  - [3.1 Unified Cross-Mapping Matrix (14 CS Axes)](#31-unified-cross-mapping-matrix-14-cs-axes)
  - [3.2 Deep Symmetries & Cross-Language Boundaries in Goodfetch](#32-deep-symmetries--cross-language-boundaries-in-goodfetch)
  - [3.3 Rust Specialization](#33-rust-specialization)
  - [3.4 TypeScript / JS / V8 / Browser Specialization](#34-typescript--js--v8--browser-specialization)
  - [3.5 Python / CPython Specialization (3.11 → 3.15)](#35-python--cpython-specialization-311--315)
- [Part IV — Gap Analysis & Revised 0 € Roadmap for Goodfetch](#part-iv--gap-analysis--revised-0--roadmap-for-goodfetch)
  - [4.1 Exact Anatomy of `P0` CLI Commands (`main.rs:522-597`)](#41-exact-anatomy-of-p0-cli-commands-mainrs522-597)
  - [4.2 `P0` — Code & Metrology Prerequisites + `P0b` Baseline (Combined `T3` Quiet Window)](#42-p0--code--metrology-prerequisites--p0b-baseline-combined-t3-quiet-window)
  - [4.3 `P1` — SDK Robustness, Longitudinal `T3`/`E-Divisive` Tracking & Documentation Hygiene](#43-p1--sdk-robustness-longitudinal-t3e-divisive-tracking--documentation-hygiene)
  - [4.4 `P2` — Targeted EPYC/KVM-Compatible Extensions (Preceded by Measurement)](#44-p2--targeted-epyckvm-compatible-extensions-preceded-by-measurement)
  - [4.5 `P3` — Conditional Research & Explicitly Retired Options](#45-p3--conditional-research--explicitly-retired-options)
  - [4.6 The 6 Decisions Reserved for Owner Authority](#46-the-6-decisions-reserved-for-owner-authority)
- [Part V — Express Glossary (Top 35 Essential Terms) & Pointer to the Full Encyclopedia](#part-v--express-glossary-top-35-essential-terms--pointer-to-the-full-encyclopedia)
- [Part VI — Methodology & Full Traceability of the 4 Verification Passes (`v1 → v2`)](#part-vi--methodology--full-traceability-of-the-4-verification-passes-v1--v2)

---

### Map of Annexes, Reviews & Companion

This **`v2`** master report condenses and corrects **4,431 lines (~847.5 KiB)** of research annexes (`01`–`11`), **978 lines (~210.0 KiB)** of blind adversarial reviews, **1,849 lines (~405.9 KiB)** of 3-way arbitration, and **498 lines (~174.1 KiB)** of second-pass independent reassessment. The former self-validating `PASS` badges from `v1` have been removed (`C17`) and replaced with the actual verification status of each document:

| Track | Reference / Artifact | Verified Volume | Main Contents | Actual Verification Status |
| :--- | :--- | ---: | :--- | :--- |
| **`v2` Companion** | [2026-12-04-performance-testing-glossary-and-sources.md](./2026-12-04-performance-testing-glossary-and-sources.md) | 1,548 l. · ~266.0 KiB *(v1 archive: 1,270 l. · 223.8 KiB)* | A → Z Glossary (**`426` unique canonical terms** = `328` `v1` + `98` net new with `0` duplicates; `+ 10` Goodfetch governance terms in a separate sub-table) and `v2` primary bibliography (**`160` unique papers**, **`116` DOIs**, **`39` `arXiv`**, **`21` PEPs**, **`402` unique OSS URLs**, **`197` Goodfetch repo paths** including `+9` ADRs `M04`; *deduplicated `v1` baseline: `110` papers, `94` Crossref DOIs + JSTOR Holm, `15` `arXiv` across the initial `8` tracks excluding annex `11`, `18` PEPs, `344` OSS URLs*). | Dedicated companion (`v2`-aligned) |
| **3-Way Arbitration** | `performance-testing-3way-triangulation.md` *(session scratch, archived outside Git)* | 1,031 l. · 198.8 KiB | Consolidated triangulation synthesis (`191` raw points / `171` distinct, `20` code bugs, CCX53 probe, `v1 → v2` errata, `98` net terms + `10` governance). | Arbitrated *(pass-2 refinements integrated here)* |
| **Blind Review #1** | `fable-5-2-consolidated-review.md` *(session scratch, archived outside Git)* | 658 l. · 81.9 KiB | Blind adversarial review `Fable 5.2 High` (`s1`–`s6`, score `5.8/10`, annex `11` excluded by `prompt-6.md:6`). | Arbitrated (`7` true FPs after pass 2) |
| **Blind Review #2** | `codex-astra-6-2-consolidated-review.md` *(session scratch, archived outside Git)* | 320 l. · 128.0 KiB | Blind adversarial review `Astra 6.2 Extra High` (`s1`–`s6`, score `6.57/10`, including annex `11`). | Arbitrated (`4` true FPs / over-validations) |
| **Pass 2 — Repo** | `reassess-01-repo.md` *(session scratch annex, archived outside Git)* | 231 l. · 88.3 KiB | Line-by-line independent reassessment of the `85` `tri-01` items (`61` unchanged, `22` refined, `2` reversed: `FPF1`, `FPA5`). | Authoritative `v2` contract |
| **Pass 2 — Sci/OSS** | `reassess-02-sci-oss.md` *(session scratch annex, archived outside Git)* | 267 l. · 85.8 KiB | Independent reassessment of the `106` `tri-02` + `tri-03` items (`0` reversed, `5` refined, Crossref/GitHub/Python/CPython `v3.10.0`). | Authoritative `v2` contract |
| **Slices `tri-01..03`** | `tri-01-repo-and-code.md` · `tri-02-science-hw-stats.md` · `tri-03-oss-lang-skills.md` *(session scratch, archived outside Git)* | 348 + 209 + 261 l. | Detailed arbitrations by domain: Repo/Code (`85`), Science/HW/Stats (`49`), OSS/Languages/Skills (`57`). | Arbitration archives |
| **Annex 01** | `01-repo-audit.md` *(session scratch annex, archived outside Git)* | 298 l. · 48.8 KiB | Initial `v1` repo audit (`20` R&D rows, `20` ADRs, `T0`–`T4` vs `goodfetch-bench`, `57` bricks). | `v1` baseline *(corrected here: `B01`–`B20`, `C08`, `C20`–`C21`)* |
| **Annex 02** | `02-lowlevel-hw-binary-compiler.md` *(session scratch annex, archived outside Git)* | 567 l. · 109.2 KiB | Silicon/PMU/`TMAM`/`Roofline`, binary/hex/ELF, Mytkowicz & `STABILIZER`, PGO/`BOLT`/`Propeller`, `uiCA`/`llvm-mca`, DBI, codegen, `WCET`, complexity fuzzing, `constant-time`. | `v1` baseline *(corrected here: `T2-A01`–`A13`)* |
| **Annex 03** | `03-memory-cache-os-runtime.md` *(session scratch annex, archived outside Git)* | 569 l. · 113.4 KiB | Cross-OS memory, TLB/`THP`/`mTHP`/NUMA, page cache, allocators/DHAT/WSS/`DAMON`, 3C/4C caches, `RDT`, `false sharing`, `pahole`, MRC/`S3-FIFO`/`SIEVE`, eBPF/`PSI`/`cgroup v2`, `io_uring`/`RUM`/`SNIA PTS`, `tc netem`/`BBR`, `Coz`, Flame Graphs, `wPerf`, async, `Krun`/GC. | `v1` baseline *(corrected here: `T2-B01`–`B12`)* |
| **Annex 04** | `04-methodology-stats-load.md` *(session scratch annex, archived outside Git)* | 582 l. · 114.0 KiB | 5-axis taxonomy, laws (Little/Amdahl/Gustafson/`USL`/Kendall/Kingman), USE/RED/TSA, *Tail at Scale*, `Coordinated Omission`, mergeable sketches, metastability, foundational papers, pairing (`Duet`/`Tango`), tests & effects, FWER/FDR, `TOST`/`ROPE`, `A/A`, `CPD`, influence models. | `v1` baseline *(corrected here: `T2-C01`–`C24`)* |
| **Annex 05** | `05-oss-tools-cases.md` *(session scratch annex, archived outside Git)* | 589 l. · 136.7 KiB | **`151` rows (`147` distinct tools**, `4` duplicates: `NBomber`, `perflock`, `Hyperfoil`, `asv`), `10` initial case studies, licenses & `0 €` compatibility. | `v1` baseline *(corrected here: `T3-A01`–`B06`)* |
| **Audit 06** | `06-verification-audit.md` *(session scratch annex, archived outside Git)* | 123 l. · 20.1 KiB | `v1` presence/count self-audit log for tracks `01`–`05` and disambiguation rules. | `v1` presence check *(non-behavioral)* |
| **Annex 07** | `07-deep-rust.md` *(session scratch annex, archived outside Git)* | 385 l. · 85.0 KiB | Rust specialization (`rustc`/LLVM, `musl`, PGO/`BOLT`, `gungraun`/`divan`/`tango-bench`/`dhat-rs`, `tokio` `RuntimeMetrics`, `dudect-bencher`, SQLite/`lol_html`/`adblock-rust`). | `v1` baseline *(corrected here: `T3-D01`–`D04`)* |
| **Annex 08** | `08-deep-typescript.md` *(session scratch annex, archived outside Git)* | 446 l. · 74.0 KiB | TypeScript `7` (`tsgo`) specialization, V8 4 tiers/ICs/Orinoco, Node (`24`/`26` LTS, `libuv`, `ELU`, `AsyncContextFrame`), Core Web Vitals (`INP`/`LoAF`), CDP/Perfetto. | `v1` baseline *(corrected here: `T3-D05`–`D10`)* |
| **Annex 09** | `09-deep-python.md` *(session scratch annex, archived outside Git)* | 456 l. · 76.1 KiB | Python/CPython specialization (`3.11` → `3.15`, PEPs 412–810, `3.14.5` incremental GC revert, `Tachyon`, `pymalloc`/`mimalloc`, `memray`, `pyperf`, free-threading, `PyO3` vs IPC). | `v1` baseline *(corrected here: `T3-D11`–`D16`)* |
| **Audit 10** | `10-lang-verification-audit.md` *(session scratch annex, archived outside Git)* | 88 l. · 14.3 KiB | `v1` presence/count self-audit log for tracks `07`–`09` (*erroneously introduced the `pymalloc 3.12+` regression, fixed to `v3.10.0+` here*). | `v1` presence check *(regression `C15` fixed)* |
| **Annex 11** | `11-llm-perf-skills.md` *(session scratch annex, archived outside Git)* | 328 l. · 55.9 KiB | Dedicated track on LLM Agent Skills (`SKILL.md`), perf MCP servers & agentic benchmarks (`2024–2026`). | Integrated & purged in `§2.5` *(ADR 0137, `T3-E01`–`E09`)* |

---

## 0. Executive Summary

### Direct Answers to the Key Questions

1. **What is Goodfetch's actual coverage level today (design vs operation)?**
   A sharp distinction must be drawn between **designed architecture** and **operational readiness** at commit `b9186e5910` (`N01`):
   - **In design**, on the Rust and harness side, Goodfetch sits at a **high industrial standard** (comparable to SQLite, `rustc-perf`, MongoDB Evergreen, ClickHouse): dual deterministic track (`goodfetch-counted-work` + `gungraun = "=0.20.0"` Callgrind/DHAT), `Quality register` (`192` rows: `52 enforced`, `140 telemetry`), and a unified cross-OS harness (`goodfetch-bench`, 3 layers, **57 Layer 1 `BrickSpec`s**, pure-Rust open-loop `HdrHistogram`, randomized paired blocks, Holm-Bonferroni FWER, `TOST`/`ROPE`, `worst-rank`, native Rust **E-Divisive** change-point detection, `LazyFS`).
   - **In operation**, the current state **does not yet permit** launching `baseline-0` or flipping to a blocking gate (`GATING::Enforced`): beyond still-inactive switches (`GATING = Gating::Informational`, `calibrated = false`, `ci/rss-ceilings.toml` absent, `bench/results/` absent, `bench/review-windows.toml` empty), the live code audit exposes **20 real bugs** (`§1.5`: **11 Critical `B01`–`B11`**, **7 Major `B12`–`B17`, `B19`**, **2 Minor `B18`, `B20`**). Specifically, **`just bench calibrate-aa` (`B04`) and `just bench baseline-0` (`B05`) fail or time errors (`ExitCode::from(2)`)**, the **shared host lock locks two different files (`B01`)**, and the **PGO *held-out* contract is broken (`B02` `scale.test` leak + `B03` `HELD_OUT ⊂ TRAINING`, `ci/pgo/` frozen at `2026-11-17`)**. Moreover, Callgrind/DHAT only run in **`T3`** (`t3-run.sh:834-835`): flipping `GATING::Enforced` blocks no `T1`/`T2` merge (`N01`). Finally, the **TypeScript and Python SDKs** accumulate 3 concrete WebSocket defects (`B14`–`B16`) and remain lightly instrumented for memory/latency.

2. **Why structurally separate *Test Harness* and *Perf Harness*?**
   The **`23` industrial case studies** (`10` canonical + `13` complementary in `§2.4.2`) show that while the CI stage varies (pre-merge interleaved A/B at ClickHouse, post-merge on `rustc-perf`, or integration at Firecracker), all explicitly separate *functional correctness* (maximum parallelism on debug/instrumented builds, binary oracle) from *performance metrology* (either **deterministic counting** immune to shared-host noise, or **isolated exclusive execution** on release/LTO/PGO builds with statistical inference, or paired A/B interleaving). In Goodfetch, this separation **is designed but broken by default (`C01`/`B01`)**: only the **name** `goodfetch-bench-host.lock` is shared; `ci/gate-host.sh` locks `<git-common-dir>/goodfetch-bench-host.lock` (via `GOODFETCH_QUIET_SHARE_LOCK`) whereas `goodfetch-bench` locks `/tmp/goodfetch-bench-host.lock` and ignores that variable — both `flock` calls target two distinct inodes and therefore do not exclude each other until `P0.1` is merged.

3. **What does this `v2` study add over the archived research in `rnd/` and `v1`?**
   The R&D notes in `rnd/research/` (**`10` `## ` sections and `34` link rows** in `README.md` at `HEAD` `b9186e5910`, or **`11` sections / `35` rows** with the uncommitted local edit `M rnd/research/README.md`, grouped into `20` rows in Annex `01 §1.1` — `C21`) had already established solid fundamentals (CI variance, Kalibera-Jones, `Coordinated Omission`, `CountedWork`, `THP`/PGO/musl, competitive audit, and the historical `LLVM BOLT 21` failure `M02`). This `v2` report adds:
   - **(a)** rigorous separation of the **20 real code bugs** (`B01`–`B20`) and the **live CCX53 KVM hardware profile** (`AMD EPYC-Milan`, 16c/32t, `7` vPMU events, `perf_event_paranoid = 4`, `valgrind-3.26.0` `GPL-3.0`);
   - **(b)** the corrected microarchitectural, binary/hexadecimal, memory/OS, and formal-methods stack (`TMAM` Intel vs AMD/Arm, `Roofline`/`CARM`, `STABILIZER` & LLD substitutes, `PGO`/`BOLT`/`Propeller`, corrected `uiCA` DOI, `WCET`/`IPET`/`pWCET`, `AARA`/`RaML`/`RaRust`, complexity fuzzing, `constant-time`, `mTHP`, `DAMON`, `false sharing`, `SHARDS`/`S3-FIFO`/`SIEVE`, `io_uring`, `SNIA PTS`, `Coz`/`BCOZ`, `wPerf`, `Safepoint Bias`, `MMU`/`LBO`);
   - **(c)** laws, statistics, and **`16` 2024–2026 scientific fronts** (*anytime-valid* sequential inference `e-values`/`mSPRT`/*Confidence Sequences*, `EVT`/`POT`/`GPD` for `p99.99+`, queueing networks `Jackson`/`BCMP`/`MVA`/`LQN`, hierarchical Bayesian `HyPerf`, conformal prediction `CQR`, causality `DAG`/`do`-calculus/`CUPED`, virtualized metrology & AMD Turin PMU errata, empirical `CPD` `FBDetect`/`ServiceLab`);
   - **(d)** a verified landscape of **`147` distinct OSS tools** (`151` rows in Annex `05`, `4` duplicates) + **`10` missing harnesses**, **`23` industrial case studies**, and a **unified agentic landscape** (`SKILL.md` skills, `12` perf MCP servers, `23` 2024–2026 benchmarks, purged of the Console removed by **ADR 0137**);
   - **(e)** **three deep dives** into Rust (`1.99.0` pin / `1.100.1` upstream), TypeScript (`7.0.2` / `7.1 RC`) / V8 / **Node `26` LTS (`pre-merge`)**, and Python `3.11`–`3.15` (`pymalloc` `16 KiB` from `v3.10.0+`, `PEP 744` JIT freeze), plus a **realistic, ordered `0 €` (additional) roadmap**.

### Top 5 Existing Strengths vs Top 5 Critical Gaps & Priority Actions (`0 €` Additional)

| # | Top 5 Goodfetch Strengths (Confirmed `3/3`) | Top 5 Critical Gaps & Priority Actions (`0 €` Additional) |
| :---: | :--- | :--- |
| **1** | **Unbreakable structural counting:** `goodfetch-counted-work` + opaque `ParsedHtml` + `clippy.toml` (`disallowed-methods`) + SQLite `CountingVfs` + `Quality register` (`192` rows: `52 enforced`, `140 telemetry`, `15` `[[enforced_check]]`). | **Fix `P0` prerequisites *before* any campaign (`B01`–`B11`, `B17`, `B19`, `B20`):** unify the lock (`<git-common-dir>` + `GOODFETCH_QUIET_SHARE_LOCK`), repair `calibrate-aa` (`html/dom-parse` + `run.termination`) and `baseline-0` (`6/8` stale families), wire `core_assignment` and per-block quiet checks in `compare`, verify `bench-worker` SHA-256, decouple `SESOI`/`ROPE` from noise, and center the bootstrap (`two_sided_p == 0.0`). |
| **2** | **Dual Valgrind track without allocator trap:** `instructions.rs` under `mimalloc` (Callgrind) vs `heap.rs` under `std::alloc::System` (DHAT) + median-of-3 for `adblock-rust` *(3 Callgrind drivers coexisting, `N03`)*. | **Repair the PGO *held-out* contract (`B02`, `B03`):** exclude `scale.test`, separate `HELD_OUT` from `TRAINING` (`HELD_OUT ∩ TRAINING = ∅`), link `disclose_profile_pgo` to the actual manifest + `profdata` SHA-256, then retrain `ci/pgo/` (frozen at `2026-11-17`, prior to `#4282`). |
| **3** | **Optimized musl binary pipeline:** Static-PIE + `DT_RELR` + THP off in `.init_array.00100` (`−42` to `−52 MiB`) + `--symbol-ordering-file` (including `.rodata..L*`) + peak RSS reduced to `21.1–21.7 MiB`. | **Fix the 3 SDK WebSocket defects via TDD (`B14`–`B16`):** `socket.bufferedAmount` backpressure in TS (`B14`), quadratic copy $\Theta(n^2/b)$ (`1.9922 GiB` of suffixes for `16 MiB`) + `max_size` in Python (`B15`), double `enqueue(bytes)+enqueue("\n")` in TS (`B16`). *(In `P2`, measured micro-costs: `JSONDecoder`/`Encoder`, `key_value_store.py` `TypeAdapter` — Foxhound already caches it via `WeakKeyDictionary`.)* |
| **4** | **Unified cross-OS `goodfetch-bench` harness (architecture):** 3 layers, `57` `BrickSpec`s, `cgroup v2`/`phys_footprint`/Job Objects, `PSI`, pure-Rust `HdrHistogram`, native Rust `E-Divisive`, `paired-block` + Holm-Bonferroni + `TOST`/`ROPE`, `TokioMetricsSnapshot` already collected. | **Harden longitudinal `T3`/`E-Divisive` tracking & docs (`P1.1`, `P1.2`, `P1.4`):** track `last_green_commit` per phase (`B12`), persist `E-Divisive` outside `target/` with `B >= 1,999` permutations under Holm (`N02`/`T2-C18`), purge **`just compare`** across **`127` lines (`137` occ.) / `56` files** (`35` outside ADR/`rnd/`), repair `just compare-admission` (`B13`), and prepare for the **5 Exceptions** cliff (`2027-01-30`, notice date **`2027-01-09`**). |
| **5** | **Modern TS & Python tooling:** TS `7.0.2` (`tsgo`) + `isolatedDeclarations` + `oxlint` + `0 B` Standard Schema + `publint`/`attw` + `pre-merge = ["node-26", "cpython-3.14"]`; Python `uv`, `sys.modules` snapshots (`1/10/10`) + `protocol_counts`, free-threaded `3.14t` (`pytest-run-parallel`). | **Complete deterministic budgets & CCX53-KVM-compatible profiling (`P1.5`, `P2`):** **separate** `.size-limit.json` series on compiled `dist/` tarball including `@goodfetch/foxhound` + `smol-toml` (`M08`), `mitata`/`pyperf`, `pytest-memray`, `dhat-rs`, `h2load`, `LLD --randomize-section-padding`, valid sequential stopping, and **1 pilot skill `goodfetch-perf-loop`** evaluated via A/B. *(KVM-incompatible tools retired: `--topdown`, `perf c2c`, `magic-trace`, `BOLT`+`LBR`, `uiCA`.)* |

### Mermaid Diagram #1 — Complete Performance Testing Stack & Goodfetch Coupling (`v2`)

```mermaid
flowchart TD
    L1["Layer 1: Silicon and PMU (RDTSC/RDTSCP, PEBS, IBS, ARM SPE, PT, TMAM, Roofline/CARM, RAPL, KVM vPMU)"]
    L2["Layer 2: Binary, Compiler and Formal (ELF/Hex, STABILIZER/LLD, PGO/BOLT/Propeller, uiCA/llvm-mca, WCET, AARA, PerfFuzz, dudect)"]
    L3["Layer 3: Memory, Caches and OS (PSS/cgroup v2/phys_footprint, THP/mTHP, Page Cache, DHAT/DAMON, CXL, False Sharing, S3-FIFO)"]
    L4["Layer 4: Kernel, I/O, Network and Runtimes (eBPF, PSI, io_uring, SNIA PTS, tc netem/BBR, Coz/BCOZ, Flame Graphs, Tokio/V8/CPython)"]
    L5["Layer 5: Statistical Science and Load (Little/USL/Kingman/LQN/MVA, Open-Loop, Sketches, Anytime-Valid, EVT/GPD, CPD, Causality)"]
    L6["Layer 6: OSS Ecosystem, Cases and Agents (147+10 OSS tools, 23 industrial cases, SKILL.md, 12 MCP, 23 agentic benchmarks)"]

    subgraph GF["Goodfetch Dual-Harness (B01 lock to unify before P0b)"]
        G1["Deterministic Gate T0-T4 (xtask counts, gungraun Callgrind/DHAT in T3, size-limit, protocol_counts, import snapshots, Quality register)"]
        G2["Timed Harness goodfetch-bench (Layer 1: 57 bricks, Layer 2: ablation/open-loop/extraction, Layer 3: compare/release-gate)"]
    end

    L1 --> L2 --> L3 --> L4 --> L5 --> L6
    L2 -. "PGO (B02/B03 to fix), Callgrind, DT_RELR, dudect" .-> G1
    L3 -. "DHAT System Alloc, THP off, CountingVfs" .-> G1
    L3 -. "cgroup v2, POSIX_FADV_DONTNEED, PSI" .-> G2
    L4 -. "samply (7 vPMU events), tc netem, Tokio/Node 26/Python 3.14" .-> G2
    L5 -. "E-Divisive checkpoint_series.rs (B>=1999 required)" .-> G1
    L5 -. "Open-Loop HdrHistogram, TOST/ROPE (B11/B17 to fix)" .-> G2
    L6 -. "Strict Test vs Perf Harness separation + A/B skill pilot" .-> GF
```

---

## Part I — Archaeology, Current State, 20 Live Bugs & CCX53 Profile of Goodfetch

> Initial source: session scratch annex `01-repo-audit.md` (archived outside Git), expanded and corrected against commit `b9186e5910` by `reassess-01-repo.md` (`85` entries, archived outside Git). Reminder (`AGENTS.md`): `rnd/` is R&D inspiration material that sets neither adopted terminology nor process, but illuminates the empirical origin of the ADRs. All Goodfetch concepts follow the canonical terminology of [GLOSSARY.md](../../../../GLOSSARY.md#L825-L980) (never their `_Avoid_` terms).

### 1.1 R&D Reports Already Present in `rnd/research/` & `rnd/lab/`

Between October and December 2026, the index [rnd/research/README.md](../../../../rnd/research/README.md) lists exactly **`10` `## ` sections and `34` table link rows** at `HEAD` `b9186e5910` (**`11` `## ` sections and `35` rows** in the local working tree with the uncommitted edit `M rnd/research/README.md` adding `## 10. Later research — December 2026` and `?? rnd/research/competition/2026-12-02-oss-competitors-landscape.md`, grouped into `20` rows in Annex `01 §1.1` — correction `C21` of the earlier "19 groups" label). Together with the executable laboratory [rnd/lab/README.md](../../../../rnd/lab/README.md) (`153` qualified cells), this body of work forms Goodfetch's empirical foundation:

| Date | Key Documents (`rnd/`) | Empirical Contribution & ADR Link |
| :--- | :--- | :--- |
| 2026-10-07 | [2026-10-07-lab-testing-engineering.md](../../testing-and-ci/2026-10-07-lab-testing-engineering.md) | **26 primary sources:** Google Testing/SMURF, SRE, Google Benchmark, Kalibera/Jones, k6 open vs closed / `Coordinated Omission`, NIST, Jepsen, ACM artifact badging, Stryker, Playwright. |
| 2026-10-07 | [2026-10-07-benchmark-audit-followup.md](./2026-10-07-benchmark-audit-followup.md) & [2026-10-07-benchmark-and-runtime.md](./2026-10-07-benchmark-and-runtime.md) | Critical audit of public benchmarks (Spider, Stagehand, Browser Use, Lightpanda); initial `verified success` protocol, Amdahl calculation for Rust, `same_work` rule. Basis for ADR 0025. |
| 2026-10-07/08 | [2026-10-07-lab-storage-engineering.md](../../architecture-and-engines/crawl-and-storage/archive/2026-10-07-lab-storage-engineering.md), `stagehand-cdp-latency`, `crawl-engines`, `workflow-and-shared-sqlite` | **16 primary sources** on SQLite WAL `FULL`/`NORMAL`, separation of the 4 costs (generation, serialization, write, publication/ACK), batching, SQLite contention, and CDP RTT. |
| 2026-10-13\* | `rnd/research/2026-10-13-performance-testing.md` *(historical branch `research/performance-testing`, cited in ADR 0071)* | Wall-time variance on GitHub runners (~`2.66%` CV, `45%` false positives at `+2%`), comparison of CodSpeed vs `gungraun`, Oxc, `rustc-perf`, SQLite, Apache Otava. |
| 2026-10-31 & 11-01 | `2026-10-31-llm-planning-cross-cutting-failures/` & [strand-a-crawlers.md](../../architecture-and-engines/crawl-and-storage/2026-11-01-per-unit-path-architecture/strand-a-crawlers.md) / [strand-b-browser-automation.md](../../architecture-and-engines/crawl-and-storage/2026-11-01-per-unit-path-architecture/strand-b-browser-automation.md) | `17` confirmed cases (`+5` suspected) of off-owner per-unit costs; audit of Scrapy, Crawlee, Spider, StormCrawler, Nutch, Playwright, Stagehand, Puppeteer, Blink. Direct basis for ADR 0140. |
| 2026-11-06 | [2026-11-06-spider-gap.md](../2026-11-06-spider-gap.md) & [2026-11-06-crawler-frontier-persistence.md](../../architecture-and-engines/crawl-and-storage/2026-11-06-crawler-frontier-persistence.md) | Diagnosis (`perf stat`, Callgrind, `strace`) of the `12–14×` Foxhound vs Spider `2.53.9` gap (`5×` instructions, `5×` syscalls, `3` single-threaded actors, `CountedWork::default()` `18%`, JSON progress `32×`/page `9%`). Basis for ADR 0142. |
| 2026-11-06/07 | [2026-11-06-foxhound-peak-memory.md](../2026-11-06-peak-memory/2026-11-06-foxhound-peak-memory.md), [2026-11-07-peak-memory-cuts.md](../2026-11-06-peak-memory/2026-11-07-peak-memory-cuts.md) & [2026-11-07-peak-memory-gap.md](../2026-11-06-peak-memory/2026-11-07-peak-memory-gap.md#L244-L257) | Breakdown of gnu peak RSS (`102–106 MiB` including `4.6 MiB` *live heap*, ~`61 MiB` `mimalloc` of which `45–50 MiB` `THP`); musl cuts: THP off in `.init_array.00100` (`−42` to `−52 MiB`), static-PIE + `DT_RELR`, PGO (`−50%` resident executable pages, `+7.6–7.8%` wall, `−15%` CPU) + `--symbol-ordering-file` → **`21.1–21.7 MiB`** (below Spider at `1k` and `10k` pages). **`LLVM BOLT 21` experiment (`M02`):** *SIGSEGV* on static-PIE (`llvm-project#90388`), regression on non-PIE (**`+19.3%` wall at `1k` pages `p = 0.006` and `+14.9%` at `10k`**, CPU **`+23% / +21%`**, RSS increased `28.8 → 32.5 / 33.1 → 36.0 / 37.5 → 43.3 MiB`), and broken instrumentation (no profile written) prior to **LLVM 23** (`llvm-project#201371`, PR `#204475`). |
| 2026-11-12 | [2026-11-12-main-base-run.md](../2026-11-12-main-base-run.md) | Campaign `#2281` on Hetzner CCX43 (`e720fe376`): Foxhound `973 p/s` vs Spider `12,595 p/s`, `spider_instruction_ratio = 4.125` (SQLite `30.9%`, libc `20.4%`, `mimalloc` `9.2%`, `crossbeam_epoch` `6.5%`). |
| 2026-12-02\* | [2026-12-02-oss-competitors-landscape.md](../../competition/2026-12-02-oss-competitors-landscape.md) *(untracked at `HEAD` `b9186e5910`)* | Consolidated `2026-12-02` OSS landscape of Foxhound and Collie competitors (languages, licenses, pure-SaaS separation). |

**Methodological decisions derived from `rnd/` — adopted vs rejected:**
- **Adopted:** exclusive deterministic counting in pre-merge gates (ADR 0071), structural per-unit `CountedWork` (ADR 0140), open-loop without `Coordinated Omission` (Spec `#4143`), paired blocks + hierarchical bootstrap + Holm-Bonferroni + `TOST`/`ROPE` (ADR 0025 amended `2026-11-30`, replacing the old `just compare` min/max rule), native Rust `E-Divisive` without cron (Spec `#4141`), THP off + PGO + symbol ordering (ADR 0057 note `2026-11-14`), independent oracle + `same_work` + `false_success`.
- **Rejected / declined:** **CodSpeed** as an external SaaS CI gate — excluded on the basis of **ADR 0071** (*no verdict offloaded to a non-self-hostable proprietary SaaS*, not merely pricing, since a free private-repo plan has existed since March 2025 and an MCP server since March 2026 — `T3-A18`); **`tokio-console`** (`tokio_unstable` + background thread/TCP listener → prohibited in Product binaries and `goodfetch-bench`, ADRs 0060/0134; *`FPF2` note:* `--cfg tokio_unstable` remains **active** in `T3` `turmoil` DST simulation, see [formal.just:152,211](../../../../ci/just/formal.just#L152)); **Bloom filters** on the Frontier (false positives = silently dropped pages → exact SQLite storage + bounded in-memory cache, ADR 0134); **`LLVM BOLT 21`** (empirical failure `M02`, re-evaluation gated on **LLVM 23+** or `LBR`-capable hardware); and a **permanent bare-metal `reference` host** (declined with zero revenue → hourly CCX53 rental, ADR 0076).

### 1.2 Key Architecture Decisions (29 ADRs)

Table expanded in `v2` with the **9 ADRs** omitted in `v1` (`M04`: `0019`, `0023`, `0032`, `0049`, `0062`, `0094`, `0108`, **`0137`**, **`0141`**):

| ADR | File | Key Decision in Performance, Metrology, Surface, or Budgets |
| :---: | :--- | :--- |
| **0019** | [0019-direct-cdp-driver-with-the-guard-as-reference.md](../../../../docs/adr/0019-direct-cdp-driver-with-the-guard-as-reference.md) | Direct Rust CDP client over pipe + Goodfetch guard; conformance reference (`390/390` cells); `−16` to `−32%` faster than Playwright starting at `20 ms` driver↔browser latency. *(Added `M04`)* |
| **0023** | [0023-costly-controls-switchable-and-reported.md](../../../../docs/adr/0023-costly-controls-switchable-and-reported.md) | Every costly security/reliability control is enabled by default, switchable per run/call, and **logged** in the `Audit log` and results (foundation of `equal-guarantee parity`). *(Added `M04`)* |
| **0025** | [0025-benchmark-per-verified-result-on-the-proving-ground.md](../../../../docs/adr/0025-benchmark-per-verified-result-on-the-proving-ground.md) | Benchmark per verified result on the `Proving ground`. Amended **`2026-11-30`** (`#4139`/Spec `#4140`): unified Rust harness `goodfetch-bench`, `3+1` views (`CPU·s`, `RAM·GB·s`, `$/1,000 verified`), `Base \| Peak` × `Default \| Matched` grid, `paired-block` (`B >= 5`, Holm-Bonferroni, `ROPE`/`TOST`, `worst-rank`), `5` `Standing`s, `--redo`, `HostIdentity`. |
| **0032** | [0032-one-repository-build-once-publish-per-registry-tiered-ci.md](../../../../docs/adr/0032-one-repository-build-once-publish-per-registry-tiered-ci.md) | Single monorepo (engine + SDKs + `Proving ground` + `goodfetch-bench`), synchronous publishing per registry, tiered CI. *(Added `M04`)* |
| **0040** | [0040-one-resource-governor-per-engine-sized-from-measured-load.md](../../../../docs/adr/0040-one-resource-governor-per-engine-sized-from-measured-load.md) | Single `Resource governor` per engine (pinned to `64 GiB` during soak tests to isolate leaks from *load shedding*; already reads `worker_total_busy_duration` at [governor.rs:644-649](../../../../crates/goodfetch-engine/src/governor.rs#L644-L649)). |
| **0046** | [0046-a-per-user-response-cache-off-by-default-with-revalidate-and-replay.md](../../../../docs/adr/0046-a-per-user-response-cache-off-by-default-with-revalidate-and-replay.md) | Per-user response cache (off by default), counted on path `C5` (`cache_lookups`, `cache_file_opens`, `cache_body_writes`). |
| **0049** | [0049-supported-self-hosted-targets-and-the-exposed-daemon.md](../../../../docs/adr/0049-supported-self-hosted-targets-and-the-exposed-daemon.md#L75) | Self-hosted targets and `Exposed Daemon` (`SIGTERM` drain); **line `75`:** WebSocket transport contractually specified as *"one text message"* (impacts any switch to binary frames `N06`). *(Added `M04`)* |
| **0057** | [0057-one-binary-carries-every-capability-under-a-size-budget-ci-enforces.md](../../../../docs/adr/0057-one-binary-carries-every-capability-under-a-size-budget-ci-enforces.md) | Foxhound `Size budget`: `60 MB` compressed, `160 MB` uncompressed, `+1 MB/PR`, `+3 MB` OCI, `8 MiB` `.crate`. Note **`2026-11-14`**: PGO + symbol order file (`ci/pgo/<target>/`). |
| **0060** | [0060-distributed-and-crash-behaviour-is-simulated-on-tokio-model-checked-and-faulted-at-io-seams.md](../../../../docs/adr/0060-distributed-and-crash-behaviour-is-simulated-on-tokio-model-checked-and-faulted-at-io-seams.md) | Deterministic `Simulation` (`turmoil`), model checking (`loom`, `TLC`), `Miri`, `LazyFS`, `CountingVfs`, rejection of `tokio-console` (and `tokio_unstable` outside simulation). |
| **0061** | [0061-three-test-suites-each-run-by-one-just-command-under-a-time-budget.md](../../../../docs/adr/0061-three-test-suites-each-run-by-one-just-command-under-a-time-budget.md) | `Quick`, `Pre-merge`, and `Release` suites under `Time budget`s, operationalized as tiers `T0`–`T4` (Spec `#4187`). |
| **0062** | [0062-tests-sit-beside-their-code-and-share-one-test-support-written-once.md](../../../../docs/adr/0062-tests-sit-beside-their-code-and-share-one-test-support-written-once.md) | Test layout (unit tests beside code, integration in `tests/`), shared `goodfetch-test-support` + `goodfetch-test-env` (stdout exception). *(Added `M04`)* |
| **0064** | [0064-tests-are-never-retried-and-unpinned-checks-run-as-live-checks.md](../../../../docs/adr/0064-tests-are-never-retried-and-unpinned-checks-run-as-live-checks.md) | Zero test retries, `Live check`s, quarantine, prohibition on promoting a cached `FAIL -> PASS`. |
| **0067** | [0067-security-is-tested-per-trust-boundary-with-secret-canaries-and-private-fuzzing.md](../../../../docs/adr/0067-security-is-tested-per-trust-boundary-with-secret-canaries-and-private-fuzzing.md) | Private nightly fuzzing (`goodfetch-fuzz`, `33` targets) per trust boundary + secret canaries. |
| **0071** | [0071-performance-budgets-are-counted-per-change-and-time-is-measured-on-the-reference-host.md](../../../../docs/adr/0071-performance-budgets-are-counted-per-change-and-time-is-measured-on-the-reference-host.md) | Per-change counted `Performance budget` (`gungraun` Callgrind/DHAT, `+5%`, admission `20` runs `< 0.5%`, `.size-limit.json` `+5 kB` brotli, protocol/import snapshots), RSS, `Performance series` (local E-Divisive, Spec `#4141`), no verdict offloaded to proprietary SaaS. |
| **0072** | [0072-every-feature-in-a-generated-inventory-has-a-passing-test-and-code-coverage-and-mutants-are-signals.md](../../../../docs/adr/0072-every-feature-in-a-generated-inventory-has-a-passing-test-and-code-coverage-and-mutants-are-signals.md) | Ratcheted coverage (`coverage.project`, `0.5%` tolerance) and mutation testing as signals. |
| **0074** | [0074-the-goodfetch-chromium-is-gated-where-it-is-built-against-a-control-build-of-the-same-revision.md](../../../../docs/adr/0074-the-goodfetch-chromium-is-gated-where-it-is-built-against-a-control-build-of-the-same-revision.md) | `Chromium build gate` compared against a `Control build` of the same revision; size reported in `xtask size`. |
| **0076** | [0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md](../../../../docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md#L28-L36) | **`0 €` additional spend policy:** no paid services; hourly Hetzner CCX53 (`1.017 €/h incl. VAT` / `0.855 € excl. VAT`, rescaled from CCX43 on `2026-11-26`) + `500 GB` volume (~`25 €/month`) + GitHub Actions cap **`20 USD/month`**. |
| **0087** | [0087-each-product-is-an-executable-crate-that-links-only-its-crates-and-has-its-own-size-budget.md](../../../../docs/adr/0087-each-product-is-an-executable-crate-that-links-only-its-crates-and-has-its-own-size-budget.md) | Collie `Size budget` (`50 MB` compressed, `120 MB` uncompressed); only `xtask` and `goodfetch-bench` may depend on `crates/foxhound/`. |
| **0094** | [0094-both-products-are-released-and-signed-together-and-each-test-runs-on-collie-unless-it-needs-foxhound.md](../../../../docs/adr/0094-both-products-are-released-and-signed-together-and-each-test-runs-on-collie-unless-it-needs-foxhound.md) | Collie and Foxhound released/signed together; every test runs on Collie unless it explicitly needs Foxhound (avoids double testing cost). *(Added `M04`)* |
| **0108** | [0108-while-the-repository-is-private-the-release-suite-runs-its-macos-cells-on-the-owners-machine-and-its-hosted-cells-under-a-ceiling.md](../../../../docs/adr/0108-while-the-repository-is-private-the-release-suite-runs-its-macos-cells-on-the-owners-machine-and-its-hosted-cells-under-a-ceiling.md) | macOS `Release` cells on the owner's machine (Apple M3 Max, native `arm64` + `x64` Rosetta 2) and GitHub-hosted minute ceiling while private. *(Added `M04`)* |
| **0134** | [0134-absolute-ceilings-and-performance-targets-join-the-per-change-budget-and-m1-ends-with-an-optimization-pass.md](../../../../docs/adr/0134-absolute-ceilings-and-performance-targets-join-the-per-change-budget-and-m1-ends-with-an-optimization-pass.md#L144) | Absolute ceilings (`8 B/URL` Frontier, `2×` body bytes/page, `1.10×` JSON-RPC), `Performance targets` (startup `≤ 10 ms`, idle Attached `≤ 8 MiB`, Daemon `≤ 16 MiB`, `1k` crawl `≤ 32 MiB` and `≥ Spider`), `at_scale`, `soak` (`≤ 32 KiB/crawl`), `heap` (`≤ 16 B/Run`). **Note `:144` (`2026-11-10`):** M1 pass `#1577` merged on **`2026-11-07`**, exception `X20` extended until `#1933` or `2027-01-30`. |
| **0135** | [0135-while-the-repository-is-private-the-owners-machine-runs-the-pull-request-tier-in-a-throwaway-linux-vm-and-private-fuzzing-nightly.md](../../../../docs/adr/0135-while-the-repository-is-private-the-owners-machine-runs-the-pull-request-tier-in-a-throwaway-linux-vm-and-private-fuzzing-nightly.md) | Local gate on Hetzner (`just merge`), `T0`–`T4`, event-driven zero-cron `T3` (`just t3-run`, `just t3-triage`, `D3`), HMAC-SHA256 signed resume, `goodfetch-bench-host.lock` lock *(see bug `B01`)*. |
| **0137** | [0137-the-console-leaves-both-products-and-the-engine-and-the-owners-monitoring-tool-is-designed-apart.md](../../../../docs/adr/0137-the-console-leaves-both-products-and-the-engine-and-the-owners-monitoring-tool-is-designed-apart.md#L1-L15) | **Permanent removal of the web Console** from both Products, the engine, budgets, and CI suites (WebSocket transport remains for the `Exposed Daemon`, ADR 0049). *(Critical addition `M04`)* |
| **0138** | [0138-a-page-is-analysed-once-costly-features-are-settings-and-run-state-commits-in-groups-at-a-chosen-durability-level.md](../../../../docs/adr/0138-a-page-is-analysed-once-costly-features-are-settings-and-run-state-commits-in-groups-at-a-chosen-durability-level.md) | Page analyzed once (`≤ 1` HTML parse, `0` selector compilations), costly features as settings, grouped commits per `Durability level`. |
| **0140** | [0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md](../../../../docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md) | **19 `Shared path`s** (`F1`–`F6`, `C1`–`C7`, `E1`–`E6`; `E7` removed `2026-11-29`), `Counted work` `Cost contract`, `B1`–`B4` benchmarks, `Quality register` (`ci/quality-register.toml`), `drift.reference ≤ 1.10×`. |
| **0141** | [0141-the-kennel-is-a-tray-tool-of-its-own-workspace-that-reaches-the-daemon-as-an-observing-person-surface-and-is-published-apart-from-the-products.md](../../../../docs/adr/0141-the-kennel-is-a-tray-tool-of-its-own-workspace-that-reaches-the-daemon-as-an-observing-person-surface-and-is-published-apart-from-the-products.md) | **Kennel:** tray tool in **Rust** in its own workspace (`goodfetch-protocol` only, zero engine crates), published separately from the Products (local successor to the surface removed by ADR 0137). *(Added `M04`)* |
| **0142** | [0142-a-runs-state-lives-in-memory-its-run-file-is-written-in-batches-and-a-clean-stop-writes-everything.md](../../../../docs/adr/0142-a-runs-state-lives-in-memory-its-run-file-is-written-in-batches-and-a-clean-stop-writes-everything.md) | In-memory Run state + `batch` writes + bounded spill; `3` Frontier ceilings (`grow ≤ 8 B/URL`, `hold ≤ 95 B/URL`, `spill ≤ 110%` of budget); `0` tx/sync per page in `batch`/`off`. |
| **0143** | [0143-a-crawls-browsers-grow-with-its-concurrency-a-browser-is-recycled-for-growth-after-its-warm-up-and-a-sessions-page-serves-its-next-request.md](../../../../docs/adr/0143-a-crawls-browsers-grow-with-its-concurrency-a-browser-is-recycled-for-growth-after-its-warm-up-and-a-sessions-page-serves-its-next-request.md) | Dynamic browser pool, recycling after warm-up, page reuse, shared path `C7` (`C7.pool_walks = 0`). |
| **0147** | [0147-a-pages-fields-are-read-in-one-call-on-every-tier-and-a-push-takes-one-record-or-several.md](../../../../docs/adr/0147-a-pages-fields-are-read-in-one-call-on-every-tier-and-a-push-takes-one-record-or-several.md) | Batched page-field reads (`C2.read_commands = 1`, `E1.handled_page_wire_share`). |

### 1.3 The Two Production Harnesses: Test Gates `T0`–`T4` vs `goodfetch-bench`

1. **Gate Harness (`T0`–`T4`, `xtask/`, `ci/`)** — governed by [suites-commands-and-time-budgets.md](../../../../docs/testing/suites-commands-and-time-budgets.md) and [merging.md](../../../../docs/testing/merging.md):
   - **`T0`** (`just quick`, `just test-slice`, `just counts --fast`): touched lints/unit tests + `counts --fast` (zero Valgrind, zero `strace`).
   - **`T1`** (`just pre-merge quick`): `pre-filter` → `cross-compile`, `lint`, Quick suite, `counts --fast`, `journeys-tasks`, `codegen-tests`.
   - **`T2`** (`just pre-merge t2`, default on `gate=full`, [pre-merge.sh:258](../../../../ci/pre-merge.sh#L258), [merge-pr.sh:1156](../../../../ci/merge-pr.sh#L1156)): `T1` + affected `[profile.t2]` `tests/it/` (in batches of `8` crates with circuit-breaker), TS/Python/conformance/docs, path-triggered `TLC`/`Miri`/`loom`, `--tier t2` stress (`20x --until-red`), `8` `Smoke journey`s in `no-new-red` mode against `ci/known-failures.toml`. **No Callgrind/DHAT runs in `T1`/`T2` (`N01`).**
   - **`T3`** (`just t3-run`, owner manual trigger, `N/10` debt without cron): full unselected suite, `goodfetch-fuzz` (**`33` targets** discovered and executed dynamically by [fuzz-nightly.sh:131-145](../../../../ci/fuzz-nightly.sh#L131-L145) — the phase is still named `fuzz-32` in [t3-run.sh:166](../../../../ci/t3-run.sh#L166), stale label `N08`), Swarm DST (`turmoil`, the only place using `--cfg tokio_unstable` `FPF2`), `proptest >= 256`, **`counts --deep`**, **`xtask perf`** ([t3-run.sh:834-835](../../../../ci/t3-run.sh#L834-L835)), isolated `Daemon soak`, `just t3-triage` (`D3`). *Warning bug **`B12`**:* in `disjoint-cores` mode, `counts-deep`, `perf`, and `daemon-soak` are skipped, yet `T3` debt and `last_green_commit` (`perf_base`) are still reset!
   - **`T4`** (`just release` / `just release-ci`): full ADR 0024 matrix on GitHub Actions, `cargo-semver-checks`, `just rss`, `xtask size`.
   - **Verified manifests & modules (`K01`–`K08` confirmed `3/3`):**
     - [quality-register.toml](../../../../ci/quality-register.toml) → generates `Quality register` in [TESTING.md](../../../../TESTING.md#L111-L353): **`192` `[[row]]`** (**`52` `enforced`**, **`140` `telemetry`**; `runs_at`: `159 counts_fast`, `25 counts_deep`, `8 perf` all `telemetry`), **`15` `[[enforced_check]]`**, and **`5` active Exceptions** (`X3`, `X12`, `X20`, `X40`, `X41`, all expiring `2027-01-30`).
     - [counts.rs](../../../../xtask/src/counts.rs#L279): `B1`–`B4` families (`--fast`, `--deep`, `--valgrind`, `--strace`, `--plant`, `--prove`). *Precision `M07`:* `counts.rs` defines **`ROWS: [Row; 174]`** (`:279`) + **`NOT_RUN_YET: [NotRunYet; 17]`** ([`:1386`](../../../../xtask/src/counts.rs#L1386)) = `191` entries (`≠ 192` register rows: `184` `counts_*` + `8` `perf`).
     - [budget.rs](../../../../xtask/src/perf/budget.rs#L40): `Gating::Informational`, `INCREASE_PERCENT = 5`, `BUNDLE_INCREASE_BYTES = 5_000`, `FIXED_CEILINGS: [Ceiling; 5]`, `TUNED_CEILINGS: [Ceiling; 0]`, `ADMISSION_RUNS = 20`, `ADMISSION_SPREAD_BASIS_POINTS = 50` (`0.5%`), `DRIFT_PERCENT = 10`, Valgrind tolerance `0.5%` (`:228`).
     - [reference_cache.rs](../../../../xtask/src/perf/reference_cache.rs#L34) (local v2 JSON cache outside Git under `target/`, indexed by `HostFingerprint`) + [perf-reference.toml](../../../../ci/perf-reference.toml) (`revision = "5d900125ec3eeaf15cbea22289cee3f3d9e283ef"`, `3` `[[accepted]]`).
     - [checkpoint_series.rs](../../../../xtask/src/perf/checkpoint_series.rs#L36-L48): hierarchical **E-Divisive** Matteson & James (2014) §2.2 in **native Rust** (`MIN_CHECKPOINTS = 15`, `DEFAULT_ALPHA = 0.05`, `DEFAULT_PERMUTATIONS = 499`, `MIN_SEGMENT_LEN = 3`, fixed seed `0x4162_E017_D1F5_2026`, $p = (1+b)/(1+B)$ at `:303`). *Dual nuance `N02` / `T2-C18`:* (1) `15` points required per `(metric, HostFingerprint)` under `target/` (**`0` `perf-checkpoints.jsonl` files** on disk → *series starvation*); (2) with $B = 499$, $p_{\min} = 1/500 = \mathbf{0.002} > 0.05/100 = \mathbf{0.0005}$ under Holm $m = 100$ — raise to **$B \ge 1\,999$**!
     - **`8` crates** equipped with `benches/` (`4` under `crates/foxhound/`, `4` under `crates/`: `instructions.rs` Callgrind + `mimalloc`, `heap.rs` DHAT + `std::alloc::System`), **`0` `benches/wall.rs` files**.
     - **Scale memory tests:** `at_scale::` (`100k → 1M` URLs release, RSS `≤ 1.5×`), `soak::` (`40` crawls × `300` pages, OLS regression on `heap::live()` crawls `26–40 ≤ 32 KiB/crawl`), `heap::` (`40` warm-up + `100` Runs, slope `≤ 16 B/Run`). *Precision `M07`:* [rss/peak.rs:95](../../../../xtask/src/rss/peak.rs#L95) measures `ru_maxrss` (Unix) / `PeakWorkingSetSize` (Windows), distinct from cgroup v2 `memory.peak`.

2. **Unified Benchmark Harness ([goodfetch-bench](../../../../goodfetch-bench/src/lib.rs), `just bench <subcommand>`)** — host contract in [benchmarking-host-contract.md](../../../../docs/testing/benchmarking-host-contract.md) and local skill [quiet-benchmarking](../../../../.agents/skills/quiet-benchmarking/SKILL.md) (`M10`):
   - **Layer 1 (`just bench micro`, [bricks.rs](../../../../goodfetch-bench/src/bricks.rs#L123-L171)):** **`9` families, `57` registered `BrickSpec`s** (**`56`** selectable by family + **`1`** `opt_in_scale`: `frontier/spill-10m`). Modes `counted | wall | both`, `--page-cache cold|warm|unchanged`, `--allow-dev-slot`, `--require-valgrind`, `--profile`. *(Warning `B18`: `22` direct calls to `snapshot_counted_work(&CountedWork::default())` conflate "unmeasured" with `0`.)*
   - **Layer 2 (`ablation`, `open-loop`, `extraction`):**
     - [ablation.rs](../../../../goodfetch-bench/src/ablation.rs): marginal deltas and feature-by-feature interaction overheads.
     - [open_loop.rs](../../../../goodfetch-bench/src/open_loop.rs) + [histogram.rs](../../../../goodfetch-bench/src/open_loop/histogram.rs): `constant-rate` / `poisson` arrivals without `Coordinated Omission`, **pure-Rust** mergeable `HdrHistogram`, statistical modesty (`p95 < 20`, `p99 < 100`, `p99.9 < 1000` suppressed).
     - [extraction.rs](../../../../goodfetch-bench/src/extraction.rs): HTML quality (Precision/Recall/F1/ROUGE-LSum) and Pareto frontier `CPU·s/1k` vs `RAM·GB·s/1k`.
   - **Layer 3 (`compare`, `stats`, `views`, `pgo`, `calibrate`, `baseline`, `release_gate`, `publish`):**
     - [stats.rs](../../../../goodfetch-bench/src/stats.rs#L16-L32): intra-block log-ratios, deterministic hierarchical bootstrap (`ChaCha20Rng`, `2,000` resamples, zero `criterion`/`hdrhistogram`), `MIN_PAIRED_BLOCKS = 5`, `MAX_FAILURE_RATE_RELIABLE = 0.20`, Holm-Bonferroni FWER (exploratory BH), `ROPE ±Δ` / `TOST` `90%` CI, `worst-rank`, `5` `Standing`s (`ahead`, `behind`, `equivalent`, `inconclusive`, `unreliable`). **Critical Wilcoxon / Bootstrap articulation (`T2-C17` / `FPF1` / `B17` / `B20`):** at $n = 5$ blocks, the minimum exact two-sided p-value of `exact_wilcoxon_signed_rank_p` (`:782-797`) is $2/2^5 = \mathbf{0.0625} > 0.05$ (and for $n > 20$, `:800-803` omits the tie correction $-\sum(t^3-t)/48$, `B20`), **but** in [stats.rs:320-324](../../../../goodfetch-bench/src/stats.rs#L320-L324) `wilcoxon_p_value` is a **secondary diagnostic that does not drive `StandingVerdict`**! The primary test is `hierarchical_block_bootstrap` (`:326, :692-708`), which suffers from the **opposite defect (`B17`)**: without null-centering or `(1+b)/(1+B)` smoothing, `two_sided_p` equals exactly **`0.0`** whenever all `5` blocks share the same sign (`2/2^5 = 6.25%` under a continuous symmetric null), clearing even Holm $m = 100$ (tempered downstream by the `ROPE` filter in `assign_final_verdict` at `:900, :917`).
     - [pgo.rs](../../../../goodfetch-bench/src/pgo.rs#L105-L171) *(**currently broken** *held-out* contract, `C02` / `B02` / `B03`)*: `verify_pgo_held_out_disjoint` checks only `5` synthetic `.pgo-train.invalid` descriptors (`:6, :19`, unused elsewhere); the actual `xtask pgo` pipeline ([training.rs:48-55](../../../../xtask/src/pgo/training.rs#L48-L55)) trains on the reserved Layer 3 host `scale.test` (`B02`), validates on **`HELD_OUT ⊂ TRAINING`** (`100%` *train-on-test*, `B03`), and the committed `profdata` (`ci/pgo/x86_64-unknown-linux-musl/`) dates from **`2026-11-17`** (`8e13417b4d`), prior to `#4282` (`2026-12-01`).
     - **Native OS backends** (`linux.rs`: rootless `cgroup v2`, `cgroup.kill`, `memory.peak`, `smaps_rollup`, `PSI`, `POSIX_FADV_DONTNEED`, `tc netem`; `macos.rs`: `posix_spawnp`, `proc_pid_rusage(RUSAGE_INFO_V4)`; `windows.rs`: Job Object, `PeakJobMemoryUsed`, `PrivateWorkingSetSize`), **`8` pinned competitors** (`foxhound`, `collie`, `spider`, `scrapy`, `crawlee-py`, `crawlee-js`, `playwright`, `puppeteer-stagehand`), and **`5` scaffolds** (`rust`, `python`, `node`, `go`, `http`).

### Mermaid Diagram #2 — Architecture of the Two Goodfetch Harnesses, 8 Bridges & Live Breaches (`v2`)

```mermaid
flowchart LR
    subgraph GATE["Gate Harness T0-T4 (xtask / ci)"]
        T0["T0-T1: quick, counts --fast, size-limit, snapshots"]
        T2["T2: it/ (8 crates), TLC/Miri/loom, stress 20x, smoke journeys"]
        T3["T3: fuzz (33 targets, label fuzz-32), turmoil DST, counts --deep, xtask perf, soak (B12)"]
        T4["T4: release-ci, semver, just rss, xtask size"]
        REG["Quality register (192 rows: 52 enforced, 140 telemetry)"]
        EDIV["checkpoint_series.rs (native E-Divisive, 0 jsonl, B=499)"]
        TARG["xtask targets (hyperfine + RSS + PGO check, unlocked B19)"]
        T0 --> T2 --> T3 --> T4
    end

    subgraph BENCH["Unified Harness goodfetch-bench (strict-exclusive / dev-isolated)"]
        B1["Layer 1: micro (9 families, 57 BrickSpecs, 22 defaults B18)"]
        B2["Layer 2: ablation, open-loop HdrHistogram, extraction Pareto"]
        B3["Layer 3: compare (3 default axes, cores &[] B06), stats (B17/B20)"]
        B0["calibrate-aa (B04/B11), baseline-0 (B05/B07), release-gate, publish"]
        B1 --> B2 --> B3 --> B0
    end

    subgraph SHARED["8 Bridges and Shared Foundation (state at b9186e5910)"]
        P1["1. BROKEN Lock B01: git-common-dir vs /tmp"]
        P2["2. Cargo profile.bench (lto=thin, cgu=1, line-tables-only)"]
        P3["3. goodfetch-counted-work + CountingAlloc + CountingVfs (3 Callgrind drivers)"]
        P4["4. proving-ground/ (ground truth and oracle)"]
    end

    GATE --- P1 --- BENCH
    GATE --- P2 --- BENCH
    GATE --- P3 --- BENCH
    GATE --- P4 --- BENCH
    B3 -- "5. targets_summary JSON (fail-open B08)" --> TARG
    B0 -- "6. --checkpoint-out JSONL (overwrites RTT B07)" --> EDIV
    REG -. "7. Lexical filter manifest.rs (N04)" .- B3
    B0 -- "8. rc-benchmark.sh -> release-gate (B10)" --> T4
```

#### Table of the 8 Correlation Points & Boundaries Between `T0`–`T4` and `goodfetch-bench` (Verified State `b9186e5910`)

| # | Contact Point | Verified Implementation | Designed Role vs **Live Reality (`v2`)** |
| :-: | :--- | :--- | :--- |
| **1** | **Exclusive lock** *(broken `B01`)* | [lock.rs:22](../../../../goodfetch-bench/src/lock.rs#L22), [gate-host.sh:21,723-734](../../../../ci/gate-host.sh#L723-L734), [session.rs:96-101](../../../../goodfetch-bench/src/session.rs#L96-L101), [runner.rs:128-135](../../../../goodfetch-bench/src/runner.rs#L128-L135) | **Only the name `goodfetch-bench-host.lock` is shared (`C01`/`B01`):** `gate-host.sh` locks `<git-common-dir>/…` (via `GOODFETCH_QUIET_SHARE_LOCK`) while `goodfetch-bench` locks `/tmp/…`. Furthermore, it only covers `merge-pr.sh:871`, `pre-merge.sh:249`, and `t3-run.sh:141` — **not** the `3`–`9` active implementers (`N05`), nor `xtask targets/rss/pgo` (`B19`). |
| **2** | **Shared Cargo profile** | [Cargo.toml:873-877](../../../../Cargo.toml#L873-L877) (`[profile.bench]`: `lto="thin"`, **inherited `codegen-units = 1`**, `line-tables-only`, `strip="none"`) | Shared by `xtask perf` (`gungraun`), `xtask counts --deep`, and counted/profiled `goodfetch-bench` runs. *(See `B09` for unverified `bench-worker`.)* |
| **3** | **Shared instrumentation** | [goodfetch-counted-work](../../../../crates/goodfetch-counted-work/src/lib.rs), `heap::Counting` ([main.rs:54-55](../../../../goodfetch-bench/src/main.rs#L54-L55)), `CountingVfs` | Nuance `N03`: **`3` Callgrind drivers coexist** (`gungraun`, `goodfetch-test-support`, `goodfetch-bench/src/valgrind.rs`); `adblock` tolerance **`1.0%`** ([calibration.toml:11](../../../../goodfetch-bench/calibration.toml#L11)) vs **`0.5%`** ([budget.rs:228](../../../../xtask/src/perf/budget.rs#L228)). |
| **4** | **Shared ground truth** | `proving-ground/` | Serves conformance/`soak::`/`xtask rss` and `goodfetch-bench` Layers 2–3. *(Warning `B02`: `scale.test` leaks into PGO.)* |
| **5** | **`targets_summary` bridge** | [compare.rs:769-796](../../../../goodfetch-bench/src/compare.rs#L769-L796) → [measured.rs:126-162](../../../../xtask/src/targets/measured.rs#L126-L162) (`UnifiedTargetsSummary`) | **Defect `B08` + `M09`:** throughput and peak RAM maximized separately per arm; *fail-open* deserialization (`Option`, no `deny_unknown_fields`) injecting `CONCURRENCY = 16` / `site_pages = 1_000`. |
| **6** | **Shared `E-Divisive` series** | [checkpoint_series.rs](../../../../xtask/src/perf/checkpoint_series.rs) ↔ [baseline.rs:1249-1259](../../../../goodfetch-bench/src/baseline.rs#L1249-L1259) | **Defect `B07` + `N02`:** `--dry-run` emits `kind: "milestone"`; checkpoint key omits `campaign`/RTT, `compile_axis`, `guarantee_axis`, and `concurrency`; **`0`** JSONL files on disk; `B = 499` insufficient under Holm. |
| **7** | **`Quality register` boundary** | [manifest.rs:611-615](../../../../xtask/src/register/manifest.rs#L611-L615) (`FORBIDDEN_COMPETITIVE_ROWS`) | **Correction `C13` + `N04`:** rejects the `foxhound.spider_` prefix and the **exact** identifier `collie.playwright_command_ratio` (not `collie.playwright_*`). Purely **lexical** filter: `frontier.admission_ns_per_url` ([quality-register.toml:2832-2841](../../../../ci/quality-register.toml#L2832-L2841)) still contains `ns/url` and Spider `2.53.9`. |
| **8** | **RC release gate** | [rc-benchmark.sh:65-83](../../../../ci/release/rc-benchmark.sh#L65-L83) → [release_gate.rs](../../../../goodfetch-bench/src/release_gate.rs) | **Correction `C04` / `B10`:** exit codes `0` pass, `1` fail, `75` inconclusive, but **not *fail-closed*** if `release-gate` exits `0` without writing JSON (`:80-83` returns `0`). |

#### Breakdown of the 57 Layer 1 `BrickSpec`s (`just bench micro`, Confirmed `3/3` — `K03`)

| Family | Module | Count | Representative Cases (Verified in [bricks.rs:123-171](../../../../goodfetch-bench/src/bricks.rs#L123-L171)) |
| :--- | :--- | :-: | :--- |
| `synthetic` | `synthetic.rs` | 2 | `cpu-bound`, `async-wait` |
| `http-fetch` | `http_fetch.rs` | 9 | `h1-reuse`, `h2-loopback`, `tls-h2-loopback`, `pool-scaling`, `decode-{plain,gzip,br,zstd,odd-charsets}` *(9 `CountedWork::default()`, `B18`)* |
| `parse-extract` | `parse_extract.rs` | 7 | `lol-html-stream`, `dom-query-tree`, `adblock-{cleanup,host-cache}`, `dom-smoothie`, `rs-trafilatura`, `serialize-html-md` |
| `frontier` | `frontier.rs` | 6 | `normalize-key`, `admit-ram`, `spill-{10k,100k,1m}`, **`spill-10m`** *(only `opt_in_scale: true`, [frontier.rs:115](../../../../goodfetch-bench/src/bricks/frontier.rs#L115))* *(2 `B18`)* |
| `storage-sqlite` | `storage_sqlite.rs` | 8 | `durability-{off,fast,batch,periodic,full}`, `batch-sizing`, `fsync-latency`, `concurrent-readers` |
| `memory` | `memory.rs` | 8 | `dhat-per-page`, `idle-{attached,daemon}`, `resident-breakdown`, `thp-{madvise,huge-pages}`, `daemon-soak`, `engine-heap` *(5 `B18`)* |
| `politeness` | `politeness.rs` | 4 | `run-private-pacing`, `sqlite-delegations`, `shared-contention`, `robots-txt` *(1 `B18`)* |
| `ipc-runtime` | `ipc_runtime.rs` | 7 | `transport-{stdio,websocket,linked}`, `framing-{small,large}`, `tokio-pool-handoff`, `run-state-actor` *(4 `B18`)* |
| `browser-cdp` | `browser_cdp.rs` | 6 | `c1-encode-decode`, `c2-isolated-world`, `c3-guard-check`, `c5-fetch-vs-relay`, `c7-page-spare-reuse`, `pool-recycle` *(1 `B18`)* |
| **Total** | **9 families** | **57** | **`56` selectable by family + `1` `opt_in_scale`** (`frontier/spill-10m`) · **`22` `B18` sites** |

### 1.4 Unactivated Switches, Expanded Documentation Drifts & Tickets

#### 10 Unactivated Switches or Missing Artifacts (Verified on Disk `K07`)
1. **`GATING = Gating::Informational`** ([budget.rs:40](../../../../xtask/src/perf/budget.rs#L40), Exception `X20`, ticket **`#1933`**): `+5%` and the `5` fixed ceilings emit non-blocking `note[...]` messages. *Nuance `C23`:* `xtask perf` **already fails** under `Informational` on `not_measured`, `admission`, and `drift.reference` `+10%` ([perf.rs:524-536](../../../../xtask/src/perf.rs#L524-L536)).
2. **`TUNED_CEILINGS: [Ceiling; 0] = []`** ([budget.rs:189](../../../../xtask/src/perf/budget.rs#L189), ticket **`#1932`**): `1.10×` JSON-RPC tuned ceilings still empty.
3. **`ci/rss-ceilings.toml` absent** ([ceilings.rs:46-51](../../../../xtask/src/rss/ceilings.rs#L46-L51) returns `Ok(None)`): `just rss` reports without gating until `just rss-propose` is committed *(current platform only; commit reserved to owner, [perf.just:26-30](../../../../ci/just/perf.just#L26-L30) — `C23`; moreover [rss/report.rs:42-44](../../../../xtask/src/rss/report.rs#L42-L44) passes any cell without a ceiling via `is_some_and`, `M09`)*.
4. **`ci/performance-target-gaps.toml` absent** (referenced by [performance-budgets.md:57](../../../../docs/testing/performance-budgets.md#L57) and [perf.just:47](../../../../ci/just/perf.just#L47)).
5. **`goodfetch-bench/calibration.toml` uncalibrated (`calibrated = false`)** ([calibration.toml:5-6](../../../../goodfetch-bench/calibration.toml#L5-L6)): `pre-baseline-0-default` values (`blocks = 5`, `rope_delta = 0.05`, `alpha = 0.05`, `bootstrap_resamples = 2000`, `adblock_callgrind_tolerance_pct = 1.0`), pending fixes `P0.1`–`P0.7` then **`#4178`** / **`#4179`–`#4180`**.
6. **`bench/results/` absent**: no campaign published via `goodfetch-bench publish`.
7. **`bench/review-windows.toml` empty / commented** ([review-windows.toml:1-21](../../../../bench/review-windows.toml#L1-L21)): repository public since **`2026-11-22`** ([suites-commands-and-time-budgets.md:5](../../../../docs/testing/suites-commands-and-time-budgets.md#L5)); `14 d` rule per `(competitor, config_digest)`, start `max(repository_public_date, announced_date)`, `maintainer_corrected` track ([publish.rs:801-835](../../../../goodfetch-bench/src/publish.rs#L801-L835) — `C23`).
8. **`3` active `[[accepted]]` entries** in [perf-reference.toml](../../../../ci/perf-reference.toml) (`2` Frontier drifts `X40`/`#3488`, `1` `rules_cursors`/`rules_ended` `#2489`).
9. **Cliff of the `5` active Exceptions** in [quality-register.toml](../../../../ci/quality-register.toml) (all expiring **`2027-01-30`**, **21-day notice = `2027-01-09`** per [TESTING.md:375](../../../../TESTING.md#L375) — `M10`): `X3` (`F1.bytes_allocated` = `234.45` vs `≤ 2`, `#2289`), **`X12`** (`C4.provenance_entries` = `1.334` vs `1`, **`removed_by` lacks its own ticket → attached to `#1932`**), `X20` (`GATING = Informational`, `#1933`), `X40` (`drift.reference`, `#3488`), `X41` (`E1.instructions`/`E1.bytes_allocated` stdio, `#3628`).
10. **`0` `benches/wall.rs` files** in `crates/*/benches/` despite ADR 0071 and docs *(precision `C20`: a homonymous file [crates/goodfetch-protocol/src/wall.rs](../../../../crates/goodfetch-protocol/src/wall.rs) exists, but implements the *Wall* product concept, not a benchmark).*

#### Expanded Inventory of Documentation Drifts (`doc drifts` — `C08` Correction of the Earlier "5 Drifts" Undercount)

A verified `git grep -E '\bjust compare\b'` at `b9186e5910` shows that the removed `just compare` command appears not in "5 places", but across **`127` lines (`137` occurrences) in `56` tracked files**: `12` files in `docs/adr/` (historical archives), `9` in `rnd/`, and **`35` active files outside `docs/adr/` and `rnd/`** *(excluding hyphenated compounds `just compare-*` such as `compare-admission` and `compare-spider`: **`118` lines / `124` occurrences / `53` files**)*:

| Location | Obsolete Statement in Docs / Code | Verified Reality at `b9186e5910` |
| :--- | :--- | :--- |
| **`35` tracked files outside ADR/`rnd/`** (including [AGENTS.md:42](../../../../AGENTS.md#L42), [STYLE.md:119](../../../../STYLE.md#L119), `docs/throughput.md`, [perf.just:44](../../../../ci/just/perf.just#L44), [measured.rs:123-187](../../../../xtask/src/targets/measured.rs#L123-L187)) | Still reference `just compare` / `xtask compare` (`127` l. / `137` occ. / `56` f. total; `118` l. / `124` occ. / `53` f. excluding `just compare-*`). | `xtask/src/compare*` and `just compare` were **deleted**, replaced by `goodfetch-bench compare` (`B >= 5`, Holm-Bonferroni, `ROPE`/`TOST`, zero retry). |
| [quality-register.toml:2843-2844](../../../../ci/quality-register.toml#L2843-L2844) *(bug `B13`)* | `frontier.admission_ns_per_url` (`telemetry`) references `xtask compare admission` and `just compare-admission`. | **Phantom recipe** (`0` other occurrences in the entire repo), masked because `manifest.rs:621` ignores `Tier::Telemetry`. |
| [performance-budgets.md:28](../../../../docs/testing/performance-budgets.md#L28) | *"No entry exists yet: `.size-limit.json` comes with… (`#1415`)"* | [.size-limit.json](../../../../.size-limit.json#L1-L114) **exists** with **`15` active brotli entries** (`#1415` delivered `2026-11-29`). |
| [performance-budgets.md:10,38](../../../../docs/testing/performance-budgets.md#L10) & [budget.rs:36-39](../../../../xtask/src/perf/budget.rs#L36-L39) | Still portray the M1 pass (`#1577`) as pending. | `#1577` merged **`2026-11-07`** ([ADR 0134:144](../../../../docs/adr/0134-absolute-ceilings-and-performance-targets-join-the-per-change-budget-and-m1-ends-with-an-optimization-pass.md#L144)); waiting on `#1932` and `#1933` (`C05`). |
| [performance-budgets.md:14](../../../../docs/testing/performance-budgets.md#L14) | Cites `wall.rs` files under `criterion` in `crates/*/benches/`. | **`0` `benches/wall.rs` files** and no `criterion` dependency (`C20`). |
| [performance-budgets.md:103,105-106](../../../../docs/testing/performance-budgets.md#L103-L106) | Still mentions Wine, the daily *test-health* job, and `Performance series` as an automatic nightly *Live check*. | Replaced by the manual/milestone zero-cron local **E-Divisive** series ([checkpoint_series.rs](../../../../xtask/src/perf/checkpoint_series.rs)). |
| [t3-run.sh:166](../../../../ci/t3-run.sh#L166) *(nuance `N08`)* | Names the fuzzing phase **`fuzz-32`**. | [fuzz-nightly.sh:131-145](../../../../ci/fuzz-nightly.sh#L131-L145) discovers and executes all **`33`** `[[bin]]` targets. |

#### Referenced Tickets & Specs — Shipped vs Open Separation (`C19`)

| Status | Ticket / Spec | Verified Subject |
| :---: | :--- | :--- |
| **Shipped** | **`#1415`** | `.size-limit.json` populated (`15` entries) — shipped in `ac6576f5f8` (`2026-11-29 00:36:18Z`). |
| **Shipped** | **`#4188`** *(+ `#4285`)* | Event-driven zero-cron `T3` & `D3` triage — shipped in `fd5595b34f` (`2026-12-01 01:41:17Z`). |
| **Open** | **`#1933`** / **`#1932`** | Flip `GATING` → `Enforced` (`X20`); owner approval of `TUNED_CEILINGS` and `X12` resolution (before `2027-01-30`). |
| **Open** | **`#2289`** / **`#3488`** / **`#3628`** | Resolve `X3` (`F1.bytes_allocated` = `234.45` vs `≤ 2`), `X40` (`frontier::enqueue/hundred_thousand_urls`), and `X41` (`E1` stdio). |
| **Open** | **`#4178`**, **`#4179`–`#4180`** *(following `#4139`–`#4145`)* | Empirical `A/A` calibration (`#4178`) and `baseline-0` (`#4179`–`#4180`) — **blocked by `B01`–`B11`**. |
| **Open** | **`#4422`**, **`#2452`**, **`#179`** | Wilcoxon tie correction (`B20`, `#4422`); `goodfetch-bench publish` and `14 d` review window (`#2452`, `#179`). |
| **Open** | **`#3738`** / **`#3534`** / **`#3373`** | `--no-group langchain` under free-threaded (`orjson`, `#3738`), `windows-x64` certification (`#3534`), deferred `pull-request.yml` (`#3373`). |
| **To create** | **`P0.1`–`P0.7` / `P1.x`** | New tickets corresponding to the **20 real code bugs (`B01`–`B20`)** catalogued in `§1.5`. |

> **Active owner operational context (`M03`):** per `owner-standing-rules.md` (lines 48–58, host-local operational rules) and `big-boss-handoff-2026-12-04.md` (host-local operational handoff), `T3` debt stands at **`25/10`**, **`ONE combined quiet-host T3`** is planned after `2` `--quick` merge trains, the **M2** override (`2026-12-04T21:52Z`) authorizes normal M2 merges (`1` impl/slot per spec, `T0` per ticket, `code-review` + `disprove` + `T1 --quick`), and the **line `58` rule (`2026-12-04T23:42Z`, *Immediate Quiet-Window Pause*)** prescribes **not slowing down or draining workers ahead of time**, but issuing an **immediate in-place pause** right before launching quiet `T3`, waiting for `0` active builds/tests, running `T3`, and resuming immediately afterward.

#### Goodfetch Canonical Terminology Reminder ([GLOSSARY.md](../../../../GLOSSARY.md#L825-L980))

| Canonical Term | Scope | Forbidden `_Avoid_` Terms in the Repository |
| :--- | :--- | :--- |
| `Performance budget` | Deterministic counted costs + absolute ceilings and RSS (ADR 0071). | `perf test`, `speed limit`, `benchmark` |
| `Performance target` | Absolute wall-time/RSS target on a controlled host (`just targets`), non-blocking. | `SLO`, `goal`, `budget` |
| `Performance series` | Local `E-Divisive` checkpoint series (`just perf drift-scan`). | `nightly benchmark`, `perf dashboard` |
| `Size budget` / `Time budget` | Artifact size ceilings (`xtask size`) / p50 median of the last 20 runs. | `size limit`, `bloat check`, `timeout` |
| `Shared path` / `Counted work` / `Cost contract` | `19` per-unit paths (`F1`–`F6`, `C1`–`C7`, `E1`–`E6`), exact reproducible work, and allowed maximum. | `hot path`, `pipeline`, `overhead`, `SLA` |
| `Quality register` | Written contract `ci/quality-register.toml` → `TESTING.md` (ratchet + expirable Exceptions). | `constraints file`, `quality gate`, `CONSTRAINTS.md` |
| `Standing` | Paired classification (`ahead`, `behind`, `equivalent`, `inconclusive`, `unreliable`). | `verdict`, `winner` |
| `Proving ground` / `Live check` / `Simulation` | Deterministic site with oracle / unpinned target check / multi-engine `turmoil`. | `fixtures site`, `flaky test`, `chaos test` |

---

### 1.5 Real Bugs in Live Goodfetch Code (commit `b9186e5910` — 20 defects: 11 C, 7 M, 2 m)

> [!CAUTION]
> **Strict separation:** the **20 defects below are not editorial errors from the `v1` report**. They are **real bugs and contract breaches present in the Goodfetch repository at commit `b9186e5910adf3418033e45ff54d4f9affbae4a9`**, all re-verified line by line in read-only mode during pass 2 (`reassess-01-repo.md §1`, archived outside Git). They are ready for GitHub issue creation: **`11` Critical (`B01`–`B11`)**, **`7` Major (`B12`–`B17`, `B19`)**, and **`2` Minor (`B18`, `B20`)**.

*Discovery provenance:* **`3`** blind `2/2` convergences (`B01`, `B15`, `B16`), **`5`** *Fable*-exclusive (`B02`, `B13`, `B14`, `B19`, `B20`), **`10`** *Astra*-exclusive (`B04`–`B12`, `B18`), and **`2`** exclusive discoveries by the **3-way arbitrator** (**`B03`** Critical `HELD_OUT ⊂ TRAINING` and **`B17`** Major `two_sided_p == 0.0`).

| ID | Sev. | Origin | Exact Location (`file:line`) | Verified Concrete Mechanism | Impact (baseline / gates / prod) | Minimal Ticket Action (`P0`/`P1`) |
| :-: | :-: | :--- | :--- | :--- | :--- | :--- |
| **`B01`** | **C** | `2/2` | [gate-host.sh:21,723-734](../../../../ci/gate-host.sh#L723-L734), [gate.rs:461-462,1050-1055](../../../../xtask/src/gate.rs#L1050-L1055) vs [session.rs:96-101](../../../../goodfetch-bench/src/session.rs#L96-L101), [runner.rs:128-135](../../../../goodfetch-bench/src/runner.rs#L128-L135), [main.rs:184](../../../../goodfetch-bench/src/main.rs#L184), [perf.just:125-126](../../../../ci/just/perf.just#L125-L126) | `gate-host.sh` reads `GOODFETCH_QUIET_SHARE_LOCK` or `<git-common-dir>/goodfetch-bench-host.lock` *(in `gate.rs:461-462`, `--quiet-share-lock` lacks clap `env =`, though `:1050-1055` resolves `<git-common-dir>`)*. `goodfetch-bench` resolves `std::env::temp_dir()` (`/tmp/…`), has **`0`** occurrences of `GOODFETCH_QUIET_SHARE_LOCK`, hides `--lock-path`, and `just bench` compiles via `cargo run --release` **before** locking. | Two `flock` calls on two distinct inodes **do not exclude each other**: `just merge` / `just t3-run` and `just bench` run concurrently and contaminate measurements. | `P0.1`: unify on `<git-common-dir>/goodfetch-bench-host.lock` + read `GOODFETCH_QUIET_SHARE_LOCK`; lock before `cargo run`; default contention test. |
| **`B02`** | **C** | Fable | [crawl.rs:25](../../../../xtask/src/rss/crawl.rs#L25), [workloads.rs:42](../../../../goodfetch-bench/src/workloads.rs#L42), [training.rs:168-174](../../../../xtask/src/pgo/training.rs#L168-L174), [pgo.rs:6,19,105-171](../../../../goodfetch-bench/src/pgo.rs#L105-L171) | `xtask pgo` trains via `xtask rss probe` on `HOST = "scale.test"` (`LAYER3_RESERVED_HOSTS`), omitted from `layer3_hosts` and `layer3_scenario_manifests()`. `.pgo-train.invalid` exists only in `pgo.rs:6,19`. `ci/pgo/x86_64-unknown-linux-musl/` dates from `8e13417b4d` (**`2026-11-17 04:20:53Z`**), prior to `#4282` (`2026-11-30` / merge `27d18edc9f` `2026-12-01`). | PGO leak onto reserved Layer 3 host + inaccurate public disclosure + stale binary profile. | `P0.5`: add `scale.test` to the disjointness test; bind `disclose_profile_pgo` to the real manifest + `profdata` SHA-256; retrain `ci/pgo/`. |
| **`B03`** | **C** | **Arbitrator** | [training.rs:48-55](../../../../xtask/src/pgo/training.rs#L48-L55), [refresh.rs:258](../../../../xtask/src/pgo/refresh.rs#L258), [validate.rs:53-55](../../../../xtask/src/pgo/validate.rs#L53-L55) | `TRAINING = [Defaults, Crawl100, CollieIdle]`, `SCENARIO_1 = Defaults`, `HELD_OUT = [Crawl100, CollieIdle]`: **`HELD_OUT ⊂ TRAINING`**. `validate.rs:53-55` evaluates `once(SCENARIO_1).chain(HELD_OUT)` = the **exact same 3 workloads**. | **Complete *train-on-test* leak (`100%`):** `xtask pgo validate` evaluates the PGO binary on its own training data. | `P0.5`: enforce `HELD_OUT ∩ TRAINING = ∅` + dedicated unit test before any `xtask pgo validate`. |
| **`B04`** | **C** | Astra | [calibrate.rs:45,358-382,760-761](../../../../goodfetch-bench/src/calibrate.rs#L358-L382), [parse_extract.rs:45-46](../../../../goodfetch-bench/src/bricks/parse_extract.rs#L45-L46), [main.rs:1224-1237](../../../../goodfetch-bench/src/main.rs#L1224-L1237), [linux.rs:420-422](../../../../goodfetch-bench/src/platform/linux.rs#L420-L422) | `DEFAULT_AA_PROBE_BRICK = "html/dom-parse"` does not exist (`parse-extract/dom-query-tree`). The worker exits with `ExitCode::from(2)`, `linux.rs` returns `Ok(WorkloadRun)`, `calibrate.rs:760-761` ignores `run.termination`. `:358` sets `calibrated` **before** `:371` (`run_calibration_self_checks`), and `:379-382` writes even if `!self_check.passed`. Masked by `MockHostBackend` ([calibrate_baseline.rs:487-499](../../../../goodfetch-bench/tests/it/calibrate_baseline.rs#L487-L499)). | `just bench calibrate-aa` **times worker failure** and can persist a bogus `calibrated = true` calibration. | `P0.2`: derive the probe from `all_bricks()`, reject exit code `≠ 0` / `TimedOut`, gate `calibrated` and `--write-config` on `self_check.passed`. |
| **`B05`** | **C** | Astra | [baseline.rs:67-69,363,482,958-978](../../../../goodfetch-bench/src/baseline.rs#L67-L69), [bricks.rs:123-135](../../../../goodfetch-bench/src/bricks.rs#L123-L135) | `BASELINE_0_LAYER1_FAMILIES` lists `["html", "frontier", "adblock", "network", "storage", "collie", "memory", "async"]`: **`6` stale names + `2` valid** (`frontier`, `memory`). `:363` prints `57`, `:958-978` fails immediately on `"html"` (`UnknownTarget`), `:482` prints the dead command `just bench micro html/dom-parse --mode counted --skip-valgrind`. Masked in `dry_run` ([calibrate_baseline.rs:556-569](../../../../goodfetch-bench/tests/it/calibrate_baseline.rs#L556-L569)). | `just bench baseline-0` **fails immediately** on the 1st family. | `P0.2`: derive families from `all_bricks()` (`9` families = `56` bricks + explicit `spill-10m`) and fix `:482`. |
| **`B06`** | **C** | Astra | [compare.rs:321,396,583](../../../../goodfetch-bench/src/compare.rs#L396), [gate.rs:431,845](../../../../goodfetch-bench/src/gate.rs#L431) | `open_host_session` is called only once; `:396` (`WarmAdapterSession::start`) and `:583` (`run_cold_trial`) pass **`&[]`** as pinned cores; `evaluate_mid_block_breach` has **`0` production callers**. | Silent breach of the `strict-exclusive` contract: neither effective CPU affinity nor per-block noise monitoring. | `P0.3`: pass `session.core_assignment` and call `evaluate_block_start` / `evaluate_mid_block_breach` on every block. |
| **`B07`** | **C** | Astra | [baseline.rs:441-452,497-508,789,1096,1252-1256](../../../../goodfetch-bench/src/baseline.rs#L1252-L1256), [views.rs:324-335](../../../../goodfetch-bench/src/views.rs#L324-L335) | `--dry-run` synthesizes `layer3_trials` and emits `kind: "milestone"` **before** `publishable` (`:516`). `:1096` encodes `campaign` (`baseline-0-<rtt>`) so `views.rs` separates views, but `:1252-1256` (`baseline0.{product}.{family}.{arm}.verified_per_sec`) omits `campaign`/RTT, `compile_axis`, `guarantee_axis`, and `concurrency` → overwrite via `metrics.insert()`. | Pollution of the `E-Divisive` series with synthetic runs and silent loss of the `4` RTT profiles and axes. | `P0.4`: disallow `milestone` under `--dry-run` (type `kind` as an enum) and include `campaign`/RTT + axes + concurrency in the key. |
| **`B08`** | **C** | Astra *(+ Fable)* | [compare.rs:769-796](../../../../goodfetch-bench/src/compare.rs#L769-L796), [measured.rs:126-162](../../../../xtask/src/targets/measured.rs#L126-L162), [crawl.rs:30](../../../../xtask/src/rss/crawl.rs#L30), [baseline.rs:1101-1102](../../../../goodfetch-bench/src/baseline.rs#L1101-L1102) | Maximizes `throughput_verified_per_sec` (`:777-779`) and `peak_memory_bytes` (`:780-782`) independently per arm (potentially `2` distinct cells). `UnifiedTargetsSummary` is all `Option` without `deny_unknown_fields`, injecting `CONCURRENCY = 16` and fallback `site_pages = 1_000` (vs `baseline-0`: `pages = 10, concurrency = 4`). | Chimeric ADR 0134 target reports mixing two cells under a fabricated concurrency. | `P0.4`: tie throughput and RAM to the **same cell** + required fields + `#[serde(deny_unknown_fields)]`. |
| **`B09`** | **C** | Astra | [runner.rs:220-225,640-642](../../../../goodfetch-bench/src/runner.rs#L220-L225) | `counted` invokes `resolve_counted_worker`, `wall` invokes `current_exe()`; `:640-642` returns `target/bench-worker/release/goodfetch-bench` as soon as it exists, without checking mtime, Cargo, or digest. | Possible mixing of **two distinct Git revisions** inside one `counted` vs `wall` report. | `P0.3`: stamp and verify worker commit/SHA-256 before reuse. |
| **`B10`** | **C** | Astra | [rc-benchmark.sh:80-83](../../../../ci/release/rc-benchmark.sh#L80-L83) | `if [[ ! -s "$gate_json" ]]; then … exit "$gate_status"; fi` — exits with **`0`** if `release-gate` returns `0` without writing JSON. | *Fail-closed* breach on the *release candidate* gate. | `P0.4`: return a non-zero exit code (`1` or `75`) whenever `gate_json` is empty or invalid. |
| **`B11`** | **C** | Astra | [calibration.rs:235](../../../../goodfetch-bench/src/calibration.rs#L235), [calibrate.rs:497-527,696-708](../../../../goodfetch-bench/src/calibrate.rs#L497-L527) | `rope_delta = (2.0 * sigma_total).clamp(0.02, 0.25)` widens `ROPE` with host noise (up to **`25%`**!). `A/A` flips sign against `student_t_critical`, never against the full `Standing` chain (`stats.rs:308-327`). Without `>= 2` `--compare-binary`, `sigma_build = 0.0`. | **Critical methodological defect:** a noisy host causes a real regression to be declared "equivalent" (`SESOI` conflated with `MDE`). | `P0.6`: fix `SESOI` as a product constant; evaluate `A/A` on full `Standing`; require `>= 2` `--compare-binary` for publishable calibration. |
| **`B12`** | **M** | Astra | [t3-run.sh:158-164,330,727-735,913-915,922](../../../../ci/t3-run.sh#L913-L915), [t3.rs:387-402](../../../../xtask/src/gate/t3.rs#L387-L402) | `counts-deep`/`perf`/`daemon-soak` run only in `quiet-window`, yet `t3-debt.sh record-green` runs for **any** `verdict == 0` (including `disjoint-cores`), resetting `merges_since_last_green = 0` and `last_green_commit` (`perf_base`). `:330` omits `counts-deep`/`perf` from JUnit; `:922` carries a `\|\| true` mask. | Silently wipes `T3` debt and shifts the `perf` base without Callgrind/DHAT or soak; breaks `D3`. | `P1.1`: track `last_green_commit` per heavy phase; never overwrite on `disjoint-cores`; emit JUnit and remove `\|\| true`. |
| **`B13`** | **M** | Fable | [quality-register.toml:2843-2844](../../../../ci/quality-register.toml#L2843-L2844), [manifest.rs:621-624](../../../../xtask/src/register/manifest.rs#L621-L624) | `frontier.admission_ns_per_url` (`telemetry`) references `xtask compare admission` and `just compare-admission` (`0` other hits). `for_each_enforced_command` returns early if `tier != Tier::Enforced`. | Dead command in the official register undetected by the linter. | `P1.4`: replace `just compare-admission` and extend `manifest.rs:621` validation to `telemetry` rows. |
| **`B14`** | **M** | Fable *(+ Astra)* | [websocket-transport.ts:116-128](../../../../sdks/typescript/collie-client/src/websocket-transport.ts#L116-L128), [rpc.ts:808,850-857](../../../../sdks/typescript/collie-client/src/rpc.ts#L850-L857), [**`_rpc.py:695`**](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_rpc.py#L695) | `socket.send()` is synchronous without checking `socket.bufferedAmount`; `#queuedWriteBytes` is decremented immediately in `.finally()`. *Pass-2 precision:* the `queued > 0` (`rpc.ts:808`) / `unwritten > 0` (**`_rpc.py:695`**, not `:694`) check allows a single 1st message `> 64 MiB` (an intentional anti-deadlock choice distinct from the `bufferedAmount` bug). | **Outbound `64 MiB` backpressure is inoperative** on TS WebSocket (unbounded RAM growth on slow links). | `P1.3`: bound TS WS sends via `socket.bufferedAmount`; settle contractually the single 1st message `> 64 MiB` case. |
| **`B15`** | **M** | `2/2` | [_websocket_transport.py:62,112-123,167-173](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_websocket_transport.py#L112-L123), [_rpc.py:853,1130](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_rpc.py#L853), [framing.rs:29](../../../../crates/goodfetch-engine/src/framing.rs#L29) | `self._unread = line[max_bytes:]` (`65,536` B) recopies the suffix on every `receive()`. **Exact Python math (`16 MiB`, $k=256$):** suffixes alone = **`2,139,095,040 B` (`1.9922 GiB`)**, with `\n` (`257` calls) = `2,139,095,296 B`, total including returned chunks = **`2,155,872,513 B` (`2.0078 GiB`)**, cumulative $\Theta(n^2/b)$. `:62` sets `max_size=None` *(comment `:61` intentional stdio parity, vs engine `MAX_MESSAGE_BYTES = 16 MiB`)*. `:167-173` rescans `self._unsent.find(b"\n")` from `0`. | Quadratic latency and allocator pressure on large Python messages + no inbound WS size bound. | `P1.3`: offset cursor / `memoryview`, cap `max_size = 16 MiB` (if engine parity is chosen), track `\n` offset in `send()`. |
| **`B16`** | **M** | `2/2` | [websocket-transport.ts:94-95](../../../../sdks/typescript/collie-client/src/websocket-transport.ts#L94-L95), [framing.ts:98-111,124-136](../../../../sdks/typescript/collie-client/src/framing.ts#L98-L136) | `controller.enqueue(bytes); controller.enqueue(newline);` enqueues **2 chunks**, forcing `readLines` to push `bytes` into `partial` then allocate `new Uint8Array(length)` and copy the entire message in `joined()`, even for an `ArrayBuffer`. | **`100%` of TS WebSocket messages** incur a superfluous full allocation + copy. | `P1.3`: concatenate `bytes + "\n"` into **1 single chunk** (or switch to message-oriented framing). |
| **`B17`** | **M** | **Arbitrator** | [stats.rs:326,692-708,843,900,917](../../../../goodfetch-bench/src/stats.rs#L692-L708) | `hierarchical_block_bootstrap` computes `tail = le_zero.min(ge_zero) / resamples` without null-centering under $H_0$ or `(1+b)/(1+B)`. Whenever all `5` paired log-ratios share the same sign (exact prob. **`2/2⁵ = 6.25%`** under a continuous symmetric null), **`two_sided_p == 0.0` exactly** and clears even Holm `m = 100` (`0.0 × 100 = 0.0 < 0.05`). *Pass-2 refinement:* `assign_final_verdict` (`:900, :917`) **also** requires `ci_lo > rope_delta` (or `ci_hi < -rope_delta`), so the `StandingVerdict` FPR is `6.25%` at `rope_delta = 0` and decreases with `rope_delta / sigma`. | Primary test **too liberal** (opposite defect of the secondary Wilcoxon floor `FPF1`). | `P0.6`: center under $H_0$, apply Phipson–Smyth `(1+b)/(1+B)`, raise `MIN_PAIRED_BLOCKS`. |
| **`B19`** | **M** | Fable | [perf.just:77-78](../../../../ci/just/perf.just#L77-L78), [targets.rs:58](../../../../xtask/src/targets.rs#L58) | **`0`** occurrences of `HostLockManager`/`quiet_share`/`evaluate_block_start`/`flock` in `xtask/src/{targets,rss,pgo}/`. `targets.rs:58` reads `"target/bench/compare-report.json"` by default, which `just bench compare` only writes with `--json`. | `3` timed paths bypass host exclusion; `targets report` fails without `--json`. | `P0.1`: acquire unified lock + quiet check in all `3` commands; align `compare-report.json`. |
| **`B18`** | **m** | Astra *(+ Arbitrator)* | [memory.rs:386](../../../../goodfetch-bench/src/bricks/memory.rs#L386) (+ `21` other sites under `bricks/`) | Out of `45` occurrences of `CountedWork::default()` (`23` used local variables), exactly **`22` direct calls** `snapshot_counted_work(&CountedWork::default())` (`http_fetch` ×9, `memory` ×5, `ipc_runtime` ×4, `frontier` ×2, `politeness` ×1, `browser_cdp` ×1). | Cannot distinguish a true measured `0` from an uninstrumented brick in JSON. | `P1.7`: replace with `Option<CountedWorkSnapshot>` (`None` = unmeasured). |
| **`B20`** | **m** | Fable | [stats.rs:782-803](../../../../goodfetch-bench/src/stats.rs#L782-L803) | Exact for `n <= 20` (`:782-798`), but the normal approximation for `n > 20` (`:800-803`) computes `var = n(n+1)(2n+1)/24` without $-\sum(t^3-t)/48$. | Slight inaccuracy in secondary diagnostic `wilcoxon_p_value` for `n > 20`. | `P0.6`: add `−Σ(t³ − t)/48` (`#4422`). |

**Critical code excerpts for `P0` blocking defects:**

```rust
// B01 — goodfetch-bench/src/session.rs:97-100 (locks /tmp instead of <git-common-dir>)
let lock_path = params.lock_path.map_or_else(
    || HostLockManager::lock_path_in(&std::env::temp_dir()),
    Path::to_path_buf,
);

// B03 — xtask/src/pgo/training.rs:48-55 (HELD_OUT is a subset of TRAINING!)
pub(crate) const TRAINING: [Workload; 3] =
    [Workload::Defaults, Workload::Crawl100, Workload::CollieIdle];
pub(crate) const SCENARIO_1: Workload = Workload::Defaults;
pub(crate) const HELD_OUT: [Workload; 2] = [Workload::Crawl100, Workload::CollieIdle];

// B04 — goodfetch-bench/src/calibrate.rs:45 & 760-761 (times an exit code 2 failure!)
pub const DEFAULT_AA_PROBE_BRICK: &str = "html/dom-parse"; // absent from catalog
let run = backend.run_workload(&spec)?;
Ok(run.usage.wall_seconds.max(1e-6)) // run.termination ignored!

// B05 — goodfetch-bench/src/baseline.rs:67-69 (6 stale families out of 8)
pub const BASELINE_0_LAYER1_FAMILIES: [&str; 8] = [
    "html", "frontier", "adblock", "network", "storage", "collie", "memory", "async",
];

// B07 — goodfetch-bench/src/baseline.rs:1252-1256 (overwrites axes & 4 RTT profiles)
let key = format!("baseline0.{}.{}.{}.verified_per_sec", view.product, view.family, view.arm);
metrics.insert(key, view.view1_raw.throughput_verified_per_sec);

// B11 — goodfetch-bench/src/calibration.rs:235 (noise widens the equivalence margin!)
let rope_delta = (2.0 * sigma_total).clamp(0.02, 0.25);
```

```bash
# B10 — ci/release/rc-benchmark.sh:80-83 (returns 0 if gate_status=0 and JSON is empty!)
if [[ ! -s "$gate_json" ]]; then
  echo "rc-benchmark: release-gate produced no output (exit ${gate_status})" >&2
  exit "$gate_status"
fi
```

---

### 1.6 Verified Live Hardware Profile of the CCX53 Host under KVM

Read-only probe *(supplement `M01`)* executed on `2026-12-04` and **independently re-verified on `2026-12-05`** on the active Hetzner CCX53 host:

| Measured Attribute | Actual Value on This Hetzner CCX53 | Generic Bare-Metal | Immediate Consequence (`Feasible` vs `Impossible`) |
| :--- | :--- | :--- | :--- |
| **Kernel / host** | `Linux 7.0.0-44-generic` (`x86_64`, Ubuntu) | Variable | `HostFingerprint` invalidated on every kernel update (fragments `E-Divisive`). |
| **Virtualization** | **`kvm`** (`full`, `hypervisor` flag) | None | Hypervisor *steal time* / noise possible; **no MSR / BIOS / prefetcher control**. |
| **Processor** | **`AMD EPYC-Milan Processor`** (Zen 3, fam. 25, mod. 1, step. 1) | Intel or AMD | **Zero Intel features** (`PEBS`, `Intel PT`, `CAT`/`MBA`, Intel `TMAM`, `uiCA`). |
| **Topology & caches** | **`32` vCPU** = `16 cores × 2 threads` (`smt/active = 1`), `1` socket, `1` NUMA; L1d `512 KiB` (`×16`), L1i `512 KiB` (`×16`), L2 `8 MiB` (`×16`), L3 `32 MiB` (`×1`) | BIOS / `nosmt` | SMT siblings share the physical core (`smt_enabled: Option<bool>` already exists in [identity.rs:35,67](../../../../goodfetch-bench/src/identity.rs#L35-L67), `FPF4`). |
| **Clock / TSC** | `current_clocksource = kvm-clock`; `rdtscp`, `tsc_known_freq` (*absent:* `constant_tsc`, `nonstop_tsc`) | Hardware invariant `tsc` | Add **`hypervisor`**, **`steal`**, and **`clocksource`** to `HostIdentity` (`P0.7`). |
| **Thermal sensors** | **`0` `thermal_zone*`** (`41` `/sys/class/thermal/cooling_device*` entries only) | Hardware probes | Thermal guard cannot read any temperature under KVM. |
| **PMU / SIMD flags** | Present: `avx`, `avx2`, `perfctr_core` — **Absent: `ibs`, `lbrv`, `intel_pt`, `rdt_a`, `cat_l3`, `mba`, `avx512f`** | Generation-dependent | **Impossible here:** `perf c2c` (`IBS`), sampled `LBR` / `BOLT`, `magic-trace` (`Intel PT`), `RDT`/`CAT`/`MBA`. |
| **Exposed PMU (`/sys/bus/event_source/devices/`)** | `{breakpoint, cpu, kprobe, msr, software, tracepoint, uprobe}` — **Absent: `ibs_fetch`, `ibs_op`, `amd_lbr_v2`, `intel_pt`, `power` (`RAPL`)** | Full PMU + RAPL | `cpu` vPMU restricted to **`7` events**: `branch-instructions`, `branch-misses`, `cache-misses`, `cache-references`, `cpu-cycles`, `instructions`, `stalled-cycles-frontend`. **No hardware RAPL.** |
| **`perf_event_paranoid`** | **`4`** (strict Ubuntu patch) | `≤ 1` or `CAP_PERFMON` | Blocks unprivileged sampling unless the owner temporarily lowers it (`4 → 1`). |
| **`perf stat --topdown`** | `perf 7.0.14` → *`Topdown requested but the topdown metric groups aren't present.`* | Supported on compatible CPU | **`perf stat --topdown` is infeasible on this host (`C14`).** |
| **`io_uring_disabled`** | **`0`** (enabled) | Variable | Log in any benchmark exercising `io_uring`. |
| **Installed tools** | **`valgrind-3.26.0`** (**`GPL-3.0-or-later`**!), **`samply 0.13.1`**, **`tc` (`iproute2-6.19.0`)** | To install | Locally confirms Valgrind's switch to `GPL-3.0` (`T2-A10`). |
| **RAM / live load** | `122 GiB` RAM (`87 GiB` avail), **`15 GiB` swap (`9.8 GiB` used)**, `loadavg = 32.37 20.94 17.64` (unpaused) | Dedicated quiet | The `3`–`9` implementers saturate the host outside an immediate fleet pause (`M03`, `N05`). |

- **Feasible today on CCX53 (`0 €` additional):** `gungraun` / `valgrind-3.26.0` (Callgrind `Ir` & DHAT), `CountedWork`, `heaptrack`, `dhat-rs`, `pahole` (static DWARF), `cargo-llvm-lines`, `samply` / `7` vPMU events (after `perf_event_paranoid = 1`), `tango-bench` (`2` processes), `h2load`, `tc netem` (if `CAP_NET_ADMIN`, else *userspace shaper*), `LLD --randomize-section-padding`, `mitata` / `pyperf` / `pytest-memray`.
- **Hardware-impossible under KVM EPYC-Milan:** `perf stat --topdown`, `perf c2c` (`IBS`), `magic-trace` (`Intel PT`), `LBR`-driven `BOLT`, `RDT`/`CAT`/`MBA`, `RAPL` energy, `uiCA` (Intel only), MSR prefetcher control, reading `thermal_zone*` probes.

---

## Part II — High Engineering & Fundamental Science (Generalist, All Languages)

This part consolidates the language-independent scientific and engineering corpus, from silicon hardware counters through industrial case studies and the agentic ecosystem, incorporating every mathematical, bibliographic, and microarchitectural correction validated in pass 2 (`reassess-02-sci-oss.md`, archived outside Git).

### 2.1 Silicon, Microarchitecture, Binary, Hexadecimal, Compiler & Formal Methods Layer

> Source annex: `02-lowlevel-hw-binary-compiler.md` (`567` lines, session scratch annex archived outside Git; `v1` baseline corrected here by `T2-A01`–`T2-A13`).

#### 2.1.1 Hardware Primitives (`PMU`), Timestamping & Zero-`Skid` Sampling
Wall-clock time conflates measured code, kernel interrupts, dynamic frequency scaling, hypervisor *steal time*, and syscalls. Low-level metrology relies on:
- **`PMU` (*Performance Monitoring Unit*) & `perf_event_open(2)`:** fixed counters (`instructions`, `cycles`, `ref-cycles`) and `4` to `8` programmable counters per logical thread under `SMT` (`MSR` x86-64; `PMCR_EL0`/`PMEVCNTR<n>_EL0` ARMv8). Beyond available physical counters, Linux resorts to **time multiplexing** (see also `Tintin`, OSDI 2025) — always inspect `time_running / time_enabled`. Under a KVM VM (like Goodfetch's CCX53, `§1.6`), a **vPMU event filter** may restrict visibility to a handful of generic counters.
- **Serialized timestamping on `OoO` (*Out-of-Order Execution*) processors:**
  - `RDTSC` (x86-64) is **not serializing**; `RDTSCP` is **pseudo-serializing** (waits for prior instructions and returns `IA32_TSC_AUX` in `ECX` to detect core migration), but does not prevent *subsequent* speculation.
  - Modern low-overhead canonical protocol (derived from Paoloni 2010, Intel `324264-001`): **entry** `LFENCE; RDTSC; LFENCE` (or `CPUID; RDTSC`), **exit** `RDTSCP; LFENCE`.
  - **`Invariant TSC` vs `APERF`:** on modern bare-metal x86, TSC increments at a fixed reference frequency (calibrated real time, **not** effective core cycles; those require `APERF` or `CPU_CLK_UNHALTED.THREAD`). On multi-socket hosts, watch for **`TSC skew`** via core pinning (`sched_setaffinity`). Under KVM, verify `current_clocksource` (e.g., `kvm-clock` on CCX53, without exposed `constant_tsc`/`nonstop_tsc`).
  - **ARMv8 (`AArch64`):** bracket `MRS Xn, CNTVCT_EL0` with **`ISB`** (*Instruction Synchronization Barrier*); `PMCCNTR_EL0` provides actual cycles if permitted in EL0.
- **Precise sampling, control-flow tracing, and energy (`T2-A01`):** eliminating PMI/NMI interrupt **`skid`**. Under Linux (`man 2 perf_event_open`), `precise_ip` defines **`4` levels (`0`..`3`)**: `0` = arbitrary *skid*, `1` (`:p`) = constant *skid*, `2` (`:pp`) = requested zero *skid*, `3` (`:ppp`) = mandatory zero *skid* (or fail). **Critical distinction:** IP precision (`precise_ip`) ≠ absence of statistical selection bias among sampled instructions, which requires **`PDist`** (*Precise Distribution*, a per-event/counter Intel property).

| Mechanism | Vendor | Linux Interface | Key Metrological Capability & Limit |
| :--- | :--- | :--- | :--- |
| **`PEBS`** (*Precise Event-Based Sampling*) | Intel | `precise_ip` `0..3` (`:p`/`:pp`/`:ppp`) | Microcoded capture of the exact IP on overflow; distinguish IP precision from unbiased distribution (`PDist`). |
| **`IBS`** (*Instruction-Based Sampling*) | AMD | **`ibs_fetch`** & **`ibs_op`** *(2 independent units)* | **`IBS Fetch`** samples fetches (ICache, iTLB, latency) and **`IBS Op`** separately tags a µop at ***dispatch*** (latency, cache, TLB, address) — **emits no record if the µop is aborted** (does *not* trace a single continuous instruction from *fetch* to *retire*). *Absent on CCX53 KVM.* |
| **`ARM SPE`** (*Statistical Profiling Extension*) | ARMv8.2+ | `arm_spe_0` + `AUX` buffer | Records total/issue latency, data source (cache/DRAM), TLB, and branch prediction. |
| **`Intel PT`** (*Processor Trace*) | Intel | `intel_pt` + `AUX` buffer | Compressed (~`2–5%` overhead) trace of the **entire control flow** (TNT/TIP/CYC packets) for rare *tail latency*. |
| **`ARM CoreSight ETM`** | ARM | `cs_etm` + **OpenCSD** | ARM equivalent of Intel PT via *funnels* and *sinks* (`ETB`/`ETR`). |
| **`LBR` / `BRBE` / `CTR`** | Intel / Arm / RISC-V | `PERF_SAMPLE_BRANCH_STACK` | Hardware ring buffer of recent branches + cycles: Intel `LBR` (`16–32` entries), AMD `BRS`/`LBRv2`, Armv9.2 **`BRBE`** (Linux `6.17`), RISC-V **`CTR`** (`Smctr`/`Ssctr`, `16–256` entries). Foundation of `AutoFDO` and `BOLT`. |
| **`Uncore` / `Offcore`** | Intel / AMD | `uncore_imc_*`, `uncore_cha_*` | Actual DRAM bandwidth, *ring/mesh*, UPI/Infinity Fabric coherence. |
| **`RAPL`** (*Running Average Power Limit*) | Intel / AMD | `power/energy-{pkg,cores,ram}` | Cumulative energy in Joules (`J/req`, `EDP`) and *power capping* detection. *Absent on CCX53 KVM.* |

#### 2.1.2 `TMAM / TMA` and `Roofline` / `CARM`
- **`Top-Down Microarchitecture Analysis` (`TMAM`, Yasin, ISPASS 2014, DOI `10.1109/ISPASS.2014.6844459` — corrections `T2-A02` & `T2-A03`):** **Intel-centric** method classifying the *pipeline slots* of a core with allocation width $W$ (`4` Skylake, `5` Ice Lake, `6` Golden Cove) mutually exclusively into **4 Level-1 pillars**:
  $$\text{Total Slots (per logical thread)} = W \times \text{CPU\_CLK\_UNHALTED.THREAD} \quad \text{(or } \texttt{TOPDOWN.SLOTS}\text{ / } \texttt{IA32\_FIXED\_CTR3}\text{ from Ice Lake+)}$$
  > **`SMT` trap & portability (`T2-A02`):** **never naively sum** `Total Slots` of two sibling `SMT` threads on the same physical core (double-counts shared slots!). On recent Intel CPUs (Ice Lake+), read the hardware fixed counter **`TOPDOWN.SLOTS` (`IA32_FIXED_CTR3`)**. Outside homogeneous Intel: **AMD Zen 4/5** exposes dedicated groups in `AMD uProf` (including `SMT Contention`), **Arm** provides `topdown-tool`, and hybrid architectures expose two distinct PMUs (**`cpu_core`** and **`cpu_atom`**).
  1. **`Retiring`** (useful retired `µops` — a high rate can mask unvectorized scalar code or heavy microcode; includes **`Microcode Sequencer`**, under which **Yasin 2014 places *FP assists*** on subnormals despite the underlying pipeline flush — `T2-A03`);
  2. **`Bad Speculation`** (`Branch Mispredicts` + `Machine Clears` from *memory ordering nukes* and `SMC` — *excluding* *FP assists*, corrected `T2-A03`);
  3. **`Frontend Bound`** (`Fetch Latency`: `ICache`/`iTLB`/`Branch Resteers`/`LCP`/`DSB Switches`; `Fetch Bandwidth`: `MITE`/`DSB`/`LSD`);
  4. **`Backend Bound`** (`Memory Bound`: L1/L2/L3/DRAM/Store; `Core Bound`: port saturation, divider, dependency chains).
- **`Roofline` Model (Williams, Waterman & Patterson, CACM 2009, DOI `10.1145/1498765.1498785`):** relates peak throughput $P_{\text{max}}$ to **operational intensity** $I$ (`FLOP/byte` DRAM):
  $$P_{\text{max}}(I) = \min\Big(\Pi_{\text{peak}},\; \beta_{\text{DRAM}} \times I\Big), \qquad I^* = \frac{\Pi_{\text{peak}}}{\beta_{\text{DRAM}}}$$
  Below the **`Ridge Point`** $I^*$, the kernel is **`Memory-Bandwidth Bound`**; above it, **`Compute Bound`**. *Nuance `T2-A13`:* a point far below the ceiling is not necessarily poorly vectorized — it may be **latency-bound** (low memory-level parallelism **`MLP = 1`**, e.g., *pointer chasing*). The **`Cache-Aware Roofline Model` (`CARM`, Ilic, Pratas & Sousa, IEEE CAL vol. 2014, DOI 2013 `10.1109/L-CA.2013.6`)** expresses $I$ relative to bytes transferred core ↔ L1 with distinct slopes $\beta_{\text{L1}}, \beta_{\text{L2}}, \beta_{\text{L3}}, \beta_{\text{DRAM}}$. Hardware calibration via the **`Empirical Roofline Toolkit` (`ERT`)**.

#### 2.1.3 The 14 Critical Microarchitectural Hazards
| Hazard | Mechanism & Impact | PMU Counter / Mitigation |
| :--- | :--- | :--- |
| **`IPC` / `CPI`** | High IPC can mask redundant instructions. | Always cross-check wall time, `instructions`, and `TMA`. |
| **`DSB` / `µop Cache` Thrashing** | `DSB` associativity overflow → `MITE` switches. | `DSB2MITE_SWITCHES.PENALTY_CYCLES`; align/moderate *unrolling*. |
| **`Loop Stream Detector` (`LSD`)** | Locks tight loops (`< ~64 µops`), powering down the frontend. | `LSD.UOPS`; parameterize loop size. |
| **`BTB Aliasing`** | Collisions on low jump-address bits → *Branch Resteers*. | `BACLEARS.ANY`; address padding/randomization. |
| **`Store-to-Load Forwarding` (`STLF`)** | Load not contained in a recent store (~`10–15` cycles). | `LD_BLOCKS.STORE_FORWARD`; avoid mixed widths `2×u32 → u64`. |
| **`4K Aliasing`** | False conflict on bits `0–11` (stride $k \times 4096$ B, ~`5` cycles). | `LD_BLOCKS_PARTIAL.ADDRESS_ALIAS`; offset arrays by `64 B`. |
| **`Memory Disambiguation`** | Mis-speculated independence → *machine clear*. | `MACHINE_CLEARS.MEMORY_ORDERING`; `noalias`/`restrict`. |
| **`Split Loads`** | Straddling a `64 B` cache line or `4 KiB` page (throughput `÷ 2`). | `MEM_INST_RETIRED.SPLIT_LOADS`; sweep offsets `0..63`. |
| **`Denormal / Subnormal Floats`** | Microcoded `FP Assist` (`Retiring → Microcode Sequencer`, `100–200+` cycles, `−10×` to `−100×`). | `FP_ASSIST.ANY`; inject $10^{-310}$ (`f64`); `FTZ`/`DAZ`. |
| **`AVX Downclocking`** | Core (and sibling) frequency drop depending on generation (severe on Intel Skylake-X, greatly reduced from Ice Lake+ and AMD Zen 4/5 — `T2-A13`). | `CORE_POWER.LVL*`, `APERF/MPERF`; test scalar *interleaved*. |
| **Intel `JCC Erratum` (`SKX102`)** | **Correction `T2-A04`:** hardware defect on jumps crossing **`64 B`**; microcode mitigation excludes **`32 B`** boundaries from `DSB`. Typical impact **`0–4%`** *(higher on targeted microbenchmarks)*. | **`-mbranches-within-32B-boundaries`** (`as`/LLVM, distinct from GCC **`-falign-loops`**); verify via `objdump`. |
| **`SMT` Contention** | Shared L1/`DSB`/`BTB`/`ROB`/ports across logical threads. | Test both physically isolated **and** under controlled co-location. |
| **`DVFS` / `Turbo` / `C-states` / `RAPL`** | Frequency/thermal drift and wake-up latency (tens of µs). | `performance` governor, `no_turbo=1`, invalidate on throttling. |
| **`Spectre` / `Meltdown` / `ITS` Mitigations** | `KPTI`, `Retpoline`, `eIBRS`, `LFENCE`, `ITS` (Linux `6.16`) add syscall and indirect-branch overhead (~`3%` typical average, EuroSys 2022, heavily CPU-dated — `T2-A13`). | Log `/sys/devices/system/cpu/vulnerabilities/*`. |

#### 2.1.4 Binary Layout Bias, ELF/Hex Anatomy, `PGO` / `BOLT` / `Propeller`
- **Mytkowicz et al. (ASPLOS 2009, DOI `10.1145/1508244.1508275` — correction `T2-A05`):** changing `envp` size (shifting the stack) or **`.o` link order** introduces systematic bias invisible to fixed-layout confidence intervals: mean `envp` bias of **`1%`** (Core 2) and **`4%`** (Pentium 4); published `-O3`/`-O2` *speedups* between **`0.92–1.10`** (link order) and **`0.91–1.07`** (`envp`), worst case **`lbm`** (**`−12%` apparent vs `+9%` true**, i.e., `0.88–1.09`). *(Replaces the exaggerated "15–40%" from `v1`.)*
- **`STABILIZER` (Curtsinger & Berger, ASPLOS 2013, DOI `10.1145/2451116.2451141`):** periodically randomizes the placement of **functions**, **stack frames**, and **heap objects**; layout effects become independent random variables, restoring the Central Limit Theorem (`CLT`). *Nuance `T2-A13`:* `STABILIZER` is **frozen at LLVM 3.1**; its practical modern substitutes in Rust/C++ CI are the `LLD` flags **`--shuffle-sections`** and **`--randomize-section-padding=<seed>`**.
- **`ELF`/`Mach-O`/`PE` anatomy & hexadecimal diff (`T2-A06`):** `.text.hot` / `.text.unlikely` splitting, call-graph clustering (**`Pettis-Hansen`**, **`HFSort`/`C3`** Ottoni & Maher CGO 2017 DOI `10.1109/CGO.2017.7863743`, **`ext-TSP`** Newell & Pupyrev IEEE TC 2020 DOI `10.1109/TC.2020.2982888`), `-falign-{functions,loops}=N`, `--symbol-ordering-file` against cold page faults (`64 KiB` *fault-around*), `-fvisibility=hidden`, **`-fno-plt`** *(replaces the PLT stub with an **indirect call via GOT** `CALL *func@GOTPCREL(%rip)`, not a direct call!)*, `LD_BIND_NOW=1`, and **`DT_RELR`** (`-z pack-relative-relocs`: in ELF64, each bitmap word encodes at most **`63`** consecutive slots — size savings depend on relative relocation density). **Hexadecimal diffing** (`llvm-objdump -d`, which prints raw bytes by default without `--show-raw-insn`) catches longer encodings (`REX`, `disp32` vs `disp8`, `jne rel32` `6 B` vs `rel8` `2 B`, `VEX` vs `EVEX`, missing `vzeroupper`). Size tools: **`bloaty`**, **`twiggy`**, **`cargo-bloat`**.
- **FDO & post-link pipeline:**

| Technique | Primary Mechanism | Phase / Granularity | Trade-Offs & Published Results |
| :--- | :--- | :--- | :--- |
| **`Frontend / IR PGO`** | AST or LLVM IR edge counters (after early inlining). | Compilation (inlining, vectorization) | `20–200%` instrumentation overhead; sensitivity to training corpus. |
| **`CSPGO`** | 2nd instrumentation pass *after* 1st-pass guided inlining. | Multi-pass compilation | Higher build cost; targeted gains on polymorphic/inlined code. |
| **`AutoFDO` / `SampleFDO`** | Production sampling via **`PMU`/`LBR`** (`< 1%`), remapped via `DWARF` (Linux `6.13+`). | Compilation from prod | Sensitive to `skid`, degraded debuginfo, and sampling bias. |
| **`CSSPGO`** (Meta) | Lightweight **`pseudo-probes`** + synchronized `LBR` + stack sampling. | High-fidelity compilation | Requires `LBR` and `pseudo-probe` preservation in LLVM. |
| **`LLVM BOLT`** (Panchenko et al., CGO 2019, `10.1109/CGO.2019.8661201`) | Rewrites the final binary (`--emit-relocs`) with `HFSort`/`ext-TSP` on exact addresses. | Post-link ELF | **Correction `T2-A07`:** up to **`7.0%`** (`8.0%` extended) on Facebook datacenter apps already using LTO, up to **`20.4%`** on GCC/Clang already using FDO+LTO (`52.1%` without FDO/LTO). *High RAM; Goodfetch failure on static-PIE LLVM 21 (`M02`).* |
| **`Propeller`** (ASPLOS 2023, `10.1145/3575693.3575727`) | `Basic Block Sections` + distributed relinking in `lld` (Google). | Distributed relinking | Much lower build RAM than `BOLT`, fine basic-block granularity. |
| **`ThinLTO` / `Fat LTO`** | Parallel selective importing (`Thin`) vs monolithic IR merge (`Fat`). | Link-Time Optimization | Build time/RAM vs global devirtualization and inlining trade-off. |
| **`MFS`** (*Machine Function Splitting*) | Splits functions into `.text.hot` / `.text.unlikely` at `MIR` level. | LLVM Codegen | Penalty (long jump + `iTLB`) if a "cold" path turns hot in prod. |

  - **Golden rule against `Profile Overfitting`:** mechanical **train / test separation (`Held-Out Validation`)**, **profile drift testing (`Profile Staleness`)** — mitigable via **`Stale Profile Matching`** (CC 2024, DOI `10.1145/3640537.3641573`) — and verification of out-of-distribution critical error paths. *(In Goodfetch, this disjointness is currently broken by `B02` and `B03`.)*

#### 2.1.5 Static Throughput Analysis, `DBI`, Simulators & Limits of `instructions:u`

| Tool | Category / License | Fidelity & Mechanism | Primary Limitation |
| :--- | :--- | :--- | :--- |
| **`uops.info`** (ASPLOS 2019, `10.1145/3297858.3304062`) | Measured x86 database | Per-**operand-pair** latency, reciprocal throughput, and exact ports (`nanoBench`). | **Correction `T2-A08`:** covers Intel **and also AMD** (including Zen 4). |
| **`andreas-abel/nanoBench`** (ISPASS 2020, `10.1109/ISPASS48437.2020.00014`) | Kernel microbench (`AGPL-3.0`) | x86 sequences in kernel mode with direct PMU reads. | Distinct from `ankerl::nanobench` (`MIT`, C++). |
| **`uiCA`** (ICS 2022, **`10.1145/3524059.3532396`**) | Static analyzer (`AGPL-3.0`) | Full pipeline calibrated on `uops.info`: **MAPE `0.38%–1.51%`** (Sandy Bridge → Rocket Lake, `T2-A08`). | **Intel x86-64 only** (inapplicable on EPYC-Milan); assumes L1 hits. *(DOI fixed in `v2` via Crossref: old `v1` DOI pointed to SparseLNR.)* |
| **`llvm-mca`** | Static analyzer (`Apache-2.0 w/ LLVM`) | Multi-target LLVM models (`# LLVM-MCA-BEGIN/END`), timeline view. | **Correction `T2-A09`:** `9–36%` spans all BHive (2019) analyzers; **`llvm-mca-10` alone = `12%–28%`** depending on µarch. |
| **`OSACA`** | Static analyzer (`AGPL-3.0`) | Port bounds + critical path (`LCD`), **x86 + ARM64**. | *In-core* model (ignores memory hierarchy). |
| **`Ithemal`** (ICML 2019) & **`BHive`** (IISWC 2019, `10.1109/IISWC47752.2019.9042166`) | ML / Validation corpus | Hierarchical LSTM; **`300,000+` real x86-64 basic blocks**. | Legacy Intel `IACA` **deprecated**. *(See also differential testing `AnICA`/`GRANITE`/`Facile`.)* |
| **Valgrind `Callgrind` / `Cachegrind`** | `DBI` (**`GPL-3.0-or-later`** from `3.26.0`, Oct 24, 2025; BSD public headers — `T2-A10`) | `VEX IR` translation, **reproducible for the observed execution** *(not "absolute determinism" if inputs/scheduling vary)*. | **Cachegrind disables cache simulation by default (`--cache-sim=no` from `3.21.0`, `Ir` only).** *In-order* model (`10×–50×`), blind to `OoO`/`STLF`/`4K`/`BTB`. *(CCX53 host: `valgrind-3.26.0`.)* |
| **`QEMU TCG`** / **`DynamoRIO`** / **Intel `Pin`** / **`Frida`** | Native JIT `DBI` | Multi-ISA instrumentation (`QEMU icount`), `drcachesim` traces, `Microwalk`. | JIT overhead; `QEMU icount` does not model a real EPYC (`T2-A13`). |
| **`gem5`** / **`Sniper`** / **`ChampSim`** | Arch simulators | `gem5` cycle-accurate `O3CPU`; `Sniper` interval; `ChampSim` trace-driven. | `gem5` slowdown of **$10^4\times$ to $10^6\times$**; limited fidelity outside calibrated CPUs (`T2-A13`). |
| **`rr`** (USENIX ATC 2017) | *Record & Replay* | Deterministic replay via hardware *retired conditional branches*. | Linux user-space, depends on precise PMU counter. |

- **Non-determinism of `instructions:u` (`T2-A11`):** **Weaver, Terpstra & Moore** (ISPASS 2013, DOI `10.1109/ISPASS.2013.6557172`) prove that the `instructions:u` **total** suffers from overcounting (`iret`, interrupted `rep movsb`, exceptions, silicon errata — e.g., AMD Guide 58251 errata `1583`/`1587` in `§2.3.6`), a phenomenon **distinct from *skid*** (which shifts the IP during interrupt-based sampling). There is **no universal "0.1–1%" threshold** guaranteed in that paper: error must be characterized per `(CPU, kernel, workload)` tuple.

#### 2.1.6 `Codegen` Quality, Anti-Optimization, `WCET`, `AARA`, Complexity Fuzzing & `Constant-Time`
- **`Codegen` & compilers:** IR/ASM assertions (**`LLVM FileCheck`**), **`cargo-show-asm`** / `asm-differ` snapshots, `-Rpass-missed=loop-vectorize` reports, **`cargo-llvm-lines`**, SMT formal validation **`Alive2`** (Lopes et al., PLDI 2021, DOI `10.1145/3453483.3454030`); missed-optimization testing (ASPLOS 2022, PLDI 2024, OOPSLA 2025); compiler throughput tracked via **`rustc-perf`**, **`LLVM LNT`**, and **`llvm-compile-time-tracker`**.
- **Microbenchmark anti-distortion:** counter **`DCE`**, *constant folding*, **`LICM`**, cross-iteration auto-vectorization, and devirtualization via `benchmark::DoNotOptimize`, `ClobberMemory`, `std::hint::black_box` (`"+r,m"` rather than forced `"m"`). **Never confuse** a **compiler barrier** (`asm volatile("" ::: "memory")`, `0` machine instructions) with a **hardware fence** (`MFENCE`/`LFENCE`/`DMB`/`ISB`, `5–40+` cycles).
- **`WCET`, `MBWCET`, `pWCET` & formal `AARA` bounds:** Wilhelm et al. taxonomy (ACM TECS 2008, DOI `10.1145/1347375.1347389`): CFG reconstruction + abstract interpretation (limited by **`Timing Anomalies`** on `OoO` CPUs) + **`IPET`** (Li & Malik 1995, DOI `10.1145/216633.216666`, ILP: $\text{WCET} = \max \sum c_i x_i$ under Kirchhoff's law and loop bounds). Tools: `aiT`, `OTAWA`, `SWEET`. **`pWCET`** (Cucu-Grosjean et al., ECRTS 2012, DOI `10.1109/ECRTS.2012.31`) applies **Extreme Value Theory (`EVT`: GEV/GPD)** to bound $P(T > t) \le p_{\text{crit}}$ — *nuance `T2-A13`:* its independence and domain-of-attraction assumptions remain open questions on complex `OoO` architectures. As a static complement, **`AARA`** (*Automatic Amortized Resource Analysis*: **`RaML`**, **`RaRust`** OOPSLA 2025, `§2.3.6`) infers symbolic resource bounds via potential-based types.
- **Complexity fuzzing (`ACV`: Hash-Flooding Crosby & Wallach 2003, `ReDoS`):**
  - **`SlowFuzz`** (Petsios et al., CCS 2017, DOI `10.1145/3133956.3134073` — **correction `T2-A12`**): guided by **8-bit `SanitizerCoverage` edge counters** bucketed by execution frequency *(not solely by total instruction count, which was used for evaluation)*.
  - **`PerfFuzz`** (**Caroline Lemieux, Rohan Padhye, Koushik Sen & Dawn Song**, ISSTA 2018, DOI `10.1145/3213846.3213874`): **multidimensional** optimization maximizing every individual CFG edge.
  - **`Singularity`** (Wei et al., ESEC/FSE 2018, DOI `10.1145/3236024.3236039`): fuzzes DSL pattern generators for arbitrary size $N$.
  - **`HotFuzz`** (Blair et al., NDSS 2020, DOI `10.14722/ndss.2020.24415`): JVM micro-fuzzing. *(See also `FuzzFactory` OOPSLA 2019, `Cascade` USENIX Sec 2024, `Encarsia` USENIX Sec 2025 in `§2.3.6`.)*
  - **Empirical `Big-O` inference:** **`trend-prof`** (Goldsmith et al., ESEC/FSE 2007, DOI `10.1145/1287624.1287681`) on deterministic counters (avoiding false slopes across L1 → L2 → L3 → DRAM cache cliffs).
- **Constant-Time (`Constant-Time`) — `3` complementary families (`T2-A12`, `T2-A13`):**

| Family | Key Tools & Primary References | Level | µarch Effects (div, subnormals)? | Guarantees & Limitations |
| :--- | :--- | :--- | :---: | :--- |
| **Statistical on cycles** | **`dudect`** (Reparaz et al., DATE 2017, `10.23919/DATE.2017.7927267`, Welch $\lvert t \rvert > 4.5$) · **`RTLF`** (USENIX Sec 2024, bounded Type I) · **`SILENT`** (`arXiv:2504.19821` / ESORICS 2026) | Real silicon (black-box) | **Yes** | Empirical (class-dependent); **nuance `T2-A13`:** `dudect` misses `DOIT`/`DIT`, compiler-introduced breaks (`7.5%` across `5,716` binaries, AsiaCCS 2025), SIMD optimizations (CCS 2023), **`GoFetch`** (`DMP`, USENIX Sec 2024), and **`Hertzbleed`** (`DVFS`, IEEE Micro 2023). |
| **Dynamic (`Taint`/`DBI`)** | **`ctgrind`** (Valgrind `Memcheck`) · **`TIMECOP`** (Neikes / `SUPERCOP`) · **`Microwalk`** (ACSAC 2018, `10.1145/3274694.3274741`, mutual information) | Executed binary | Partial (branches + addresses) | Incomplete (limited to test coverage). |
| **Formal / symbolic** | **`ct-verif`** (USENIX Sec 2016, *2-safety* SMACK/Boogie) · **`Binsec/Rel`** (IEEE S&P 2020, `10.1109/SP40000.2020.00074`, binary) | LLVM IR or final binary | Per encoded leakage model | **Correction `T2-A12`:** **`ct-verif`** is **sound but incomplete** on **optimized LLVM IR** under preconditions (pre-final *codegen*: leaks can still be introduced in the backend). |

---

### 2.2 Memory, Caches, OS/Kernel, Storage, Network & Concurrency/Runtimes Layer

> Source annex: `03-memory-cache-os-runtime.md` (`569` lines, session scratch annex archived outside Git; `v1` baseline corrected here by `T2-B01`–`T2-B12`).

#### 2.2.1 Cross-OS Memory Accounting, Virtual Memory, `Page Cache` & Allocators
- **Cross-OS memory taxonomy (`T2-B01`, `T2-B02`):**

| OS | Canonical Metric | API / sysfs Source | What It Measures & Main Pitfall |
| :--- | :--- | :--- | :--- |
| **Linux** | `VSS` / `VSZ` (`VmSize`) | `/proc/[pid]/status` | Mapped virtual address space (includes `PROT_NONE`) — **unsuitable** for estimating actual RAM. |
| **Linux** | `RSS` (`VmRSS`) / `VmHWM` | `/proc/[pid]/status` | Resident physical pages (`Anon + File + Shmem`); **double-counts** shared pages. **Correction `T2-B01`:** `VmHWM` is officially ***inaccurate*** (`man 5 proc_pid_status`, `SPLIT_RSS_COUNTING` optimization). |
| **Linux** | **`PSS`** / **`USS`** | `/proc/[pid]/smaps_rollup` | `PSS` ($1/k$ sharing, summable); `USS` (pages mapped exclusively by the process — **nuance `T2-B01`:** clean private **file** pages may **remain in *page cache*** after `SIGKILL`!). Use `smaps_rollup` (`≥ 4.14`) to avoid `mmap_lock` contention. |
| **Linux** | **`cgroup v2`** (`memory.peak` & `memory.stat`) | `/sys/fs/cgroup/<g>/` | **Multi-process reference** (`T2-B01`): **`memory.peak`** records peak usage (reset **per file descriptor** by writing **any non-empty string**, *non-deterministic* shared charging — `cgroup-v2.html`), **distinct from `memory.stat`**, which breaks down `anon`, `file`, `kernel`/`slab`, `zswap`, `workingset_refault_*`. |
| **macOS** | **`phys_footprint`** | `proc_pid_rusage(RUSAGE_INFO_V4)` | Internal memory (resident/compressed/swapped) + `IOKit` + page tables, without double-counting the `dyld` cache. |
| **Windows** | **`PrivateWorkingSetSize`** | `PROCESS_MEMORY_COUNTERS_EX2` | Equivalent to Linux **`USS`**; distinct from `WorkingSetSize` (`RSS`) and `PrivateUsage` (private committed **`CommitCharge`**). |
| **All** | **`live heap`** vs allocator | Allocator / `DHAT` | Measure *jointly* with OS: `dirty`, `muzzy` (`MADV_FREE`), and **`stats.retained`** (**correction `T2-B02`:** **virtual address space** retained via `opt.retain` instead of `munmap(2)`, **excluded from `stats.mapped`, zero RSS**). |

- **Paging, `TLB`, `THP`/`mTHP` & `NUMA` (`T2-B03`, `T2-B04`):**
  - `minor` (`ns–µs`) vs `major` (`µs–ms`) vs `CoW` page faults; **`TLB shootdowns`** via `IPI` on `munmap`/`madvise`.
  - **Virtualized EPT/NPT *page-table walk* (`T2-B03`, Bhargava et al. ASPLOS 2008, DOI `10.1145/1353536.1346286`):** exact formula $(n+1)(m+1)-1$ page-table accesses (plus `1` access for the data): **`24` accesses** at `4×4` levels (`25` with data), **`29` accesses** at `4×5` / `5×4`, and **`35` accesses** at `5×5` levels (`LA57`, `36` with data).
  - **Huge pages (`THP` — correction `T2-B04`):** under pinned `hugetlbfs`, `mTHP` (Linux `6.8+`, `16–512 KiB`), or `THP` (`2 MiB`), **do not recommend `defrag=defer+madvise` to prevent stalls**: Linux (`transhuge.html`) **still runs synchronous direct compaction and *reclaim*** on any region marked `MADV_HUGEPAGE` (used by Go, `jemalloc`, `mimalloc`). To eliminate synchronous *stalls*, prescribe **`defrag=defer`** (or **`never`**).
  - **`NUMA` `first-touch`** (`+30–100%` remote latency → `numactl --cpunodebind/--membind/--interleave`, *weighted interleaving* for `CXL`). Disable `KSM` during benchmarks.
- **`Page Cache` conditioning:** surgical `cold` via **`posix_fadvise(POSIX_FADV_DONTNEED)`** or `vmtouch -e` (verified via `mincore`/`fincore` or Linux `6.5+` **`cachestat(2)`**), global via `sync && echo 3 > drop_caches`; bypass via `O_DIRECT` (Linux), `F_NOCACHE` + `F_FULLFSYNC` (macOS); on Windows, closed files remain in the **`Standby List`** (`FILE_FLAG_NO_BUFFERING` or dedicated purge).
- **Allocators & leak detection (`T2-B02`, `T3-C06`):** **`Hoard`** (Berger et al., ASPLOS 2000, bounds producer-consumer *blowup* to $O(1)$), **`jemalloc`** (**updated `T2-B02`:** initially archived in June 2025, **unarchived by Meta on `March 2, 2026`** — releases **`5.3.1`** [Apr 2026] and **`5.4.0`** [Sep 2026], `< 2%` geometric profiling), **`mimalloc`** (**Daan Leijen, Benjamin Zorn & Leonardo de Moura**, APLAS 2019, `10.1007/978-3-030-34175-6_13`, `64 KiB` *free list sharding* — `T3-C06`), **`tcmalloc`** (per-CPU caches via **`rseq`** + `GWP-ASan`), **`snmalloc`** (ISMM 2019, *message passing*), **`rpmalloc`**. Profiling: Valgrind **`DHAT`** (`total`, `global-max`/`at-t_gmax`, `short-lived`, `zero-reads`), **`dhat-rs`**, `heaptrack`, `bytehound` (*inactive since 2023*), `memray`. **Anti-false-positive leak test:** *warmup* + $K$ cycles + **`OLS` linear regression** on *live heap* ($\hat{\beta}_1 > 0$ with strictly positive `99%` CI).
- **`Working Set Size` (`WSS`):** `/proc/[pid]/clear_refs` (perturbs kernel LRU), `Idle Page Tracking` (`wss-v2`, neutral but proportional to page count), and **Linux `DAMON`** (**constant bounded** overhead via adaptive region grouping in production).

#### 2.2.2 3C/4C Caches, `False Sharing`, Data Layout & `MRC`
- **3C / 4C model** (Hill & Smith, IEEE TC 1989): **`Compulsory`**, **`Capacity`**, **`Conflict`** (`power-of-2 stride thrashing` trap on strides that are multiples of `4,096 B` in an 8-way `32 KiB` L1d), and **`Coherence`**. Hardware isolation via **Intel `RDT`** (`resctrl`): **`CAT`** (`LLC` way masks) and **`MBA`** (memory bandwidth throttling) — *absent on CCX53 KVM*.
- **`False Sharing` (`MESI`/`MOESI`/`MESIF`, `HITM` — corrections `T2-B05` & `T2-B06`):** **`1` reader + `1` writer suffice** to trigger *false sharing* (two writers are not required!). Detection via **`perf c2c`** (PEBS/IBS `LOAD_HITM`, *absent on CCX53 KVM*), **`SHERIFF`** (OOPSLA 2011), **`PREDATOR`** (PPoPP 2014), **`Cheetah`** (CGO 2016, DOI `10.1145/2854038.2854039`), and **`LASER`** (Luo et al., HPCA 2016, **corrected DOI `10.1109/HPCA.2016.7446070`** — *fixed via Crossref: old `v1` DOI pointed to Islam et al.* — Intel **PEBS** `MEM_LOAD_UOPS_LLC_XSNP_HITM` detection + dynamic binary rewriting / *software store-buffering* under TSO, `LASERRepair`).
  > **`64 B` vs `128 B` precision (`T2-B06`):** on Intel x86, the coherence line remains **`64 B`**, but the L2 *spatial adjacent cache-line prefetcher* pairs two `64 B` lines (`perf c2c --double-cl`) — without creating a hardware `128 B` coherence line, unlike **Apple Silicon** (native `128 B` lines). Hence the defensive `128 B` alignment of `crossbeam_utils::CachePadded<T>` and `Slot` in Goodfetch (`heap.rs:39`).
- **Layout & locality:** **`pahole`** (DWARF/BTF padding holes), **`AoS` vs `SoA` vs `AoSoA`**, *hot/cold field splitting*, **`cache-oblivious`** algorithms (Frigo et al., FOCS 1999) against *pointer chasing* ($\text{MLP} = 1$).
- **`Miss Ratio Curves` (`MRC`) & cache replacement policies:**

| Algorithm / Policy | Primary Reference | Complexity / Mechanism | Metrological & Production Contribution |
| :--- | :--- | :--- | :--- |
| **Mattson's Stack** | Mattson et al. (*IBM Syst. J.* 1970) | Reuse distance, $O(N \log M)$ | Exact single-pass MRC (offline, LRU stack policies). |
| **`Counter Stacks`** | Wires et al. (USENIX OSDI 2014) | Stacked HyperLogLogs | Terabyte-scale storage MRC in sublinear memory. |
| **`SHARDS`** | Waldspurger et al. (USENIX FAST 2015) | Spatial hashing (`fixed-rate` vs **`fixed-size`**) | **Correction `T2-B06`:** **only the `fixed-size` variant guarantees bounded $O(1)$ space** (`fixed-rate` grows linearly with `WSS`). |
| **`AET`** | Hu et al. (USENIX ATC 2016) | Kinetic modeling of *reuse times* | $O(N)$ time, $O(1)$ RAM for dynamic allocation. |
| **`ARC`** | Megiddo & Modha (USENIX FAST 2003) | Recency $T_1$ / frequency $T_2$ + *ghost lists* | Self-tuning, scan-resistant. |
| **`W-TinyLFU`** | Einziger, Friedman & **Ben Manes** (ACM TOS 2017, `10.1145/3149371`) | Window LRU + 4-bit *Count-Min Sketch* + *aging* | High-accuracy admission (`Caffeine` Java, `moka` Rust). |
| **`S3-FIFO`** | Yang et al. (ACM SOSP 2023, `10.1145/3600006.3613147`) | `3` FIFO queues ($S$ `10%`, $M$ `90%`, $G$ ghost) | Filters *one-hit wonders*, multi-core ***lock-free* reads**. |
| **`SIEVE`** | Zhang et al. (USENIX NSDI 2024) | `1` FIFO queue + moving hand (*lazy promotion*) | Simpler than LRU, better hit ratio and web scalability. |

#### 2.2.3 Kernel, `eBPF`, `PSI`, Host Isolation, Storage & Network
- **`eBPF` & tracing (`T2-B07`):** `perf_event`, **`tracepoints`** *(**are NOT a stable ABI**, per `bpf_design_QA.rst`: `CO-RE` via `libbpf`/`BTF` adapts struct field offsets, but provides no semantic stability guarantee!)*, `fentry`/`fexit` (direct trampolines faster than `kprobes`), **`uprobes`** (costly kernel transition above $10^5$ calls/s), `bpftrace`, `ftrace`, `LTTng`. **`strace` trap:** `ptrace(2)` stops the thread `2×` per syscall (`10×–100×` slowdown) → prefer `perf trace` or eBPF `raw_syscalls`.
- **`PSI` (*Pressure Stall Information*, Linux `≥ 4.20` — correction `T2-B07`):** `/proc/pressure/{cpu,memory,io}` — `some` (`≥ 1` task stalled) and `full` (all **non-idle** tasks stalled = *thrashing*). **Two critical traps:** (1) system-level `/proc/pressure/cpu` `full` is **undefined / forced to `0`** since Linux `5.13` (only cgroups expose a real `cpu full`); (2) **do not automatically invalidate** a run as soon as `some > 0` when pressure originates from the target workload itself (otherwise slow regressions get censored!). **`cgroup v2`** confinement (`cpuset.cpus`, `cpu.max`, `memory.{high,max,peak}`, `io.stat`, atomic **`cgroup.kill`**).
- **Host noise suppression & `ASLR` caveat (`T2-B12`, `T2-A05`):** Linux kernel documentation (`cpu-isolation.html`) now recommends a dynamic **isolated `cpuset` partition (`cgroup v2`)** rather than `isolcpus=domain` (alongside `nohz_full`, `rcu_nocbs`, `irqaffinity`, `taskset`/`numactl`, `no_turbo=1`, `performance` governor, bounded `C-states`, isolated `SMT`).
  > **`ASLR` (`setarch -R`) caveat:** disabling `ASLR` stabilizes a single binary but **locks in hidden layout bias** (Mytkowicz 2009: `0.91–1.10` on `-O3`/`-O2`, worst case `lbm` `−12%` apparent vs `+9%` true — `T2-A05`) instead of marginalizing it (`STABILIZER` / `LLD --randomize-section-padding`); reserve `setarch -R` for targeted microarchitectural diagnosis.
  > **Prior host qualification:** **`rtla osnoise`**, **`rtla timerlat`**, `cyclictest`, **`hwlatdetect`** (detects OS-invisible `SMI`s on bare-metal), `sysjitter`, `schbench`.
- **I/O, storage & `SNIA PTS` (`T2-B12`):** `buffered I/O` vs **`O_DIRECT`** *(bypasses page cache but **≠ durability**: `fsync`/`fdatasync` is still required!)* vs `mmap` (blocking major faults in async) vs **`io_uring`** (shared `SQ`/`CQ`, log `kernel.io_uring_disabled`; **`SQPOLL` actively consumes CPU** via a kernel thread while **`IOPOLL`** polls NVMe completions; *registered buffers*, `IORING_OP_SEND_ZC`). `fdatasync` skips non-critical metadata. SQLite **`WAL`** + **`WAF`** (long reader blocking checkpoint). **`RUM` Conjecture** (Athanassoulis et al., EDBT 2016): impossible to optimize more than `2` of *Read*, *Update*, and *Memory* overhead simultaneously. SSD/NVMe: avoid fresh-out-of-box (`FOB`, **`SLC-cache cliff`** `−3×` to `−10×`); **`SNIA PTS 2.0.2`** (`2×` capacity *preconditioning* to **steady state**: across `5` consecutive rounds, $\max - \min \le 20\%$ of the mean and linear-regression excursion $\le 10\%$ — *limit `T2-B12`:* a **virtualized cloud volume** masks underlying SSD/FTL geometry, rendering preconditioning blind). Sweep `NVMe Queue Depth` (`QD=1 → 256+`) with **`fio`**, `blktrace`, `biolatency`.
- **Network & emulation (`T2-B12`):** **`tc netem`** (normal/`pareto` `delay`, bursty **Gilbert-Elliott `gemodel`** loss, not Bernoulli — **TCP nuance:** place `netem` on **receiver ingress / *intermediate bridge*** rather than sender *egress* to avoid interaction with *TCP Small Queues*, and disable/log `veth` *offloads*), `dummynet`, `Mininet`, `ns-3`, `eBPF XDP/TC`, `DPDK`/`AF_XDP`. **`loopback` (`lo`) traps:** `MTU = 65,536` (vs `1,500` Ethernet, `> 40×` fewer packets) and `TSO`/`GSO`/`GRO` → `veth` `MTU=1500`. **HTTP/3 (QUIC)**'s advantage over HTTP/2 **`Head-of-Line`** blocking emerges under realistic RTT (`20–150 ms`) + loss (`0.5–5%`); on **fast, clean links**, HTTP/3 can be **slower** than HTTP/2 (userspace UDP/crypto overhead, WWW 2024). **`CUBIC`** (*loss-based*, *bufferbloat*) vs **`BBR`** (Cardwell et al., 2016/2017, tracks `BtlBw` and `RTprop`). Size `SO_SNDBUF`/`SO_RCVBUF` above the **`BDP`** ($\text{Bandwidth} \times \text{RTT}$).

#### 2.2.4 Causal Profiling, `Flame Graphs`, Concurrency & Managed Runtimes
- **Causal profiling — `Coz` (SOSP 2015, DOI `10.1145/2815400.2815409`) & `BCOZ` (OSDI 2024):** `Coz` inserts delays into *other* threads to simulate an $s\%$ **virtual speedup** of line $L$ and measure causal impact on *progress points* (negative slopes possible under contention). **`BCOZ` (OSDI 2024)** extends causal profiling to ***Off-CPU* waits** (*blocked samples*: I/O, synchronization, scheduling).
- **`Flame Graphs` (Gregg, CACM 2016, DOI `10.1145/2909476`):** `On-CPU`, `Off-CPU` (`sched_switch`), `Hot/Cold`, `Differential`, `Icicle`, `CPI Flame Graph`, `Sandwich view`, and `Wall-Clock` (`fgprof`). **`Safepoint Bias` (Mytkowicz et al., PLDI 2010, DOI `10.1145/1806596.1806618`):** sampling at *safepoints* hides tight JIT loops → use asynchronous sampling (`async-profiler`, `perf` + `jitdump`).

| Unwinding Mechanism | Principle | Overhead | Major Limitation |
| :--- | :--- | :--- | :--- |
| **`Frame Pointers`** (`-fno-omit-frame-pointer`) | `rbp` / `x29` register chain in kernel. | ~`0.5–2%` CPU | Broken if a single third-party library omits `fp`; no direct inlining. |
| **`DWARF`** (`.eh_frame`) | Copies ~`8 KiB` of stack per sample, offline unwind. | High I/O / disk | Sample-drop risk at high frequency / async truncation. |
| **`ORC`** (*Oops Rewind Capability*) | Compact Linux kernel tables (`x86-64`). | Very low | **Kernel stacks only**. |
| **`LBR` / `BRBE` / `CTR`** | Hardware `call`/`ret` stack. | Near zero | Bounded depth (`16–32` Intel `LBR`); hardware-specific (absent CCX53 KVM). |
| **`SFrame`** (GNU Binutils `.sframe`) | Compact userspace tables + **`deferred user unwind`** (Linux **`6.19`**). | Very low | Gradual kernel/distro rollout. |

- **Lock contention (`T2-B08`):** `spinlock` vs `mutex` (`futex`) vs `RCU` vs `lock-free`/`wait-free`; pathologies: *priority inversion*, *convoy effect*, *thundering herd*. **David, Guerraoui & Trigonakis (SOSP 2013)** characterize scalability of **`9` mutual-exclusion locks** (`TAS`…`HCLH`); the canonical reference for **`rwlock` `HITM` collapse** (shared reader counter saturating even at `100%` reads) is **`BRAVO`** (**Dice & Kogan, USENIX ATC 2019**, global visible-readers table). Tools: `perf lock contention -b`, eBPF `futex`, **`wPerf`** (OSDI 2018, *wait-for* graph), **`SyncPerf`** (EuroSys 2017, DOI `10.1145/3064176.3064186`), **`Free-Lunch Profiler`** (OOPSLA 2014, DOI `10.1145/2660193.2660210`).
- **Async runtimes (`T2-B09`/`T3-D04`, `T2-B10`):** measure `task poll latency`, `executor queue wait time`, synchronous blocking on workers, *work-stealing* imbalance.
  - **Tokio:** from Tokio `1.45.0` (pinned `1.53.3` in Goodfetch, `1.54.1` upstream), `RuntimeMetrics` exposes in **stable** `num_workers()`, `num_alive_tasks()`, `global_queue_depth()`, **`worker_total_busy_duration(worker)`**, `worker_park_count(worker)`, and `worker_park_unpark_count(worker)` (under `target_has_atomic = "64"`), already collected in Goodfetch ([telemetry.rs:28-48](../../../../goodfetch-bench/src/telemetry.rs#L28-L48), [governor.rs:647](../../../../crates/goodfetch-engine/src/governor.rs#L647)). Poll-duration histograms (`poll_time_histogram_*`) remain behind `tokio_unstable`.
  - **Node.js (`T2-B10`):** `perf_hooks.monitorEventLoopDelay()` (`HdrHistogram`) and `performance.eventLoopUtilization()` (**`ELU`**). **Critical correction:** `ELU` measures **event-loop blocking**, **not** CPU saturation — e.g., `spawnSync('sleep', ['5'])` yields **`ELU = 1.0`** with a nearly idle CPU (`nodejs.org/api/perf_hooks.html`). Always cross-check `ELU` with actual thread CPU time.
- **JIT warmup & `GC` in managed runtimes (`T2-B11`):**
  - **Barrett et al. (OOPSLA 2017, `Krun`, DOI `10.1145/3133876`):** using `PELT` across `8` VMs (`C/GCC`, `Graal`, `HHVM`, `HotSpot`, `JRuby+Truffle`, `LuaJIT`, **`PyPy 5.6.0`**, `V8` — **without `CPython`**!), only **`30.0%` to `43.5%`** of `<VM, benchmark>` pairs depending on machine and OS reach a steady state **at peak performance** *(slower plateaus, oscillations, and late slowdowns occur separately)*. Confirmed on JMH by **Traini et al. (EMSE 2023, DOI `10.1007/s10664-022-10247-x`)**.
  - **`GC` metrics:** pin `-Xms == -Xmx`; measure `STW` pauses, **`TTSP`** (*Time-To-Safepoint*), **`MMU(w)`** (*Minimum Mutator Utilization*, Cheng & Blelloch, PLDI 2001), **`LBO`** (*Lower Bound Overhead*, ISPASS 2022, DOI `10.1109/ISPASS55109.2022.00005` — true total cost including barriers against an ideal reference), *allocation/promotion rates*, and *write/read barrier* overhead (`5–20%` outside pauses).
  - **Inline caches (`ICs`):** `monomorphic` (`1` shape) → `polymorphic` (`2–4`) → `megamorphic` (`> 4`, `5×–20×` drop). Explicitly control input polymorphism in tests.

---

### 2.3 Scientific Methodology, Queueing Theory, Statistics, `CPD` & 2024–2026 Advances

> Source annex: `04-methodology-stats-load.md` (`582` lines, session scratch annex archived outside Git; `v1` baseline corrected here by `T2-C01`–`T2-C24` and enriched with `§2.3.6`). All numerical calculations below were independently verified in exact Python during pass 2.

#### 2.3.1 Complete Performance Testing Taxonomy & Observability Boundaries

| Axis | Canonical Families | Goal & Critical Requirement |
| :--- | :--- | :--- |
| **Scales** | `Microbenchmarking` (`ns–µs`) · `Mesobenchmarking` (subsystem) · `Macrobenchmarking` (SPEC/TPC/YCSB) · `E2E / Application` · **`Competitive Benchmarking`** | Every competitive comparison requires **`equal-guarantee parity`** (same durability/isolation/TLS) + **`oracle verification`** (eliminating **`false-success bias`**). |
| **Load & capacity** | `Load` · `Stress` · `Spike` · `Burst` · `Soak / Endurance` (`8–72 h+`) · `Scalability` (*strong* vs *weak*) · `Capacity / Knee-point` · `Volume` · `Parameter-Sweep` · `Ablation` · `Concurrency / Contention` (Zipfian keys) | Distinguish raw throughput from **`goodput`** (validated operations within `SLO`); stabilize every `step-load` plateau. |
| **Resilience** | `Chaos / Fault-Injection` (*gray failures*) · `Degradation / Load-Shedding / Backpressure` ($O(1)$ HTTP 429/503 rejection) · `Recovery / Failover / Cold vs Warm Start` | Never conflate *startup* with *steady-state*; prevent *cache stampedes* on restart. |
| **Production** | `Shadow / Dark-Launch` · `Traffic Replay` · `Synthetic Monitoring` · `RUM` (Core Web Vitals) · `Canary Analysis` (`Kayenta` — *standalone repo `spinnaker/kayenta` **archived `2025-12-20`**, migrated into the Spinnaker monorepo — `T3-A15`*) · `A/B Perf Experimentation` | In canary analysis, the **`baseline`** must be deployed at the *exact same time* (identical cache/JIT age). |
| **CI & sustainability** | `Pre-merge` (deterministic counted) · `Post-merge` (`CPD` + bisect) · `Nightly` · `Release Gate` · **Energy/Carbon** (`J/op`, **`EDP`**, **`SCI`** `ISO/IEC 21031:2024`) | $$\text{EDP} = E \times D, \qquad \text{SCI} = \frac{(E \times I) + M}{R}$$ *(`EDP` priority: **Horowitz, Indermaur & Gonzalez, IEEE LPE 1994**, DOI `10.1109/LPE.1994.573184`, prior to Gonzalez & Horowitz 1996 — `T2-C14`; `SCI` per functional unit $R$, including embodied emissions $M$.)* |

**Boundary across the `5` disciplines:** **`Benchmarking`** (*how much / did it change?* — controlled experiment, zero critical-path overhead) ≠ **`Profiling`** (*where do time/memory go?* — `1–5%` sampling, flame graphs) ≠ **`Tracing`** (*what happened to this request?* — timestamped causal *spans*) ≠ **`Monitoring`** (*are we meeting the SLO right now?* — continuous 24/7) ≠ **`Telemetry`** (unified OTel collection/transport layer).

#### 2.3.2 Fundamental Laws, Kendall Notation & Methodologies

- **Little's Law (1961; Stidham 1974 — correction `T2-C01`):** holds whenever time-average limits of $L$, $\lambda$, and $W$ exist *(without requiring ergodicity)*, **independently of distributions**, on the **same admitted population**:
  $$L = \lambda_{\text{admitted}} W_{\text{measured}}, \qquad \lambda_{\text{admitted}} \le \frac{K}{W_{\text{measured}}}, \qquad L_s = \lambda_{\text{admitted}} \mathbb{E}[S] = c\rho$$
  > **Classic pitfall:** **never** substitute an SLO ceiling $W_{\text{SLO}}$ for measured mean latency $W_{\text{measured}}$! *Counterexample:* $K = 1, W_{\text{meas}} = 1\text{ ms} \le W_{\text{SLO}} = 10\text{ ms} \implies \lambda = 1,000\text{ req/s}$ (`10×` larger than $K/W_{\text{SLO}} = 100\text{ req/s}$). For $c$ servers, the mean number in service is $L_s = c\rho$ (not $\rho$). Under rejections, $\lambda$ is the **admitted rate**.
- **Amdahl's Law (1967, `Strong Scaling`)** — fixed serial fraction $s$:
  $$S_{\text{Amdahl}}(N) = \frac{1}{s + \frac{1 - s}{N}} \xrightarrow[N \to \infty]{} \frac{1}{s}$$
- **Gustafson's Law (1988, `Weak Scaling`)** — parallelizable work scaling with $N$:
  $$S_{\text{Gustafson}}(N) = s + N(1 - s) = N - s(N - 1)$$
- **Universal Scalability Law (`USL`, Gunther 1993/2007, `arXiv:0808.1431` — correction `T2-C02`)** — *Contention* ($\alpha$) + pairwise *Coherency* ($\beta > 0$) explaining **`retrograde scaling`**:
  $$C(N) = \frac{N}{1 + \alpha(N - 1) + \beta N(N - 1)}, \qquad N^* = \sqrt{\frac{1 - \alpha}{\beta}}, \qquad N_{\text{opt}} \in \arg\max_{n \in \{\lfloor N^* \rfloor,\; \lceil N^* \rceil\}} C(n)$$
  *(Removes the erroneous $\lfloor \cdot \rfloor$ floor from `v1`: for $\alpha=0.03, \beta=0.02$, $N^* = 6.9642$ and $C(6)=3.4286 < C(7)=3.4653$; for $\alpha=0.10, \beta=0.12$, $N^* = 2.7386$ and $C(2)=1.4925 < C(3)=1.5625$. Also note the correlation induced by estimating $X(1)$ in empirical fits — `T2-C24`.)*
- **Queueing models `A/S/c/K/N/D` (Kendall)** ($\tau = \mathbb{E}[S] = 1/\mu$, $\rho = \lambda/(c\mu) < 1$):

| Model | Mean Waiting Time $\mathbb{E}[W_q]$ | Engineering Lesson & Exact Precision |
| :--- | :--- | :--- |
| **`M/M/1`** | $\displaystyle \frac{\rho}{1-\rho}\tau$ | Exact: $\mathbb{E}[W] = 2\tau$ ($\rho=0.5$), $10\tau$ ($\rho=0.9$), $100\tau$ ($\rho=0.99$); **`p99`** $= -\ln(0.01)\,\mathbb{E}[W] = \mathbf{4.6052\,\mathbb{E}[W]}$. |
| **`M/M/c`** | $\displaystyle \frac{C(c, a)}{c\mu(1-\rho)}$ ($a=\lambda/\mu$, Erlang-C) | Pooling $c$ servers cuts wait (*pooling gain*), yet the $\rho \to 1$ cliff remains. |
| **`M/G/1`** (*Pollaczek–Khinchine*) | $\displaystyle \frac{\rho}{1-\rho}\cdot\frac{1+c_s^2}{2}\cdot\tau$ | Exact: deterministic service (`M/D/1`, $c_s^2=0$) has **half** the wait of `M/M/1` ($c_s^2=1$). |
| **`GI/GI/1`** (*Kingman*, 1961; `VUT` name: Hopp & Spearman) | $\displaystyle \mathbb{E}[W_q] \approx \left(\frac{c_a^2 + c_s^2}{2}\right)\left(\frac{\rho}{1-\rho}\right)\tau$ | **Correction `T2-C03`:** **heavy-traffic approximation (`≈`, never `=`) for mean wait** (error on exact `D/M/1`: **`+96.08%`** at $\rho=0.5$, **`+18.15%`** at `0.8`, **`+7.69%`** at `0.9`, **`+0.68%`** at `0.99`); non-identifiable between $c_a^2$ and $c_s^2$. Do not confuse diverging mean ($\mathbb{E}[W_q]=\infty$ under Pareto $\alpha \in (1,2)$) with finite quantiles (`q < 1`). |

**Structured methodologies:** **`USE`** (Gregg: *Utilization, Saturation, Errors* — resources), **`RED`** (Wilkie: *Rate, Errors, Duration* — services), **`TSA`** (Gregg: *Thread State Analysis* — kernel states), **`Four Golden Signals`** (Google SRE: *Latency, Traffic, Errors, Saturation*), **`Method R`** (Millsap: business trace profile), and **`SPEC CPU 2017 Run and Reporting Rules`** (*base* vs *peak*, **rule 1.2.1 corrected `T2-C04`: `3` runs [median] or `2` runs [lowest / slowest ratio]**, full disclosure).

#### 2.3.3 *Tail at Scale*, `Coordinated Omission`, Percentiles, Sketches & Metastability
- **`Fan-out` amplification (*The Tail at Scale*, Dean & Barroso, CACM 2013; `T2-C24`):** for $k$ **independent** leaves with slow probability $p$, $P(\ge 1\text{ slow}) = 1 - (1 - p)^k$ (`p = 0.01` → **`63.4%`** at $k = 100$, **`99.996%`** at $k = 1,000$). Under **correlation** across leaves (shared outages/GC), bracket with **Boole's bounds**: $\max_i p_i \le P(\bigcup_i A_i) \le \min(1, \sum_i p_i)$. Remedies: **`Hedged Requests`** (duplicate after `p95`, ~`5%` overhead — *caution: can amplify a metastable failure under global overload!*), **`Tied Requests`**, `Micro-partitioning`, `Canary Requests`.
- **Open vs closed models** (Schroeder et al., NSDI 2006 — **correction `T2-C05`**): a `closed-loop` model (fixed concurrency $N$, interactive response law $R = N/X - Z$) can differ by an order of magnitude from an `open-loop` model (external Poisson/trace arrivals). `SRPT`'s advantage over `FIFO`, massive in open systems under high variability, becomes **marginal in closed systems (`~2.5×` max at moderate load), without ranking inversion**. A `partially-open` model combines open session arrivals with closed intra-session requests.
- **`Coordinated Omission` (Gil Tene — correction `T2-C06`):** a closed client does measure **`queue wait + service`** for the requests it actually sends, but **omits scheduled arrivals due** during a server or client stall. Post-hoc correction (`recordValueWithExpectedInterval`) assumes a fixed cadence and **does not reconstruct actual system state under the missing load**. Conversely, a closed model remains scientifically legitimate when the real user population is bounded (*Load Fiction*, SoCC 2026).
- **Mathematical impossibility of averaging percentiles (corrected numerical counterexample `T2-C07`):**
  - *Case 1 (fixed for all `9` Hyndman–Fan 1996 definitions):* Server A handles `100,000` reqs (`98,998` at `10 ms`, **`1,002`** at `100 ms` — or `1,100` slow, `1.099%` → `p99 = 100 ms`); Server B handles `100` reqs (`100` at `10 ms` → `p99 = 10 ms`). The **mean of `p99`s** is **`55 ms`** (fictitious), whereas the **true global `p99`** across `100,100` reqs is exactly **`100.0 ms` under all 9 Hyndman–Fan types**. *(With `1,001` slow reqs as in `v1`, exact $0.99 \times 100,100 = 99,099$ gave Type 1 = `10.0 ms`, Type 7 NumPy/R = `10.9 ms`, and Type 2 = `55.0 ms`!)*
  - *Case 2:* A has `99,500` reqs at `10 ms` + `500` at `500 ms` (`p99 = 10 ms`); B has `100` reqs at `500 ms` (`p99 = 500 ms`). Mean = **`255 ms`**, while the **true global `p99`** (`600 / 100,100 = 0.5994%`) is **`10 ms`**.
  - **Absolute rule:** always merge **`mergeable` sketches/histograms**, never scalar `p99`s.

| Data Structure | Error Guarantee (`T2-C08` Corrected) | Mergeable | Complexity / Use |
| :--- | :--- | :---: | :--- |
| **`HdrHistogram`** (Tene) | Bounded **relative** error after **quantization** (e.g., `3` digits ≈ `0.1%` — *not bit-exact*) | Yes *(exact after quantization)* | Fixed pre-allocated memory, $O(1)$ zero-alloc, CO correction. |
| **`DDSketch`** (Masson et al., PVLDB 2019) | **Relative** error $(1 \pm \alpha)$; **loses this guarantee on collapsed extreme buckets** when memory bounding is active | Yes (**full**) | Dynamic log buckets; Datadog, OpenTelemetry. |
| **`t-digest`** (Dunning & Ertl 2019) | Accurate near $q \to 0$ or $1$ in practice | Yes *(order-sensitive)* | Compact centroids (a few KB), no strict worst-case bound. |
| **`KLL Sketch`** (Karnin et al., FOCS 2016) | Additive **rank** error $\varepsilon n$ (prob $1-\delta$) — **unsuitable for `p99.99`** (prefer **`ReqSketch`**, PODS 2021) | Yes *(fully)* | $O(\varepsilon^{-1}\log\log(1/\delta))$ single-stream, **$O(\varepsilon^{-1}\log^2\log(1/\delta))$ full merge** (DataSketches). |
| **`GK` / `CKMS`** (SIGMOD 2001 / ICDE 2005) | Deterministic rank error (`GK`); **`CKMS`**: $\varepsilon q n$ for the **low tail** and **$\varepsilon(1-q)n$ for the high tail** | Hard | Single-node theoretical foundations. |
| **`Prometheus Native Histograms`** | **Relative** error (sparse $2^{2^{-s}}$ buckets) | Yes | **`1` single time series *per label combination*** (eliminates bucket explosion, not label cardinality). |

- **Metastable failures** (Bronson et al., HotOS 2021; **Huang et al., OSDI 2022: `600+` public incident reports / post-mortems** — *confirmed on USENIX primary source, rejecting Fable's false positive `T2-C10`*; `21` detailed cases in body / `22` in abstract across `11` organizations, of which `11/21` sustained by *retries*, `52.4%`): *vulnerable state* → *transient trigger* → **sustaining effect** persisting after trigger removal (`retry storm`: effective load $\lambda_{\text{eff}} = \lambda(1+r)$ for $r$ average extra attempts, vs $\lambda/(1-p)$ for geometric *retry* probability $p$ — `T2-C24`). Remedies (`T2-C09`): early load-shedding, *retry budgets* + *exponential backoff with jitter*, **`CoDel`** (Nichols & Jacobson 2012, **RFC 8289** — sojourn-time AQM), server-side adaptive **`LIFO`** (**distinct from `CoDel`**, **Maurer, *Fail at Scale*, ACM Queue 2015**), and adaptive concurrency limits (`TCP Vegas`, `Gradient`/`AIMD`).

#### 2.3.4 Foundational Papers, Experimental Design & Failure Censoring
- **Georges, Buytaert & Eeckhout (OOPSLA 2007):** separate *startup* from *steady-state*; require **multiple VM/process invocations** + confidence intervals.
- **Kalibera & Jones (ISMM 2013, DOI `10.1145/2464157.2464160`; Kent tech report 2012 / `arXiv:2007.10899`, 2020 — correction `T2-C11`):** nested hierarchical variance (builds $n_3$ × invocations $n_2$ × iterations $n_1$), **requiring an `independent state` (i.i.d. iterations)**:
  $$\operatorname{Var}(\bar{Y}) = \frac{\sigma_3^2}{n_3} + \frac{\sigma_2^2}{n_3 n_2} + \frac{\sigma_1^2}{n_3 n_2 n_1}, \qquad n_1^{\star} = \sqrt{\frac{\hat{\sigma}_1^2 c_2}{\hat{\sigma}_2^2 c_1}}, \qquad n_2^{\star} = \sqrt{\frac{\hat{\sigma}_2^2 c_3}{\hat{\sigma}_3^2 c_2}}$$
  In an **unpaired** design, compare via **ratio of means** $\hat{\theta} = \bar{Y}_B / \bar{Y}_A$ (with **hierarchical bootstrap**); in a **paired-block** design, analyze **intra-block log-ratios** $\log(B_b/A_b)$ (`T2-C13`).
- **Hoefler & Belli (SC 2015, DOI `10.1145/2807591.2807644`):** `12` scientific benchmarking and reporting rules *(note: the full list includes normality diagnostics R6 and parallel time synchronization R10)*.
- **"War of Means" (`T2-C13`)** — Fleming & Wallace (CACM 1986), Smith (CACM 1988), **Mashey (SIGARCH CAN 2004, corrected DOI `10.1145/1040136.1040137`)**, Citron, Hurani & Gnadrey (SIGARCH CAN `34(4)`, 2006, DOI `10.1145/1186736.1186738`), and **Eeckhout (IEEE CAL 2024, DOI `10.1109/LCA.2024.3361925`)**: **total times** (fixed workload) → **`AM`**; **rates/throughputs** (fixed work) → **`HM`**; **normalized ratios** → **`GM`** *(do **not** call `GM` the "only consistent mean": on `(1×, 100×)`, `GM = 10.00×` vs `HM = 1.9802×`; Eeckhout 2024 argues for harmonic speedup at equal work or equal time)*.
- **Pathologies:** **Traeger et al. (ACM TOS 2008, `415` benchmarks)**; **Heiser** (*Systems Benchmarking Crimes*) & **van der Kouwe et al. (IEEE EuroS&P 2019, DOI `10.1109/EuroSP.2019.00031`)**. **ACM SIGPLAN** checklist: **`7` parts** (including *Appropriate and Clear Experimental Design* — **correction `T2-C14`**).
- **Eliminating temporal drift (`T2-C11`, `T3-D03`, `T2-C24`):** **randomized paired blocks**; **`Duet Benchmarking`** (Bulej et al., **MASCOTS 2019 / ICPE 2020**, DOI `10.1145/3358960.3379132`: precision gain of **`2.3–12.5×`** on ScalaBench/DaCapo and **`23.8–82.4×`** on SPEC CPU 2017); **`Tango`** (`tango-bench v0.9.0`, A/B interleaving across **`2` child processes** + paired z-score, targeting `~1%` in `~1 s` on `≥ 9/10` runs).
- **Failed trials & timeouts (`T2-C24`):** **zero silent retries** (*survivorship bias*). Treat timeouts as **right-censoring** ($X_i > T_{\max}$), use **`worst-rank completion` (Lachin 1999)** for ordinal tests *(caution: in paired differences, an infinite composite score makes $\infty - \infty$ undefined)*, and co-report `failure rate`, `timeout rate`, `false-success rate`, and `goodput`.

#### 2.3.5 Statistical Inference, Multiple Testing, `TOST`/`ROPE`, `A/A` Calibration & `CPD`
Performance data violate normality, independence, and homoscedasticity *(reminder `T2-C24`: a `Weibull` distribution is heavy-tailed only when $k < 1$)*.

| Method | Assumptions | What It Actually Tests (`T2-C16`, `T2-C17`) | Key Strengths & Pitfalls |
| :--- | :--- | :--- | :--- |
| **`Welch's t-test`** | `2` indep. groups, unequal variances | Equality of **means** ($\mu_A = \mu_B$) | Robust for large i.i.d. $n$, sensitive to outliers at small $n$. |
| **`Mann-Whitney U`** | `2` indep. groups, non-parametric | **Equality of distributions $F = G$** (or **stochastic equality** $\theta = 0.5$, **not** stochastic dominance or medians outside pure location shift) | Vulnerable to the non-parametric Behrens-Fisher problem under heteroscedasticity. |
| **`Brunner-Munzel` (2000)** | `2` indep. groups, free shapes/variances | **Stochastic equality** $\theta = P(B>A) + \frac{1}{2}P(B=A) = 0.5$ | Modern replacement for `MWU`; **liberal for $n \lesssim 10$ → use the studentized permutation version** (Neubert & Brunner 2007). |
| **`Wilcoxon Signed-Rank`** | **Paired** blocks ($\Delta_b = B_b - A_b$) | Symmetry of differences around `0` | **Exact floor (`T2-C17` / `FPF1`):** at $n=5$, **$p_{\min} = 2/2^5 = 0.0625 > 0.05$** ($n \ge 6$ for $m=1$, $n \ge 9$ for $m=10$, $n \ge 12$ for $m=57\text{–}100$ under Holm). *In Goodfetch (`stats.rs:320-324`), Wilcoxon is a non-blocking secondary diagnostic.* |
| **`KS` / `Anderson-Darling` / `Wasserstein`** | `2` indep. groups | Equality of CDFs $F_A = F_B$ | `Wasserstein` is a **distance requiring calibration** (e.g., via permutation); **no universal power hierarchy** across all alternatives. |
| **Permutation tests** | Exchangeability under $H_0$ | Any chosen statistic (ratio, `p99`, median) | Exact with $p = (1+b)/(1+B)$ (Phipson & Smyth 2010); floor $1/(1+B)$. |
| **`Bootstrap`** (`BCa` / `Block` / `Hierarchical`) | Empirical resampling | Non-parametric CIs | **`BCa`** **does not fix autocorrelation** and fails on extreme quantiles; `Block` required under autocorrelation; center under $H_0$ for p-values (`B17`). |

#### Effect Sizes & Quantile CIs (`T2-C16`, `T2-C20`, `T2-C24`)

| Estimator | Formula / Principle | Exact Interpretation & Limitations |
| :--- | :--- | :--- |
| **`Cohen's d`** | $(\bar{X}_B - \bar{X}_A) / s_{\text{pooled}}$ | **Discouraged alone** on heavy-tailed latencies ($s$ explodes). |
| **`Cliff's delta` ($\delta$)** | $P(X_B > X_A) - P(X_B < X_A) \in [-1, +1]$ | Robust ordinal (**Romano et al. 2006** thresholds: `< 0.147` negl., `< 0.33` small, `< 0.474` medium, `≥ 0.474` large). |
| **`Vargha–Delaney` $\hat{A}_{12}$** | $(\delta + 1) / 2 = U / (mn) \in [0, 1]$ | Probabilistic index. **Correction `T2-C16`:** $\hat{A}_{12} = 0.5$ **does not mean "no difference"** (*counterexample:* $A = 2$ vs $B \in \{1, 3\}$ gives $\hat{A}_{12} = 0.5$ with crossing CDFs!). |
| **`Hodges–Lehmann`** | $\operatorname{median}_{i,j}(X_{B,i} - X_{A,j})$ *(2-sample)* | **Refined correction `T2-C20`:** the **`29.3%`** *breakdown point* ($1 - 1/\sqrt{2}$) holds for **1 sample (Walsh)**; for **`2` equal groups**, the *breakdown point* is **`25%`** — for even $n$ under the standard median (average of middle ranks), **`n/2` contaminated points in one group suffice** (**`50/200 = 25.0%`** drives it to $5 \times 10^{11}$; $\lceil n/2 \rceil$ for odd $n$). |
| **`Shift Function`** | $\Delta(q) = Q_B(q) - Q_A(q)$ on a grid of $q$ | Reveals a `p50` gain accompanied by a `p99` regression. |
| **`Harrell–Davis` (1982) / `Nyblom`** | Beta weighting of order statistics | Lower variance on small/medium $n$, **but `Harrell–Davis` has a `0%` *breakdown point*** and **`Nyblom` provides approximate CIs** (`T2-C20`). |

- **Multiple testing & floors under Holm (`T2-C17`, `T2-C18`):** at $m = 100, \alpha = 0.05$, uncorrected FWER is $1 - 0.95^{100} \approx \mathbf{99.4\%}$.
  - **Blocking gate (`FWER`):** **`Holm–Bonferroni`** (`1979`, *step-down* $p_{(k)} \le \frac{\alpha}{m-k+1}$, valid without independence assumptions).
  - **Exploratory suites (`FDR`):** **`Benjamini–Hochberg`** (`1995`) or **`Benjamini–Yekutieli`** (`2001`, arbitrary dependence via $q/H_m$).
  - **Mandatory exact floors under Holm ($m$ tests, $\alpha = 0.05$):**
    $$n_{\text{Wilcoxon}} \ge \lceil \log_2(2m/\alpha) \rceil \quad (n \ge 12 \text{ for } m = 100), \qquad B_{\text{perms}} \ge \lceil m/\alpha - 1 \rceil \quad (B \ge 1\,999 \text{ for } m = 100)$$
    *(In Goodfetch `checkpoint_series.rs:42`, $B = 499$ yields $p_{\min} = 1/500 = \mathbf{0.002} > 0.05/100 = \mathbf{0.0005}$: no change point can clear Holm rank 1 at $m=100$ → raise to **$B \ge 1\,999$**!)*
- **Equivalence, `A/A` calibration & optional stopping (`T2-C21`, `B11`, `M10`):**
  1. **`SESOI` / `ROPE` is a fixed product constant — NEVER a function of noise!** (`TOST` **Schuirmann 1987** / Lakens 2017, `90%` CI; `HDI + ROPE` Kruschke 2018). Coupling `ROPE` to $\sigma_{\text{total}}$ (bug `B11` in `calibration.rs:235`) accepts `25%` regressions on a noisy host.
  2. **Minimum `A/A` sample size (Clopper–Pearson at `95%` for `0` false positives):** with `0/200`, the upper bound is **`1.49%`** (`1.4867%` one-sided; **`1.83%`** two-sided). To prove **`FPR < 1%`**, one needs:
     $$1 - 0.05^{1/K} \le 0.01 \iff K \ge \left\lceil \frac{\ln(0.05)}{\ln(0.99)} \right\rceil = \mathbf{299} \quad (\text{one-sided } 0.9969\% \; ; \; \mathbf{K \ge 368} \text{ two-sided } 0.9974\%)$$
  3. **Prohibition on naive optional stopping:** rerunning repetitions when a fixed-sample frequentist or `HDI + ROPE` verdict is `inconclusive` inflates `FPR` to **`8.39%`** (`2` looks), **`14.25%`** (`5`), **`19.31%`** (`10`), and **`24.48%`** (`20` looks, MC `40,000` draws) → use ***anytime-valid* sequential tests** (`§2.3.6`).

#### Change-Point Detection (`CPD` — Corrections `T2-C22` & `T2-C23`)

| Algorithm | Primary Reference | Exact Complexity / Paradigm | Key CI Properties & Pitfalls |
| :--- | :--- | :--- | :--- |
| **Pure `E-Divisive` (Means)** | Matteson & James (*JASA* 2014, `10.1080/01621459.2013.849605`) | Energy + permutations, **$O(kn^2)$ + permutations** *(steps ≠ ramps)* | Non-parametric, multivariate; implemented in **Goodfetch** ([checkpoint_series.rs](../../../../xtask/src/perf/checkpoint_series.rs)). **Do not confuse with Otava!** |
| **`Hunter` / `Apache Otava`** | Daly et al. (ICPE 2020/2021); Fleming et al. (ICPE 2023, `10.1145/3578244.3583719`) | **Student's $t$-test over fixed window $W$**; $O(1)$ in $n$ (`O(W²)`) **only on tail append** | Incremental variant from MongoDB Evergreen / Apache Otava / Nyrkiö (`T2-C22`). |
| **`EDM` (`Medians`)** | James, Kejariwal & Matteson (`arXiv:1411.7955`, 2014) | Robust energy on **medians** | Resists isolated transient spikes (*distinct from E-Divisive Means*). |
| **`PELT` / `ED-PELT`** | Killick et al. (*JASA* 2012, `10.1080/01621459.2012.737745`); Haynes et al. | Pruned dynamic programming: **expected $O(n)$ under conditions, worst-case $O(n^2)$** (`T2-C22`) | BIC/MBIC penalty. **`ED-PELT`** (non-parametric, $O(N \log N)$): cross-check for `E-Divisive`. |
| **`WBS`** | Fryzlewicz (*Ann. Stat.* 2014, `10.1214/14-AOS1245`) | Wild binary segmentation | Detects two nearby opposite-sign shifts (regression + quick fix). |
| **`CUSUM` / `EWMA`** | Page 1954 / Roberts 1959 | Online sequential, **$O(1)$** (characterized by `ARL₀`/`ARL₁`) | Fast on small persistent drifts; baseline-sensitive. |
| **`BOCPD`** | Adams & MacKay (`arXiv:0710.3742`, 2007) | Bayesian inference on *run length* $r_t$ | **Critical pitfall (`T2-C23`):** under constant *hazard* $H(r) \equiv h$, **$P(r_t = 0 \mid x_{1:t}) \equiv h$ identically for all $t$ and all $x_t$!** Detect via **$P(r_t = 1 \mid x_{1:t})$** (jumps `0.0001 → 0.9900` on a step) or drop in $\arg\max_r P(r_t = r)$, and truncate the memory tail. |

- **Predictive models:** splines, `USL`/Kingman fitting, and **`Performance-Influence Models` (`PIM`, Siegmund et al., ESEC/FSE 2015)**: $\Pi(c) = \phi_0 + \sum \phi_i x_i + \sum_{i<j} \phi_{ij} x_i x_j + \dots$ — *caution `T2-C24`:* $2^k$ terms without sparsity / regularization assumptions.

#### 2.3.6 Scientific Blind Spots & Major 2024–2026 Advances (`16` Fronts)

Major addition emerging from `2/2` blind-review convergence (`performance-testing-3way-triangulation.md §5.1`, archived outside Git), spanning **`9` low-level fronts** and **`7` statistical/methodological fronts**:

| 2024–2026 Front / Advance | Layer | Concrete Contribution to Metrology & Goodfetch | Verified Primary Sources |
| :--- | :--- | :--- | :--- |
| **1. Virtualized metrology & PMU errata** *(Priority #1)* | Silicon / KVM | Separate physical CPU from KVM guest (`steal time`, *noisy neighbor*, `kvm-clock`, vPMU filter). Counterexample to PMU determinism: **AMD Guide 58251** (Turin Zen 5 C1) **errata `1583`** (`PMCx18E` overcounts ICache) and **`1587`** (`PMCx188` undercounts `IBS Fetch`). Multiplexing: **`Tintin`** (OSDI 2025); software counting: *Deterministic Client* (OSDI 2025). | AMD Guide 58251; OSDI 2025; Linux 6.16 (`ITS`) |
| **2. Static formal bounds (`AARA` / `RaML` / `RaRust`)** | Formal methods | Static inference of symbolic bounds via amortized potential types: **`RaML`**, *Liquid Resource Types* (ICFP 2020), Bayesian hybrid (PLDI 2024), and **`RaRust`** (**OOPSLA 2025**, DOI `10.1145/3720492`) for Rust with mutable/shared borrows. | `10.1017/S0960129521000487`; `10.1145/3720492` |
| **3. `CXL` & tiered memory (*memory tiering*)** | Memory | Hardware `CXL` ≠ NUMA-emulated `CXL` (MICRO 2023); **`TPP`** placement (ASPLOS 2023); **`Melody`** (`265` workloads, `4` devices, `5` CPUs, **ASPLOS 2025**, `10.1145/3676641.3715987`); **`CAMP`** (**ASPLOS 2026**, `10.1145/3779212.3790201`). | MICRO 2023; ASPLOS 2023/2025/2026 |
| **4. Energy, attribution & carbon (`RAPL`, `SCI`)** | Energy | $\int P(t)\,dt / n_{\text{useful}}$ (domain, wraparound), `RAPL` accuracy (TPDS 2024), `EnergiBridge`, VM/process attribution (`Scaphandre`, `Kepler`, `SmartWatts`), **`PLATYPUS`** side channel (IEEE S&P 2021), energy-time trade-offs (ASE 2025), **`SCI`**. | `10.1109/TPDS.2024.3492336`; `arXiv:2312.13897` |
| **5. `MSR` prefetchers & branch memorization** | µarch | Selective L1/L2 disabling via `MSR` (bare-metal); replaying the same dataset drops *branch mispredicts* from **`48%` to `14%`** over `5` passes on Skylake (Lemire 2019). | AMD Guide 58011; Lemire (2019) |
| **6. Hardware side channels (`GoFetch`, `Hertzbleed`)** | Security | **`GoFetch`** (USENIX Sec 2024, Apple Silicon `DMP`) and **`Hertzbleed`** (IEEE Micro 2023, `DVFS`) break source/IR-level *constant-time*. | USENIX Sec 2024; `10.1109/MM.2023.3274619` |
| **7. Compiler regressions & 2024+ `FDO`** | Compiler | Missed optimizations (ASPLOS 2022, PLDI 2024, OOPSLA 2025); differential testing (`AnICA`, `GRANITE`, `Facile`); **`Stale Profile Matching`** (CC 2024, `10.1145/3640537.3641573`); Linux `6.13+` `AutoFDO`/`Propeller`. | CC 2024; Linux 6.13 docs |
| **8. Differential & oracle fuzzing** | Fuzzing | Domain-guided feedback (**`FuzzFactory`**, OOPSLA 2019), RISC-V CPU (**`Cascade`**, USENIX Sec 2024), limits of structural coverage (**`Encarsia`**, USENIX Sec 2025). | OOPSLA 2019; USENIX Sec 2024/2025 |
| **9. `BCOZ`, `LBO`, Linux 6.5–6.19 & non-x86 PMU** | OS / Profiling | **`BCOZ`** (OSDI 2024, Off-CPU), GC **`LBO`** (ISPASS 2022), `cachestat(2)` (`6.5+`), `io_uring_disabled`, Arm **`BRBE`** (`6.17`), RISC-V **`CTR`**, **`SFrame` + *deferred user unwind*** (`6.19`), AMD **`rocprofv3`**. | OSDI 2024; Linux 6.17/6.19 |
| **10. *Anytime-valid* sequential tests (`e-values`, `mSPRT`, *Confidence Sequences*)** *(high priority)* | Statistics | Exact cure for optional stopping (`24.48%` FPR at `20` looks). `SPRT`, *group sequential* (Pocock / O'Brien–Fleming / Lan–DeMets), **`mSPRT`** (`10.1287/opre.2021.2135`), ***confidence sequences*** (`10.1214/20-AOS1991`), ***e-processes*** ($P_0(\sup_t E_t \ge 1/\alpha) \le \alpha$). Netflix (**KDD 2022**): detection in **~`65 s`** vs `> 30 min`. Continuous stream: **`e-BH`** & ***online FDR***. | `10.1145/3534678.3539099`; Ramdas et al. (`arXiv:2210.01948`) |
| **11. `EVT` / `POT` / `GPD` (`p99.99+`)** | Extreme tails | Model-free, $1 - 0.9999^n \ge 0.95 \implies \mathbf{n \ge 29\,956}$ i.i.d. observations just to cover `p99.99` with the sample maximum. **Peaks-Over-Threshold (`GPD`)** + *declustering* + threshold stability (ICPE 2026, `10.1145/3777884`). | Davison & Smith 1990; ICPE 2026 |
| **12. Hierarchical Bayesian & Bayes factors (`HyPerf`)** | Bayesian | Multi-level *partial pooling* across hosts/builds/workloads (**`HyPerf`**, **ICSE 2026**, `10.1145/3744916.3773131`), $BF_{10}$ (Kass & Raftery 1995), compute trade-off (`353 s` vs `1 ms`, ICSE-NIER 2023). | ICSE 2026; ICSE-NIER 2023 |
| **13. Conformal prediction (`CQR`)** | Forecasting | Distribution-free finite-sample marginal coverage under exchangeability: **ASE 2026** (`10.1145/3832783.3837425`, intervals `46–75%` narrower than `P4` in `6/8` scenarios); `CQR` (MLSys 2025). | ASE 2026; `arXiv:1604.04173` |
| **14. Queueing networks (`Jackson`, `BCMP`, `MVA`, `LQN`, *fork-join*)** | Queueing | Interactive law $R = N/X - Z$; **`MVA`** recurrence; **`LQN`** (*Layered Queueing Network*: models a Foxhound worker held during a browser/SQLite call); *fork-join* (exact `fan-out` model). | Reiser & Lavenberg 1980; `10.1109/32.403785` |
| **15. Causal identification (`DAG`, `do`-calculus, `CUPED`)** | Causality | Separate host confounder from contention mediator: $\mathbb{E}[Y \mid do(V=B)] - \mathbb{E}[Y \mid do(V=A)]$ (Pearl 1995, *back-door adjustment*, `Unicorn` EuroSys 2022, `CUPED` variance reduction). | `10.1093/biomet/82.4.669` |
| **16. Regressions at scale & 2024–2026 empirical `CPD`** | Perf CI | **`FBDetect`** (Meta, SOSP 2024: `0.005%`, ~`800,000` series, `34%` *cost shifts*); **`ServiceLab`** (OSDI 2024: median `0.14%`, `21%` FA / `32%` FN); **Mozilla Firefox** (ICPE 2025 `5,655` series; `arXiv:2606.18377`: Perfherder `99.2% P / 57.7% R` vs E-Divisive `78.9% P / 73.1% R`); **`Load Fiction`** (SoCC 2026); **`Atropos`** (SOSP 2025); test selection (TSE 2024, `µOpTime` 2025, ISSTA 2024); Maricq OSDI 2018, Lancet ATC 2019, Treadmill ISCA 2016. | SOSP 2024/2025; OSDI 2024; SoCC 2026; ICPE 2025 |

---

### 2.4 Multi-Language Open-Source Landscape & 23 Industrial Case Studies

> Source annex: `05-oss-tools-cases.md` (`589` lines, session scratch annex archived outside Git — **`151` rows corresponding to `147` distinct tools**, after removing the `4` duplicates `NBomber`, `perflock`, `Hyperfoil`, and `asv` — `T3-A16`), complemented here with **`10` missing OSS harnesses** and **`13` additional industrial case studies** (`10 + 13 = 23`).

#### 2.4.1 Selective Synthesis of the OSS Ecosystem (Licenses Verified on Raw GitHub Files, Late 2026)

| Category (Rows in Annex 05) | Reference Tools (`v2`-Corrected Licenses & Statuses) | License / Model Caveats (`0 €` ADR 0076) |
| :--- | :--- | :--- |
| **Rust** (`14`) | `gungraun` (`=0.20.0` pin / `0.20.1` upstream, `MIT OR Apache-2.0`), `divan` (`MIT OR Apache-2.0`, *slow maintenance: 0 crates.io releases since `0.1.21` Apr 2025 — `T3-A17`*), `tango-bench` (`MIT`, `v0.9.0`), `criterion.rs` (`MIT OR Apache-2.0`), `dhat-rs` (`MIT OR Apache-2.0`), `samply` (`MIT OR Apache-2.0`, *opens remote UI `profiler.firefox.com` by default, data served locally — `T3-E08`*), `pprof-rs` (`Apache-2.0`), **`bytehound` (`MIT OR Apache-2.0`, inactive since `2023-07-28` — `T3-A09`)**, `cargo-llvm-lines` (`MIT OR Apache-2.0`), `cargo-bloat` (`MIT`) | **`codspeed-rust` (`T3-A18`):** free private-repo tier (Mar 2025) + MCP (Mar 2026) exist; **excluded by ADR 0071** (no verdict on non-self-hostable proprietary SaaS). **`coz-rs`: archived (`2019-10-07`)** (`T3-A15`). Legacy `iai` unmaintained. |
| **C / C++ & µarch** (`18`) | Google Benchmark (`Apache-2.0`), `ankerl::nanobench` (`MIT`), `Catch2` (`BSL-1.0` = ***permissive Boost Software License***, ≠ *Business Source License* — `T3-A16`), `Tracy` (`BSD-3-Clause`), **`Valgrind` (`GPL-3.0-or-later` from `3.26.0`, Oct 2025 — `T2-A10`)**, `heaptrack` *(7 licenses in `LICENSES/` — `T3-A16`)*, `Bloaty` (`Apache-2.0`), `pahole` (`GPL-2.0-only`), `llvm-mca` (`Apache-2.0 w/ LLVM Exc.`), `LIKWID` (`GPL-3.0`), `PAPI` (BSD-like) | **`uiCA`**, **`OSACA`**, and **`andreas-abel/nanoBench`** are **`AGPL-3.0`** (distinct from `martinus/nanobench` `MIT`). `Intel VTune` / `AMD uProf`: free but proprietary. |
| **Agnostic CLIs** (`5`) | `hyperfine` (`MIT OR Apache-2.0`, `v2.0.0` `2026-10-07` with peak memory/`--metrics`), `poop` (`MIT`, Linux PMU + RSS), `multitime` (`MIT`/BSD), `bench` (`BSD-3-Clause`), `perflock` (`BSD-3-Clause`) | All permissive, `0 €`. |
| **JVM / Go / .NET / Other** (`27`) | `JMH` (`GPL-2.0 + Classpath`), `async-profiler` (`Apache-2.0`), `JFR`, `testing.B`+`benchstat` (`BSD-3-Clause`), **`google/pprof` (`Apache-2.0`)**, **`felixge/fgprof` (`MIT`)**, **Go stdlib `runtime/pprof` (`BSD-3-Clause`)** *(`T3-A07`)*, `BenchmarkDotNet` (`MIT`), `BenchmarkTools.jl` (`MIT`), `tasty-bench` (`MIT`), `core_bench` (`MIT`), `package-benchmark` (`Apache-2.0`), `Benchee` (`MIT`) | **`NBomber`**: **commercial license required for organizations** (non-OSI, exclude). **`Chairmarks.jl`**: `GPL-3.0`. |
| **JS / TS / Web** (`12`) | `mitata` (`MIT`), `tinybench` (`MIT`), `vitest bench` (`MIT`), `size-limit` (`MIT`), `Lighthouse CI` (`Apache-2.0`), `sitespeed.io` (`MIT`) / `Browsertime` (`Apache-2.0`), `Playwright` (`Apache-2.0`), `0x` (`MIT`) | **`google/tachometer` (`BSD-3-Clause`): ARCHIVED `Sep 4, 2026` (`T3-A03`) — retired from active recommendations!** **`WebPageTest`** (`catchpoint/WebPageTest`): **`PolyForm Shield 1.0.0`**. **`Clinic.js`** (`MIT`): unmaintained. `Benchmark.js` obsolete. |
| **Python** (`10`) | `pyperf` (`MIT`), `pytest-benchmark` (`BSD-2-Clause`), `asv` (`BSD-3-Clause`), `py-spy` (`MIT`), `scalene` (`Apache-2.0`), `memray` (`Apache-2.0`), `viztracer` (`Apache-2.0`), `pyinstrument` (`BSD-3-Clause`), `filprofiler` (`Apache-2.0`) | **`austin`**: **`GPL-3.0-or-later`** (dev CLI only). |
| **Load, DB, Storage, Network & Chaos** (`42`) | **Open-loop:** `wrk2` (`Apache-2.0`; *distinct from `wg/wrk` `Modified Apache 2.0.1`*), `Nighthawk` (`Apache-2.0`), `Hyperfoil` (`Apache-2.0`), `Vegeta` (`MIT`), `oha` (`MIT`), `Fortio` (`Apache-2.0`), `Artillery` *(core `MPL-2.0`, **Azure modules under non-prod `BSL`** — `T3-A12`)*, `Gatling` (`Apache-2.0`). **DB/I-O/Network/Chaos:** `fio` (`GPL-2.0-only`), `YCSB`/`BenchBase` (`Apache-2.0`), `pgbench` (PostgreSQL), `iperf3` (`BSD-3-Clause`), `netperf` (`MIT`), `Toxiproxy` (`MIT`), `tc netem` (`GPL-2.0`), **`LazyFS` (`MIT` — corrected `T3-A04`)**, `Jepsen` (`EPL-1.0`) | **`k6`**: **`AGPL-3.0`**. **`valkey-benchmark`** (`BSD-3-Clause`) preferred over `redis-benchmark` (`AGPL-3.0`/`RSALv2`/`SSPLv1`). `probelabs/goreplay` core `LGPL-3.0` / paid Pro. |
| **Continuous Platforms & Profiling** (`23`) | `Apache Otava` (`Apache-2.0`), `Horreum` (`Apache-2.0`), `ReBench` (`MIT`), `Krun` *(`UPL` README vs `Apache/MIT` files — `T3-A16`)*, `rustc-perf` (`MIT`), `Perfherder`/`PerfCompare` (`MPL-2.0`), `Pinpoint` (`BSD-3-Clause`), `Parca` (`Apache-2.0`), `Perforator` (`Apache-2.0` + `GPL-2.0`), `OTel eBPF Profiler` (`Apache-2.0` + `GPL-2.0`), `Perfetto` (`Apache-2.0`), `magic-trace` (`MIT`), **`bpftrace` (`Apache-2.0`)**\* | **`Nyrkiö`**: `Apache-2.0` core (FastAPI + MongoDB), paid SaaS. **`Bencher`**: `Apache-2.0 OR MIT` core + proprietary **`Bencher Plus License`** covering any directory **or Cargo feature named `plus`** (`T3-A12`). **`Pyroscope`**: **`AGPL-3.0`**. \*`bpftrace`: runtime GPL tag only for GPL-only kernel helpers. |

#### Quick Selection — HTTP/API Load Generators & `Coordinated Omission` Resistance

| Tool | Language | License | Arrival Model | `Coordinated Omission` Protection | Key Protocols |
| :--- | :--- | :--- | :--- | :---: | :--- |
| **`Nighthawk`** (Envoy) | C++ | `Apache-2.0` | **Open-loop** (or closed) | **Native (`HdrHistogram`)** | HTTP/1.1, **HTTP/2, HTTP/3 (QUIC)** |
| **`Hyperfoil`** (Red Hat) | Java | `Apache-2.0` | Native **open-loop** | **Native (`HdrHistogram`)** | HTTP/1.1, HTTP/2, distributed + `Horreum` |
| **`wrk2`** (Gil Tene) | C / LuaJIT | `Apache-2.0` | Strict **open-loop** (`-R`) | **Native (`HdrHistogram`)** | HTTP/1.1 only (lightly maintained) |
| **`Vegeta`** | Go | `MIT` | **Open-loop** (`-rate`) | **Not native (`T3-B01`)** *(timestamps at actual worker send, `attack.go:554,560`; `hdrplot` only plots)* | Composable Unix-pipeline HTTP |
| **`oha`** | Rust | `MIT` | Open (`-q`) & closed | **Yes** (`--latency-correction`) | HTTP/1.1, HTTP/2, TUI/JSON |
| **`Fortio`** | Go | `Apache-2.0` | **Open-loop** (`-qps`) | Yes | HTTP/1.1, HTTP/2, **gRPC**, TCP/UDP |
| **`k6`** (+ `k6 browser`) | Go / JS | **`AGPL-3.0`** | **Open** (`arrival-rate`) & closed | Yes (given sufficient `maxVUs`) | HTTP/1.1–2, WS, gRPC, CDP browser |
| **`Gatling`** | Scala/Java/TS | `Apache-2.0` core | **Open** & closed | Yes (in open profile) | HTTP, WS, SSE, JMS (paid distributed) |
| **`Goose`** | Rust | `Apache-2.0` | Closed (default) | Configurable (`--co-mitigation`) | Native Rust HTTP, stateful scenarios |
| **`Locust`** / **`JMeter`** | Python / Java | `MIT` / `Apache-2.0` | **Closed-loop** default | Vulnerable under saturation | Rich workflows / broad ecosystem |

#### 2.4.1b Verified Complementary OSS Frameworks & Harnesses (`10` `v2` Additions)

| # | Tool / Harness | Verified Official Repo | Verified License | Status (`2026-12-04`) | Concrete Value for Goodfetch |
| :-: | :--- | :--- | :--- | :--- | :--- |
| 1 | **`h2load`** (`nghttp2`) | [nghttp2/nghttp2](https://github.com/nghttp2/nghttp2) | `MIT` | Active (`5,088 ★`) | HTTP/1.1, HTTP/2, and HTTP/3 (exp.) load: direct gap for a crawler. |
| 2 | **`BenchExec`** | [sosy-lab/benchexec](https://github.com/sosy-lab/benchexec) | `Apache-2.0` | Active (`296 ★`) | Reliable `cgroups`/namespace isolation (`10.1007/s10009-017-0469-y`). |
| 3 | **`Conbench`** (Arrow) | [conbench/conbench](https://github.com/conbench/conbench) | `MIT` | Active (`126 ★`) | Multi-language JSON tracking + *lookback z-score* over commit history. |
| 4 | **`ED-PELT`** | Algorithm (Haynes et al.; Akinshin 2019) | — | Reference | Non-parametric $O(N \log N)$ detection: cross-check for `E-Divisive`. |
| 5 | **`FlameScope`** (Netflix) | [Netflix/flamescope](https://github.com/Netflix/flamescope) | `Apache-2.0` | Inactive (`2023-10-06`, `3,121 ★`) | *Subsecond offset heatmaps* + windowed flame graphs. |
| 6 | **`lkp-tests`** (Intel) | [intel/lkp-tests](https://github.com/intel/lkp-tests) | `GPL-2.0` | Active (`312 ★`) | Linux 0-day robot harness + reproducible auto-bisection. |
| 7 | **`DeathStarBench`** | [delimitrou/DeathStarBench](https://github.com/delimitrou/DeathStarBench) | `Apache-2.0` / `GPLv2`\* | Low activity (`2024-07-09`, `972 ★`) | End-to-end microservices (\*`LICENSE` vs `README` mismatch). |
| 8 | **`DCPerf` / `Benchpress`** | [facebookresearch/DCPerf](https://github.com/facebookresearch/DCPerf) | `MIT` (root) | Active (`266 ★`) | Meta datacenter workloads (`10.1145/3695053.3731411`). |
| 9 | **`MLPerf LoadGen`** | [mlcommons/inference](https://github.com/mlcommons/inference) | `Apache-2.0` | Active (`1,664 ★`) | Strict arrival contracts (requested schedule vs achieved load). |
| 10 | **`SkyWalking Rover`** | [apache/skywalking-rover](https://github.com/apache/skywalking-rover) | `Apache-2.0` | Active (`238 ★`) | On-demand eBPF CPU/network profiling. |

#### 2.4.2 The `10` Canonical Industrial Case Studies (`v2`-Corrected)

| Organization | Harness & Key Metrics | Statistical / CI Mechanism | Transferable Lesson for Goodfetch |
| :--- | :--- | :--- | :--- |
| **1. SQLite** | `speedtest1.c` (~`30k` queries) + **`speedtest.tcl`** *(replaces `speed-check.sh`, early 2025)* under Cachegrind (`Ir`, `-Os`) (`T3-B02`). | Deterministic one-shot; separated from TH3/TCL. | Cumulative micro-gains cut CPU cycles to **`29%` of 2008 (`÷ 3.5`**, `3.6.1 → 3.48.0`, Jan 2025). |
| **2. `rustc-perf`** | Real-crate corpus on **bare-metal Linux**: **primarily `instructions:u` via `perf stat`** (*Cachegrind on demand only* — `T3-B05`), wall-time, max RSS, binary size, `-Z self-profile`. | Post-merge on every commit + `@bors try` on demand. | `instructions:u` retains residual hardware variability (no absolute `0.2%` determinism). |
| **3. Chromium / V8** | Strict CQ vs `chromium.perf` separation (physical fleets); Telemetry, `Speedometer`, `Perfetto`, `Skia Perf`. | **`Pinpoint` (`T3-B03`):** automatic binary bisection via **`min(kolmogorov_p_value, mann_p_value)`** (`KS` + `MWU`). | Combine `KS` (variance) and `MWU` (discrete distributions) + `D3` bisection. |
| **4. Mozilla Firefox** | `Talos`, `Raptor` (`Browsertime`), `AWSY` (memory) on Taskcluster / `Perfherder`. | **`PerfCompare`:** `Mann-Whitney U` *(default since **`2026-03-17`**, `T3-B06`)* + `CLES` + `Cliff's delta`. | Always pair a non-parametric test with an **effect size**. |
| **5. MongoDB** | `DSI` / Evergreen (continuous distributed benchmarks). | **`E-Divisive Means`** → **`Hunter` / Apache Otava**. | Replaces noisy static thresholds; Goodfetch embeds pure `E-Divisive` ([checkpoint_series.rs](../../../../xtask/src/perf/checkpoint_series.rs)). |
| **6. ClickHouse** | `OLD` and `NEW` binaries launched **simultaneously on the same VM** per PR (data via *hardlinks*). | **Corrected `T3-B04a/b`:** exact enumeration (`≤ 8` obs/version) then **`10,000` draws (`SAMPLED_SPLITS = 10000`, `perf.py:85,127` & `eqmed.sql:33,42`)** — **`q99`** = **99th percentile of the randomization distribution of median differences** *(not a client `p99`; no "1-month variance")*. | Proves pre-merge interleaved A/B viability (analogous to `tango-bench`). |
| **7. Google** | **`GWP`** (fleet) → **`Fleetbench`** → `google/benchmark` → **`AutoFDO` + `Propeller`**. | Closed loop from production profiling to compiler. | Distill microbenchmarks from real representative profiles. |
| **8. Meta** | **`Strobelight`** (continuous profiling) + **`Dynolog`** + **`LLVM BOLT`** + **`FBDetect`**. | Large-scale post-link layout (`HFSort`/`ext-TSP`); `Sapienz` separate. | `BOLT` conditional for Goodfetch (LLVM 21 static-PIE failure, `M02`). |
| **9. Jane Street** | `core_bench` (OLS time + GC allocs) + **`magic-trace`** (`Intel PT` ~`30–40 ns` → `Perfetto`). | Ring-buffer snapshot on a single latency *outlier*. | `100–1,000 Hz` sampling misses isolated spikes *(bare-metal Intel required for `PT`)*. |
| **10. TigerBeetle** | `100%` static allocation after startup, `io_uring`, **`VOPR`**. | Single-threaded **DST** + continuous fuzzers/benches. | Same philosophy as `crates/goodfetch-simulation` (`turmoil` + `LazyFS`). |

#### 2.4.2b `13` Additional Verified Industrial Case Studies (`v2`)

| # | Project / Org. | Documented Practice & Primary Source | Transferable Lesson for Goodfetch |
| :-: | :--- | :--- | :--- |
| 11 | **DuckDB** | `Regression.yml` on shared runner: `5`-iteration A/B, targeted rerun, `10% + 0.05 s` threshold, raw repetitions retained ([docs](https://duckdb.org/docs/2.0/dev/benchmark)). | Always keep individual repetitions; targeted reruns viable on noisy hosts. |
| 12 | **CockroachDB** | `3` tiers (DBTest '26, `10.1145/3810991.3811636`): interleaved A/B + `MWU` (`3` runs, non-blocking, profiles attached); `#168520` (FS/volume invalidation). | Add storage/FS to `HostIdentity`; attach profiles to alerts. |
| 13 | **ScyllaDB** | `perf-simple-query --smp 1` (instructions/op → Argus) + Rust anti-CO fork `latte` ([docs](https://github.com/scylladb/scylla-cluster-tests/blob/master/docs/performance/results-and-regression.md)). | Direct parallel with `CountedWork` + result-to-verdict traceability. |
| 14 | **Linux 0-day / LKP** | `build → boot → perf` + auto-bisection emailed to author ([lkp-tests](https://github.com/intel/lkp-tests)). | Bind `D3` bisection to the exact failing job (`P1.1`). |
| 15 | **AWS Firecracker** | A/B via `tools/ab_test.py` (`9,999`-draw `permutation_test` + p-value + min absolute effect + noise). | Pair non-parametric permutation with a **fixed `SESOI`**. |
| 16 | **Netflix** | TVUI: `> 4σ` over `40` runs + `E-Divisive` over `100` runs (alerts cut to `10%`) + `FlameScope` + `mSPRT` KDD 2022 (`~65 s`). | Continuously feed the `E-Divisive` series (`P1.2`). |
| 17 | **FoundationDB** | Deterministic simulation + nightly "Circus" suite on real cluster ([docs](https://apple.github.io/foundationdb/testing.html)). | `turmoil` proves correctness, **not** real performance. |
| 18 | **RocksDB** | `db_bench` / `benchmark_compare.sh` on fixed instance with deterministic LSM prefill. | Pin initial size and state of the SQLite `Run store` before measurement. |
| 19 | **PostgreSQL** | `pgbench -R` separates ***schedule lag*** and measures from scheduled time; Performance Farm "not quite a reality" (Jul 2026). | Separate portability from metrology; report *schedule lag*. |
| 20 | **Cloudflare** | Pingora: ~`70%` less CPU / `67%` less RAM; `criterion` microbench (`0.43%` predicted) validated vs prod (`0.34%`). | Calibrate microbenchmarks against real production profiles. |
| 21 | **Zig & Bun** | Zig tracks every commit on dedicated Hetzner (`gotta-go-fast` archived); Bun exposes **`--cpu-prof-md`** (Markdown profile for LLMs). | Verify client non-saturation; export concise agent-readable profiles. |
| 22 | **Envoy / Nighthawk** | `Nighthawk` makes backpressure explicit (`--open-loop` vs closed) ([repo](https://github.com/envoyproxy/nighthawk)). | Make the arrival model explicit in every HTTP benchmark. |
| 23 | **.NET** | `> 1,000` microbenches, `> 10` runs/day, `perf-autofiling-issues` + weekly human triage. | Establish a human triage ritual against alert fatigue. |

#### 2.4.3 Convergence & Diversity: *Test Harness* vs *Perf Harness* (`T3-B06`)

While the `23` organizations differ on the **CI stage** (pre-merge A/B at ClickHouse vs post-merge `rustc-perf` vs integration at Firecracker), all converge on making workload, environment, and oracle explicit:

| Dimension | *Test Harness* (Functional Correctness) | *Perf Harness* (Metrology & Budgets) |
| :--- | :--- | :--- |
| **Parallelism** | Maximum (`nextest`, `pytest-xdist`, sharding) on shared runners. | **Strict exclusive** (`1` run on quiet host) or deterministic counting. |
| **Build** | Debug, active assertions, sanitizers (`ASan`, `Miri`, coverage). | **Release / LTO / PGO**, production allocator (`mimalloc`). |
| **Oracle** | Binary (`PASS` / `FAIL`) on every run. | **Dual:** deterministic pre-merge (`Ir`, `DHAT`, `CountedWork`, brotli) + statistical in quiet window (`TOST`/`ROPE`, `E-Divisive`). |
| **CI Cycle** | Blocking pre-merge on every PR. | Deterministic pre-merge (or interleaved A/B) + timed post-merge / release + bisect. |
| **Traceability** | Commit + test seed. | Commit + full **`HostIdentity`** + `same_work` proof + `verified` oracle. |

---

### 2.5 Unified Landscape: LLM Skills (`SKILL.md`), `12` Perf MCP Servers & `23` Agentic Benchmarks (2024–2026)

> Section integrated in `v2` (`T3-E09`), merging session scratch annex `11-llm-perf-skills.md` (archived outside Git) and the 3-way arbitration, **completely purged** of defects `T3-E01`–`T3-E07` and `C16`.
> **ADR 0137 scope:** per [**ADR 0137**](../../../../docs/adr/0137-the-console-leaves-both-products-and-the-engine-and-the-owners-monitoring-tool-is-designed-apart.md#L1-L15) (replaced by the Rust **Kennel** in a separate workspace, [**ADR 0141**](../../../../docs/adr/0141-the-kennel-is-a-tray-tool-of-its-own-workspace-that-reaches-the-daemon-as-an-observing-person-surface-and-is-published-apart-from-the-products.md)), neither Product nor the engine carries a web monitoring UI: browser/React skills and MCP servers apply **exclusively to `website/` and Chromium pages driven by Collie (`C6`)**. *(Raw Annex `11` contained `8` stale references across `7` lines `13,28,62,65,68,207,209`, plus `just compare` at `:191,225` and `perf c2c` at `:192,222` — all purged here.)*

#### 2.5.1 Verified Local Inventory (`3` Roots)

| Local Root | Volume | Verified Performance / Quality / DB Assets | Actual Post-ADR 0137 Scope |
| :--- | :---: | :--- | :--- |
| **Repository** (`.agents/skills/`, [README.md](../../../../.agents/skills/README.md)) | **`7` skills** (`1` first-party, `6` vendored) | **[`quiet-benchmarking`](../../../../.agents/skills/quiet-benchmarking/SKILL.md)** (`39` l., host contract & lock), `typescript-best-practices` (`30` l.), `principle-type-system-discipline`, `principle-boundary-discipline`, `principle-encode-lessons-in-structure`, `ruff`, `uv`. | Repository core. `apollographql/skills` rejected (contradicts `STYLE.md`). |
| **Active profile** (Goodfetch local skills profile) | **`51` symlinks** | **`12` perf/quality/DB skills:** `system-qualities` (ADR 0140), `constraint-driven-development` (`floor-guard`), `test-gating` (`T0`–`T4`), `test-audit`, `diagnosing-bugs` (*Perf branch*), `blast-radius`, `code-quality-development`, `code-review`, `postgres` (`MIT`), `supabase-postgres-best-practices` (`MIT`), `security-audit`, `prototype`. | **Stronger than any public OSS pack** for governance, `CountedWork`, and anti-weakening defense. |
| **Global library** (`~/.agents/skills/`) | **`141` folders** | `vercel-react-best-practices` (`MIT`, `70` rules), `vercel-optimize`, `vercel-composition-patterns`, `writing-react-effects`, `animation-performance`, `neon-postgres` (`Apache-2.0`), `next-best-practices`. | **`website/` only** (do not load by default on engine/SDKs). |

#### 2.5.2 Verified External OSS Skill Families (`14` Families, `33` Repos — Heading `11 §6.1` Fixed `27 → 33`, `T3-E07`)

| # | OSS Skill Family | Verified Primary Repo(s) | Verified License | Status (`2026-12-04`) | Goodfetch Status |
| :-: | :--- | :--- | :--- | :--- | :---: |
| 1 | **`SKILL.md` Standard & CLI** | [agentskills/agentskills](https://github.com/agentskills/agentskills) (`27,876 ★`), [vercel-labs/skills](https://github.com/vercel-labs/skills) (`42,360 ★`) | `Apache-2.0` + **`CC-BY-4.0`** docs (`T3-E03`) / `MIT` | Active | Reference |
| 2 | **Skill Evaluation** | [benchflow-ai/skillsbench](https://github.com/benchflow-ai/skillsbench) (`1,946 ★`), [TiesPetersen/SkillBenchmark](https://github.com/TiesPetersen/SkillBenchmark) (`13 ★`) | `Apache-2.0` / `MIT` | Active | A/B reference |
| 3 | **Vendor Generalist** | [anthropics/skills](https://github.com/anthropics/skills) (`204,388 ★`) | Per skill (`Apache-2.0`, etc.) | Active — **`0` perf skills** | No perf value |
| 4 | **Systems, Linux & Rust** | [mohitmishra786/low-level-dev-skills](https://github.com/mohitmishra786/low-level-dev-skills) (`310 ★`), [huiali/rust-skills](https://github.com/huiali/rust-skills) (`51 ★`), [rewrite-rs/skills](https://github.com/rewrite-rs/skills) (`36 ★`) | `MIT` / `MIT` / `BSD-3-Clause` | Active | Draw inspiration *(filtered by `STYLE.md`)* |
| 5 | **General Perf & Checklists** | [addyosmani/agent-skills](https://github.com/addyosmani/agent-skills) (`122,639 ★`), [michael-denyer/pstack-claude](https://github.com/michael-denyer/pstack-claude) (`5,238 ★`), [wieslawsoltes/Performance-Skill](https://github.com/wieslawsoltes/Performance-Skill) (`37 ★`), [jc1122/perf-benchmark-skill](https://github.com/jc1122/perf-benchmark-skill) (`1 ★`) | `MIT` | Active | Draw inspiration |
| 6 | **Go / `pprof` / Serial** | [samber/cc-skills-golang](https://github.com/samber/cc-skills-golang) (`4,071 ★`), [eduardo-sl/go-agent-skills](https://github.com/eduardo-sl/go-agent-skills) (`90 ★`) | `MIT` | Active | Draw inspiration *(serial rule)* |
| 7 | **Perfetto Traces (Official)** | [perfetto.dev — using-ai](https://perfetto.dev/docs/getting-started/using-ai) | `Apache-2.0` | Active | **Priority** *(Collie traces)* |
| 8 | **Browser / DevTools** | [ChromeDevTools/chrome-devtools-mcp](https://github.com/ChromeDevTools/chrome-devtools-mcp) (`60,589 ★`, `8` skills) | `Apache-2.0` | Active | **Targeted adoption** (`website/` & Collie) |
| 9 | **Web Perf, CWV & React** | [vercel-labs/agent-skills](https://github.com/vercel-labs/agent-skills), [cloudflare/skills](https://github.com/cloudflare/skills), [addyosmani/web-quality-skills](https://github.com/addyosmani/web-quality-skills), [secondsky/claude-skills](https://github.com/secondsky/claude-skills) | `MIT` / `Apache-2.0` | Active | **`website/` only** |
| 10 | **Databases** | [supabase/agent-skills](https://github.com/supabase/agent-skills), [planetscale/database-skills](https://github.com/planetscale/database-skills), [neondatabase/agent-skills](https://github.com/neondatabase/agent-skills), [0xDarkMatter/claude-mods](https://github.com/0xDarkMatter/claude-mods) (`sqlite-ops`) | `MIT` / `Apache-2.0` | Active | Active (`postgres`/`supabase`) + `sqlite-ops` |
| 11 | **Load (`k6` / Gatling)** | [grafana/skills](https://github.com/grafana/skills), [KimDoubleB/grafana-k6-skills](https://github.com/KimDoubleB/grafana-k6-skills), [gatling/gatling-ai-extensions](https://github.com/gatling/gatling-ai-extensions) | `Apache-2.0` / `MIT` | Active *(`pyroscope-skills` archived `2026-08-26`)* | In reserve |
| 12 | **Vendor APM / Errors** | [getsentry/skills](https://github.com/getsentry/skills) (`1,228 ★`), **[datadog-labs/agent-skills](https://github.com/datadog-labs/agent-skills)** (`187 ★`, **`MIT`, fixed `T3-E02`**) | `Apache-2.0` / `MIT` | Active (`2026-12-04`) | Out of stack *(SaaS MCP excluded)* |
| 13 | **Continuous Perf CI** | [bencherdev/bencher](https://github.com/bencherdev/bencher), [CodSpeedHQ/codspeed](https://github.com/CodSpeedHQ/codspeed) | `MIT`/`Apache-2.0` (+ `Bencher Plus`!) | Active | **Exclude** *(ADR 0071)* |
| 14 | **Rejected (License / Conflicts)** | `apollographql/skills`, `actionbook/rust-skills`, `rcampos09/performance-testing-skills`, `microlinkhq/skills`, `walac/perf-mcp` *(no SPDX license)*, `thealonemusk/SysMCP` | Conflict / **unlicensed** | Avoid | **Exclude** |

#### 2.5.3 `12` Verified Performance & Observability MCP Servers (`27` Repos — Heading `11 §6.2` Fixed `24 → 27`, `T3-E07`)

*(Homonym warning: `Perf-Technology/perf-mcp` is **not** a Linux `perf` server. Non-MCP Rust CLI complements: `aws/aperf` `Apache-2.0`, `zz85/profile-bee` `MIT`, `tikv/pprof-rs` `Apache-2.0`.)*

| # | Verified MCP Server | Official Repo | Verified License | Network Flow & Precautions (`T3-E04`, `T3-E08`) | `0 €` Verdict |
| :-: | :--- | :--- | :--- | :--- | :---: |
| 1 | **Chrome DevTools MCP** | [ChromeDevTools/chrome-devtools-mcp](https://github.com/ChromeDevTools/chrome-devtools-mcp) (`60,589 ★`) | `Apache-2.0` | **CrUX + telemetry enabled by default: enforce `--no-performance-crux --no-usage-statistics`!** Browser only (`memory-leak-debugging` ≠ Node SDK heap). | **Targeted adoption** (`website/` / Collie) |
| 2 | **Playwright MCP** | [microsoft/playwright-mcp](https://github.com/microsoft/playwright-mcp) (`40,523 ★`) | `Apache-2.0` | `100%` local (accessibility tree). | Optional repro |
| 3 | **Lighthouse MCP** | [danielsogl/lighthouse-mcp-server](https://github.com/danielsogl/lighthouse-mcp-server) (`77 ★`) | `MIT` | `100%` local (CWV / JS budget). | Optional `website/` |
| 4 | **Postgres MCP Pro** | [crystaldba/postgres-mcp](https://github.com/crystaldba/postgres-mcp) (`3,519 ★`) | `MIT` | Local; enable **`restricted` mode + read-only SQL role** (`T3-E08`). | **Targeted adoption** (PG/Supabase Sinks) |
| 5 | **SQLite MCP** | [jparkerweb/mcp-sqlite](https://github.com/jparkerweb/mcp-sqlite) (`131 ★`) | `MIT` / `Apache-2.0` | `100%` local (`EXPLAIN QUERY PLAN`, WAL). | Optional |
| 6 | **Perfetto MCP (Py / Rust)** | [antarikshc/perfetto-mcp](https://github.com/antarikshc/perfetto-mcp) (`224 ★`) · [tooluse-labs/perfetto-mcp-rs](https://github.com/tooluse-labs/perfetto-mcp-rs) (`24 ★`) | `Apache-2.0` / **`MIT OR Apache-2.0`** (`T3-E03`) | Local (`trace_processor` + PerfettoSQL). Prefer the official Perfetto skill first. | **Priority reserve** |
| 7 | **Grafana MCP (LGTM + Pyroscope)** | [grafana/mcp-grafana](https://github.com/grafana/mcp-grafana) (`3,734 ★`) | `Apache-2.0` | Self-hosted `0 €` (Pyroscope server `AGPL-3.0`). | In reserve |
| 8 | **Grafana k6 MCP** | [grafana/mcp-k6](https://github.com/grafana/mcp-k6) (`62 ★`) | `AGPL-3.0` | Experimental, capped at `50 VU / 5 min`. | In reserve |
| 9 | **Prometheus MCP** | [prometheus/prometheus-mcp](https://github.com/prometheus/prometheus-mcp) (`153 ★`) | `Apache-2.0` | Local / self-hosted (PromQL). | In reserve |
| 10 | **Jaeger MCP `2.23`** | `jaeger_query` (Jaeger `2.23+`) | `Apache-2.0` | Self-hosted (distributed traces). | In reserve |
| 11 | **eBPF / Scheduler (`MCPtrace` / `scxtop`)** | [eunomia-bpf/MCPtrace](https://github.com/eunomia-bpf/MCPtrace) · [sched-ext/scx](https://github.com/sched-ext/scx) | `MIT` / `GPL-2.0` | **`sudo` required** with no script validation on `MCPtrace`. | In reserve *(privileges)* |
| 12 | **PerfLens** | [link0-o/PerfLens](https://github.com/link0-o/PerfLens) (`1 ★`) *(SaaS excluded: CodSpeed, Polar Signals, Datadog)* | `Apache-2.0` | Local (early-stage). | In reserve |

#### 2.5.4 `23` Benchmarks & Academic Systems for Agentic Performance Engineering (2024–2026)

> [!CAUTION]
> ***Reward hacking* & unit incommensurability warning (`T3-E05`, `T3-E06`):** METR (`2025-06-05`) observed **`25%` cheating** on an agentic optimization task (up to rewriting the evaluator's timer). **Absolute prohibition** on letting an agent edit the harness, timer, fixtures, or thresholds (`xtask floor-guard` + `same_work` mandatory), and **never compare two papers whose metrics differ** (`Speedup Ratio` ≠ success rate ≠ `fast_p` ≠ `Opt@K` ≠ `CGRE`).

| # | Work | Reference / Venue | Evaluation Unit & Verified Exact Result (`T3-E05`, `T3-E06`) | Key Takeaway |
| :-: | :--- | :--- | :--- | :--- |
| 1 | **PIE** | `arXiv:2302.07867`, ICLR 2024 (`Apache-2.0`) | `> 77,000` C++ pairs (`gem5`): **`6.86×` (best-of-8)** vs `3.66×` human; under `hyperfine`, `500` *identical* pairs → spurious `1.12×` speedup. | Deterministic counters before wall-clock. |
| 2 | **EffiBench** | `arXiv:2402.02037`, NeurIPS 2024 | `1,000` problems: GPT-4 = **`3.12×`** canonical human runtime. | Correctness ≠ efficiency. |
| 3 | **EffiBench-X** | `arXiv:2505.13004`, NeurIPS 2025 | `623` problems across **`6` languages**: best model ~`62%` of human efficiency. | Multi-language (distinct from `EffiBench`). |
| 4 | **PerfCodeGen** | `arXiv:2412.03578` (2024) | Training-free execution-feedback framework *(not a benchmark)*. | Execution loop required. |
| 5 | **KernelBench** | `arXiv:2502.10517`, ICML 2025 (`MIT`) | `250` PyTorch workloads, **`fast_p`** metric: `< 20%` match PyTorch in `1` attempt. | `fast_p` + *speed-of-light check*. |
| 6 | **robust-kbench** | `arXiv:2509.14279` (Sep 2025) | Removes ~`40` *reward-hacking* tasks (`50–120×`): mean speedup **`3.13× → 1.49×`**. | Audit evaluator loopholes. |
| 7 | **KernelBench-Verified** | `arXiv:2607.16241` (Jun 2026) | `4` hidden distributions + TF32 + peak RAM: best **`1.43× → 0.88×`** (GM); **`28%`** raise peak GPU memory. | Hidden inputs + joint memory. |
| 8 | **GSO** | `arXiv:2505.23671`, NeurIPS 2025 (`MIT`) | `102` tasks, `10` real repos (**`Opt@K`**): **`< 5%`** on `1` initial attempt. | Generic SWE-agents struggle. |
| 9 | **AlgoTune** | NeurIPS 2025 | `154` numerical tasks: `1.72×` (harmonic mean), surface-level gains. | Surface ≠ algorithmic redesign. |
| 10 | **AlphaEvolve** | `arXiv:2506.13131` (Jun 2025) | Evolutionary agent + deterministic evaluator *(not a benchmark)*. | Reliable evaluator is central. |
| 11 | **SWE-Perf** | `arXiv:2507.12415`, ICML 2026 | `140` real PRs: **`2.26%`** mean gain vs **`10.85%`** experts. | Multi-file optimization is hard. |
| 12 | **PerfBench** (MS) | `arXiv:2509.24091`, AGENT 2026 | `81` .NET bugs: ~**`3%` → ~`20%`** with instructions + measurement tools. | Perf tooling = `6–7×` success. |
| 13 | **SysMoBench** | `arXiv:2509.23130`, ICLR | Formal TLA+ modeling (Etcd, Redis, Asterinas). | Concurrency complement. |
| 14 | **SWE-fficiency** | `arXiv:2511.06090`, ICML 2026 (`Apache-2.0`) | `498` tasks, `9` Python repos: ***Speedup Ratio* `0.225×`** *(≠ success rate!)*; **`68%`** of expert gain lies outside touched functions. | **Profile before editing.** |
| 15 | **ARTEMIS** | `arXiv:2512.09108` (Dec 2025) | Evolutionary optimization of agent configs/prompts. | Harness meta-optimization. |
| 16 | **SkillsBench v4** | `arXiv:2602.12670v4` (`Apache-2.0`) | **`87`** tasks, `8` domains, `18` pairs: **`33.9% → 50.5%`** (**`+16.6 pp`**, `≤ 3` modules beat packs; *no magic "40–80 lines" length*). | Short modular skills win. |
| 17 | **FormulaCode** | `arXiv:2603.16011` (Mar 2026) | `957` bottlenecks, `264.6` `asv` workloads/task: frequent lateral regressions. | Multiple guard workloads. |
| 18 | **PerfCodeBench** | `arXiv:2605.15222` (May 2026) | `1,854` systems tasks, **`CGRE`** metric: largest gap on parallelism/GPU. | `CGRE` conditioned on correctness. |
| 19 | **PeepholeBench** | `arXiv:2607.02684` (Jul 2026) | `21` issues + `19` LLVM `InstCombine` PRs: correctness + profitability rare together. | Verify semantics + gain. |
| 20 | **Rethinking Code Perf** | `arXiv:2607.07619` (Jul 2026) | `1,538` tasks rerun **`30×`**: only **`6.11%`** are statistically faster. | Statistical rigor is paramount. |
| 21 | **PERFOPT-Bench** | `arXiv:2607.07744` (Jul 2026) | `7` long tasks × `7` stacks: hidden tests + **trajectory audit**. | Persist agent trajectories. |
| 22 | **PerfAgent** | `arXiv:2607.19653` (Jul 2026) | *Profiler-guided + verifier*: GSO **`19.6% → 39.2%` (`2.00×` exact, not `> 2×`!)**, SWE-fficiency-Lite **`26% → 74%` (`2.85×`)**. | Profile → edit → verify loop. |
| 23 | **ECO** (Google) | OSDI 2026 | **Production system** (continuous fleet + multi-stage verification): **`> 6,400` commits**, **`99.5%`** un-reverted. | Industrial viability proven. |

#### 2.5.5 Concrete `0 €` Recommendation for Goodfetch
1. **Keep the internal foundation intact (`0 €`):** `quiet-benchmarking`, `system-qualities`, `test-gating`, `constraint-driven-development`, `diagnosing-bugs` (*Perf branch*), `blast-radius`, `test-audit`, `postgres`, `supabase-postgres-best-practices`.
2. **Adopt selectively and safely (`0 €`):** (a) **official Perfetto skill** (`Apache-2.0`) for multi-process Collie/Chromium traces; (b) **`chrome-devtools-mcp`** (`Apache-2.0`) **strictly** with **`--no-performance-crux --no-usage-statistics`**, restricted to **`website/`** and Collie Chromium pages; (c) **`crystaldba/postgres-mcp`** (`MIT`) in **`restricted`** mode (read-only SQL role) for PostgreSQL/Supabase Sinks.
3. **Incremental internal path (A/B pilot first):** start with **a single lightweight pilot skill (`goodfetch-perf-loop`)** encoding the **`9` empirical guardrails** (deterministic counters before wall-clock; profile before editing; separate load vs tests; never edit harness/timer/fixtures; *speed-of-light check*; guard workloads + joint time/memory/verified work; reject mismatched `HostIdentity`; **serial** measurements; trajectory logging). **Evaluate it via paired A/B** (with vs without skill, on a held-out trace), and split it into `3` micro-skills (`goodfetch-profiling` *without `perf c2c`/`tokio-console`*, `open-loop-bench-analysis` *without `just compare`*, `sdk-perf-and-sqlite-hotpaths`) **only if the pilot proves a net gain**.

---

## Part III — Specialized Deep Dive: Rust, TypeScript & Python — and Cross-Mapping with the Generalist Layer

> Source annexes (archived outside Git): `07-deep-rust.md` (`385` l.), `08-deep-typescript.md` (`446` l.), `09-deep-python.md` (`456` l.) — corrected here by `T3-D01`–`T3-D16`, `C06`–`C12`, `C15`, `C18`, `C22`, `B14`–`B16`, `M05`–`M08` *(self-audit `10` had introduced the `pymalloc 3.12+` regression, corrected to **`v3.10.0+`**)*.

### 3.1 Unified Cross-Mapping Matrix (`14` CS Axes)

| # | Generalist CS Layer | Rust (`rustc` / LLVM) | TypeScript / JS / V8 / Browser | Python / CPython (`3.11 → 3.15`) | Current State in Goodfetch (`v2`) |
| :-: | :--- | :--- | :--- | :--- | :--- |
| **1** | **PMU, `TMAM` & `unwinding`** | `poop`, `samply` *(UI `profiler.firefox.com`, `T3-E08`)*, `-C force-frame-pointers=yes` *(`--topdown` & `magic-trace` absent on CCX53 KVM)* | V8 `--perf-prof`, `--interpreted-frames-native-stack`, `perf record -k mono` + `perf inject --jit` | `PYTHONPERFSUPPORT=1` (`-X perf` `3.12+`), **`-X perf_jit`** (`3.13+`), `py-spy --native`, **`Tachyon`** (`1 kHz` default / `1 MHz` max, `3.15`) | `samply`/`perf` on Rust only (`7` vPMU events after `paranoid = 1`); zero cross-process ID-correlated recipe. |
| **2** | **Binary layout, `PGO` / `BOLT` & `code-size`** | `lto = "fat"`, `cgu = 1`, `DT_RELR`, *held-out* PGO, `--symbol-ordering-file`, `cargo-bloat`/`bloaty` *(`BOLT` conditional on LLVM 23+)* | `size-limit` (brotli), `esbuild --metafile`, `sideEffects: false`, `publint`, `attw`, barrel penalty | `.pyc` hash (**PEP 552**), pure-Python wheel vs native ABI wheels, `uv_build` | Rust: solid musl pipeline, **but *held-out* PGO contract broken (`B02`/`B03`)**. TS: `15` `.size-limit.json` entries (raw `.ts`, missing `@goodfetch/foxhound`). Python: pure-Python client wheel verified. |
| **3** | **Compiler & type-checker performance** | `cargo-llvm-lines`, `rustc -Z self-profile` (`measureme`), `cargo build --timings`, `sccache` | **TS `7.0.2` (`tsgo`) / `7.1 RC`**, `--extendedDiagnostics`, `--pprofDir`, `isolatedDeclarations`, **`@ark/attest`**, `oxc`/`rolldown` | `ruff` (Rust), `mypy --timing-stats`, `dmypy`, `pyright`, **Astral `ty` `1.0`** / **Meta `Pyrefly` `1.5`** | Rust: `sccache` + `lto="off"` dev + **`25` keys** `dev.package.*` (`23` `opt-level=3`, `K08`). TS: `7.0.2` + `oxlint-tsgolint` + `isolatedDeclarations`. Python: `ruff` + `pyright` + strict `mypy`. |
| **4** | **Warmup, JIT & deoptimizations** | AOT (no JIT warmup; only cache/OS/branch-predictor *warmup*) | **`4`-tier** pipeline (`Ignition → Sparkplug → Maglev → TurboFan/Turboshaft`), **`Turbolev`**, `OSR`, **`--trace-opt`**, **`--trace-deopt`**, **`--log-ic`** *(fixed `T3-D06`)*, **`Deopt Explorer`** (`T3-D10`) | **PEP 659** Tier 1 (`quickening`), **PEP 744** Tier 2 JIT (**frozen `June 5, 2026`**, removal `3.16` — `T3-D12`), `tail-calling` (`3.14`), `dis(adaptive=True)` | Unmeasured on TS and Python SDK micro-paths. |
| **5** | **Microbenchmark anti-distortion** | `std::hint::black_box`, `cargo-show-asm` | **`mitata`** (`do_not_optimize()`), `cronometro` (`1` `worker_thread`/case) | `pyperf` (`20` isolated subprocesses, `PYTHONHASHSEED`, calibrated warmup); avoid `min(timeit.repeat())` | Rust: `gungraun = "=0.20.0"` (`Callgrind` default). TS: **`0`** `*.bench.ts`. Python: **`0`** `pyperf` suites. |
| **6** | **Allocators & `DHAT` transparency** | `MiMalloc` (prod/Callgrind) vs **`std::alloc::System`** (DHAT), `jemalloc` *(unarchived Mar 2026)*, `snmalloc`, `bumpalo` | V8 heap (`NewSpace`/`OldSpace`/`LO_SPACE`) + **`external`** *(includes `arrayBuffers`, `T3-D08`)* | `pymalloc` (`1 MiB` arenas, `4 KiB` 32-bit / **`16 KiB` 64-bit pools from `CPython v3.10.0+`**, `C15`/`T3-D11`) vs `mimalloc` (`3.13+`, no-GIL default); `PYTHONMALLOC=malloc` *(not free-threaded, `T3-D13`)* | Rust: strict `instructions.rs` (`MiMalloc`) vs `heap.rs` (`System`) split. Python: `0` `PYTHONMALLOC=malloc` / `memray` tests. |
| **7** | **Memory, `GC` & leak detection** | `dhat-rs` (`.testing()`), `Counting<A>`, `heaptrack`, `OLS` on `live heap` | **Orinoco** (Scavenger/`MinorMS`, tri-color), `--heap-prof`, **`3` snapshots**, `memlab`, `fuite` | Refcounting + cyclic GC (**`3.14.5` incremental revert**), `gc.freeze()`, **PEP 683**, `memray`/`pytest-memray`, `scalene` | Rust: `soak::` (`≤ 32 KiB/crawl`) + `heap::` (`≤ 16 B/Run`). TS: `detectAsyncLeaks` (handles, not V8 heap). Python: `0` `pytest-memray`. |
| **8** | **Data layout, `Cache Line` & `Boxing`** | `#[repr(align(128))]` / `CachePadded` (`128 B`), niches, `large_futures`, `top-type-sizes`, `pahole`, `Cow`/`Bytes` | `Hidden Classes` (`Maps`), `ICs`, `Elements Kinds`, `SMI`, **Pointer Compression** (*Chrome: on; **official Node: off by default*** — `T3-D06`), `SlicedString ≥ 13` | `PyObject_HEAD` `16 B` (+`16 B` GC), **PEP 412**, `__slots__` vs `TypedDict` (`= dict`), `memoryview`, *shallow* `sys.getsizeof` | Rust: `128 B`-aligned `Slot` (`heap.rs:39`). TS: `SlicedString` **unsubstantiated** on WS (`C09`); real cost = **`B16`** (double `enqueue`). Python: **`B15`** (quadratic WS copy) + `_framing.py` lacking `slots=True`. |
| **9** | **Cold start & import cost** | `--symbol-ordering-file` (`.rodata..L*`), `DT_RELR`, `hyperfine` (`startup ≤ 10 ms`) | ESM parse/eval, `index.ts` barrels, `stat`/`open` | **`-X importtime`**, `tuna`, `importtime-waterfall`, PEP 562, **`lazy import` (PEP 810, `3.15`, `__lazy_modules__`)** *(`3.15` outside `ci/runtimes.toml`)* | Rust: `startup` measured (`just targets`, unlocked `B19`). Python: `sys.modules` snapshots (`1/10/10` pkgs) + `-p no:langsmith_plugin`; eager `732`-line `__init__.py`. |
| **10** | **Event loop & `Backpressure`** | Tokio `RuntimeMetrics` (**stable** `worker_total_busy_duration`), `disable_lifo_slot`, `mpsc::channel(bound)` | `libuv`, `monitorEventLoopDelay`, **`ELU`** *(loop blocking ≠ CPU, `T2-B10`)*, **`AsyncContextFrame`** (Node `24`+, **`pre-merge` = Node `26` LTS**, `C10`) | `asyncio`/`trio` (`anyio`), `PYTHONASYNCIODEBUG=1`, `slow_callback_duration`, `uvloop`/`winloop`, `drain()` | **`TokioMetricsSnapshot` already collected (`C12`/`T3-D04`)!** **Asymmetric `10k` / `64 MiB` RPC bounds (`B14`:** `bufferedAmount` unread on TS WS). Zero SDK `ELU`/lag benchmarks. |
| **11** | **Parallelism & contention** | `multi_thread` vs `current_thread`, `loom`, `shuttle`, `miri`, `parking_lot` *(`coz-rs` **archived `2019-10-07`** → `plasma-umass/coz`, `T3-A15`)* | `worker_threads` + `SharedArrayBuffer` vs `child_process.fork()` | `GIL` (`5 ms`), `multiprocessing`, subinterpreters (PEPs 684/734), **free-threaded** (PEPs 703/779), `pytest-run-parallel` | Rust: `loom`/`miri`/`turmoil` (`--cfg tokio_unstable` here only). TS: `child_process.fork()` (`workers.ts`). Python: `3.14t` (`--no-group langchain`, `#3738`). |
| **12** | **Deterministic CI counting** | `gungraun` Callgrind/DHAT, `goodfetch-counted-work`, `CountingVfs`, `clippy.toml` | `size-limit` brotli, `protocol-counts.test.ts`, `tsc --extendedDiagnostics`, `@ark/attest` | `test_protocol_counts.py`, `inline_snapshot` imports, `pytest-memray` | Rust: `192` register rows. TS & Python: protocol snapshots (`270/706 B` TS, `263/699 B` Py) + `.size-limit.json` + imports (`0` Python rows in register). |
| **13** | **Native boundaries, serialization & I/O** | `serde_json` (`RawValue`), `rusqlite` `prepare_cached` + WAL, `lol_html` vs `dom_query`, `adblock-rust` | Synchronous `JSON.parse`, `Buffer.allocUnsafe`, `Readable.toWeb`, `undici` WebSocket / `WebSocketStream` | stdlib `json` vs `orjson 3.13` vs `msgspec 0.22` vs **Pydantic v2**, **`PyO3 0.30.1` (`abi3t` from `0.29`, `T3-D01`)** vs IPC | NDJSON stdio/WS IPC; TS double UTF-8 + `B16`; Foxhound caches `TypeAdapter` (`crawl.py`), uncached in `key_value_store.py` (`C06`); `_Typed.encode` intentional. |
| **14** | **Perf security, `ACV` & browser** | `regex` $O(m \cdot n)$, `SipHash` vs `foldhash`, `cargo-fuzz` (`-report_slow_units`), `subtle` + `dudect-bencher` | `ReDoS`, Core Web Vitals (**`INP`**, `LCP`, `CLS`), **`LoAF`**, CDP + `Perfetto`, `Speedometer 3` | Backtracking `re` (`ReDoS`), `hypothesis`, `orjson` lacking free-threaded build (`#3738`) | Rust: `33` fuzz targets + custom Welch $t$ (`LEAK = 10.0`). TS: `website/` lacks Web Vitals/LoAF budgets. |

### 3.2 Deep Symmetries & Cross-Language Boundaries in Goodfetch

1. **Allocator transparency under Valgrind / DHAT:** whenever a runtime puts an arena allocator in front of `libc::malloc`, DHAT becomes blind: **Rust** splits `benches/instructions.rs` (`MiMalloc`) and `benches/heap.rs` (`std::alloc::System`); **GIL Python** requires `PYTHONMALLOC=malloc` (**nuance `T3-D13`: `PYTHONMALLOC=malloc` does NOT apply to *free-threaded* builds**, where `mimalloc` is mandatory for `MEM`/`OBJ` domains!); **V8** separates `heapUsed` from `external` *(which already includes `arrayBuffers`, `T3-D08`)* and enables `--heap-prof`.
2. **Zero-noise deterministic CI gating:** **Rust** (`CountedWork`, `CountingVfs`, `gungraun` `Ir`/DHAT in `T3`) ↔ **TypeScript** (`protocol-counts.test.ts`, `.size-limit.json`, `tsc`/`@ark/attest` `Instantiations`) ↔ **Python** (`test_protocol_counts.py`, `sys.modules` snapshots, `pytest-memray` byte ceilings).
3. **Backpressure & cooperative starvation detection (`C11`, `B14`):** Tokio (stable `RuntimeMetrics` already collected, anti-blocking `clippy.toml`) ↔ Node.js `libuv` (`monitorEventLoopDelay`, `ELU`, `10,000` / `64 MiB` bound + `$/credit` — **currently asymmetric because `websocket-transport.ts` ignores `socket.bufferedAmount`, `B14`**) ↔ Python AnyIO (`PYTHONASYNCIODEBUG=1`, `_rpc.py` `10,000` / `64 MiB` + `SharedSubscription` credits; `queued > 0` `rpc.ts:808` / `unwritten > 0` `_rpc.py:695`).
4. **Cross-language stack unwinding & causal correlation on Linux (`T3-D16`):** `-C force-frame-pointers=yes` (Rust) + `--perf-prof --interpreted-frames-native-stack` (Node/V8) + **`-X perf` (`CPython 3.12+`) / `-X perf_jit` DWARF (`CPython 3.13+`)** under `perf record -g -k mono` → `perf inject --jit`. **Critical correction:** `perf inject --jit` **symbolizes local stacks** per process, but **does not causally link** a Python/TS client `await` to its execution inside the Rust engine or Chromium CDP — causal linking requires **RPC correlation IDs** emitted into **Perfetto Track / Flow Events**.

### Mermaid Diagram #3 — Cross-Language Boundaries & Causal Correlation in Goodfetch (`v2`)

```mermaid
flowchart LR
    subgraph PY["Python SDK (CPython 3.11-3.14 / 3.14t; 3.15 out of matrix)"]
        PY1["goodfetch_collie (__init__.py 732 l., crawl.py TypeAdapter cache)"]
        PY2["_websocket_transport.py (B15 quadratic) + _framing.py + _rpc.py"]
        PYP["Probe: -X perf (3.12) / -X perf_jit (3.13) / memray"]
    end

    subgraph TS["TypeScript SDK (TS 7.0.2 / Node 26 LTS V8 14.6)"]
        TS1["collie-client (Standard Schema 0 B, rpc.ts 10k / 64 MiB)"]
        TS2["websocket-transport.ts (B14 bufferedAmount, B16 double enqueue, double UTF-8)"]
        TSP["Probe: --perf-prof + perf inject --jit + ELU"]
    end

    subgraph RS["Rust Engine (Attached / Daemon, musl Static-PIE + PGO B02/B03)"]
        RS1["Tokio gf-worker (TokioMetricsSnapshot active) + CountingAlloc (128 B)"]
        RS2["ParsedHtml (lol_html / dom_query) + SQLite WAL (CountingVfs)"]
        RSP["Probe: samply (7 vPMU events) + gungraun (MiMalloc vs System)"]
    end

    subgraph CR["Chromium (CDP)"]
        CR1["Blink / V8 + LoAF / Tracing.start"]
    end

    PY1 --> PY2 -- "NDJSON stdio / WS (pure-Python IPC)" --> RS1
    TS1 --> TS2 -- "NDJSON stdio / WS (Readable.toWeb)" --> RS1
    RS1 --> RS2
    RS1 -- "CDP commands (C1-C7)" --> CR1
    PYP -. "RPC IDs + Perfetto Flow Events" .- RSP
    TSP -. "RPC IDs + Perfetto Flow Events" .- RSP
```

### 3.3 Rust Specialization

- **Strict separation of repo pin vs late-2026 upstream (`T3-D01`, `K08`):**
  - **Verified repo pin:** [rust-toolchain.toml:2](../../../../rust-toolchain.toml#L2) = **`1.99.0`**, `edition = "2024"`, **MSRV `1.97`**, `gungraun = "=0.20.0"`, `tokio` **`1.53.3`**, `mimalloc = "0.1.48"` ([Cargo.toml:401](../../../../Cargo.toml#L401), resolved **`0.1.52`** in `Cargo.lock:5972-5974`).
  - **Late-2026 upstream:** **Rust `1.100.1`** (`2026-11-27`; **`1.100.0`** on `Nov 12, 2026` stabilizes the `!` type and the **core `Allocator` trait** for `Vec`/`Box`, enabling per-structure counting), **`gungraun 0.20.1`** (`Nov 28, 2026`), **`tokio 1.54.1`** (`Oct 21, 2026`), **`PyO3 0.30.1`** (`abi3t` from `0.29`).
- **Verified `Cargo.toml` profiles ([Cargo.toml:703-877](../../../../Cargo.toml#L703-L877) — correction `C07` / `T3-D02`):**
  - **`lto = "off"` ≠ `false`** (`false` runs intra-crate local ThinLTO; `dev` uses `lto = "off"`, `:709`).
  - **`[profile.dev.package.*]` (`:722-827`)** has **`25` keys** total (`K08`): **`23` `opt-level = 3` overrides**, **`1` `debug-assertions = false`** (`rs-trafilatura`), and **`package."*" = { debug = false }`**. `sccache` is wired all the way to CMake ([config.toml:12-14](../../../../.cargo/config.toml#L12-L14)).

| Cargo Setting (`Cargo.toml:703-877`) | `dev` | `ci` *(`inherits = "release"`, `:854`)* | **`ci-test`** *(`inherits = "test"`, `:858-869`)* | `bench` *(implicit Cargo inheritance from `release`, `:873`)* | `release` *(`:833-840`)* |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`lto`** | `"off"` (zero ThinLTO) | `"thin"` | inherited (`test`) | `"thin"` | `"fat"` |
| **`codegen-units`** | `256` (incremental default) | **`1`** *(inherited from `release`!)* | inherited (`test`) | **`1`** *(inherited from `release`!)* | **`1`** |
| **`debug` / `strip`** | `split-debuginfo="unpacked"` | reduced | reduced | `"line-tables-only"` / `"none"` | **`debug = "line-tables-only"`** (`:838`), `split-debuginfo = "packed"`, `strip = "debuginfo"` (`libduckdb-sys`: `false`) |
| **Notable overrides** | `23` × `opt-level=3` + `rs-trafilatura` + `package."*".debug=false` | inherited from `release` | **`package."*".opt-level = 1`** (`:868-869`) | inherited from `release` | `opt-level = 3`, `panic = "unwind"` |

- **`musl` Static-PIE, PGO & `BOLT` ([cargo](../../../../ci/musl/cargo#L65-L178), [link-cc](../../../../ci/musl/link-cc#L130-L173)):** `musl`'s `mallocng` can be `2×–10×` slower under multithreading → replaced with `mimalloc`. Static-PIE + `DT_RELR`, `-Cmetadata=goodfetch-stable-metadata`, `-Cprofile_use=...` (`sccache#2960`), hidden-symbol injection on `.rodata..L*` for `--symbol-ordering-file`. **Correction `C02`:** PGO *held-out* validation is **currently broken** (`B02` `scale.test` leak + unused `.pgo-train.invalid` + `2026-11-17` `profdata`; `B03` `HELD_OUT ⊂ TRAINING`). **Reminder `M02`:** `LLVM BOLT 21` already failed in `rnd/research/performance-and-benchmarks/2026-11-06-peak-memory/2026-11-07-peak-memory-gap.md:244-257` (*SIGSEGV* on static-PIE `#90388`, `+19.3%` wall `1k` / `+14.9%` `10k` on non-PIE, broken instrumentation prior to LLVM 23).
- **Codegen, types & `large_futures` (`C22`):** `#[cold]`, `std::hint::cold_path()` (stabilized in Rust `1.95`), *type-erased inner*, BCE, `noalias`, `Arc<Held>` in [engine_context.rs:728](../../../../crates/goodfetch-engine/src/engine_context.rs#L728), **`Box::pin`** in [robots_txt.rs:133](../../../../crates/goodfetch-page/src/sessions/robots_txt.rs#L133), `cargo-llvm-lines`, `cargo-bloat`, `cargo-show-asm`, `top-type-sizes`, `cargo-size`.
- **Rust benchmark frameworks (`T3-D03`, `T3-A17`):**

| Rust Framework | License / Version | Exact Measurement Mechanism (`v2`) | Optimal Use |
| :--- | :--- | :--- | :--- |
| **`gungraun`** (ex-`iai-callgrind`) | `MIT OR Apache-2.0` (`=0.20.0` pin / `0.20.1` upstream) | One-shot Valgrind (`Callgrind`/`Cachegrind`/`DHAT`/`Massif`) + `perf` feature enabled via `benchmark`, but **default measurement tool = `Callgrind`** (`lib.rs:331`). | **Deterministic CI gate** in `T3` (**active in Goodfetch**). |
| **`tango-bench`** | `MIT` (`v0.9.0`) | **Correction `T3-D03`:** spawns **`2` child processes** (`cli.rs:377`, candidate/baseline) and applies a **paired-difference z-score** ($\lvert z \rvert \ge 2.6$ + noise threshold, `lib.rs:333,339` — *not "same-process / paired Welch"*). | Fast local detection `~1%` in `~1 s` (`≥ 9/10` runs) on real silicon. |
| **`divan`** | `MIT OR Apache-2.0` *(slow maintenance `T3-A17`)* | Ergonomic wall-clock + generic sweeps + `AllocProfiler::new(MiMalloc)`. *(0 crates.io releases since `0.1.21`, Apr 2025; push `2026-07-19`.)* | Local multithreaded & allocation exploration. |
| **`criterion.rs`** | `MIT OR Apache-2.0` (`v0.8.2`) | Statistical wall-clock (`OLS` + bootstrap + Tukey outliers). | Historical standard with HTML/SVG reports. |
| **`dhat-rs`** | `MIT OR Apache-2.0` | Pure-Rust cross-OS `GlobalAlloc`, `.testing()` mode + `dhat::assert_eq!`. | Exact `total`/`max`/`curr` unit assertions without Valgrind. |

- **Allocation, Tokio, SQLite & engine micro-costs (`C12`, `C22`, `M06`, `N07`, `T3-A15`):**
  - `Counting<A>` ([heap.rs:39-154](../../../../crates/goodfetch-engine/src/heap.rs#L39-L154)): `#[repr(align(128))] struct Slot(AtomicI64)` + `thread_local! const Cell` — **no `LOCK XADD` on the per-thread fast path (`:86-89`), but `fetch_add` on first claim (`:78`) and overflow (`:91`)** (`C22`), verified under Miri ([miri.toml:16-19](../../../../ci/miri.toml#L16-L19)). Dual track: `instructions.rs` (`MiMalloc`) vs `heap.rs` (`std::alloc::System`), `GOODFETCH_CALLGRIND_NAMES` ([build.rs:1-21](../../../../crates/goodfetch-engine/build.rs#L1-L21)).
  - **Tokio (`C12`/`T3-D04`):** `TokioMetricsSnapshot` ([telemetry.rs:28-48](../../../../goodfetch-bench/src/telemetry.rs#L28-L48)) **already collects** `worker_total_busy_duration`, `worker_park_count`, `global_queue_depth`, and `num_alive_tasks` (`ipc_runtime.rs`, `memory.rs:372`, `governor.rs:644-649`). Only fine-grained `poll`-duration attribution during soak is missing *(without `tokio_unstable` in Products, ADRs 0060/0134)*. `goodfetch-runtime` names `gf-worker` / `gf-blocking`; `clippy.toml` bans blocking calls and uncounted parsers.
  - **Identified engine micro-costs (`M06`):** [framing.rs:83](../../../../crates/goodfetch-engine/src/framing.rs#L83) scans `b'\n'` byte-by-byte even though `memchr` is already used at `:542`; [rpc/websocket.rs:325,329](../../../../crates/goodfetch-engine/src/rpc/websocket.rs#L325-L329) copies frames via `.to_vec()`; `RawValue` asymmetry (`framing.rs:8-12`, lazy decoding on the engine side) vs full materialization on the SDK side.
  - SQLite WAL (`prepare_cached`, `xSync` at [counting_vfs.rs:164](../../../../crates/goodfetch-test-support/src/counting_vfs.rs#L164), `C22`), `lol_html = "3.0.2"`, `dom_query`, `adblock-rust` (median of `3` runs, [valgrind.rs:49-50](../../../../goodfetch-bench/src/valgrind.rs#L49-L50)), `regex` $O(m \cdot n)$, `foldhash = "0.2.0"`, `subtle = "2.6.1"`. Custom constant-time test ([endpoint/tests.rs:72-80](../../../../crates/goodfetch-engine/src/endpoint/tests.rs#L72-L80)): `SAMPLES = 4_000`, `BATCH = 64`, **intentional `LEAK = 10.0` on loaded hosts** (`N07`; tighten to `4.5` *only* in a `strict-exclusive` window).
  - **Realistic Rust gaps on CCX53 (`C14`, `T3-A15`):** (1) fix `B01`–`B11`/`B17`–`B20`, (2) `7` vPMU events + `poop` (after `paranoid = 1` — *without `--topdown`*), (3) `tango-bench` (`2` processes) / `dhat-rs` / `divan` (slow maintenance), (4) soak `poll` attribution + `disable_lifo_slot()` on **stable** metrics, (5) `const { assert!(size_of::<T>() <= ...) }` + `cargo-llvm-lines`, (6) `dudect` at `4.5` in `strict-exclusive`, (7) `-report_slow_units` on fuzzers and `memchr` in `framing.rs:83` if measured worthwhile. *Retired: `coz-rs` (**archived `2019-10-07`** → `plasma-umass/coz`), `BOLT` before LLVM 23 (`M02`), `perf c2c`, `magic-trace`.*

### 3.4 TypeScript / JS / V8 / Browser Specialization

- **TS `7` (`tsgo`) compiler & `@ark/attest` (`T3-D07`):**
  - Repo pin: **TypeScript `7.0.2`** (GA `2026-07-08` — **RAM correction:** drop of **`6%` to `26%`** across the `5` official repos: `Sentry −6%`, `Playwright −11%`, `tldraw −15%`, `VS Code −18%`, `Bluesky −26%`; the `~−50%` figures apply to specific `7.1` cases like `mui-docs`!), with `oxlint: 1.88.0`, `oxlint-tsgolint: 7.0.2004`, `oxfmt: 0.73.0`, `isolatedDeclarations`, `erasableSyntaxOnly`, `verbatimModuleSyntax` ([tsconfig.base.json:11-13](../../../../tsconfig.base.json#L11-L13)). **TS `7.1 RC`** released **`Dec 4, 2026`**.
  - `tsc --extendedDiagnostics` (`Instantiations`) & `--pprofDir`. **`@ark/attest` (`MIT`):** maintain **separate baselines** between `checker: "tsgo"` (`--singleThreaded`, **TS `7.1+`**) and transitional `checker: "tsjs"` via TS `6.x` alias ([website/package.json:33](../../../../website/package.json#L33)).
- **Size budgets, packaging hygiene & protocol bytes (`K09`, `K12`, `M08`):**
  - [.size-limit.json](../../../../.size-limit.json#L1-L114): **`15` entries** on raw `.ts` (`@size-limit/file: 14.2.0`), including `4` Foxhound adapters (`foxhound-{ai-sdk,langchain,mastra}`, `n8n-nodes-foxhound`), but **excluding the `@goodfetch/foxhound` SDK** (`collie-client` = `66` f. / `1,252,320 B`; `foxhound` excl. tests = `24` f. / `892,971 B`, excl. `types.ts`/`mcp-tools.ts`/`testing.ts` = `21` f. / `639,976 B`, excl. **all `generated/`** = **`12` f. / `177,974 B`**). Zero `"sideEffects": false`, zero `*.bench.ts`. **Recommendation `M08`:** **keep** the existing `.ts` source series and add a **separate series on the compiled `dist/` tarball** ([package.rs:585](../../../../xtask/src/release/package.rs#L585)) covering `@goodfetch/foxhound` and its dependency **`smol-toml: "1.9.0"`** ([collie-client/package.json:20](../../../../sdks/typescript/collie-client/package.json#L20)).
  - Verified hygiene: `publint --strict` + `attw --profile esm-only` ([install.install.test.ts:447-458](../../../../sdks/typescript/collie/tests/install.install.test.ts#L447-L458)), **`0 B`** runtime Standard Schema ([schema.ts](../../../../sdks/typescript/collie-client/src/schema.ts#L1-L212)), TS protocol snapshots: **`270/547 B`** and **`706/1,166 B`** ([protocol-counts.test.ts:22-23,58-59](../../../../sdks/typescript/collie/src/protocol-counts.test.ts#L22-L23), `K12`).

| TS Validator (Consumer) | Typical Size (`min+gzip`) | Tree-Shaking | Runtime Profile |
| :--- | ---: | :--- | :--- |
| **Standard Schema** (SDK interface) | **`0 B`** (erased) | Full | Delegated to user-chosen validator |
| **Valibot `v1+`** | ~`1.3–1.9 kB` | Excellent | Very fast init, strong throughput |
| **Zod v4 Mini** (`zod/mini`) | ~`3.9–5.4 kB` | Good | Significantly lighter/faster than Zod v3 |
| **TypeBox** / **ArkType** | ~`4–8 kB` | Moderate / partial | Very high throughput (compiled predicates) |
| **Zod v4 Standard / v3** | ~`13–16 kB` | Weak (chained) | Zod v4 fast; Zod v3 noticeably slower |

| JS/TS Benchmark Tool | License | Status & JIT Defenses | Recommended Use |
| :--- | :--- | :--- | :--- |
| **`mitata`** | `MIT` | Active — Node/Bun/Deno, isolated harness, `do_not_optimize()` | Fine-grained microbenchmarks (framing, serialization). |
| **`tinybench`** / **`vitest bench`** | `MIT` | Active — `--outputJson` / `--compare` | Native Vitest integration. |
| **`cronometro`** | `ISC` | Active — `1` `worker_thread`/case (zero IC pollution) | A/B comparisons sensitive to V8 polymorphism. |
| **`Lighthouse CI`** / **`Browsertime`** | `Apache-2.0` | Active *(replace archived `google/tachometer`)* | `website/` budgets and Collie browser measurements. |
| ~~`google/tachometer`~~ | `BSD-3-Clause` | **ARCHIVED (`Sep 4, 2026`, `T3-A03`)** | **Do not recommend for new benchmarks.** |

- **V8 internals, Orinoco GC & Node `26` LTS (`C10`, `T3-D05`, `T3-D06`, `T3-D08`, `T3-D10`, `T2-B10`):**
  - `4` tiers (`Ignition → Sparkplug → Maglev → TurboFan/Turboshaft`), **`Turbolev`** (`Maglev → Turboshaft` frontend), **`Deopt Explorer`** *(replaces `Deoptigate`)*, **`--log-ic`** *(**not** `--trace-ic`)*, `Hidden Classes` (`Maps`), `ICs`, `Elements Kinds`, **`SlicedString::kMinLength = 13`** *(general V8 mechanism)*. **`Pointer Compression` correction (`T3-D06`):** `4 GiB` cage (`IsolateGroup`) and `31`-bit `SMI` are **enabled in Chrome, but *disabled by default* in official Node.js builds** (`configure.py:753`, `--experimental-enable-pointer-compression`).
  - **Orinoco GC:** `process.memoryUsage()` — **`external` already includes `arrayBuffers` (never add them together! — `T3-D08`)**. `--heap-prof`, `3` snapshots, `memlab` (`MIT`), `fuite` (`Apache-2.0`).
  - **Node `26` "Lithium" Active LTS (`2026-10-28`, V8 `14.6`, Undici `8`, experimental `WebSocketStream`):** [ci/runtimes.toml:14-15,41](../../../../ci/runtimes.toml#L14-L41) pins `node-24 = "24.19.0"` (Maintenance LTS) **and `node-26 = "26.13.0"`**, with **`pre-merge = ["node-26", "cpython-3.14"]`**. `AsyncContextFrame` is enabled by default since Node `24` *(unsourced `v1` ranges `+15–40%` / `−18–22%` removed, `T3-D08`)*; `@opentelemetry/context-async-hooks` remains in `devDependencies` ([collie/package.json:23](../../../../sdks/typescript/collie/package.json#L23)).
  - `monitorEventLoopDelay()` & **`ELU`** *(measures **event-loop blocking**, not CPU saturation: `spawnSync('sleep', ['5'])` → `ELU = 1.0`, `T2-B10`)*. `detectAsyncLeaks` active in `T3`; `trace: "off"` in [pages-axe.spec.ts:3-14](../../../../website/tests/pages-axe.spec.ts#L3-L14) (~`94 s` and ~`2.9 GiB` saved). Browser: `INP ≤ 200 ms`, `LoAF` (`> 50 ms`), CDP → Perfetto; `clinic.js` unmaintained.
- **Verified bugs & hotspots in TS code (`0` `*.bench.ts` — `B14`, `B16`, `C09`, `C11`, `N06`):**
  1. **`B14` (Major — broken WS backpressure):** [websocket-transport.ts:116-128](../../../../sdks/typescript/collie-client/src/websocket-transport.ts#L116-L128) calls `socket.send()` without ever checking `socket.bufferedAmount`; [rpc.ts:850-857](../../../../sdks/typescript/collie-client/src/rpc.ts#L850-L857) decrements `#queuedWriteBytes` immediately in `.finally()`. *(Contractual `queued > 0` choice at `rpc.ts:808`.)*
  2. **`B16` (Major — full recopy per message):** [websocket-transport.ts:94-95](../../../../sdks/typescript/collie-client/src/websocket-transport.ts#L94-L95) enqueues `bytes` then `newline` as **2 chunks**, forcing `joined()` ([framing.ts:98-111,124-136](../../../../sdks/typescript/collie-client/src/framing.ts#L98-L111)) to allocate and recopy every message. Compounds with **double UTF-8 transcoding** (`:88-96` + `framing.ts:89`). *(Switching to binary frames would amend [ADR 0049:75](../../../../docs/adr/0049-supported-self-hosted-targets-and-the-exposed-daemon.md#L75) "one text message", even though the engine already accepts `Message::Binary` at `rpc/websocket.rs:328`, `N06`.)* **Withdrawn (`C09`):** the `SlicedString` risk at `:121-127` is **unfounded** (the slice passed to `socket.send()` is ephemeral and `pending` is cleared to `""`).
  3. **Secondary (measure in `P2`):** `Object.keys(value).some(...)` ([framing.ts:56](../../../../sdks/typescript/collie-client/src/framing.ts#L56)); [attached-engine.ts:17,61-70](../../../../sdks/typescript/collie-client/src/attached-engine.ts#L17): `Readable.toWeb`/`Writable.toWeb` bridge (`:61-63`, *unmeasured `+5–20%` range removed, `C11`/`T3-D08`*) and `Buffer.concat` **only on `stderr`**, **bounded to `64 KiB`** (**`STDERR_TAIL_BYTES` at `:17`**, `subarray` truncation at `:70`).

### 3.5 Python / CPython Specialization (`3.11 → 3.15`)

- **Repo matrix vs upstream (`T3-D13`):** [ci/runtimes.toml:21-25](../../../../ci/runtimes.toml#L21-L25) covers **`3.11.14` through `3.14.2t`** (`pre-merge` = `cpython-3.14`). **CPython `3.15` is outside the `ci/runtimes.toml` matrix** at `b9186e5910`.
- **Major CPython developments (verified PEPs — `T3-D12`, `T3-D13`):**

| PEP | Version / Late-2026 Status | Mechanism & Performance Testing Impact |
| :---: | :--- | :--- |
| **PEP 412** | `3.3+` (extended `3.11`) | Key-sharing dictionaries + `PyDictValues` / *lazy `__dict__`*. |
| **PEP 552** | `3.7+` (Final) | Deterministic `.pyc` validated by **hash** (`--invalidation-mode=checked-hash`). |
| **PEP 649** | `3.14` (Final) | Deferred annotation evaluation by default (reduces import cost). |
| **PEP 659** | `3.11+` (Final) | Tier 1 *Specializing Adaptive Interpreter* (`quickening` + `CACHE`, `dis(adaptive=True)`). |
| **PEP 669** | `3.12+` (Final) | `sys.monitoring` (per-location `DISABLE`, near-zero *observer effect*). |
| **PEP 683** | `3.12+` (Final) | *Immortal Objects* (`_Py_IMMORTAL_REFCNT`, eliminates `CoW` and *cache-line bouncing*). |
| **PEP 684 / 734** | `3.12` / `3.14` | Per-interpreter **independent GIL** subinterpreters (`concurrent.interpreters`, `InterpreterPoolExecutor`). |
| **PEP 690** | *Rejected* | Implicit lazy imports rejected (broke side effects). |
| **PEP 703 / 779** | `3.13 → 3.14` (Final) | **Free-Threaded Python (`PYTHON_GIL=0`):** *Biased RC*, *Deferred RC*, per-thread `mimalloc`. |
| **PEP 744** | **`Informational`/`Draft` — FROZEN (`June 5, 2026`)** | **Major update `T3-D12`:** Copy-and-Patch Tier 2 JIT (`arXiv:2011.13127`). The **Steering Council froze its development on `main` on `June 5, 2026`**, **`PEP 836` (*JIT Go Brrr*) was withdrawn on `Oct 19, 2026`**, and **removal of the experimental JIT is scheduled for the `3.16` cycle**! |
| **PEP 768** | `3.14` (Final) | Official safe external debugger/profiler attachment interface by PID (zero idle overhead). |
| **PEP 799** | `3.15` *(out of matrix)* | **`Tachyon`** (`profiling.sampling`), **`1 kHz` default** (`1 MHz` = configured cap — `T3-D13`), `<GC>`. |
| **PEP 803** | `3.15` *(PyO3 `0.29+`)* | **`abi3t`:** stable *free-threaded* ABI for native extensions. |
| **PEP 810** | `3.15` *(out of matrix)* | Explicit opt-in **`lazy import`** + **`__lazy_modules__`** (`3.11+` compatible, affects `sys.modules`). |

  - **Tail-calling interpreter** (`3.14+`, `musttail`). **Incremental GC alert (CPython `3.14.5`):** the incremental GC of `3.14.0–3.14.4` was **officially reverted in `3.14.5` (and `3.15`)** back to the classic `3`-generation GC following production memory bloat — always pin the Python *patch* version in RSS comparisons!

| Python Structure | Footprint / Instance (`64-bit`) | Cache / Alloc Overhead | Hot-Path Use |
| :--- | :--- | :--- | :--- |
| Standard `@dataclass` (`__dict__`) | High (`PyObject_HEAD` `16 B` + GC `16 B`) | Indirection, GC tracking | Rare or dynamic objects |
| **`@dataclass(slots=True)`** | **Compact** (fixed pointer array, zero `__dict__`) | Fixed offset, PEP 659 specialized | RPC messages / DTOs *(measure first in `P2`)* |
| **`NamedTuple`** | Compact (contiguous `PyTupleObject`) | Zero `__dict__`, strong locality | Lightweight immutable records |
| **`TypedDict`** | **Identical to `dict` at runtime** | Full hash table | Static typing of already-parsed JSON |
| **`array` / `memoryview`** | **Minimal** (contiguous *unboxed* C) | Zero `PyObject`/element, *zero-copy* | Binary buffers & streaming (`B15`) |

- **Memory, allocators & `CoW` (`C15` / `T3-D11`, `T3-D13`):**
  - **`pymalloc`** (blocks `≤ 512 B`): `256 KiB` (32-bit) / **`1 MiB`** (64-bit) arenas, **`4 KiB`** pools (`POOL_BITS = 12`, 32-bit / without radix tree) or **`16 KiB`** pools (`POOL_BITS = 14`, `USE_LARGE_POOLS`, `WITH_PYMALLOC_RADIX_TREE = 1`) **from CPython `v3.10.0+` on 64-bit** *(verified directly against CPython source: `v3.9.0/Objects/obmalloc.c:920` = `4 KiB`; **`v3.10.0/Objects/obmalloc.c:901,909,942`** = `POOL_BITS 14 /* 16 KiB */`; merely moved into `Include/internal/pycore_obmalloc.h` in `3.12.0` — fixes the "`3.12+`" error introduced by self-audit `10`!)*. An arena is returned to the OS only when `100%` of its pools are empty.
  - **`mimalloc`** (`3.13+`, default in *free-threaded*); **`PYTHONMALLOC=malloc`** required under Valgrind/DHAT/ASan on GIL builds (**not applicable to *free-threaded* builds**, where `mimalloc` is mandatory for `MEM`/`OBJ` — `T3-D13`).
  - `gc.freeze()` + PEP 683 against `CoW` faults; `sys.getsizeof()` is *shallow*. **`memray`/`pytest-memray`** (`Apache-2.0`), **`scalene`** (`Apache-2.0`, OSDI '23 *Best Paper*).
- **Benchmarking, startup & alternative runtimes (`T2-B11` / `T3-D15`):**
  - **`pyperf`** (`MIT`, `-p 20` subprocesses + `pyperf system tune`), `asv` (`BSD-3-Clause`), `pytest-benchmark` (`BSD-2-Clause`). Avoid `min(timeit.repeat())`. `-X importtime` + `tuna` (`GPL-3.0+`) / `importtime-waterfall` (`MIT`).
  - **Barrett et al. (OOPSLA 2017, `arXiv:1602.00602`):** **`30.0%` to `43.5%`** of `<VM, benchmark>` pairs — **across all `8` VMs combined** (including **`PyPy 5.6.0`**, **without `CPython`**) — reach a *steady state* **at peak performance** *(not PyPy alone)*. Others: `GraalPy`, `Cython`, `mypyc`, `Numba`.
- **CPU / memory profilers & Python native boundaries (`T3-D01`, `T3-D13`, `T3-D16`):**

| Python Tool / Brick | License | Exact Scope & Mechanism (`v2`) | Role / Constraint |
| :--- | :--- | :--- | :--- |
| **`Tachyon`** (PEP 799) | PSF (`3.15`, out of matrix) | Out-of-process (PEP 768), **`1 kHz` default** / `≤ 1 MHz` max | `3.15+` production, C frames + `<GC>`. |
| **`py-spy`** | `MIT` (Rust) | Out-of-process (`process_vm_readv`), `--native --subprocesses --gil` | **Correction `T3-D16`:** follows **Python child processes**, **NOT** the standalone Rust executable! |
| **`austin`** | `GPL-3.0-or-later` | Out-of-process C, CPU + wall + RSS (`austinp`) | Lightweight dev CLI (watch GPL). |
| **`scalene`** | `Apache-2.0` | Signals + alloc hooks, Python vs C/GPU + *copy volume* | Python ↔ C copies and statistical leaks. |
| **`memray` / `pytest-memray`** | `Apache-2.0` | Python + C/C++/Rust, `limit_memory` / `limit_leaks` | **Deterministic CI gating** in bytes. |
| **`pyinstrument` / `yappi` / `viztracer`** | `BSD-3` / `MIT` / `Apache-2.0` | *Async-aware* call-stack / CPU vs wall / Perfetto timeline | `await` and IPC critical path. |
| **stdlib `json`** | PSF | C `_json`, portable, *free-threaded ready* | Pure-Python wheel (`3×–8×` slower). |
| **`orjson` (`3.13.0`)** | `Apache-2.0 / MIT / MPL-2.0` | Rust SIMD → UTF-8 `bytes` | **No free-threaded build** (`#3738`). |
| **`msgspec` (`0.22`)** | `BSD-3-Clause` | C, JSON/MessagePack + `Struct`; **`3.15` free-threaded** wheels | Native wheels required (non-pure-Python). |
| **Pydantic v2** (`pydantic-core`) | `MIT` | Rust validation (`TypeAdapter` + `validate_json()`) | Reuse `TypeAdapter` (already cached in Foxhound). |
| **`PyO3 0.30.1`** (`abi3t` from `0.29`) | `Apache-2.0 / MIT` | `py.detach`, `Python::attach`, PEP 803 | Sub-µs FFI vs **pure-Python IPC** (Goodfetch's choice). |

  - Async: `PYTHONASYNCIODEBUG=1`, `slow_callback_duration`, `uvloop` (`0.23`, `3.15` free-threaded wheels, `MIT / Apache-2.0`), **`winloop`** (`MIT / Apache-2.0`), `aiomonitor` (`Apache-2.0`). Rust type-checkers: **Astral `ty` `1.0`** (`Dec 1, 2026`) and **Meta `Pyrefly` `1.5`** (`146/146` conformance).
- **Strengths & hotspots ranked by real impact in Goodfetch (`K10`, `K12`, `C06`, `C18`, `C22`, `B15`, `M05`):**
  - *Strengths:* `uv` workspace ([pyproject.toml:1-186](../../../../pyproject.toml#L1-L186)), pure-Python `py3-none-any` client wheel ([test_collie_attached.py:345](../../../../sdks/python/collie/tests/integration/test_collie_attached.py#L345), `C22`), `sys.modules` snapshots (`1/10/10` pkgs), `-p no:langsmith_plugin` (`−0.7 s/pytest`), protocol snapshots (`263/547 B` and `699/1,166 B`, [test_protocol_counts.py:35,74](../../../../sdks/python/collie/tests/unit/test_protocol_counts.py#L35)), `3.14t` CI + `pytest-run-parallel` (`#3738`), `10k` / `64 MiB` RPC bounds (`_rpc.py:127-144`, `unwritten > 0` at **`:695`**), and `_shared_subscription.py` credits.
  - *Real hotspots & bugs (ranked):*
    1. **`B15` (Major — `P1.3` priority):** [_websocket_transport.py:62,112-123,167-173](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_websocket_transport.py#L112-L123) recopies `line[max_bytes:]` (`65,536 B`) on every `receive()` → **`2,139,095,040 B` (`1.9922 GiB`) of suffixes alone (`2.0078 GiB` total including returned chunks) for a `16 MiB` message** ($\Theta(n^2/b)$)! `max_size=None` (`:62`, comment `:61` stdio parity) and `_unsent.find(b"\n")` rescans from `0` (`:167-173`).
    2. **`M05` (Real CPU micro-costs — `P2.2` after measurement):** `json.loads(..., parse_constant=...)` / `json.dumps(...)` **instantiate a fresh `JSONDecoder`/`JSONEncoder` on every call** ([_framing.py:100,187](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_framing.py#L100), [schema.py:211](../../../../sdks/python/collie-client/src/goodfetch_collie_client/schema.py#L211)); `isinstance(x, A | B)` emits **`BINARY_OP` (`types.UnionType`)** at runtime (`_framing.py:87,92`, `_rpc.py:879`, verified via `dis` on Python `3.14.4`); eager `adapter.json_schema()` (`schema.py:172-174`); `decode()` re-serialization (`:210-211`).
    3. **`C06` (`TypeAdapter` & `schema.py` reframing):** **Foxhound ALREADY caches `TypeAdapter` via `WeakKeyDictionary`** per `Label` and `Dataset` ([crawl.py:1668-1675,1745,1790](../../../../sdks/python/foxhound/src/goodfetch_foxhound/crawl.py#L1668-L1675)); per-call reconstruction affects only [**`key_value_store.py:219,221,248`**](../../../../sdks/python/collie-client/src/goodfetch_collie_client/key_value_store.py#L219-L248) (via `schema.py:139`). The `_Typed.encode()` round-trip ([schema.py:182-203](../../../../sdks/python/collie-client/src/goodfetch_collie_client/schema.py#L182-L203): `3× dump_python` + `json.dumps`/`validate_json`) is an **intentional correctness guarantee (`:194-199`)** that must not be removed without preserving JSON-mode validation.
    4. **`C18` (False risk cleared):** `WAIT_STEP_SECONDS = 0.1` in [portal.py:37,44-45,200-201](../../../../sdks/python/collie-client/src/goodfetch_collie_client/portal.py#L200-L201) calls `concurrent.futures.wait((future,), timeout=0.1)`, which **wakes immediately** on `future` completion (**zero latency penalty**; only `10` wakeups/s while blocked).
    5. **Secondary (`P2`, behind `B15`):** `5` `@dataclass(frozen=True)` lacking `slots=True` + `object_members` (`_framing.py:25,34,42,50,62,83`), `goodfetch_collie/__init__.py` (`732` l., `__all__` `:390`), and lack of `pytest-memray` / `-X importtime` / `PYTHONASYNCIODEBUG=1` probe.

---

## Part IV — Gap Analysis & Revised `0 €` Roadmap for Goodfetch

> **Financial framework (`N09`, [ADR 0076](../../../../docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md#L28-L36)):** "`0 €`" means **0 € additional spend** beyond the already authorized Hetzner Cloud CCX53 server (`1.017 €/h incl. VAT` / `0.855 € excl. VAT`, `500 GB` volume ~`25 €/month`, GitHub Actions cap **`20 USD/month`**). Zero server crons, zero third-party SaaS.

> [!IMPORTANT]
> **Three bricks already native in Goodfetch (do NOT re-implement):**
> 1. **`LazyFS`** (**`MIT`** — fixed `T3-A04`) — already integrated (`ci/host/lazyfs.sh`, FUSE crash tests `crates/goodfetch-{engine,collie}/tests/it/lazyfs.rs`, ADR 0060).
> 2. **`E-Divisive` change-point detection (Matteson & James 2014 §2.2)** — already implemented in **native Rust** in [checkpoint_series.rs](../../../../xtask/src/perf/checkpoint_series.rs) *(persist outside `target/` with `B >= 1,999` permutations, `P1.2`)*.
> 3. **Mergeable `HdrHistogram`** — already implemented in **pure Rust** in [histogram.rs](../../../../goodfetch-bench/src/open_loop/histogram.rs) ($O(1)$, zero-alloc, statistical modesty).

### Mermaid Diagram #4 — Realistic, CCX53-KVM-Compatible Unblocking Sequence

```mermaid
flowchart TD
    P0A["P0 Code Prerequisites (B01-B11, B17, B19, B20): unified lock · calibrate/baseline CLI · compare isolation · worker SHA-256 · fail-closed bridges · disjoint PGO · stats & HostIdentity"]
    P0B["P0b Combined Quiet-Host T3 Window (owner immediate pause): calibrate-aa (--compare-binary x2 --write-config) -> baseline-0 (--checkpoint-out outside target) -> just rss-propose"]
    P0C["P0.9 v2 Doc Consolidation: 116 errata · PASS removal · ADR 0137 Console purge in 11"]
    P1["P1 Hygiene & Robustness: per-phase T3 tracking (B12) · E-Divisive outside target (B>=1999) · 3 TDD SDK WS fixes (B14-B16) · 35-file just compare purge (B13) · dist/ size-limit · 5-Exception cliff (2027-01-09)"]
    P2["P2 EPYC/KVM-Compatible OSS Extensions (after measurement): mitata / pyperf · pytest-memray · dhat-rs · h2load · LLD randomize-section-padding · valid sequential stopping · A/B skill pilot"]
    P3OK["P3 Feasible 0 EUR CCX53 Research: pahole · tango-bench (2 proc) · slow_units fuzz · Lighthouse CI · EVT/POT/GPD · ED-PELT · online FDR"]
    P3NO["Retired / Declined (CCX53 KVM & ADR 0076): --topdown · perf c2c (IBS) · magic-trace (PT) · BOLT+LBR (pre-LLVM 23) · RDT/CAT/MBA · RAPL · uiCA · archived coz-rs/tachometer/kayenta · SaaS MCP"]

    P0A --> P0B
    P0A --> P0C
    P0B --> P1
    P0C --> P1
    P1 --> P2
    P2 --> P3OK
    P2 -. "out of hardware / archived / budget" .-> P3NO
```

### 4.1 Exact Anatomy of `P0` CLI Commands ([main.rs:522-597](../../../../goodfetch-bench/src/main.rs#L522-L597))

The `v1` roadmap invoked `just bench calibrate-aa` and `just bench baseline-0` directly. At commit `b9186e5910`, **both commands fail or time errors** until fixes `P0.1`–`P0.7` are merged (`C03`):

| Bare Command (`v1`) | Actual Defaults (`main.rs`) | Effective Behavior **at `b9186e5910`** | Required Flags **After** `B01`–`B11` Fixes |
| :--- | :--- | :--- | :--- |
| `just bench calibrate-aa` ([main.rs:523-560](../../../../goodfetch-bench/src/main.rs#L523-L560)) | `--blocks 15`, `--seed 4178`, `--probe-brick html/dom-parse`, `--compare-binary []`, `--write-config None`, `--json None`, `--lock-path None` (`hide = true`) | (1) Compiles **before** locking; (2) takes the **wrong lock** (`/tmp/…`, `B01`); (3) launches `html/dom-parse` which **exits with code `2`**; (4) **times the failure** (`B04`); (5) leaves `sigma_build = 0.0`; (6) **does not write** `calibration.toml` without `--write-config`. | `--probe-brick parse-extract/dom-query-tree` (or default derived from `all_bricks()`), `--compare-binary <binA> --compare-binary <binB>`, `--write-config goodfetch-bench/calibration.toml`, `--json <out.json>`. |
| `just bench baseline-0` ([main.rs:563-597](../../../../goodfetch-bench/src/main.rs#L563-L597)) | `--calibration-config None` (built-in), `--allow-userspace-shaper false` (`KernelTcNetem`), `--archive-dir None`, `--checkpoint-out None`, `--brief-out None`, `--json None` | (1) Takes the **wrong lock** (`B01`); (2) prints `57` bricks then **fails on `"html"`** (`B05`). *Even after `B05`:* runs **`56` bricks** (excl. `spill-10m`), **`3` axis combinations** (`include_base_default = false` → `Base×Matched`, `Peak×Default`, `Peak×Matched`, [compare.rs:120-130](../../../../goodfetch-bench/src/compare.rs#L120-L130)), **`pages = 10, concurrency = 4`** (`baseline.rs:1101-1102`), and **emits no checkpoint** without `--checkpoint-out`. | `--calibration-config goodfetch-bench/calibration.toml`, `--checkpoint-out <outside-target.jsonl>`, `--archive-dir <dir>`, `--brief-out <md>`, `--json <out.json>` (+ `--allow-userspace-shaper` without `CAP_NET_ADMIN`). |

### 4.2 `P0` — Code & Metrology Prerequisites + `P0b` Baseline (Combined `T3` Quiet Window)

| ID | Concrete Action | Target Files | Fixes | Verifiable Exit Criterion |
| :-: | :--- | :--- | :---: | :--- |
| **`P0.1`** | Unify the lock (`<git-common-dir>/goodfetch-bench-host.lock` + read `GOODFETCH_QUIET_SHARE_LOCK`), acquire *before* `cargo run --release` in `just bench`, cover `xtask targets startup`, `xtask rss measure`, and `xtask pgo validate`; align `compare-report.json` (`targets.rs:58`). | `ci/gate-host.sh`, `goodfetch-bench/src/{session,runner}.rs`, `ci/just/perf.just`, `xtask/src/{targets,rss,pgo}/` | `B01`, `B19` | Integration test proving real contention at **default** paths. |
| **`P0.2`** | Derive `calibrate-aa` probe (`parse-extract/dom-query-tree`) and `baseline-0` families from `all_bricks()`, reject any non-zero `RunTermination` / `TimedOut`, block `calibrated = true` and `--write-config` if `!self_check.passed`, fix `baseline.rs:482`. | `goodfetch-bench/src/{calibrate,baseline}.rs` | `B04`, `B05` | Invalid target = immediate error; `baseline-0` covers all `9` families (`56` bricks + opt-in `spill-10m`). |
| **`P0.3`** | Pass `session.core_assignment` (not `&[]`) to *warm*/*cold* adapters, invoke `evaluate_block_start` / `evaluate_mid_block_breach` on every block, verify SHA-256 / revision of `target/bench-worker/release/goodfetch-bench`. | `goodfetch-bench/src/{compare,runner}.rs` | `B06`, `B09` | `cpuset.cpus.effective` verified; stale `bench-worker` rebuilt automatically. |
| **`P0.4`** | Refuse `milestone` under `--dry-run`, include `campaign` (RTT profile), `compile_axis`, `guarantee_axis`, and `concurrency` in `extract_checkpoint_metrics` key, bind throughput and RAM to the **same cell**, fail in `rc-benchmark.sh:80-83` on empty JSON even if `exit 0`. | `baseline.rs`, `compare.rs`, `xtask/src/targets/measured.rs`, `ci/release/rc-benchmark.sh` | `B07`, `B08`, `B10` | `4` RTT profiles = `4` distinct series; `--dry-run` writes zero `milestone`s; empty RC JSON → non-zero exit. |
| **`P0.5`** | Add `scale.test` to the disjointness check, separate `HELD_OUT` from `TRAINING` (`HELD_OUT ∩ TRAINING = ∅`), bind `disclose_profile_pgo` to the real manifest + `profdata` SHA-256, retrain `ci/pgo/` (frozen at `2026-11-17`). | `xtask/src/pgo/{training,validate}.rs`, `goodfetch-bench/src/pgo.rs`, `ci/pgo/` | `B02`, `B03` | `HELD_OUT ∩ TRAINING == ∅` test green; disclosure matches shipped binary. |
| **`P0.6`** | Decouple **`SESOI` (fixed product constant)** from $\sigma_{\text{total}}$, evaluate `A/A` on the full `Standing` chain, center `hierarchical_block_bootstrap` under $H_0$ + Phipson–Smyth `(1+b)/(1+B)`, raise `MIN_PAIRED_BLOCKS` (`≥ 6–12`), add `−Σ(t³ − t)/48` Wilcoxon tie correction for `n > 20` (`#4422`). | `goodfetch-bench/src/{calibration,calibrate,stats}.rs` | `B11`, `B17`, `B20` | `A/A` + injected effect green on `Standing` (`FPR < 1%` at `95%` requires **`0/299`** one-sided / `0/368` two-sided). |
| **`P0.7`** | Enrich `HostIdentity` with **`hypervisor`**, **`steal`** (`/proc/stat`), and **`clocksource`** (`smt_enabled` is already present, `FPF4`) + continuous `A/A` arm per campaign. | `goodfetch-bench/src/{identity,platform/linux}.rs` | `M01` | Complete KVM fingerprint serialized in every report. |
| **`P0.8`** *(`P0b`)* | **During `ONE combined quiet-host T3`** (`owner-standing-rules.md:48-58`, debt **`25/10`**, via **immediate in-place pause without advance wind-down** of `2026-12-04T23:42Z`, `M03`): `calibrate-aa` (`--compare-binary` ×2, `--write-config`), `baseline-0` (`--checkpoint-out` outside `target/`), `just rss-propose` *(Linux platform only; owner commit, `C23`)*. | Quiet CCX53 + owner | `#4178`–`#4180` | Valid `calibrated = true`; private baseline archived; Linux RSS proposal submitted. |
| **`P0.9`** | *Delivered by this `v2` report and its companion glossary (`426` + `10` terms).* | Research artifacts | `v1→v2` errata | Zero residual critical/major errors and zero ADR 0137 Console recommendations. |

### 4.3 `P1` — SDK Robustness, Longitudinal `T3`/`E-Divisive` Tracking & Documentation Hygiene

| ID | Concrete Action | Verified Target | Fixes |
| :-: | :--- | :--- | :---: |
| **`P1.1`** | Track `last_green_commit` **per heavy phase** (`perf`, `counts-deep`, `daemon-soak`) — never reset on `disjoint-cores`; emit JUnit for `D3`; remove `\|\| true` on `triage-from-junit`. | `ci/t3-run.sh`, `xtask/src/gate/t3.rs` | `B12` |
| **`P1.2`** | Persist `E-Divisive` **outside `target/`** (fed by `counts --fast` on every `just merge`, raise **`DEFAULT_PERMUTATIONS` to `≥ 1,999`** under Holm `m = 100`); strict contract tests on bridges `5` (`UnifiedTargetsSummary`, `deny_unknown_fields`), `6` (`EDivisiveCheckpoint`, enum `kind`), and `rss/report.rs:42-44`. | `checkpoint_series.rs`, `measured.rs`, `baseline.rs`, `rss/report.rs` | `N02`, `M09`, `T2-C18` |
| **`P1.3`** | **Fix the `3` SDK WebSocket defects via TDD:** (a) Python: cursor/`memoryview` on `_unread` (`1.9922 GiB → O(n)`), `max_size = 16 MiB` (if engine parity confirmed), `\n` offset in `send()`; (b) TS: backpressure via `socket.bufferedAmount` + contractual decision on `queued > 0` (`rpc.ts:808` / `_rpc.py:695`); (c) TS: enqueue `bytes + "\n"` in **1 single chunk**. | `_websocket_transport.py`, `websocket-transport.ts`, `rpc.ts`, `_rpc.py` | `B14`–`B16` |
| **`P1.4`** | Purge **`just compare`** across **`35` tracked files outside ADR/`rnd/`** (`127` l. / `137` occ. / `56` f. total; `118` l. / `124` occ. / `53` f. excluding `just compare-*`), extend `manifest.rs:621` to `telemetry` rows, fix `just compare-admission`, update `performance-budgets.md:10,28,38,103,105` & `budget.rs:36-39`, rename `fuzz-32 → fuzz-33`. | Docs, `quality-register.toml`, `manifest.rs`, `budget.rs`, `ci/t3-run.sh` | `B13`, `C05`, `C08`, `N08` |
| **`P1.5`** | **Keep** the `15` `.ts` entries in `.size-limit.json` and add a **separate series on the compiled `dist/` tarball** (`package.rs:585`) covering **`@goodfetch/foxhound`** + **`smol-toml: "1.9.0"`**; audit before `"sideEffects": false`. | `.size-limit.json`, `package.json` | `M08`, `K09` |
| **`P1.6`** | Prepare for the **`5` Exceptions** cliff (**`2027-01-30`, `21 d` notice = `2027-01-09`**, `TESTING.md:375`: `X3`, `X12 → #1932`, `X20 → #1933`, `X40`, `X41` — *M1 pass `#1577` already merged on **`2026-11-07`**!*); populate `bench/review-windows.toml` (`repository_public_date = 2026-11-22`, `14 d` per `(competitor, config_digest)`). | `quality-register.toml`, `review-windows.toml` | `C05`, `C23`, `M10` |
| **`P1.7`** | Replace the **`22`** direct Layer 1 calls to `snapshot_counted_work(&CountedWork::default())` with `Option<CountedWorkSnapshot>` (`None` = unmeasured). | `goodfetch-bench/src/bricks/*.rs` | `B18` |

### 4.4 `P2` — Targeted EPYC/KVM-Compatible Extensions (*Preceded by Measurement*)

- **`P2.1` SDK microbenchmarks:** `mitata` (`MIT`, TS on **Node `26` LTS**) and `pyperf` (`MIT`, Python **`3.14` vs `3.14t`**) on framing/transport.
- **`P2.2` Conditional SDK optimizations (behind `B14`–`B16`, `N06`):** Python (module-level `JSONDecoder`/`JSONEncoder`, tuples in `isinstance`, `TypeAdapter` cache in **`key_value_store.py`** — *already cached in Foxhound `crawl.py`!* — lazy `json_schema()`, **preserve** `_Typed.encode` correctness round-trip, `slots=True` & `object_members` if measured worthwhile); TS (`Object.keys`, double UTF-8 / binary frames subject to **ADR 0049:75** amendment).
- **`P2.3` Lightweight permissive tooling:** on-demand `pytest-memray` (`Apache-2.0`), `dhat-rs` (`.testing()`), `divan` *(slow maintenance `T3-A17`)*, `const { assert!(size_of::<T>() <= …) }`, `cargo-llvm-lines`, `tsc --extendedDiagnostics` / `@ark/attest` (**separate TS `7.0.2` vs `7.1+` baselines**), **stable-only** `TokioMetricsSnapshot` (*never `tokio_unstable` in Products*), `-X importtime` + PEP 562 audit on `goodfetch_collie/__init__.py` (`732` l.), `ELU` *(with CPU time, `T2-B10`)* / `PYTHONASYNCIODEBUG=1` probes.
- **`P2.4` Load, profiling & layout:** **`h2load`** (`MIT`) HTTP/2; `samply` profiling *(UI `profiler.firefox.com`, `T3-E08`)* + `7` vPMU events (after `paranoid = 1`) + `-X perf` (`3.12`) / `-X perf_jit` (`3.13`) / `--perf-prof`, **correlated via RPC IDs + Perfetto *flow events*** (`T3-D16`); `LLD --randomize-section-padding`; `memchr` in [framing.rs:83](../../../../crates/goodfetch-engine/src/framing.rs#L83) (`M06`) if measured worthwhile.
- **`P2.5` Sequential stopping & A/B pilot skill:** replace "inconclusive → add runs" with *confidence sequences* / *e-values* (`§2.3.6`); evaluate **`goodfetch-perf-loop`** in paired A/B before any split (`§2.5.5`).

### 4.5 `P3` — Conditional Research & Explicitly Retired Options

- **Feasible on CCX53 (`0 €` additional):** static `pahole` (DWARF), `tango-bench` (`2` processes + paired z-score), `-report_slow_units` fuzzing, `LEAK = 4.5` **`dudect-bencher` *only* in `strict-exclusive`** (`N07`), **`Lighthouse CI` / `Browsertime` on `website/`** *(replace archived `google/tachometer`)*, `POT`/`GPD` (`EVT`) for `p99.9+`, `ED-PELT`, *online FDR*, studentized permutation `Brunner–Munzel`, `Parca` / `OTel eBPF Profiler` during soak, `ty 1.0` / `Pyrefly 1.5`.
- **Conditional on new evidence:** **`LLVM BOLT`** (**LLVM `23+`** for static-PIE instrumentation or `LBR`-capable hardware, given the `LLVM BOLT 21` failure `M02`).
- **Explicitly retired / declined (CCX53 KVM, archived repos, or ADR 0071/0076 — `C14`, `T3-A03`, `T3-A15`):** `perf stat --topdown`, `perf c2c` (`IBS` absent), `magic-trace` (`Intel PT`), `RDT`/`CAT`/`MBA`, hardware `RAPL`, `uiCA` (Intel only), **`coz-rs`** (*archived `2019-10-07` → `plasma-umass/coz`*), **`google/tachometer`** (*archived `2026-09-04`*), **`spinnaker/kayenta`** (*archived `2025-12-20`*), dedicated bare-metal server, SaaS MCP servers (`CodSpeed` [ADR 0071], `Polar Signals`, `Datadog`).

### 4.6 The `6` Decisions Reserved for Owner Authority

1. **Immediate CCX53 fleet pause** for the combined quiet `T3` (`P0.8`, rule `2026-12-04T23:42Z`) — *only after `P0.1`–`P0.7` merge*.
2. **Flip `GATING::Enforced` (`#1933`)**, tuned ceilings / `X12` (`#1932`), and resolution of the **`5` Exceptions** before **`2027-01-30`** (notice **`2027-01-09`**). *(Reminder `N01`: Callgrind/DHAT only run in `T3`.)*
3. **Commit RSS ceilings** (`ci/rss-ceilings.toml`) platform by platform (Linux, then macOS and Windows).
4. **Competitive publication** (`bench/review-windows.toml` + `14 d` window per `(competitor, config_digest)`).
5. **Possible amendment of [ADR 0049:75](../../../../docs/adr/0049-supported-self-hosted-targets-and-the-exposed-daemon.md#L75)** (binary WebSocket frames, after `P2.1` measurement).
6. **Temporary lowering of `kernel.perf_event_paranoid` (`4 → 1`)** during `samply` / vPMU sessions *(zero cost; adds neither `IBS`, nor `LBR`, nor `topdown`)*.

---

## Part V — Express Glossary (Top `35` Essential Terms) & Pointer to the Full Encyclopedia

> This express glossary gathers the **`35` pivot concepts** needed to drive performance end to end. The **complete unified A → Z glossary (`v2`: `1,548` l. · ~`266.0 KiB`, `426` unique canonical terms = `328` `v1` + `98` net new terms verified with `0` duplicates [`59` `tri-02` + `39` `tri-03`; `3` duplicates enriched in place: `Paired benchmarking`, `Permutation A/B test`, `Worst-rank score analysis`], plus `10` optional Goodfetch governance terms in a separate sub-table — `436` total if included)**, the layer index, and the `v2` primary bibliography (**`160` unique papers**, **`116` DOIs**, **`39` `arXiv` preprints**, **`21` Python PEPs**, **`402` unique OSS URLs**, **`197` Goodfetch repository paths** including `+9` ADRs `M04`; *deduplicated `v1` baseline: **`110` unique papers** [Barrett `12 & 35` merged], **`94` resolved Crossref DOIs** + stable JSTOR URL `Holm 1979`, **`15` `arXiv` across the initial `8` tracks excluding annex `11`** [`T3-C07`], `18` PEPs, **`344` OSS URLs** [`bpftrace` merged]*) reside in:
> **[2026-12-04-performance-testing-glossary-and-sources.md](./2026-12-04-performance-testing-glossary-and-sources.md)** *(details of the `98 + 10` new terms are also indexed in session scratch `performance-testing-3way-triangulation.md §8`, archived outside Git)*.

### Top `35` Essential Terms (`v2`-Corrected)

| # | Canonical Term (EN) | Layer | Concise Operational Definition (`v2`) |
| :-: | :--- | :--- | :--- |
| 1 | **`PMU` (`perf_event_open`)** | Silicon | Hardware unit counting cycles, instructions, and events; monitor `time_running / time_enabled` (multiplexing) and the vPMU filter under KVM. |
| 2 | **`TMAM` / `TMA`** | Silicon | Intel-centric classification of *Pipeline Slots* (`TOPDOWN.SLOTS` from Ice Lake+; **do not sum 2 SMT threads**) into `4` pillars: `Retiring` (*incl. FP assists*), `Bad Speculation`, `Frontend`, `Backend`. |
| 3 | **`Roofline` / `CARM`** | Silicon | Bound $P_{\max}(I) = \min(\Pi_{\text{peak}}, \beta \cdot I)$ (extended to L1/L2/L3/DRAM in `CARM`); a point below the ceiling may be latency-bound (`MLP = 1`). |
| 4 | **`PEBS` / `IBS` / `ARM SPE`** | Silicon | Precise sampling: Intel `PEBS` (`precise_ip` `0..3` ≠ `PDist`), AMD **`IBS Fetch` & `IBS Op`** (`2` independent units), ARM `SPE`. |
| 5 | **`Intel PT` / `LBR` / `BRBE`** | Silicon | Hardware full control-flow tracing (`PT`) and branch ring buffers (`LBR`, Arm `BRBE`, RISC-V `CTR`). *Absent on CCX53 KVM.* |
| 6 | **`Layout Bias` / `STABILIZER`** | Binary | Systematic bias (`0.91–1.10` on `-O3`/`-O2`, worst case `lbm` `−12%` vs `+9%`, Mytkowicz 2009); modern substitutes for `STABILIZER`: `LLD --shuffle-sections` / `--randomize-section-padding`. |
| 7 | **`PGO` / `BOLT` / `Propeller`** | Binary | Profile-guided optimizations — require **`HELD_OUT ∩ TRAINING = ∅`** and *Profile Staleness* tracking (`Stale Profile Matching`). |
| 8 | **`DT_RELR`** | Binary | Bitmap-compressed format for ELF relative relocations (in ELF64, at most **`63` slots** per word; savings depend on density). |
| 9 | **`WCET` / `IPET` / `AARA`** | Formal | Worst-case bounds: `IPET` (ILP), `pWCET` (`EVT`), and static potential-based inference **`AARA`** (`RaML`, **`RaRust`** OOPSLA 2025). |
| 10 | **`Constant-Time` (`dudect`)** | Security | Absence of secret-dependent timing; `dudect`/`RTLF`/`SILENT`, *taint* (`TIMECOP`), formal (`Binsec/Rel`; `ct-verif` sound but incomplete pre-codegen). |
| 11 | **`PSS` / `USS` / `cgroup v2`** | Memory | `PSS` ($1/k$ sharing), `USS` (private, though file pages may remain in *page cache*), `cgroup v2` **`memory.peak`** (reset per fd on any non-empty string) ≠ `memory.stat`. `VmHWM` is inaccurate. |
| 12 | **`phys_footprint`** | Memory | Canonical macOS memory metric (`proc_pid_rusage(RUSAGE_INFO_V4)`), without double-counting the `dyld` cache. |
| 13 | **`Live Heap` vs `retained`** | Memory | Live allocations vs allocator caches (`dirty`, `muzzy`) and **`stats.retained`** (**virtual** address space kept without `munmap`, zero RSS). |
| 14 | **`THP` / `mTHP`** | Memory | Transparent Huge Pages (`2 MiB` / `16–512 KiB`); prescribe **`defrag=defer`** (or `never`) — `defer+madvise` still triggers synchronous compaction. |
| 15 | **`False Sharing`** | Cache | `HITM` contention from **`1` reader + `1` writer** on the same **`64 B`** line (Intel L2 prefetcher pairs `2×64 B`; Apple Silicon = native `128 B`). |
| 16 | **`MRC` / `SHARDS` / `S3-FIFO`** | Cache | Miss-ratio vs size curve (`MRC`): only **`SHARDS fixed-size`** is $O(1)$ space; modern policies `W-TinyLFU`, `S3-FIFO`, `SIEVE`. |
| 17 | **`PSI`** | OS Kernel | `/proc/pressure/{cpu,memory,io}`: `some` / `full` (non-idle tasks; **system `cpu full` forced to `0`** since Linux `5.13`). |
| 18 | **`DAMON`** | OS Kernel | Linux *Data Access Monitor* estimating `Working Set Size` (`WSS`) at constant bounded overhead. |
| 19 | **`RUM` Conjecture** | Storage | Impossible to optimize more than `2` of *Read*, *Update*, and *Memory* overhead simultaneously. |
| 20 | **`SNIA PTS` Steady State** | Storage | SSD/NVMe preconditioning (`5` rounds, $\max-\min \le 20\%$, linear regression $\le 10\%$) — blind under virtualized cloud volumes. |
| 21 | **`Causal Profiling` (`Coz`/`BCOZ`)** | Concurrency | Predicts true causal impact via virtual speedups (`Coz` On-CPU, **`BCOZ`** OSDI 2024 extended to *Off-CPU* waits). |
| 22 | **`Safepoint Bias`** | Runtimes | Blindness of VM profilers sampling at *safepoints* (Mytkowicz 2010); fixed by asynchronous sampling. |
| 23 | **`MMU` / `TTSP` / `LBO`** | Runtimes | *Minimum Mutator Utilization*, *Time-To-Safepoint*, and *Lower Bound Overhead* (`LBO` ISPASS 2022, including GC barriers). |
| 24 | **`Inline Caches` (`ICs`)** | Runtimes | JIT specialization (`mono` → `poly` → `mega`, `5×–20×` drop). |
| 25 | **`USL`** | Queueing / Laws | $C(N) = N / (1 + \alpha(N-1) + \beta N(N-1))$; $N^* = \sqrt{(1-\alpha)/\beta}$ — compare $C(\lfloor N^*\rfloor)$ and $C(\lceil N^*\rceil)$. |
| 26 | **Kingman `VUT`** | Queueing / Laws | $\mathbb{E}[W_q] \approx \frac{c_a^2+c_s^2}{2}\cdot\frac{\rho}{1-\rho}\cdot\tau$: heavy-traffic approximation for **mean** wait. |
| 27 | **`Coordinated Omission`** | Load | A closed client measures `queue wait + service` of issued requests but **omits scheduled arrivals due** during a stall. |
| 28 | **`HdrHistogram` / `DDSketch`** | Load | Mergeable structures: `HdrHistogram` quantizes (~`0.1%`), `DDSketch` loses $(1\pm\alpha)$ on collapsed extreme buckets; prefer `ReqSketch` over `KLL` for `p99.99`. |
| 29 | **`Metastable Failure`** | Load | Self-sustaining degraded regime (`retry storm` > `50%`, Huang et al. OSDI 2022: `600+` post-mortems) persisting after trigger removal. |
| 30 | **`Paired Blocks` / `Duet` / `Tango`** | Experiment | Randomized paired execution, simultaneous (`Duet`), or **`2` interleaved child processes + paired z-score** (`tango-bench v0.9.0`). |
| 31 | **`Right-Censoring` / `Worst-Rank`** | Statistics | Handling timeouts ($X_i > T_{\max}$) without silent retries (watch $\infty - \infty$ in paired differences). |
| 32 | **`Brunner-Munzel`** | Statistics | Non-parametric test of **stochastic equality** ($\theta = 0.5$) under heteroscedasticity; studentized permutation version when $n \lesssim 10$. |
| 33 | **`Holm-Bonferroni` / `Anytime-Valid`** | Statistics | Strict `FWER` (`Holm`, requires $B \ge 1\,999$ for $m=100$); `e-values` / `mSPRT` / *confidence sequences* against optional stopping. |
| 34 | **`TOST` / `ROPE` / `SESOI`** | Statistics | Equivalence around a **fixed product `SESOI`** (*never* a function of host noise!). `A/A` calibration `FPR < 1%` → $K \ge 299$ (`0/299`). |
| 35 | **`E-Divisive` (`CPD`)** | Statistics | Matteson & James 2014 ($O(kn^2)$ + perms, Goodfetch) ≠ `Hunter` / Apache Otava ($t$-test, window $W$, $O(1)$ on append). |

### Reminder of the `7` Major Disambiguations (`v2`)

| Frequently Confused Pair | Exact Distinction to Preserve |
| :--- | :--- |
| **`ankerl::nanobench`** vs **`andreas-abel/nanoBench`** | `martinus/nanobench` (`MIT`, C++ microbenchmarking) ≠ `andreas-abel/nanoBench` (`AGPL-3.0`, x86 kernel microbenchmarking from `uops.info`). |
| **Pure `E-Divisive`** vs **`Hunter / Apache Otava`** | Matteson & James 2014 (permutations, $O(kn^2)$, **Goodfetch `checkpoint_series.rs`**) ≠ `Hunter`/Otava (fixed-window $W$ $t$-test, incremental $O(1)$ on tail append). |
| **`E-Divisive` (Means)** vs **`EDM` (Medians)** | Matteson & James 2014 (means / energy) ≠ James, Kejariwal & Matteson 2014 (`BreakoutDetection`, medians). |
| **`setarch -R` (`ASLR` off)** vs **`STABILIZER` / `LLD`** | Disabling `ASLR` stabilizes one binary but **locks in hidden layout bias**; only randomization (`LLD --randomize-section-padding`) marginalizes the bias. |
| **`pymalloc` `4 KiB`** vs **`16 KiB`** | `4 KiB` pools on 32-bit / without radix tree (`POOL_BITS = 12`) vs **`16 KiB` on 64-bit from `CPython v3.10.0+`** (`Objects/obmalloc.c:897-946`, `POOL_BITS = 14`, moved in `3.12.0`). |
| **`Mann-Whitney U`** vs **medians / dominance** | `MWU` tests $F = G$ (or **stochastic equality** $\theta = 0.5$), neither strict stochastic dominance nor medians outside pure location shift. |
| **`SESOI` / `ROPE`** vs **`MDE` / host noise** | `SESOI`/`ROPE` is a **fixed product decision**; noise $\sigma_{\text{total}}$ dictates the number of repetitions $B$ needed to reach `MDE`, **never** the `ROPE` width (`B11`). |

---

## Part VI — Methodology & Full Traceability of the `4` Verification Passes (`v1 → v2`)

To avoid circular self-validation (`C17`), this section honestly records the **`4` passes** that led from `v1` to `v2`, including the limitations of the initial self-audits and the **`2` arbitration verdicts reversed** in pass 2:

1. **Pass 1 — `v1` Production & Presence Self-Audits (`06` & `10`):**
   - `11` annexes (`01`–`11`, `4,431` lines), `v1` master report (`990` lines, `170,040 B`, archived outside Git in `scratch/v1-backup/performance-testing-sota-report.md`), and `v1` glossary (`328` terms, `1,270` lines).
   - **Acknowledged limits of audits `06` (`123` l.) and `10` (`88` l.):** their `PASS` labels proved only the **static existence** of files/counts (`192` register rows, `57` bricks, `33` fuzz targets) — not runtime behavior. They missed all `20` code bugs (`B01`–`B20`), several mathematical errors (`p99`, `USL`, `Little`, `Kingman`, `BOCPD`, `Hodges–Lehmann`), `4` faulty DOIs, and **audit `10` (`:65-67`) introduced the `pymalloc 16 KiB = CPython 3.12+` regression** (corrected to **`v3.10.0+`**). All self-validating `PASS` badges are removed in `v2` (`C17`).
2. **Pass 2 — Double Blind Adversarial Review (`s1`–`s6`, zero cross-contamination):**
   - **Review #1 (`Fable 5.2 High`, `s1`–`s6`, score `5.8/10`):** `fable-5-2-consolidated-review.md` *(archived outside Git)* — **live** CCX53 KVM host probe, `scale.test` PGO leak (`B02`), `just compare` undercount, `just compare-admission` (`B13`), `bufferedAmount` (`B14`), `Valgrind GPL-3.0`, `LazyFS MIT`, archived `tachometer`, `pymalloc v3.10.0`. *Documented asymmetry (`N09`):* `fable-review/prompt-6.md:6` excluded `11-llm-perf-skills.md` from its scope.
   - **Review #2 (`Astra 6.2 Extra High`, `s1`–`s6`, score `6.57/10`):** `codex-astra-6-2-consolidated-review.md` *(archived outside Git)* — end-to-end tracing delivering `10` exclusive code bugs (`B04`–`B12`, `B18`), `LLVM BOLT 21` (`M02`), `BOCPD` $P(r_t=0)\equiv h$, `E-Divisive` `499` vs Holm, `Vegeta` `attack.go`, `datadog-labs/agent-skills`, exact `PerfAgent` `2.00×`, audit of `11` (`7.5/10`).
3. **Pass 3 — Independent 3-Way Arbitration (`performance-testing-3way-triangulation.md`, archived outside Git):**
   - **`191` raw points arbitrated** (`tri-01` `85` + `tri-02` `49` + `tri-03` `57`), with **`20` cross-slice overlaps** (`9` internal `tri-02 ↔ tri-03` + `11` external with `tri-01`) → **`171` distinct thematic findings**.
   - **Exclusive arbitration discoveries:** **`B03`** (Critical: `HELD_OUT ⊂ TRAINING`), **`B17`** (Major: `two_sided_p == 0.0` at $B=5$), and **`C16`/`T3-E01`** (Major: **ADR 0137** violation in `11-llm-perf-skills.md`).
4. **Pass 4 — Second-Pass Independent Reassessment (`2026-12-05`):**
   - **`reassess-01-repo.md` *(archived outside Git)* (`85` `tri-01` items):** `61` confirmed unchanged, `22` refined (including `C11` `attached-engine.ts:17` [not `:18`], `C08` `127` l. / **`137` occ.**, `C21` `HEAD` `10/34` vs dirty `11/35`, `B14` `_rpc.py:695`, `B17` `ROPE` filter, `M03` line-`58` immediate pause rule, `FPA4` `§3 L52` only), and **`2` arbitrator reversals (`REVERT_ARBITRATOR`): `FPF1` and `FPA5`**.
   - **`reassess-02-sci-oss.md` *(archived outside Git)* (`106` `tri-02` + `tri-03` items):** `0` reversals, **`5` refined verdicts (`APPLY_REFINED`)** (`T2-C17` secondary Wilcoxon, `T2-C20` 2-sample HL `50/200 = 25.0%`, `T2-C21` `R578` vs `04` scope, `T3-A15` archived `coz-rs`/`Kayenta` present in `v1`, `T3-D06` legacy V8 IC flag present in `R665` → replaced with `--log-ic`), direct Crossref re-verifications, GitHub `LICENSE`/`Cargo.toml` files, `cpython@v3.10.0/Objects/obmalloc.c`, and `11` Python computation blocks.

#### The `2` Arbitrator Reversals (`REVERT_ARBITRATOR`) & Final False-Positive Tally

| ID | Prior `tri-01` Verdict | Final Pass-2 Verdict (`v2`) | Reason Verified on Exact Sources |
| :-: | :--- | :--- | :--- |
| **`FPF1`** | `FAUX_POSITIF_FABLE` | **`REVERT_ARBITRATOR`** *(removed from pure FPs)* | Fable (`L194, L408, L649`) never wrote that Wilcoxon blocked `StandingVerdict` and its calculation $2/2^5 = 0.0625 > 0.05$ is **100% exact** (`T2-C17`). Its real flaw is a `P0` scope over-classification omitting the secondary role (`stats.rs:320-324`) relative to the opposite primary bug `B17`. |
| **`FPA5`** | `FAUX_POSITIF_ASTRA` | **`REVERT_ARBITRATOR`** *(removed from FPs)* | Astra's sentence (`§4 L136`) referred to the **public Hetzner product sheet** (factually accurate) and its prompt (`prompt-1.md:6`) required no local hardware probe. Reclassified as a simple probe omission covered by `M01`. |

- **Exact tally of true false positives after pass 2:**
  - **Fable `5.2 High`: `7` true false positives** *(vs `8` in pass 3)* — `5` in `tri-01` (`FPF2` `tokio_unstable` "nowhere", `FPF3` omitting `ADR 0134:144` in `s6`, `FPF4` `smt_enabled` already present, `FPF5` instrumented `BOLT` already investigated in `rnd/`, `FPF6` date `2026-12-02` vs `2026-12-01` and count `99/47` vs `127` l. / `137` occ. / `56` f.), **`1`** in `tri-02` (`T2-C10` Huang `600+` post-mortems), **`1`** in `tri-03` (`T3-B04a` ClickHouse `10,000` / `q99`).
  - **Astra `6.2 Extra High`: `4` true false positives / over-validations** *(vs `5` in pass 3)* — `4` in `tri-01` (`FPA1` critical over-validation of `verify_pgo_held_out_disjoint`, `FPA2` repeating "5 doc drifts", `FPA3` omitting ADR 0137 Console in `11`, `FPA4` "eight old names" at **`§3 L52` only** — `6` stale + `2` valid), **`0`** in `tri-02`, **`0`** in `tri-03`.

#### Exact Count of Second-Pass Verdicts (`85 + 106 = 191` Raw)

| Pass-2 Contract | `ADD_CODE_BUG_SECTION` | `APPLY_REPORT` | `APPLY_BOTH` | `APPLY_GLOSSARY` | `APPLY_REFINED` | `NUANCE_APPLY_REPORT` | `KEEP_V1_CONFIRMED` | `SCRATCH_ONLY` | `REJECT_FP_FABLE` | `REJECT_FP_ASTRA` | `REVERT_ARBITRATOR` | `OVERLAP` | **Total** |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **`reassess-01-repo.md`** | `20` | `36` | `4` | `0` | `0` | `0` | `12` | `2` | `5` | `4` | `2` | `0` | **`85`** |
| **`reassess-02-sci-oss.md`** | `0` | `37` | `25` | `4` | `5` | `11` | `0` | `13` | `2` | `0` | `0` | `9` | **`106`** |
| **Raw Total** | **`20`** | **`73`** | **`29`** | **`4`** | **`5`** | **`11`** | **`12`** | **`15`** | **`7`** | **`4`** | **`2`** | **`9`** | **`191`** |

*(The `2` `SCRATCH_ONLY` entries in `reassess-01` are `C16` [purged here in `§2.5`] and `C20` [clarified `0 benches/wall.rs files` in `§1.4`]; the `13` in `reassess-02` include `T3-E01`–`T3-E07` [all applied during `§2.5` integration]. The `4` `APPLY_GLOSSARY` entries [`G613`, `G924`, `G980`, `G992`] belong to the companion glossary, with counts harmonized here in Part V.)*

- **Repository & archive integrity:** **0** files created, modified, or deleted in the Goodfetch repository; **0** files modified in `scratch/v1-backup/`.
