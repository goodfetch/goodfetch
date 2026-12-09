# Universal Application Performance Testing — Consolidated Cross-Model Engineering Wiki

**Edition Date:** `2026-12-09` · **Architecture:** `26` atomic, portable, self-contained Markdown pages + unified executable [`./cross-model-review-kit/`](./cross-model-review-kit/README.md) · **Cross-Model Consolidation Baseline:** Fused from **two blind independent frontier builds** (**Gemini 4 Neon XHigh** × **GPT-6.2-Astra XHigh**) and **`100` primary-source-arbitrated divergences** (`X1` [`26`] + `X2` [`42`] + `X3` [`32`]: `14` `RUN_A_WINS`, `43` `RUN_B_WINS`, `35` `BOTH_REFINED_MERGED`, `8` `BOTH_WRONG_CORRECTED`), covering `81+` independently executed mathematical/statistical formulas, `582` deduplicated glossary terms (`572` core + `10` governance), `228` peer-reviewed papers/standards (`225` unique verified DOIs, `71` arXiv IDs), `21` Python PEPs, `295` deduplicated active/reference OSS tools + `258` carry-forward docs/resources, `17` archived GitHub repos + `3` unarchived-retired/EOL warnings, `28` industrial case studies, `9` E2E blueprints (`BP-01`–`BP-09`), `46` disambiguations (`D01`–`D46`), `76` benchmarking crimes, and `23` explicitly disclosed `[UNVERIFIED — MEMORY]` / unresolved-upstream items.

---

## 1. Scope & Architecture Map

This engineering wiki provides an actionable, primary-source-verified reference covering **every measurable performance dimension (`12`), architectural layer (`L1`–`L8`), execution environment (`7`), language runtime (`15+` paradigms), application framework (`40+`), and full-lifecycle CI/CD & production observability blueprint (`BP-01`–`BP-09`)**. Start with the accepted user outcome and the event that ends the clock: a compiler count, a server span, and a client receipt can each be exact while answering completely different questions.

```mermaid
flowchart TD
    IDX["Index & Navigation Hub"] --> M01["01 Unified 12x8x7 Dimensions Matrix & Env Walls"]
    M01 --> L12["02 Silicon, Binary, Compiler, Formal & Embedded"]
    M01 --> L1G["03 GPU, NPU, Graphics & AI Hardware"]
    M01 --> L38["04 Memory, Caches, OS, I/O, Network, Energy & Obs"]
    M01 --> STAT["05 Scientific Methodology, Queueing, Stats & CPD"]

    L12 --> LANG["06 Languages: Systems / Managed JIT-GC / Dynamic"]
    L38 --> LANG
    STAT --> LANG

    LANG --> FW["07 Frameworks: Web / Mobile-Desktop-Games / Backend / DB / AI-LLM"]
    L1G --> FW

    FW --> BP["08 E2E Application Blueprints (BP-01 through BP-09)"]
    STAT --> BP

    BP --> OSS["09 Master OSS Tools Catalog (295 Active + 17 Archived + 3 EOL)"]
    BP --> CASE["10 Industrial Case Studies (28) & Agentic Perf"]
    BP --> PLAY["11 Playbooks, 46 Disambiguations & 76 Crimes"]
    OSS --> VER["12 Verification Ledger (100 Verdicts) & Cross-Model Review Kit"]
    CASE --> VER
    PLAY --> VER
    VER --> GLOS["13 A-Z Operational Glossary (582 Unique Terms)"]
    VER --> BIB["14 Verified Primary Bibliography (228 Papers, 21 PEPs, Carry-Forward)"]
```

---

## 2. Live Cross-Model Validation Status (`2026-12-09`)

| Validation Stage / Frontier Model Family | Execution Scope & Isolation | Status (`2026-12-09`) | Raw Verified Outcome |
| :--- | :--- | :--- | :--- |
| **Gemini 4 Neon (XHigh)** | Independent blind Run A (`24`-page wiki, Master Report, Glossary, `V1`/`V2`/`V3` audits) | **Completed (`2026-12-09`)** | `64/64` Python formulas exit `0`, `203` DOIs, `40` arXiv, `268` live GitHub checks, `867 → 836` card dedup, `21/21` `V3` blind adversarial patches applied. |
| **GPT-6.2-Astra (XHigh)** | Independent zero-history blind Run B via Codex CLI (`2` sealed blind internal reviewers, executable `review.mjs` kit) | **Completed (`2026-12-09`)** | `66` formula IDs / `112` cases (`109` confirmed, `3` corrected), `2,375` scoped source items, `377` pinned GitHub repos, `54` mixed-license locators, `20` sealed internal challenges. |
| **2-Way Scientific Primary-Source Arbitration (`X1` + `X2` + `X3`)** | Full-corpus primary-source adjudication across live GitHub source/`LICENSE`/APIs, Crossref/OpenAlex/DataCite, RFC/W3C/ISO specs, silicon manuals & Python proofs | **Completed (`2026-12-09`)** | **`100` divergences adjudicated (`0` unresolved):** `14` `RUN_A_WINS`, `43` `RUN_B_WINS`, `35` `BOTH_REFINED_MERGED`, **`8` `BOTH_WRONG_CORRECTED`** (all merged into this consolidated wiki; details in [Page 12](./12-verification-ledger-and-cross-model-protocol.md)). |
| **3rd Frontier Model Family (e.g., Claude)** | Formal blind 3-family intake (`12` domain packets `W01`–`W12` + `4` full-page cluster prompts via zero-dep `review.mjs` CLI) | **Ready (`0/36` formal `review.mjs` cells)** | Ready for immediate blind execution via [`./cross-model-review-kit/README.md`](./cross-model-review-kit/README.md) (`observed-status.json` & `arbitration-log.md`). |

---

## 3. Navigation by Engineering Role

| Engineering Role | Recommended Reading Path |
| :--- | :--- |
| **Systems / Kernel / Compiler Engineer** | [01 Dimensions Matrix](./01-measurable-dimensions-matrix.md) → [02 Silicon & Binary](./02-silicon-binary-compiler-formal.md) → [04 Memory/OS/Net](./04-memory-caches-os-io-network-energy.md) → [06 Systems](./06-languages/systems.md) → [BP-01 Rust/Native](./08-e2e-app-blueprints/rust-apps.md) |
| **Frontend / Mobile / Desktop / Game Engineer** | [06 Dynamic Scripting](./06-languages/dynamic-scripting.md) → [07 Frontend Web](./07-frameworks/frontend-web.md) → [07 Mobile/Desktop/Games](./07-frameworks/mobile-desktop-games.md) → [BP-04 Full-Stack](./08-e2e-app-blueprints/fullstack-web.md) / [BP-05, BP-06, BP-09](./08-e2e-app-blueprints/desktop-mobile.md) |
| **Backend / Distributed / Database Engineer** | [05 Methodology & Stats](./05-scientific-methodology-and-statistics.md) → [06 Managed JIT/GC](./06-languages/managed-jit-gc.md) → [07 Backend/Edge](./07-frameworks/backend-distributed-edge.md) → [07 Databases](./07-frameworks/databases-storage-data.md) → [BP-02](./08-e2e-app-blueprints/rust-apps.md) / [BP-03](./08-e2e-app-blueprints/node-ts-apps.md) / [BP-08](./08-e2e-app-blueprints/databases-distributed.md) |
| **AI / ML / GPU / LLM / Agentic Engineer** | [03 GPU/NPU/AI HW](./03-gpu-npu-graphics-ai.md) → [07 AI/LLM Serving](./07-frameworks/ai-llm-serving.md) → [BP-07 Python/AI/GPU](./08-e2e-app-blueprints/python-ai-gpu.md) → [10 Cases & Agentic](./10-industrial-case-studies-and-agentic-perf.md) |
| **SRE / Observability / FinOps / Sustainability** | [01 Dimensions Matrix](./01-measurable-dimensions-matrix.md) → [04 Memory/OS/Net/Energy](./04-memory-caches-os-io-network-energy.md) → [09 OSS Catalog](./09-oss-tools-catalog.md) → [11 Playbooks & Crimes](./11-playbooks-disambiguations-and-crimes.md) |
| **CI / Perf-Gate Architect & Sheriff** | [05 Methodology & Stats](./05-scientific-methodology-and-statistics.md) → [10 Industrial Cases](./10-industrial-case-studies-and-agentic-perf.md) → [11 Playbooks & Crimes](./11-playbooks-disambiguations-and-crimes.md) → [12 Verification Ledger & Review Kit](./12-verification-ledger-and-cross-model-protocol.md) |

---

## 4. Navigation by E2E Application Archetype (`BP-01`–`BP-09`)

> **Experimental Scope Disclosure (`X3-24`):** Every blueprint (`BP-01`–`BP-09`) specifies a complete 4-stage experimental design (Stage 1 Local, Stage 2a Deterministic PR-Blocking, Stage 2b Quiet Locked Lab, Stage 3 Pre-Release Load/Soak/Chaos, Stage 4 Prod RUM/Canary). These are **proposed experimental architectures** — no target production deployment, datacenter GPU, or physical mobile handset was benchmarked live during this documentation build.

| Blueprint | Target Application Archetype | End-to-End Clock Boundary & Contract | Wiki Page |
| :-: | :--- | :--- | :--- |
| **`BP-01`** | **Systems CLI / Daemon / Crawler / Compiler** | Invocation to validated closed streams / durable acknowledgment (`CountedWork`, `gungraun`, `tango-bench`, ELF `ld.lld` layout randomization). | [08-e2e-app-blueprints/rust-apps.md](./08-e2e-app-blueprints/rust-apps.md) |
| **`BP-02`** | **High-Throughput Async API & WebSocket Service** | Open-loop ingress to validated response; separate WebSocket handshake vs ordered/unique replies & cancellation cleanup (`Nighthawk`, `wrk2`, Rust/Go/JVM/.NET/BEAM). | [08-e2e-app-blueprints/rust-apps.md](./08-e2e-app-blueprints/rust-apps.md) |
| **`BP-03`** | **Node.js / TypeScript API, Worker & CLI + Edge** | API ingress to verified response, durable idempotent job delivery + duplicate check, post-overload drain (`Node 24.24.0`/`26.15.0`, `TS 7.0.2 bin.tsc`, `Bun`, `Deno`, `workerd`, Ruby/PHP notes). | [08-e2e-app-blueprints/node-ts-apps.md](./08-e2e-app-blueprints/node-ts-apps.md) |
| **`BP-04`** | **Full-Stack Web SaaS (React 19 / Next.js SSR+RSC)** | Navigation/input to usable client state (`LCP`/`INP` top-10 cap/`CLS` strict `<`/`LoAF >= 50 ms`, `Server-Timing` + `traceparent`, field `p75` device-mix cohort reweighting). | [08-e2e-app-blueprints/fullstack-web.md](./08-e2e-app-blueprints/fullstack-web.md) |
| **`BP-05`** | **Desktop Application (Tauri vs Electron / Native)** | Signed-release cold/warm launch to editable/saved document; multi-process `sum(PSS)` / `phys_footprint` / Job Objects (never `sum(RSS)`). | [08-e2e-app-blueprints/desktop-mobile.md](./08-e2e-app-blueprints/desktop-mobile.md) |
| **`BP-06`** | **Mobile Application (iOS / Android / RN / Flutter / KMP)** | Physical-device 4-state launches (`first-install`/`process-cold`/`resident`/`warm-data`), `120 Hz` ProMotion/VRR hitches, pinned ART Baseline Profiles, `<= 32 °C` thermal control. | [08-e2e-app-blueprints/desktop-mobile.md](./08-e2e-app-blueprints/desktop-mobile.md) |
| **`BP-07`** | **Python / AI / LLM Serving, Training, RAG & Agents** | Open-loop scheduled prompt to verified answer (`TTFT` first token-bearing event, `ITL` vs inter-chunk SSE, `TPOT` $N_{\text{out}} \ge 2$, joint SLO goodput, `nsys`→`ncu`, `JAX block_until_ready()`, `CUTLASS` EULA audit). | [08-e2e-app-blueprints/python-ai-gpu.md](./08-e2e-app-blueprints/python-ai-gpu.md) |
| **`BP-08`** | **Database, Storage Engine & Distributed Streaming** | Intended transaction to explicit completion endpoint (`local commit` vs `quorum ack` vs `replica visibility` vs `durable sink`), `pgbench -R -L` skipped-tx ledger, `LazyFS` crash parity, post-spike drain. | [08-e2e-app-blueprints/databases-distributed.md](./08-e2e-app-blueprints/databases-distributed.md) |
| **`BP-09`** | **Real-Time Games / 3D Graphics & Low-Latency Audio DSP** | Cold+warm PSO pass, harmonic FPS & `1%` Low CVaR vs `p99` in ms, 4-timestamp presentation chain (`PresentMon`/`Tracy`/`RenderDoc`), Audio DSP `<= 50%` + Clang `RTSan` + `Oboe` loopback. | [08-e2e-app-blueprints/desktop-mobile.md](./08-e2e-app-blueprints/desktop-mobile.md) |

---

## 5. Complete 26-Page Sitemap by Layer (`01`–`14`)

### Foundations & Cross-Layer Architecture (`01`–`05`)

| # | Wiki Page | Core Scope (Post-Phase-4 Consolidated Ground Truth) |
| :-: | :--- | :--- |
| 1 | [index.md](./index.md) | Master navigation hub by role, archetype, and layer, architecture diagram, and live cross-model validation status table (this page). |
| 2 | [01-measurable-dimensions-matrix.md](./01-measurable-dimensions-matrix.md) | Unified `12` Dimensions × `8` Layers × `7` Environments matrix, **Missing/Denied/Unscheduled ≠ `0`** observability axiom, privilege/virtualization walls (`perf_event_paranoid`, KVM vPMU/`qemu-vmsr-helper`, K8s DaemonSets, macOS `sudo powermetrics`, Linux `UNWIND_USER_TYPE_FP` vs `.eh_frame` & `OTEP 4719` process resource attrs), and escalation ladder. |
| 3 | [02-silicon-binary-compiler-formal.md](./02-silicon-binary-compiler-formal.md) | CPU PMUs (`PEBS`/`IBS`/`SPE`/`PT`/`LBR`, `MFENCE; RDTSCP`, `t_running == 0 → unavailable`), `TMAM` / Arm Spec `109542/02` Stage 1–2 / `AMD uProf 6.0`, Roofline/`CARM` + `MLP` `transaction·cycles`, `14` µarch hazards, ELF-only `LLD --shuffle-sections`, PGO/LTO/`BOLT` (LLVM `23.1.7`)/Propeller, `binsec/binsec 0.11.3`, unlicensed `RTLF`/`SILENT` (`10.1007/978-3-032-38692-2_1`), Embedded Cortex-M `DWT->CYCCNT`/`orbuculum`. |
| 4 | [03-gpu-npu-graphics-ai.md](./03-gpu-npu-graphics-ai.md) | NVIDIA `ncu`/`nsys`/`DCGM v4.7.0`, **`AMD ROCm/rocm-systems` `therock-10.2`** (`SQ_LDS_BANK_CONFLICT` stalled cycles), **`AMD RGP v2.7.1`** (`MIT` + RGA `EULA`), **`Intel GPA 2025.1` EOL**, `OpenXLA XProf` (`v2.23.2`/`2.24.3`), Apple Metal TBDR `.atStageBoundary`-only, Peak-vs-Sustained HBM Roofline (`H100`/`H200`/`B200` `281.25 FLOP/B`), PagedAttention KV-cache block slack (`W2-F05`), `NVIDIA CUTLASS v4.9.0` `CuTeDSL` EULA, On-Device Edge ML (`ExecuTorch`/`LiteRT`/`ONNX Runtime`). |
| 5 | [04-memory-caches-os-io-network-energy.md](./04-memory-caches-os-io-network-energy.md) | 4-layer Cross-OS memory, 2D `EPT`/`NPT`, `THP defrag=defer`/`never`, `jemalloc` (unarchived `2026-03-02`), `128 B` false sharing, `EEVDF`/`PSI`/K8s `cpu.max`, `Coz v0.2.5` macOS ARM64 `kperf` vs `BCOZ` Linux `5.3.7`, `WindowsPerf` vs `wPerf`, `SNIA PTS`/`LazyFS`, PQC TLS `RFC 10024` & QUIC `RFC 9000 §8.1`, `RAPL` + `QEMU` `qemu-vmsr-helper` + gross/incremental `W3-F03`, `powermetrics(1)` within-device wall & iOS `26+` charging-zero rule, `SCI`/`SWDM v4`, FinOps Spot renewal `W11-F03`, OTel `.eh_frame` & `OTEP 4719`. |
| 6 | [05-scientific-methodology-and-statistics.md](./05-scientific-methodology-and-statistics.md) | `5`-discipline boundary, open/closed/`CO` (`HdrHistogram` synthetic drain gap `p90 = 1.5 vs 500.5 ms`), `M/M/1`/`M/M/c`/`M/G/1`/Interactive Response/Kendall/BCMP/LQN/USL/Kingman (`D/M/1` `+96.08%`), `Huang OSDI '22` (`21` body vs `22` abstract), Kalibera–Jones (fixed L3), `Krun` (`7` VMs + `C/GCC`), `MWU`/`BM`/`WEAK-NULL` `25%` FPR, `FDR = E[V/max(R, 1)]`, Clopper–Pearson `0/200` (`1.82753%`) / `0/299` / `0/368`, exact `N >= 59` NI & `WCR2` ban, Armitage peeking curve (`8.31/14.17/19.33/24.79%`), `mSPRT` + Netflix KDD '22 / `arXiv:2210.08589`, **`EVT`/`GPD` ($\xi > 0, =0, <0$ + Azuaje & Aguiar ICPE '26 `10.1145/3777884.3797817`)**, `Kaplan–Meier`/`CQR`/Partial Pooling/Pearl Backdoor, `6` sketches (`Java 25+` DataSketches), non-convex Pareto, `CPD` (`Otava v0.8.1`, `E-Divisive` $(\tau,\kappa)$ & `Q = -1`, `PELT`, `BOCPD`). |

### Language Runtimes (`06-languages/`)

| # | Wiki Page | Core Scope |
| :-: | :--- | :--- |
| 7 | [06-languages/systems.md](./06-languages/systems.md) | `Rust 1.100.1` (`gungraun`, `tango-bench` concurrent commpage barrier, `Tokio 1.54.1` 64-bit atomics, `dhat-rs`, `samply`, `compio`), `C/C++` (`Google Benchmark v1.10.0`, `martinus/nanobench v4.6.0` `2026-08-14` Active, `Catch2 v3.16.1`, `Tracy v0.15.0`, `KDE/heaptrack` macOS `HOST-ONLY`), **`Zig 0.15–0.17.1`** (`debug`/`safe`/`fast`/`small`), `Swift 6.2–6.4.3` (`ordo-one/benchmark 1.43.2`, `Xcode 27.2`), WebAssembly `3.0` & `WASI 0.3` (`Wasmtime v51.0.1` selectable `Winch`/`Cranelift`). |
| 8 | [06-languages/managed-jit-gc.md](./06-languages/managed-jit-gc.md) | JVM (**`Java 21–27.0.1.1`**, `JMH`, `async-profiler v4.6`, `LBO` empirical `MDC`, `HotSpot safepoint.cpp`, continuous-time `MMU(w)`), **`.NET 8–11.0.1`** (`BenchmarkDotNet v0.15.8` Windows-only ETW & no macOS CoreCLR Disasm, `DATAS`, `Perfolizer`), **`Go 1.23–1.27.5`** (`b.Loop()`, cgroup `GOMAXPROCS`, Green Tea GC, `GOMEMLIMIT`), BEAM (**`OTP-29.2`**, **`Benchee 1.5.1`**, exposure-weighted scheduler utilization `49/110`, `:recon`), Unified Cross-VM Warmup Protocol. |
| 9 | [06-languages/dynamic-scripting.md](./06-languages/dynamic-scripting.md) | JS/TS (V8 `Turboshaft` IR, `Array.prototype.fill` exception, `--log-ic`, **`Node 24.24.0`/`26.15.0`** `configure.py#L896-906`, **`TypeScript 7.0.2` `bin.tsc`** & archived `microsoft/typescript-go`, `Bun 1.4.5`, `Deno 2.9.9`, `workerd v1.20261208.1`), Python (`3.11–3.16`, `pymalloc` `16 KiB` `v3.10.0+` radix-tree guard, `PEP 744` freeze / `3.16` `Python/jit.c`, `Tachyon`, `Memray`, **`Scalene 2.0+` full Windows memory**), Ruby (`4.0.0` `--rjit` removal + Shopify `ZJIT` `125→101 MiB`), PHP (`8.4`/`8.5` defaults, `FrankenPHP v1.14.1`, `Swoole v6.3.1`, `Excimer`, `SPX v0.4.22`), `LuaJIT` + Additional Execution Models (`Julia`, `R`, `Fortran/MPI`, `Haskell/GHC`, `OCaml`, `Dart`, etc.). |

### Application Frameworks & Domains (`07-frameworks/`)

| # | Wiki Page | Core Scope |
| :-: | :--- | :--- |
| 10 | [07-frameworks/frontend-web.md](./07-frameworks/frontend-web.md) | CWV (`LCP` 4 parts, `INP` top-10 cap, `CLS` strict `<`, **`LoAF >= 50 ms` & `renderStart === 0`**), `React 19.3.1`/Compiler/RSC (`React Scan` → `React Doctor`), `Next.js 16.5.0`, **`Vue v3.5.47` stable (`v3.6.0-rc.18` RC)**, `Angular 22.3.2`, Svelte 5/Solid/Astro/Qwik, **`Playwright v1.65.2`**, `Browsertime v29.6.0`, `MemLab v2.0.7`, `fuite v5.0.9`, `WebPageTest` `apache` branch, `size-limit v14.3.0`, `SWDM v4`. |
| 11 | [07-frameworks/mobile-desktop-games.md](./07-frameworks/mobile-desktop-games.md) | iOS (`Instruments`/`XCTMetric`/`MetricKit` immediate vs 24 h/`Jetsam`), Android (`Macrobenchmark`/`Baseline Profiles`/`Perfetto`/`Simpleperf`), `Flashlight` (`iOS < 17` & Rosetta), Desktop (`Electron v45.7.0`, `Tauri v2.13.0`, `GTK4`, `+27.1716%` RSS distortion), Games/3D (`Unity 6000.0`, `Unreal`, `Godot`, `Bevy`, `Tracy v0.15.0`, `RenderDoc v1.47`, `PresentMon`), Audio DSP (`RTSan`, `Web Audio 1.1`, `Oboe` loopback). |
| 12 | [07-frameworks/backend-distributed-edge.md](./07-frameworks/backend-distributed-edge.md) | `13` framework diagnostic probes (Axum/Actix/Fastify/Hono/Express/FastAPI/Django/Gin/Fiber/Spring/Quarkus/ASP.NET/Deno Deploy), **`TechEmpower` archived `2026-03-24`**, `17`-tool Load Generator Matrix (`wrk2` `src/wrk.c` default vs `-B`, `oha v1.17.0`, `ghz v0.121.0`, `hey -q`, `Nighthawk --rps`, `h2load --rps`, `Artillery` TTFB, `NBomber 3.2`, `Vegeta` non-CO), Service Mesh vs `Cilium`/Ambient, Raft leader-mandatory (`80.96 ms`) vs symmetric (`8.12 ms`), **`Jepsen` `EPL-1.0`** / `Maelstrom` / `turmoil`. |
| 13 | [07-frameworks/databases-storage-data.md](./07-frameworks/databases-storage-data.md) | `PostgreSQL 18/19.0` (`EXPLAIN (ANALYZE, BUFFERS)`, `pgbench -R -L` skipped-tx ledger, `TEMPLATE` DB), SQLite WAL, `RocksDB`/`ScyllaDB`, `ClickHouse`/`DuckDB v2.0.1`/`DataFusion`, `Prisma 7.10.1`, `Valkey 9.2.2`, **`Apache Kafka 4.4.0`**/`Flink`/`Spark`, `OpenSearch Benchmark 2.5.0`/`ES Rally 2.13.0`, `HammerDB v6.1.1` (≠ audited TPC), `BenchBase`, `ClickBench` (`CC-BY-NC-SA-4.0`). |
| 14 | [07-frameworks/ai-llm-serving.md](./07-frameworks/ai-llm-serving.md) | LLM Inference (`TTFT` first token-bearing event, `ITL` vs multi-token SSE inter-chunk, `TPOT` $N_{\text{out}} \ge 2$, joint SLO `goodput`, KV-cache GQA/FP8/MLA + block slack, piecewise speculative decoding, `vLLM v0.35.0`/`SGLang v1.0.0`/`TensorRT-LLM`/`llama.cpp`/`GuideLLM`/`AIPerf`/`MLPerf LoadGen`), `JAX block_until_ready()`, `CUTLASS v4.9.0` `CuTeDSL` EULA, RAG & `8` Vector DBs (filtered-ANN cliffs), Multimodal (`RTF`/`RTFx`/`TTFA`), Agentic $O(T^2)$ turns. |

### End-to-End 4-Stage Application Blueprints (`08-e2e-app-blueprints/`)

| # | Wiki Page | Blueprints Covered |
| :-: | :--- | :--- |
| 15 | [08-e2e-app-blueprints/rust-apps.md](./08-e2e-app-blueprints/rust-apps.md) | **`BP-01`** (Systems CLI / Daemon / Compiler) & **`BP-02`** (Async API & WebSocket Service). |
| 16 | [08-e2e-app-blueprints/node-ts-apps.md](./08-e2e-app-blueprints/node-ts-apps.md) | **`BP-03`** (Node.js/TS `7.0.2 bin.tsc` API, Worker & CLI + Edge + Ruby/PHP notes). |
| 17 | [08-e2e-app-blueprints/fullstack-web.md](./08-e2e-app-blueprints/fullstack-web.md) | **`BP-04`** (Full-Stack Web SaaS — React 19 / Next.js SSR+RSC + `Server-Timing` & `LoAF >= 50 ms`). |
| 18 | [08-e2e-app-blueprints/desktop-mobile.md](./08-e2e-app-blueprints/desktop-mobile.md) | **`BP-05`** (Desktop: Tauri/Electron/Native), **`BP-06`** (Mobile: iOS/Android/RN/Flutter/KMP) & **`BP-09`** (Games/3D & Audio DSP). |
| 19 | [08-e2e-app-blueprints/python-ai-gpu.md](./08-e2e-app-blueprints/python-ai-gpu.md) | **`BP-07`** (Python / AI / LLM Serving, Training, RAG, Multimodal & Agentic GPU Metrology). |
| 20 | [08-e2e-app-blueprints/databases-distributed.md](./08-e2e-app-blueprints/databases-distributed.md) | **`BP-08`** (Database, Storage Engine & Distributed Data / Streaming Pipeline). |

### Master Catalogs, Case Studies, Playbooks, Verification & Reference Archive (`09`–`14`)

| # | Wiki Page | Core Scope |
| :-: | :--- | :--- |
| 21 | [09-oss-tools-catalog.md](./09-oss-tools-catalog.md) | `100%` deduplicated Master OSS Catalog (**`295` active/reference tools** = `256` `W1`–`W12` + `7` gap-fill + `32` Run B/`X3` tools), **`17` archived GitHub repos (`16` families) + `3` unarchived-retired/EOL warnings**, all `21` mixed-license nuances, `6` unresolved-grant/paper-only entries, repaired `§3` carry-forward index, `7` canonical GitHub redirects, and late-2026 version anchors. |
| 22 | [10-industrial-case-studies-and-agentic-perf.md](./10-industrial-case-studies-and-agentic-perf.md) | All **`28` verified industrial case studies** (`henrikingo/dsi` 2020 snapshot vs 404 `10gen/dsi`, `FBDetect` paper-only, `Netflix` KDD '22 + `arXiv:2210.08589`, `Huang OSDI '22` `21` vs `22`), `17` public engineering wikis + local Goodfetch/agent wikis harvest, `14` skill families (`33` repos), `12` perf MCPs (privacy/read-only flags), `23` unit-separated agentic benchmarks, and `9` METR anti-reward-hacking guardrails. |
| 23 | [11-playbooks-disambiguations-and-crimes.md](./11-playbooks-disambiguations-and-crimes.md) | `4` Mermaid diagnostic decision trees (`LoAF >= 50 ms`), `10` Frequent False Equivalences, `T0`–`T4` CI gate playbooks & runner economics, two-tier `HostIdentity`, all **`46` Canonical Disambiguations (`D01`–`D46`)**, and all **`76` Canonical Benchmarking Crimes (`L1`–`L8`)**. |
| 24 | [12-verification-ledger-and-cross-model-protocol.md](./12-verification-ledger-and-cross-model-protocol.md) | Complete honest Run A × Blind Run B × Phase-4 **`100`-divergence Arbitration Ledger**, all `8` `BOTH_WRONG_CORRECTED` wins, unified **`23` (`14 + 9`) `[UNVERIFIED — MEMORY]`** disclosures, `20`-zone Cross-Model Blind-Spot Map, CI `errata_guards`, and instructions for adding a 3rd frontier model family via [`./cross-model-review-kit/README.md`](./cross-model-review-kit/README.md). |
| 25 | [13-glossary.md](./13-glossary.md) | Complete **`100%` deduplicated A → Z Operational Glossary** (`572` core terms + `10` Goodfetch governance terms = **`582` unique terms**, `0` duplicates) with layer, operational definition, primary pitfall, and provenance/arbitration tags. |
| 26 | [14-bibliography-and-sources.md](./14-bibliography-and-sources.md) | Complete **Verified Primary Bibliography & Baseline Consolidation Archive**: `2026-12-04 v2 → 2026-12-09` Changelog, all **`228` peer-reviewed papers & standards** (`225` unique verified DOIs, `71` arXiv IDs, `0` broken DOIs), **`21` Python PEPs**, `17` public + `6` local wikis, **`258` non-overlapping carry-forward official doc/crate/skill/MCP URLs**, and **`197` preserved Goodfetch baseline repo paths** (`HEAD 2e1d14659f` drift notes). |
