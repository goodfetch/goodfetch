[← Wiki Index](../index.md) | [Previous: AI & LLM Serving](../07-frameworks/ai-llm-serving.md) | [Next: BP-03: Node/TS Apps](./node-ts-apps.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# E2E Blueprints: Systems Binaries (`BP-01`) & High-Throughput Async APIs (`BP-02`)

> **Quick Navigation & Key Takeaways**
> - **Proposed-Experiment Disclaimer:** Every blueprint (`BP-01`–`BP-09`) is a **proposed experimental design and budget template** grounded in primary-verified mechanisms and formulas—illustrative SLO targets, variance budgets, and release decisions MUST be measured live on the actual target application, corpus, and hardware.
> - **Strict End-to-End Correctness Contracts:** In `BP-01`, time CLIs with an external monotonic clock from **invocation to closed output streams and verified exit/result**, and separate daemon spawn, ready, first validated IPC reply, and durable ack. In `BP-02`, keep HTTP transactions separate from WebSocket sessions (handshake is its own metric; assert ordered, unique replies and cancellation cleanup in PR CI; verify post-spike backlog drain).
> - **Arbitrated 2026 Runtime & Unwinding Ground Truth:** `torvalds/linux` `v6.17`–`v7.4-rc6` merges ONLY deferred **frame-pointer** user unwinding (`UNWIND_USER_TYPE_FP`, zero upstream in-kernel `SFrame` unwinder yet; `OTel eBPF Profiler`/`Parca` unwind FP-less native binaries via **`.eh_frame`** eBPF maps alongside `-C force-frame-pointers=yes`); `OTEP 4719` shares **process-level resource attributes** via `mmap` (NOT per-request `trace_id`/`span_id`); `LLD --shuffle-sections` is **ELF-only**; `Zig 0.17.1` renamed modes to `debug`/`safe`/`fast`/`small`; `BenchmarkDotNet v0.15.8` CoreCLR `DisassemblyDiagnoser` rejects macOS and `[HardwareCounters]` is Windows-only ETW; `TechEmpower` is sunset/archived (`2026-03-24`); `wrk2` pipelining requires `-B`/`-U`/calibration disclosure.
> - **Sections:** [BP-01 Systems CLI/Daemon/Crawler](#bp-01--systems-cli--daemon--crawler--compiler-binary-rust-cc-zig-swift) · [BP-02 Async API & WebSocket Service](#bp-02--high-throughput-async-api--websocket-service-rust-axumactix--go--jvm--net--beam)

This page provides complete 4-stage (with a strict Stage 2a/2b split) performance engineering lifecycles for **`BP-01`** (Systems CLI, Daemon, Crawler, and Compiler Binaries in Rust `1.100.1`, C/C++, Zig `0.17.1`, and Swift `6.2–6.4`, including Goodfetch's reference dual-harness architecture) and **`BP-02`** (High-Throughput Async APIs and WebSocket Services in Rust Axum/Actix with cross-runtime playbooks for Go `1.27.5`, OpenJDK `27.0.1.1`, `.NET 11.0.1`, and BEAM `OTP-29.2`).

```mermaid
flowchart LR
    S1["Stage 1: Local Dev\nMicrobenches, flame graphs, CountedWork"]
    S2A["Stage 2a: PR Blocking (Shared CI)\nIr / DHAT / allocs / size / query caps"]
    S2B["Stage 2b: Quiet Host + Post-Merge\nstrict-exclusive, paired A/B, Otava CPD, FACF"]
    S3["Stage 3: Pre-Release\nOpen-loop load, soak, chaos, $/goodput, SCI"]
    S4["Stage 4: Production\n<1% eBPF (.eh_frame/FP), OTel Exemplars, mSPRT canary"]

    S1 --> S2A --> S2B --> S3 --> S4
    S4 -. "Real prod profiles (AutoFDO/PGO) + escaped regressions" .-> S1
```

---

## `BP-01` — Systems CLI / Daemon / Crawler / Compiler Binary *(Rust, C/C++, Zig, Swift)*

**Canonical Crosswalk:** `BP-01` (`W12 §8.1` Blueprint 1 · Primary annexes: `W1`, `W2`, `W3`, `W4`, `W11`, `W12`).

**Operational Contract:** Use a versioned corpus spanning small, typical, large, and malformed inputs with pinned seeds and expected output/error fingerprints. For a **CLI**, measure an external monotonic clock from **process invocation to closed stdout/stderr streams and verified exit status/result**. For a **daemon**, record **process spawn**, **ready**, **first validated IPC reply**, and (where contracted) **durable acknowledgment** as separate endpoints. A faster parser with unchanged invocation-to-verified-result supports only the parser claim.

### Target Archetype, SLOs, Key Metrics & Budget Formulas

| Metric Domain | Canonical ID(s) | Typical Production / CI Budget Template | Primary Measurement Mechanism |
| :--- | :--- | :--- | :--- |
| **Cold Start & CLI Latency** | `W4-M05`, `W12-M10` | `<= 10 ms` cold start (`hyperfine v2.0.0`/`poop`); sub-`1%` tail drift | Interleaved fresh process launches (`W4-T19`) |
| **Memory Footprint & Leak Slope** | `W2-M01`, `W2-M02`, `W2-A14` | Idle RSS `<= 8–16 MiB`; crawler `<= 8 B/URL`; soak live-heap OLS slope $\hat{\beta}_1 \le 32\text{ KiB/crawl}$ | Linux `PSS`/`cgroup v2 memory.peak`, macOS `phys_footprint`, Windows `PeakJobMemoryUsed`; `jemalloc stats.active` |
| **Deterministic Work (`CountedWork` & `Ir`)** | `W3-M02`, `W4-M01` *(alias `W12-M03`)* | `<= +5%` Callgrind `Ir` (`20`-run `< 0.5%` admission); `0` regression on measured structural counters | `gungraun 0.20.1` (`W4-T01`), `dhat-rs 0.3.3` (`W4-T05`), `ordo-one/benchmark 1.43.2` `MallocInterposer` (`W4-T21`) |
| **Binary & Allocation Budgets** | `W1-M16`, `W4-M02`, `W4-M04` | Compressed `<= 60 MB` / uncompressed `<= 160 MB`; zero unexpected `size_of::<T>()` growth | `xtask size`, `cargo-bloat` / `bloaty`, `const { assert!(size_of::<T>() <= ...) }` |
| **Cache, Layout & Roofline Ceilings** | `W1-M05`, `W1-F01`, `W2-M05`, `W2-F02` | `128 B` alignment (`CachePadded`) for cross-thread atomics; `MLP > 1` on hot tables | `perf` / `TMAM` (`W1-T01`), `pahole` (`W2-T12`), `Valgrind Cachegrind` (`W1-T18`) |
| **CI Noise & Sample Sizing** | `W12-M01`, `W3-M11` *(alias `W12-M02`)*, `W12-F01` | Dedicated quiet host `CV <= 0.5%`; `n >= 6` (`m=1`) or `n >= 12` (`m=100` Holm) paired blocks | `strict-exclusive` `flock` + `HostIdentity` (`W2-A08`), `W3-F08`, `W3-F13` |

**Core Budget Formulas:**
- **CPU Roofline & `MLP = 1` Latency Ceiling (`W1-F01`):** $I^*_L = \Pi_{\text{peak}} / \beta_L$, $P_{\max,L}(I) = \min(\Pi_{\text{peak}}, \beta_L \cdot I)$, and pointer-chasing ceiling $\beta_{\text{lat}} = (\text{MLP} \cdot \text{CL}) / L_{\text{DRAM}}$ (at $\text{MLP}=1, \text{CL}=64\text{ B}, L_{\text{DRAM}}=80\text{ ns}$, throughput stalls at `0.8 GB/s` — `2.5%` of a `32 GB/s` DRAM channel regardless of SIMD width). Keep `MLP` denominators distinct: total integral (`transaction·cycles`), mean over all elapsed cycles, vs mean over busy cycles only (`X1-D07`).
- **CI Economics (`W12-F01`, applying `V3-MR08`):** Unpaired two-sample normal sizing $n_{\text{per arm}} = \lceil 2((z_{1-\alpha/2}+z_{1-\beta})\,\mathrm{CV}/\Delta_{\text{MDE}})^2 \rceil$ requires **`252` runs/arm (`4.20 h`/PR)** on an `8%`-CV shared cloud runner to detect `2%` at `80%` power (`n=5` leaves a `14.18%` blind spot), versus **`6` paired blocks (`0.10 h` = `6.0 min`/PR at `€0.1017`/PR on Hetzner CCX53)** on a `0.5%`-CV quiet host — a **`42×`** wall-time speedup comparing *unpaired* shared CI against *paired* quiet-host CI. When co-located interleaved pairing (`Duet` `W3-P14`) is used on a shared VM, size using the paired block standard deviation $\sigma_d$ ($n = \lceil ((z_{1-\alpha/2}+z_{1-\beta})\sigma_d/\Delta_{\text{MDE}})^2 \rceil$) rather than unpaired $\sqrt{2}\,\mathrm{CV}$.
- **Kalibera–Jones Level-3 Layout Build Sizing (`W3-F13`, applying `V3-CD01`):** Compute inner optima $n_1^* = \sqrt{(\hat{\sigma}_1^2 c_2)/(\hat{\sigma}_2^2 c_1)}$ (iterations/invocation) and $n_2^* = \sqrt{(\hat{\sigma}_2^2 c_3)/(\hat{\sigma}_3^2 c_2)}$ (invocations/build), then size outermost layout builds $n_3$ from either total wall-clock budget $n_3 = \lfloor T_{\text{budget}} / (c_3 + n_2^*(c_2 + n_1^* c_1)) \rfloor$ or target standard error $n_3 \ge \lceil (\hat{\sigma}_3^2 + \hat{\sigma}_2^2/n_2^* + \hat{\sigma}_1^2/(n_1^* n_2^*)) / \text{SE}_{\text{target}}^2 \rceil$, enforcing floors $K \ge 5$ layouts when $\sigma_{\text{build}} > 0.5\%$ (`W12-Q3`), $K \ge 6$ (`m=1` Wilcoxon), and $K \ge 12$ (`m=100` Holm Wilcoxon).

> **Goodfetch Dual-Harness Reference Pattern (`W12-A01`, `ADR 0025`, `ADR 0071`, `ADR 0140`):** Separate functional verification (`xtask` + `T0`–`T4` tiered CI) from performance metrology (`goodfetch-bench`), sharing ground-truth fixtures (`proving-ground/`) and deterministic `CountedWork` counters (`ci/quality-register.toml`: `55` enforced / `137` telemetry rows, `4` expiring exceptions) while never sharing parallel test slots or debug builds. Every comparative benchmark enforces `same_work` plus an independent `verified success` oracle (`ADR 0025`).

### Stage 1 — Local Developer Profiling & Microbenchmarking

- **Microbenchmarking (`0 €` OSS):**
  - **Rust (`1.99–1.100.1`):** `divan 0.1.21` (`W4-T04`), `criterion.rs 0.8.2` (`W4-T03`), and **`tango-bench v0.9.0`** (`W4-T02`, **concurrent lock-step shared-memory commpage barrier** across `2` processes on Linux/macOS/`windows-2022` — eliminates thermal drift [`W4-F01` cuts `SE` `19.15×` vs unpaired] while introducing shared-cache/bandwidth coupling distinct from serial `AB`/`BA`) with `std::hint::black_box` (compiler barrier only, `0` HW fences, `W1-A14`). Note Cargo `[profile.bench]` inherits `[profile.release]` defaults (`codegen-units = 16` unless explicitly pinned).
  - **C/C++:** **`Google Benchmark v1.10.0` (`2026-10-14`, `W4-T11`)** or **`martinus/nanobench v4.6.0` (`2026-08-14`, `MIT`, Active, `W4-T12`** — distinct from `andreas-abel/nanoBench` `AGPL-3.0` `W1-T16`, `W4-A01`). **Hard rule (`W4-F02`):** never call `PauseTiming()`/`ResumeTiming()` on kernels `< 35 µs` (`350 ns` pause overhead inflates a `50 ns` kernel `8.0×` and collapses a `2.0×` speedup to `1.07×`).
  - **CLI & Multi-Language:** `poop 0.5.0` (`W4-T19`, Linux PMU cycles/instructions/branches/faults + peak RSS) and `hyperfine v2.0.0 --warmup 3 --runs 20`.
  - **Zig (`0.17.1`, `2026-11-02`) / Swift (`6.2–6.4`):** Zig `0.17+` renamed `lang.OptimizeMode` to **`lang.Optimize`** (`-Doptimize=fast` / `debug` / `safe` / `small`; pass `-fllvm` when testing ELF `LLD` layout flags); Swift **`ordo-one/benchmark 1.43.2` (`2026-12-08`, canonical repo, `W4-T21`)** using `some P` / `borrowing` / `~Copyable` instead of `any P` existentials (`W4-F04`: `> 24 B` existential boxing costs `11.125×` slowdown in tight loops).
- **CPU, Heap & Binary Layout Profiling:**
  ```bash
  # Local CPU flame graph with strict privacy (never auto-uploads to profiler.firefox.com)
  samply record --save-only -o profile.json.gz -- ./target/release/app --bench-fixture

  # Linux release build preserving reliable FP unwind chains (works with Linux 6.17+/6.19 deferred FP unwind_user
  # and perf/eBPF; OTel eBPF Profiler & Parca also parse .eh_frame for FP-less ELF binaries — in-kernel .sframe is not upstream)
  RUSTFLAGS="-C force-frame-pointers=yes" cargo build --profile release-bench

  # Inspect struct layout & false-sharing alignment (pad cross-thread atomics to 128 B per W2-F02)
  pahole -C MyHotStruct ./target/release/app
  cargo llvm-lines --release | head -n 30
  ```
- **Heap & Allocator Hygiene:** Run `dhat-rs 0.3.3` (`W4-T05`) `.testing()` for exact allocation counts/lifetimes; use **`KDE/heaptrack v1.5.0`** (`W4-T15`, `LGPL-2.1-or-later` preload + `GPL-2.0-or-later` GUI; Linux collector, **`HOST-ONLY`** `heaptrack_gui`/`heaptrack_print` offline analysis on macOS via Homebrew) or `jemalloc` (`W2-T01`, unarchived `2026-03-02`) with `jemalloc_pprof`. Always separate logical live heap (`stats.active`) from physical resident (`stats.resident`) and virtual address space (`stats.retained` = `0` RSS, excluded from `stats.mapped`, `W2-A01`). On Linux hosts, set `THP=madvise` + `defrag=defer` or `never` (**never `defrag=defer+madvise`**, `W2-A02`).
- **Wasm Binary Inspection Note (`V3-CD08`):** Do **not** use archived `rustwasm/twiggy` (`Archived 2026-03-14`, moved to `AlexEne/twiggy`); use `wasm-opt`, `bloaty`, and `wasm-tools` (`W1-T15`, `W4-T23`).
- **Embedded / MCU (`no_std`, ARM Cortex-M) Note (`V2 §6.4`, `V3-MR09`):** Use hardware `DWT->CYCCNT` (handling 32-bit wraparound every `25.5653 s` [`~25.6 s`] at `168 MHz`), `ITM`/`SWO` + `orbuculum V2.2.0 (2024-09-21)` (`BSD-3-Clause`) decoded into `Perfetto` (`W8-T01`), never UART `printf`.

### Stage 2a — PR-Blocking Deterministic Gates (Shared CI Runners)

Shared cloud runners exhibit `CV` from `< 0.03%` to `> 100%` (`W12-P04`), so **zero wall-clock assertions** are permitted to block PRs on shared runners (`W12-A02`). Gate strictly on deterministic signals (`1–5 min`):
1. **Output Equivalence & Structural `CountedWork` (`W3-M02`, `ADR 0140`):** Assert output/error fingerprints and one verified result per input; gate per-unit counts of parses, repeated opens, syscalls (`strace -c`), SQLite transactions, wire frames, or regex compilations against `ci/quality-register.toml` (`0` regression tolerance on measured figures; unmeasured metrics emit `?`, never `0`).
2. **Instruction & Allocation Counting:** `gungraun 0.20.1` (`W4-T01`, Valgrind Callgrind `Ir` on a fixed ISA/DBI series — noting `Cachegrind` defaults to `--cache-sim=no` since Valgrind `3.21.0`, `W1-A14`, and Valgrind is `GPL-3.0-or-later` from `3.26.0+`), `dhat-rs 0.3.3` (`W4-T05`) exact heap blocks/bytes, `ordo-one/benchmark` `MallocInterposer` (`W4-T21`) for Swift, or `Wasmtime v51.0.1` fuel (`W4-M12`, `W4-T23`) for Wasm targets.
3. **Binary & Compile-Time Ceilings:** `xtask size` compressed/uncompressed thresholds, `size_of::<T>()` compile-time assertions, and `cargo-semver-checks`.
4. **Hard Exclusion (`W4-A07`):** Builds with `ASan`/`TSan`/`MSan`/`UBSan` or coverage instrumentation are strictly confined to functional testing and banned from timed pipelines (`2×–5×` distortion).

### Stage 2b — Quiet-Host Timed Gates & Post-Merge Longitudinal CPD

- **Host Isolation (`W2-A08`, `W12-A07`):** Acquire a unified exclusive OS lock (`flock` / `LockFileEx`, `strict-exclusive` class) on a dedicated quiet host (e.g., hourly Hetzner CCX53, `CV <= 0.5%`) using **Immediate Quiet-Window Pause** (pause concurrent dev slots in-place, run once `0` builds/tests are active, resume immediately). Compare production-profile base vs candidate in randomized same-host blocks of **fresh process launches** (CLI) or independent daemon lifetimes (steady state). Attest two-tier **`HostIdentity`** (`W1-Q1`): series-keyed hard tuple (`arch`, `cpu_model`, `vpmu_capability_mask`, `kernel_major_minor`, `clocksource`, `mitigations_hash`, `thp_mode`, `thp_defrag`, `cgroup_cpu_max`, `nvme_model_fw`, `fs_mount_opts`) + soft metadata.
- **Conditional Binary Layout Randomization — ELF-Only Scope (`W12-Q3`, `W1-A11`, `V3-CD01`, `X1-D15`):** Run a calibration sweep (`K = 10` seeds) per benchmark family to measure $\sigma_{\text{build}}$. If $\sigma_{\text{build}} \le 0.5\%$, single-layout Stage 2b suffices with quarterly re-check. Whenever $\sigma_{\text{build}} > 0.5\%$ or when gating hot-loop CPU/compiler/PGO/LTO changes on **Linux ELF** targets, build $K \ge 5$ (or `K >= 6` / `K >= 12` for Holm Wilcoxon floors) randomized binaries via **ELF `ld.lld`** (`--shuffle-sections` and `--randomize-section-padding` exist **ONLY in `lld/ELF`** as of `llvmorg-23.1.7`, NOT `lld/MachO` or `lld/COFF` — on macOS/Windows use format-native order-file randomization):
  ```bash
  # ELF Linux only (ld.lld); seed 0 = random, -1 = reverse
  RUSTFLAGS="-C link-arg=-fuse-ld=lld -C link-arg=-Wl,--shuffle-sections=*=$SEED \
    -C link-arg=-Wl,--randomize-section-padding=$SEED -C link-arg=-Wl,--pack-dyn-relocs=relr" \
    cargo build --profile release-bench
  ```
  Never rely on `setarch -R` (`ASLR` off) for comparative timing — it converts visible layout variance into invisible deterministic bias (`W1-P08`, `W2-A07`).
- **Statistical Decision Layer (`W3-Q3`, `W3-Q7`, `V3-MR03`):**
  - Export raw paired `(A_k, B_k)` samples from `tango-bench` (`W4-T02`), `poop` (`W4-T19`), or `BenchExec 3.38` (`W12-T09`) into ONE unified `W3` decision layer: **Holm–Bonferroni** across all $m$ benchmarks + **fixed product `SESOI`/`ROPE`** tested via `TOST` (`W3-F09`) + null-centered bootstrap/permutation with Phipson–Smyth `(1+b)/(1+B)` (`B >= 1,999` for `m=100`, `B >= 3,839` for `m=192`, `W12-F04`) and studentized permutation `Brunner–Munzel` (`W3-F10`). Profile only after an outcome shifts, then repeat uninstrumented.
  - **Anytime-Valid Early Stopping (`V3-MR03`):** Closed-form Gaussian `mSPRT` (`W3-F12`) requires **known/calibrated $\sigma$** — plugging estimated $\hat{\sigma}_n$ at small Stage 2b sample sizes (`n = 3..12`) inflates FPR above $\alpha$. For optional capped-horizon early stopping at small $n$, use **scale-invariant $t$-test e-processes** (Pérez-Ortiz et al. 2024) or **self-normalized / empirical-Bernstein confidence sequences** (Howard et al. 2021).
  - **Empirical Gate Calibration (`W3-M15`, `X2-D03`):** Certify `FPR < 1%` at `95%` confidence via `0/299` (one-sided) or `0/368` (two-sided) clean `A/A` replays across the entire verdict pipeline (`0/200` gives `1.48670%` 1-sided / `1.82753%` 2-sided).
- **Post-Merge CPD & Culprit Finding:** Persist checkpoint series outside ephemeral `target/` dirs (`W12-A09`), run **`Apache Otava 0.8.1-incubating (2026-12-08)`** (`W12-T01`, `Apache-2.0`, aliasing `W3-T05`) or full $(\tau, \kappa)$ `E-Divisive` (`B >= 1,999`), and trigger **Bayesian noisy binary search (`FACF`, `W12-P09`)** on regressions rather than naive single-probe bisect (`39.36%` wrong-revert rate at `8%` noise over `64` commits, `W12-F02`). Trigger debt-bounded full runs by commit volume (`N/10` merges) instead of blind nightly crons (`W12-A07`).
- **PGO & `LLVM BOLT` Discipline (`W1-A12`, `W4-A04` alias):** Enforce strictly disjoint `HELD_OUT ∩ TRAINING == ∅`. Attempt `LLVM BOLT` on Rust/C++ static-PIE binaries **only on `LLVM 23.1+` (`2026-08-26`, `PR #204475`/`#201371`)** and bare-metal `LBR` hardware (pre-`LLVM 23` `BOLT 21` SEGFAULTed on static-PIE and regressed non-PIE `+14.9%–19.3%`).
- **KVM vPMU Fallback (`W1-A05`, `W2-Q1`, `X1-D01`):** On restricted KVM guests lacking `PEBS`/`IBS`/`LBR`/`topdown`/`RAPL` (e.g., CCX53 exposing `7` basic events), calibrate `instructions:u` empirically (`±1.5%–2.5%` tolerance vs `±0.5%–1.0%` bare-metal, `W3-Q1`), use `Valgrind`/`drcachesim` + `pahole` for false sharing, and use `-C force-frame-pointers=yes` or eBPF `.eh_frame` unwinding (`OTel eBPF Profiler`/`Parca`).

### Stage 3 — Pre-Release Load, Soak, Thermal, Durability, Chaos & Unit-Economics

- **Deterministic End-to-End Target Oracle (`ADR 0025`):** Run bursty CLI launches and separately a daemon soak (mixed sizes, reopen/reconnect, graceful shutdown) against `proving-ground/` under open-loop arrival rates (`HdrHistogram` `W3-T01`, CO-free `W3-A03`), verifying `same_work` and `verified success` before scoring throughput or `$/1,000 verified` (`W12-M07`).
- **Scale & Leak Soak:** Execute `at_scale` (`100k → 1M` items, peak memory `<= 1.5×` linear scaling) and multi-hour OLS live-heap regression soak (`W2-A14`) checking FDs, queue growth, and cross-OS physical footprints (`cgroup v2 memory.peak` minus `inactive_file`, macOS `phys_footprint`, Windows Job Objects `PeakJobMemoryUsed`, `W2-M01`). Separate cold data faults, allocator retention, and genuinely growing live state.
- **Durability & Network Chaos:** Interrupt eligible operations on disposable data and prove un-fsynced crash consistency via `dsrhaslab/lazyfs` (`W2-T18`, `LICENSE` `MIT` + `6` bundled libs vs `README` `BSD-3-Clause` badge conflict, separate from timed runs), shape WAN RTT/loss via `tc netem` + `IFB` ingress (`W2-A10`, never loopback `lo MTU=65536` `W2-F05`), and run `tokio-rs/turmoil` (`W9-T25`) for protocol correctness only — never as a wall-time proxy (`W9-A11`).
- **Energy & `SCI` (`W11-F01`, `W11-F02`, `X1-D19`, `X1-D20`):** Measure gross + matched-idle incremental `J/op` (`METRION` `W3-F03`) and `EDP` via bare-metal `RAPL` (`EnergiBridge` `W11-T01`) or Apple `IOReport` (`macmon` `W11-T08`, unprivileged model-based; `powermetrics(1)` strictly requires `sudo` and is **within-device only**, never valid for cross-device watt comparisons). On standard cloud KVM guests where `RAPL` is masked, ban uncalibrated guest `Kepler`/`Scaphandre` (`W11-A01`, noting self-hosted QEMU `qemu-vmsr-helper` must stay in its own series) and bound `SCI = ((E × I) + M) / R` via `Cloud Carbon Footprint` (`W11-T06`) / `BoaviztAPI` (`W11-T07`).

### Stage 4 — Production Observability, `<1%` Continuous Profiling & Feedback Loop

- **Continuous Profiling (`< 1%` CPU, `W11-M12`, `X1-D01`, `X1-D02`):** Deploy **`OTel eBPF Profiler`** (`W11-T11`), **`Parca`** (`W11-T13`), or **`Perforator`** (`W11-T15`) as a privileged host DaemonSet (`PARTIAL(requires privileged host DaemonSet with CAP_BPF/CAP_PERFMON/CAP_SYS_ADMIN)` on K8s; `PARTIAL(eBPF software/timer profiling FULL; hardware PMU/LBR counters restricted on cloud vPMUs)` on Cloud VMs per `V3-CD05`). Unwind native ELF frames using **`-C force-frame-pointers=yes`** (with Linux `6.17`/`6.19` deferred FP `unwind_user`) or **eBPF `.eh_frame` map unwinding** (`OTel eBPF Profiler`, `Parca` — in-kernel `.sframe` parsing is NOT merged in mainline `torvalds/linux` as of `v7.4-rc6`). Attach process-level resource attributes via **`OTEP 4719`** (`service.name`, `service.version`, etc. via anonymous `mmap`) alongside separate per-request SDK/thread-local trace correlation.
- **Runtime & OS Health:** Export stable `Tokio 1.54.1 RuntimeMetrics` (`worker_total_busy_duration`, `worker_park_count` — note `64-bit` atomics gate `target_has_atomic = "64"` and never ship `--cfg tokio_unstable` or `tokio-console` in release binaries, `W4-M03`, `D10`), `PSI` memory/I-O stalls (ignoring system `/proc/pressure/cpu` `full == 0` since Linux `5.13`, `W2-A04`), segment production telemetry by build/platform/input-size/cold-vs-resident state, and feed harvested production profiles back into Stage 1 `AutoFDO`/PGO and distilled microbenchmarks (`W12-P08`).

### Anti-Patterns & Traps Specific to `BP-01`

| Crime ID | Failure Mode | Binding Remedy |
| :--- | :--- | :--- |
| `W12-A02` | Blocking PRs with `n=5` wall-time thresholds on `8%`-CV shared runners (`14.2%` MDE blind spot) | Gate PRs solely on deterministic `CountedWork` / `gungraun` `Ir` / `dhat-rs` / binary size (`Stage 2a`) |
| `W1-A11` / `W2-A07` | Running `setarch -R` (`ASLR` off) and claiming single-build timed speedups (`Mytkowicz 2009`) | Marginalize layout bias with `K >= 5` ELF `LLD --shuffle-sections` builds (format-native order files on Mach-O/COFF) |
| `W4-A02` | Assuming Cargo `lto = false` disables all LTO | `lto = false` still runs thin local LTO; `lto = "off"` disables LTO completely (`D20`) |
| `W4-A06` | Calling Google Benchmark `PauseTiming()` on `< 35 µs` kernels (`8×` distortion, `W4-F02`) | Pre-allocate inputs outside timed loops or batch iterations so measured spans are `>= 35 µs` |
| `W1-A12` | Training PGO on benchmark holdouts or running `BOLT < 23.1` on static-PIE binaries | Enforce `HELD_OUT ∩ TRAINING == ∅`; require `LLVM 23.1+` (`PR #204475`) + LBR hardware |
| `W2-A01` | Treating `jemalloc stats.retained` as RSS or trusting `/proc/pid/status` `VmHWM` | Separate `stats.active` (live), `stats.resident` (physical), `stats.retained` (virtual); use `PSS`/`cgroup v2` |
| `W12-A09` | Storing CPD series inside `target/` or running `E-Divisive` with `B = 499` under Holm `m = 100` | Persist outside build dirs with `HostIdentity` key; set `B >= ceil(m/alpha) - 1` (`1,999` at `m=100`, `W12-F04`) |

---

## `BP-02` — High-Throughput Async API & WebSocket Service *(Rust Axum/Actix + Go / JVM / .NET / BEAM)*

**Canonical Crosswalk:** `BP-02` (`W12 §8.1` Blueprint 2 · Primary annexes: `W2`, `W3`, `W4`, `W5`, `W9`, `W11`, `W12`).

**Operational Contract:** Model HTTP transactions and long-lived WebSocket sessions **separately**. Define success as a correctly correlated client reply with expected payload, sequence, and required acknowledgment; track **WebSocket handshake as its own separate metric**. Use a held-out mix of sessions, per-session message rates, key skew, payload sizes, slow consumers, and cancellations, preserving client monotonic intended/send/receive timestamps and trace IDs.

### Target Archetype, SLOs, Key Metrics & Budget Formulas

| Metric Domain | Canonical ID(s) | Typical Production / CI Budget Template | Primary Measurement Mechanism |
| :--- | :--- | :--- | :--- |
| **Open-Loop Tail Latency & Goodput** | `W3-M01`, `W3-M06` *(alias `W9-M01`)*, `W12-M10` | `p99 <= 50 ms`, `p99.9 <= 150 ms` at target RPS with `0` CO and `dropped_iterations <= 0.1%` | `Nighthawk` (`W9-T02`), `Hyperfoil` (`W9-T03`), `wrk2` (`W9-T04`), `oha v1.17.0 --latency-correction` (`W9-T05`) |
| **Async Reactor & Scheduler Saturation** | `W4-M03`, `W5-M08`, `W5-M11`, `W5-M12`, `W2-M07` | Tokio busy `< 70%`; `nr_throttled / nr_periods <= 1%`; `0` Loom pins `> 5 ms`; BEAM exposure-weighted sched util `< 70%` | Stable `Tokio 1.54.1 RuntimeMetrics`, `cgroup v2 cpu.stat`, `jdk.VirtualThreadPinned`, Go `/sched/latencies`, `msacc` |
| **GC Overhead (`LBO`) & Pause (`MMU`/`TTSP`)** | `W5-M01`, `W5-M02`, `W5-M03`, `W5-M09`, `W5-M10` | `MMU(50 ms) >= 0.85`; Go GC CPU `< 15%` (`GOMEMLIMIT` at `80%–85%` `memory.max`); `LBO` (`MDC` baseline) on Pareto | `JFR`, `async-profiler v4.6` (`W5-T02`), `dotnet-counters` (`W5-T10`), Go `runtime/metrics` |
| **Network, Connection Pools & Proxy Tax** | `W9-M02`, `W9-M08`, `W9-M11`, `W9-M12` | Ephemeral port util `< 70%`; DB pool wait `< 5 ms`; isolated CNI vs mesh proxy tax | `Cilium` eBPF (`W2-T15`), `W9-F02`, `PgBouncer` metrics, `W9-P08` |
| **Unit Economics & Carbon** | `W11-M06`, `W11-M08`, `W11-M11` | `$/1M SLO-compliant reqs` & `gCO2eq / 1k verified reqs` (`SCI`) non-regression on Pareto | `OpenCost` (`W11-T21`), `FOCUS 1.3/1.4` (`W11-P16`), `W11-F02` |

**Core Budget Formulas:**
- **Kubernetes `cpu.max` Quota Throttling (`W2-F04`):** $t_{\text{active}} = \min(P, (Q + B)/T)$, $t_{\text{stall}} = \max(0, P - t_{\text{active}})$. With period $P = 100\text{ ms}$, `limits.cpu = "1"` ($Q = 100\text{ ms}, B = 0$), and $T = 4$ bursting threads (GC, JIT, or Tokio workers), quota drains in **`25.0 ms`**, freezing ALL threads in the pod for **`75.0 ms` (`75%` stall duty cycle)** even at low average CPU! Adding `cpu.max.burst = 100 ms` doubles burst active time to `50.0 ms`, and unsetting `limits.cpu` (or using `Guaranteed` QoS + `CPU Manager static`) removes the cliff completely.
- **Load-Generator `TIME_WAIT` Exhaustion (`W9-F02`):** $\lambda_{\text{conn,max}} = (M \cdot P_{\text{avail}}) / T_{\text{TW}}$, $\lambda_{\text{req,max}} = K \cdot \lambda_{\text{conn,max}}$. On default Linux (`[32768, 60999]`, $P_{\text{avail}} = 28{,}232$, $T_{\text{TW}} = 60\text{ s}$), short-lived connections ($K=1, M=1$) exhaust ephemeral ports at **`470.53 conn/s`** (`1,075.20 conn/s` even when widened to `[1024, 65535]`); HTTP keep-alive ($K = 100$) raises capacity to **`47,053.33 req/s`**. Also size Linux `nf_conntrack_max` (120 s `TIME_WAIT` hold under `kube-proxy`) or replace `kube-proxy` with `Cilium` eBPF (`W2-T15`, `W9-Q2`).
- **Fan-Out & Multi-Tier E2E Latency (`W12-F03`, `W3-F05`):** For $K = 8$ parallel shards each with `p99` exceedance $p_{\text{slow}} = 0.01$, unhedged parent exceedance jumps to $P_{\text{fanout}} = 1 - (1 - 0.01)^8 = \mathbf{7.73\%}$, demanding per-shard compliance $q_{\text{shard}} = 0.99^{1/8} = \mathbf{p99.874}$ unless 2-replica hedging is applied ($P_{\text{hedged}} = 0.080\%$, **`96.6×`** risk drop).
- **Little's Law Bulkhead Sizing (`W3-F02`, `W5-Q5`):** $L_{\max} = \lambda_{\text{admitted}} \cdot W_{\text{measured}}$ (using measured mean latency, **never** $K / W_{\text{SLO}}$ which understates capacity `10×` in `W3-F02`). Lightweight concurrency (Tokio tasks, Go goroutines, JVM Virtual Threads, BEAM processes) removes OS-thread backpressure and requires explicit app-to-DB concurrency semaphores + adaptive `LIFO` load shedding (`W3-A06`).
- **Go `GOMEMLIMIT` Thrash Cliff (`W5-F02`):** Setting `GOMEMLIMIT` too close to live heap (`465 MiB` vs `400 MiB` live + `50 MiB` runtime) spikes GC CPU to `67.33%`, engaging Go's `50%` GC CPU limiter and letting RSS breach the limit; pin `GOMEMLIMIT` to `80%–85%` of `cgroup v2 memory.max` (`W5-A08`).
- **PQC TLS 1.3 `X25519MLKEM768` & QUIC `3×` Anti-Amplification (`RFC 10024` Aug 2026, `NIST FIPS 203`, applying `V3-CD10`):** Hybrid `X25519MLKEM768` expands client `key_share` to **`1,216 B`** (`1,184 + 32`, wire order reversed as `ML-KEM-768 || X25519` per `RFC 10024 §3.1`, whereas `SecP256r1MLKEM768` `1,249 B` puts `secp256r1` first) and server `key_share` to **`1,120 B`** (`1,088 + 32`), pushing `ClientHello` to `~1.5–2.3 KiB` (splitting across 2 TCP segments or 2+ QUIC Initial datagrams). Under **`RFC 9000 §8.1`**, an unvalidated QUIC server may send at most **`3 × bytes_received_from_client`**: a single `1,200 B` padded client Initial grants a `3,600 B` server send allowance, while a received 2-packet Initial (`~2,400 B`) actually *expands* the allowance to `~7,200 B`. The `+1 RTT` anti-amplification stall triggers specifically when (a) **one packet of the 2-packet client Initial is lost or reordered** (capping server send allowance at `3,600 B`), OR (b) the **server's first flight (`ServerHello` `1,120 B` share + uncompressed X.509 cert chain or PQ ML-DSA signatures) exceeds `3,600 B`** against a single `1,200 B` Initial.

### Stage 1 — Local Developer Profiling & Microbenchmarking

- **3-Step Differential Attribution Before Blaming a Framework (`W9-Q4`):** Run the single-variable framework probe from [Backend, Distributed & Edge §1](../07-frameworks/backend-distributed-edge.md#13-single-variable-framework-diagnostic-probes-evidenceframework-probesjson) (`Axum`, `Actix Web`, `Gin`, `Fiber`, `Spring Boot`, `Quarkus`, `ASP.NET Core`): (1) benchmark bare echo/JSON baseline (never using **sunset/archived `TechEmpower/FrameworkBenchmarks` (`2026-03-24`)** `Plaintext` ranks, `W9-A01`/`X3-03`); (2) inspect runtime saturation (`Tokio 1.54.1 RuntimeMetrics`, `jdk.VirtualThreadPinned`, Go `GOMEMLIMIT` GC fraction, BEAM exposure-weighted `msacc`); (3) run causal/off-CPU profiling (`plasma-umass/coz v0.2.5` [has macOS ARM64 Mach/`kperf` port, `X1-D16`; note `alexcrichton/coz-rs` is archived and `BCOZ` requires modified Linux `5.3.7` / Ubuntu `20.04`]; `perf`; `async-profiler v4.6`; `fgprof v0.9.5`). Repeat one fixture with a controlled store delay and one slow consumer so pre-poll, in-store, and post-enqueue bottlenecks separate cleanly.
- **Per-Runtime Local Stack (`0 €` OSS):**
  - **Rust (`Axum`/`Actix`/`compio`/`Seastar`):** `criterion`/`divan`/`tango-bench` (`W4-T02..T04`), stable `Tokio 1.54.1 RuntimeMetrics` (`W4-M03`, `D10`), `samply --save-only` (`W4-T06`). When evaluating thread-per-core `io_uring` (`compio` `W4-T10` — falls back to `kqueue` readiness on macOS per `V3-MR07`; `Seastar` `W4-T18`), always test under **Zipfian skew ($\alpha \ge 1.0$, `W4-Q8`)** to expose hot-shard collapse and note default Docker/K8s seccomp blocks `io_uring_setup` (`EPERM`, `W4-Q2`).
  - **Go (`1.23–1.27`, `Go 1.27.5` `2026-12-08`):** Use `for b.Loop()` (`Go 1.24+`, refined in `Go 1.26` to fix `#73137` inlining distortion, `W5-A09`) + `benchstat` (`W5-T13`), `pprof` (`W5-T14`), `fgprof v0.9.5` (`W5-T16`) for off-CPU waits, and `go tool trace` + `FlightRecorder` (`W5-T15`). Verify native cgroup-aware `GOMAXPROCS` (`Go 1.25+`, `W5-M11`) and `Green Tea GC` (`Go 1.26`, `8 KiB` spans → use Linux `mTHP` `16 KiB`/`64 KiB` orders, `W5-Q2`).
  - **JVM (`Java 21–27`, `OpenJDK 27.0.1.1` `2026-11-17`):** `JMH 1.37` (`W5-T01`) with compiler blackholes and `>= 5` forks (`W5-A01`, `Krun` `7` VMs + `C/GCC` baseline), **`async-profiler v4.6` (`2026-10-19`, `W5-T02`, `--event ctimer` on KVM VMs)**, **`JDK 25+ JEP 509`** (`CLOCK_THREAD_CPUTIME_ID` JFR sampling), `JOL 0.17` (`W5-T04`, `JEP 519` `8 B` compact object headers, `W5-F03`), and `jdk.VirtualThreadPinned` (`JEP 491` unmounts `synchronized`, JNI/FFM still pin, `W5-M08`).
  - **`.NET` (`8–11`, `.NET 11.0.1` `2026-12-09`):** `BenchmarkDotNet v0.15.8` (`W5-T09`, `Perfolizer`, `[MemoryDiagnoser]` — **note CoreCLR `DisassemblyDiagnoser` rejects macOS and `[HardwareCounters]` is Windows 8+ Admin ETW ONLY**, `X2-D21`), `dotnet-trace` / `dotnet-counters` (`W5-T10`), `PerfView v4.0.2` (`W5-T11`), `.NET DATAS` (`W5-M09`), and note **`NBomber v6.7.1`** (`W9-T13`) requires a paid commercial license (`NBomber License Agreement 3.2`) for organizations.
  - **BEAM (`OTP-29.2` / `Benchee 1.5.1`):** `tprof`, `msacc` (`W5-T18`, always aggregate scheduler utilization via exposure-weighted `sum(Δactive)/sum(Δtotal)`, `X2-D28`), `observer_cli v2.0.0` (`W5-T19`); verify zero unmarked blocking NIFs (`> 1 ms` violates `CONTEXT_REDS = 4000` fairness and inflates peer wait `8.45×`, `W5-F05` — mark `ERL_NIF_DIRTY_JOB_CPU_BOUND`) and zero `refc` binary leaks (`W5-A10`).

### Stage 2a — PR-Blocking Deterministic Gates (Shared CI Runners)

1. **WebSocket Ordering, Uniqueness & Cancellation Cleanup:** Assert ordered, unique application replies and complete cancellation/disconnect resource cleanup in PR CI—dropping or reordering messages fails correctness even if queue depth or instruction counts shrink. Keep HTTP and WebSocket budgets strictly distinct.
2. **Per-Request Allocation Ceilings:** `testing.B -benchmem` (`B/op`, `allocs/op`), `JMH -prof gc`, `BenchmarkDotNet [MemoryDiagnoser]`, or `dhat-rs` (`W4-T05`) for codecs, middleware, and serialization paths.
3. **Protocol & Query Amplification `CountedWork` (`W9-M04`, `W9-F01`):** Assert `Query Amplification Ratio <= 1` per RPC endpoint (catching `N+1` queries that inflate intra-AZ latency `9.0×` and cross-AZ `14.25×` while hiding on localhost), wire-payload byte snapshots, and container image size budgets.
4. **Runtime Safety Static Checks:** Block `tokio_unstable` in release builds, block unmarked `cpu.limits` without burst/pinning in K8s manifests (`W2-A05`), and assert bounded WebSocket outbound queues (`W9-A12`).

### Stage 2b — Quiet-Host Timed Gates & Post-Merge Longitudinal CPD

- **Co-Located Disjoint-Core Harness (`BenchExec 3.38` `W12-T09`):** Pin service and open-loop load generator to disjoint physical cores / NUMA nodes on an exclusively locked host (`strict-exclusive`), verifying generator headroom against a trivial responder first and enforcing the mandatory **Generator Health Tuple** (`W3-Q5`, `W9-A02`): `{mode, target_rps, achieved_rps, schedule_lag_p99_ms, dropped_iterations, client_cpu_pct, ephemeral_port_util_pct}` — **fail closed** if `dropped_iterations > 0.1%`, `schedule_lag_p99 > 5%` of `p99`, `client_cpu > 75%`, or `ephemeral_port_util > 70%`.
- **Unified `W3` Statistical Engine (`W3-Q3`, `V3-MR03`):** Feed raw per-fork/per-block samples into Holm-adjusted `TOST`/`ROPE` + studentized permutation `Brunner–Munzel` (`W3-F08`..`W3-F10`). Across JIT runtimes (`JMH`, `BenchmarkDotNet`), run `F >= 5` independent forks and classify each fork via `Krun`/`Traini 2023` (`W5-P01`, `W5-P02`, `W5-Q4`) — never peek at `A vs B` to stop warmup, and report `% non-steady-state forks`. Use scale-invariant $t$-e-processes / empirical-Bernstein CS (not known-$\sigma$ `mSPRT`) if early-stopping small-$n$ blocks (`V3-MR03`).
- **Mandatory JVM Multi-Heap Sweep (`W5-Q6`, `W5-Q7`, `W5-A12`):** Run a post-merge debt-bounded `3`-point heap sweep (`1.5×`, `2×`, `4× H_min`) comparing `G1` vs `Gen ZGC` vs `Parallel` on the **2D `(p99.9 Latency, LBO CPU [vs MDC] / $/1M reqs & SCI)` Pareto frontier** so `15%–63%` concurrent-GC `LBO` taxes (`W5-M03`, `W5-P06`) and allocation-rate regressions cannot hide behind oversized `4×` heaps. Pair with weekly sheriffing (`W12-A04`).
- **CPD & Auto-Bisect:** Track post-merge series in `Apache Otava 0.8.1-incubating` (`W12-T01`) or `Horreum 0.19.2` (`W12-T03`) + `Conbench` (`W12-T10`), bisecting regressions via `FACF` (`W12-P09`).

### Stage 3 — Pre-Release Load, Soak, Chaos & Unit-Economics (`$/goodput`, `SCI`)

- **Strict Open-Loop CO-Resistant Load (`W3-A03`, `W3-F06`, `X3-01`, `X3-02`):**
  ```bash
  # Open-loop HTTP/2 load with native HdrHistogram (Nighthawk, Apache-2.0; remember --rps is PER WORKER!)
  nighthawk_client --open-loop --concurrency 4 --rps 1250 --connections 64 --duration 600 \
    --h2 --output-format json https://staging-api.internal/v1/items

  # Lightweight Rust alternative with explicit CO latency correction (oha v1.17.0, MIT; log pacer lag separately)
  oha -q 5000 -z 600s --latency-correction --output-format json https://staging-api.internal/v1/items
  ```
  Use `Nighthawk` (`--open-loop`, summing `N × --rps`), `Hyperfoil` (`W9-T03`), `wrk2` (`W9-T04` — **must disclose `-B`/`-U` pipelining flags, calibration reset, `gettimeofday()` NTP discipline, and both histogram sample count and `complete` count per `X3-01`**), `oha v1.17.0 --latency-correction` (`W9-T05`), `h2load --rps` (`W9-T07`, per-client rate), or `k6` `constant-arrival-rate` (`W9-T01`, `AGPL-3.0`). **NEVER use `Vegeta` (`W9-T06`) for CO-corrected tail SLOs** (`attack.go:548-610` lacks native CO correction) and never use closed-loop `wrk`/`Locust` defaults for public APIs (`W3-F06` proves `1,901×` `p99` distortion under a `1 s` freeze).
- **CNI, Service-Mesh & PQC Handshake Validation (`W2-Q7`, `W9-A10`, `V3-CD10`):** Benchmark baseline pod-to-pod over **`Cilium` eBPF** (`W2-T15`) *before* enabling Envoy sidecars vs Istio Ambient so sidecar double-proxy tax (`+269%` `p99` / `+163%` vCPU, `W9-P08`) is attributed cleanly. Test both classical `X25519` and PQC `X25519MLKEM768` over emulated WAN (`tc netem` + `IFB` ingress, `1,280 B` and `1,500 B` path MTUs) verifying `RFC 8879` cert compression and zero unexpected `HelloRetryRequest` / QUIC `3×` anti-amplification `+1 RTT` stalls.
- **Metastability, Chaos, Backlog Drain & `24 h` Soak:** Cross independent session-arrival rate with message rate and fan-out; ramp, hold, spike (`2×–5×`), inject slow-shard faults via `Toxiproxy` (`W9-T22`) / `Chaos Mesh` (`W9-T23`), **then reduce demand and observe backlog drain**. Verify bounded queues (`CoDel` `RFC 8289` / server-side adaptive `LIFO`, `W3-A06`), request coalescing (`singleflight`), WebSocket `bufferedAmount` backpressure under slow consumers (`W9-A12`), zero duplicate sends, bounded memory per live session, zero monotonic heap/FD growth, and `K8s` `nr_throttled <= 1%`.
- **Mandatory Release Unit-Economics & Carbon Gate (`W11-Q7`, `W11-M08`, `V3-CD02`):** Compute **`$/1M SLO-compliant reqs`** (including cross-AZ egress `$0.02/GB` — `$4.00/1M reqs` at `200 kB` round-trip, `W11-F03` stateless RPC comparison using drain/warmup availability $\frac{T_{\text{boot}}}{1/\lambda + T_{\text{boot}}}$, NOT stateful 2-hour checkpoint rollback!) and **`SCI` (`ISO/IEC 21031:2024`, `W11-F02`)** including embodied carbon $M = TE \cdot (TiR/EL) \cdot (RR/ToR)$ on a non-convex 5D Pareto frontier (`p99`, `goodput`, `J/op`, `SCI`, `$/goodput`, `W3-F14`).

### Stage 4 — Production Observability, `<1%` Profiling, Burn-Rate SLOs & Post-Kayenta Canaries

- **OTel 4-Signal Convergence (`W11-M13`, `W12-Q7`, `X1-D02`):** Pair **Prometheus Native Histograms** (`W11-T20`, never averaging scalar percentiles across pods, `W3-F07`) with **OpenMetrics Exemplars** carrying `trace_id`/`span_id`, tail-sampled traces (`1%` head sampling is **`94.15%` blind** to a `60 s` `p99.9` incident vs `100%` capture at identical storage via tail sampling, `W11-F05`), and **`OTLP v1.10+` Profiles** (`OTEP 4719` supplies process-level resource attributes via `mmap`, paired with SDK/thread-local span context for request correlation).
- **Hybrid `< 1%` Continuous Profiling (`§3.8`, `V3-CD05`, `X1-D01`):** Deploy `OTel eBPF Profiler` (`W11-T11`), `OBI`/`Beyla` (`W11-T12`), or `Parca` (`W11-T13`) as a privileged host DaemonSet (`PARTIAL` on Containers/K8s and Cloud VMs per `V3-CD05`), combining **`-C force-frame-pointers=yes` / eBPF `.eh_frame` tables** for Rust/Go native frames (Linux `6.17`/`6.19` deferred FP `unwind_user`; no upstream kernel `SFrame`) with runtime eBPF walkers / `-XX:+PreserveFramePointer` for JVM/CLR/BEAM JIT frames (`W5-Q3`). Feed fleet profiles into automated continuous Go/Rust PGO.
- **Multi-Window Burn-Rate SLOs (`W11-F04`, `V3-MR06`):** Implement Google SRE Table 5-8 pairs (`2%` budget in `1 h`/`5 m` fast page; `5%` in `6 h`/`30 m` moderate page; `10%` in `72 h`/`6 h` ticket), noting $t_{\text{detect}}(e) = W_{\text{long}} \cdot (e_{\text{thresh}}/e)$ applies strictly for $e > e_{\text{thresh}}$ under stationary traffic.
- **Post-Kayenta Canaries (`W11-A12`, `W11-P15`, `X2-D05`):** Replace archived **`spinnaker/kayenta` (`Archived 2025-12-20`)** with **`Argo Rollouts`** (`W11-T22`) driven by **anytime-valid `mSPRT` (`W3-F12`)** (eliminating **`24.79%`** optional-stopping FPR at `20` equal-spaced two-sided Gaussian $\alpha=0.05$ looks per Armitage et al. 1969).

### Anti-Patterns & Traps Specific to `BP-02`

| Crime ID | Failure Mode | Binding Remedy |
| :--- | :--- | :--- |
| `W2-A05` | Setting K8s `limits.cpu` on multi-threaded APIs (`75 ms` freeze per `100 ms` period, `W2-F04`) | Unset `limits.cpu` (Burstable with sized `requests`) or use `Guaranteed` QoS + `CPU Manager static` / `cpu.max.burst` |
| `W3-A03` / `W9-A02` | Benchmarking public APIs with closed-loop `wrk`/`Locust`, `Vegeta` (no native CO), or undisclosed `wrk2` `-B` pipelining | Use open-loop `Nighthawk`/`Hyperfoil`/`wrk2` (disclosing `-B`/`-U`/calibration)/`oha --latency-correction` + fail-closed Generator Health Tuple |
| `W5-A02` | Profiling JVM with safepoint-biased samplers (`W5-F04`: `85%/15%` flips to `40%/60%`) | Use `async-profiler v4.6` (`ctimer` on KVM) or `JDK 25+ JEP 509` CPU-time JFR sampling |
| `W5-A08` | Setting Go `GOMEMLIMIT` near `95%+` of container RAM (`50%` GC CPU thrash cliff, `W5-F02`) | Set `GOMEMLIMIT` to `80%–85%` of `cgroup v2 memory.max` and alert on `/gc/limiter/classes/gc-assist` |
| `W2-A02` | Enabling `THP defrag=defer+madvise` on JVM/.NET/Go pods (synchronous compaction stalls) | Use `THP=madvise` + `defrag=defer` for JVM/.NET, `mTHP` (`16/64 KiB`) for Go `1.26+` Green Tea GC |
| `W3-A04` / `W11-A08` | Averaging pod `p99`s (`55` vs `100 ms`, `W3-F07`) or using `1%` head sampling (`94%` blind, `W11-F05`) | Aggregate with Prometheus Native Histograms / `DDSketch` + Exemplars and tail-based trace sampling |
| `W11-T23` | Deploying archived `spinnaker/kayenta` (`2025-12-20`) or unadjusted peeking on canaries (`24.79%` FPR @ 20 looks) | Deploy `Argo Rollouts` + anytime-valid `mSPRT` (`W11-P15`, `W3-F12`) |

---

### Cross-Links

- **Layer Deep-Dives:** [Silicon, Binary & Compiler](../02-silicon-binary-compiler-formal.md) · [Memory, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md) · [Methodology & Statistics](../05-scientific-methodology-and-statistics.md)
- **Language & Framework Guides:** [Systems Languages](../06-languages/systems.md) · [Managed / JIT / GC](../06-languages/managed-jit-gc.md) · [Backend, Distributed & Edge](../07-frameworks/backend-distributed-edge.md)
- **Catalogs & Case Studies:** [OSS Tools Catalog](../09-oss-tools-catalog.md) · [Industrial Case Studies & Agentic Perf](../10-industrial-case-studies-and-agentic-perf.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md) · [Verification Ledger](../12-verification-ledger-and-cross-model-protocol.md)
- **Sibling Blueprints:** [Node/TS & Scripting (`BP-03`)](./node-ts-apps.md) · [Full-Stack Web (`BP-04`)](./fullstack-web.md) · [Desktop, Mobile & Games (`BP-05`/`06`/`09`)](./desktop-mobile.md) · [Python, AI & GPU (`BP-07`)](./python-ai-gpu.md) · [Databases & Distributed (`BP-08`)](./databases-distributed.md)
