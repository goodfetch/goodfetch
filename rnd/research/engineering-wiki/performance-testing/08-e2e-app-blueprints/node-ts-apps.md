[← Wiki Index](../index.md) | [Previous: BP-01 & BP-02: Rust Apps](./rust-apps.md) | [Next: BP-04: Full-Stack Web](./fullstack-web.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# E2E Blueprint: Node.js/TS API, Worker, Edge & Scripting Backends (`BP-03`)

> **Quick Navigation & Key Takeaways**
> - **Proposed-Experiment Disclaimer:** This blueprint is a **proposed experimental lifecycle and budget template** grounded in primary-verified mechanisms and formulas—SLO budgets, heap ceilings, and release thresholds MUST be measured live on the actual target workload, dependency topology, and hardware.
> - **Correctness & Idempotency Contracts:** Separate API responses (decoded payload + side effect), background workers (**durable, idempotent final action per job ID** with PR duplicate-delivery assertions), CLIs (stdout/stderr, exit code, completed child processes), and TypeScript builds (own experiment). Always include a **post-overload backlog-drain soak** in Stage 3.
> - **Arbitrated 2026 Runtime & Tooling Ground Truth:** Pin **`Node 24.24.0` (`V8 13.6.233.17`)** / **`Node 26.15.0` (`V8 14.6.202.34`)** (`configure.py#L896-906`: Pointer Compression OFF by default); **`TypeScript 7.0.2`** ships directly as **`bin.tsc`** while **`microsoft/typescript-go` is `Archived (2026-08-31)`** (`tsgo` was preview-only); **`bestiejs/benchmark.js` is `Archived`** and **`Clinic.js` is explicitly unmaintained**; **`V8 Turboshaft`** is an optimizing IR (not a 5th tier) and `Array.prototype.fill` is an exception to downward elements-kind transitions; `Ruby 4.0.0` removed `--rjit`; `PHP 8.4/8.5` defaults `opcache.jit=disable`, `jit_buffer_size=64M`, `enable_cli=0`.
> - **Sections:** [Target SLOs & Formulas](#target-archetype-slos-key-metrics--budget-formulas) · [Stage 1 Local Dev](#stage-1--local-developer-profiling--microbenchmarking) · [Stage 2a PR Gates](#stage-2a--pr-blocking-deterministic-gates-shared-ci-runners) · [Stage 2b Quiet Host & CPD](#stage-2b--quiet-host-timed-gates--post-merge-longitudinal-cpd) · [Stage 3 Pre-Release Soak](#stage-3--pre-release-load-soak-backlog-drain--unit-economics-goodput-sci) · [Stage 4 Production](#stage-4--production-observability-1-profiling-burn-rate-slos--canaries) · [Anti-Patterns](#anti-patterns--traps-specific-to-bp-03)

This page details **`BP-03`**, the end-to-end 4-stage (with Stage 2a/2b split) performance engineering lifecycle for **Node.js `24.24.0`/`26.15.0` & TypeScript `7.0.2` APIs, Background Workers, and CLIs**, with cross-runtime extensions for **Deno `2.9.9`**, **Bun `1.4.5` (`JSC`)**, **Cloudflare `workerd v1.20261208.1` Edge Isolates**, **Ruby (`3.4`–`4.0` `YJIT`/`ZJIT`)**, **PHP persistent workers (`FrankenPHP v1.14.1`/`RoadRunner`/`Swoole v6.3.1`)**, and **`LuaJIT` proxy filters**.

**Canonical Crosswalk:** `BP-03` (`W12 §8.1` Blueprint 3 · Primary annexes: `W2`, `W3`, `W6`, `W9`, `W11`, `W12`).

```mermaid
flowchart LR
    S1["Stage 1: Local Dev\nmitata, 0x, --log-ic + system-analyzer, Vernier"]
    S2A["Stage 2a: PR Blocking (Shared CI)\nsize-limit v14.3.0, idempotency, CountedWork"]
    S2B["Stage 2b: Quiet Host + Post-Merge\nCross-VM warmup (F>=5), paired A/B, Otava CPD"]
    S3["Stage 3: Pre-Release Soak\nOpen-loop + drain, ELU<0.70, GVL<15%, PHP recycle"]
    S4["Stage 4: Production\n<1% eBPF (.eh_frame/FP + runtime walkers), ELU/ELD, mSPRT"]

    S1 --> S2A --> S2B --> S3 --> S4
    S4 -. "Deopt/IC traces + memory leaks -> regression fixtures" .-> S1
```

---

## Target Archetype, SLOs, Key Metrics & Budget Formulas

**Operational Decision Contract:** Verify whether a candidate release completes the same verified API, job, and CLI work within its deadlines and resource budgets using a versioned corpus of mixed JSON shapes/payload sizes and deterministic recorded dependencies:
- **API:** Decoded response + verified side effect.
- **Background Worker:** **Durable, idempotent final action per job ID** (surviving duplicate delivery and worker restart).
- **CLI:** Expected stdout/stderr, exit status, and completed child processes.
- **Typechecking:** Measured in its own dedicated build experiment (`tsc --extendedDiagnostics`), never conflated with runtime benchmarks.

| Metric Domain | Canonical ID(s) | Typical Production / CI Budget Template | Primary Measurement Mechanism |
| :--- | :--- | :--- | :--- |
| **Event Loop Utilization & Delay (Node `24`/`26`)** | `W6-M01`, `W6-M02`, `W6-F01` | Sustained `ELU < 0.70` (always paired with `process.cpuUsage()`); `monitorEventLoopDelay` `p99 < 20 ms` | `perf_hooks.performance.eventLoopUtilization()`, `monitorEventLoopDelay({ resolution: 10 })` |
| **V8 / JSC Heap & IC Health** | `W6-M03`, `W6-M04`, `W6-A02` | `0` megamorphic ICs on hot request paths; `0` monotonic old-space/Buffer/closure OLS slope (`W2-A14`) | `--log-ic` + V8 `tools/system-analyzer`, `--heap-prof`, `process.memoryUsage()` |
| **CLI Cold Start & Bundle Budget** | `W7-M12`, `W7-T11` *(alias `W6-T06`)* | CLI startup `<= 50–100 ms`; `dist/` Brotli delta `<= +5 kB`; separate legacy JS `tsc` vs TS `7.0.2` native `tsc` baselines | `size-limit v14.3.0` (`2026-10-22`), `poop`/`hyperfine v2.0.0`, `tsc --extendedDiagnostics` |
| **Edge Isolate (`workerd`) vs Serverless** | `W6-M06`, `W9-M03`, `W11-M10` | Active `CPU-ms` `< 70%` of isolate kill ceiling; Lambda amortized `INIT` tracked in `$/1M reqs` | `workerd v1.20261208.1` (`W6-T09`), `W6-A04`, `W9-A09` (`AWS Lambda 2025-08-01` `INIT` billing) |
| **Ruby `GVL` & `YJIT`/`ZJIT` Memory** | `W6-M11`, `W6-M12`, `W6-T18` | `GVL` wait ratio `< 15%`; bounded JIT code memory (late-2026 Shopify `ZJIT` `125 -> 101 MiB`) | `Vernier v1.12.0` (`2026-10-26`), `rbspy v0.56.0` (`2026-11-19`) |
| **PHP Persistent Worker Recycling** | `W6-M15`, `W6-F04`, `W6-T28` | Jittered `max_requests` (`±15%`) sized below `R_max`; `0` cross-request state bleed (`W6-A12`) | `FrankenPHP v1.14.1` / `RoadRunner` / `Swoole v6.3.1`, `Excimer`, `php-spx v0.4.22` |

**Core Budget Formulas:**
- **Node.js `ELU` vs CPU Saturation Disambiguation (`W6-F01`, `W6-A01`, `D25`):**
  $$\mathrm{ELU} = \frac{t_{\text{active}}}{t_{\text{active}} + t_{\text{idle}}}, \qquad U_{\text{CPU,1-core}} = \frac{t_{\text{user}} + t_{\text{sys}}}{t_{\text{wall}}}$$
  `ELU` measures **event-loop blocking, NOT CPU saturation**: calling `spawnSync('sleep', ['5'])` in a `5 s` window produces **`ELU = 1.00`** at **`0.04%` CPU**, whereas heavy off-thread `libuv` `crypto.scrypt` on a `4`-core host yields **`95%` host CPU** at **`ELU = 0.05`**. Always log both metrics side-by-side (`W2-Q5`), and treat VM/container CPU throttling as a named exposure (a process-level profile alone cannot see the host's scheduler decisions).
- **Edge `CPU-ms` vs AWS Lambda `INIT` Billing (`W9-Q3`, `W11-M10`, `D26`):**
  $$\$ / \text{req}_{\text{Lambda}} = P_{\text{GB-s}} \cdot M_{\text{GB}} \cdot \left(t_{\text{exec}} + \frac{t_{\text{INIT}}}{N_{\text{warm\_reuse}}}\right) + P_{\text{inv}}$$
  Effective **`2025-08-01`**, AWS Lambda bills the `INIT` phase uniformly across managed ZIP and container runtimes (`W9-A09`), penalizing bloated dependency graphs on bursty cold starts. Conversely, Cloudflare `workerd` (`W6-M06`, `W6-A04`) caps and bills **active `CPU-ms` only** (zero billing while awaiting upstream I/O), making downstream RTT invisible to compute cost while making synchronous JS parsing/crypto fatal to isolate CPU ceilings.
- **FFI (`N-API`/`Wasm`) vs IPC Breakeven (`W4-F03`, `W6-F02`):** JS↔Wasm Canonical ABI breaks even only when work density exceeds $w_{\text{crit}} = 0.60\text{ ops/B}$ and payload size exceeds $N^* = 102.86\text{ B}$ (`W4-F03`); unbatched NDJSON IPC adds `~45 µs` RTT + `~4 µs` serialization per call (breakeven `t_work* = 974.75 µs` at `5%` overhead vs `250 ns` in-process FFI, `W6-F02`). Batch cross-boundary calls into typed `ArrayBuffer` / Arrow slices `>= 4 KiB` (`W6-Q6`).
- **PHP Persistent Worker Recycle Bound (`W6-F04`, `W6-Q4`):**
  $$X_{\text{pers}}(R) = \frac{W}{t_{\text{req}} + t_{\text{restart}}/R}, \qquad R_{\max} = \left\lfloor \frac{M_{\text{budget}}/W - M_{\text{base}}}{\ell} \right\rfloor$$
  With $W = 16$ workers, $t_{\text{boot}} = 18\text{ ms}$, $t_{\text{req}} = 6\text{ ms}$, $M_{\text{base}} = 45\text{ MiB}$, container budget $2{,}048\text{ MiB}$, and leak $\ell = 0.08\text{ MiB/req}$, persistent workers raise throughput **`3.92×`** over PHP-FPM (`2,616` vs `667 req/s`) at $R_{\max} = 1{,}037$ reqs, yet unrecycled workers OOM-kill in `6.23 s` (`1,038` reqs). Set $R_{\text{safe}} < R_{\max}$ (e.g., `500` reqs) and **jitter per-worker recycle counts by `±15%`** to prevent synchronized restart thundering herds.

---

## Stage 1 — Local Developer Profiling & Microbenchmarking

- **Node.js (`24.24.0` / `26.15.0`) Microbenchmarking & Flame Graphs (`0 €` OSS):**
  - Replay a mixed-shape API route, queued job, and fresh CLI invocation through production entrypoints, recording exact Node/V8 revision, lockfile, module/import policy, process flags, and worker-pool settings. Apply the single-variable probes for `Fastify`, `Hono`, `Express`, and `Deno Deploy` in [Backend, Distributed & Edge §1](../07-frameworks/backend-distributed-edge.md#13-single-variable-framework-diagnostic-probes-evidenceframework-probesjson).
  - Use **`mitata v1.0.34`** (`W6-T01`, `MIT`), **`tinybench v6.2.5`** (`W6-T02`, `MIT`, powering `vitest bench`), or **`cronometro v7.0.1`** (`W6-T03`) — **NEVER** use **`bestiejs/benchmark.js` (`Archived`)** or **`clinicjs/node-clinic` (`Clinic.js`, explicitly unmaintained in README despite `archived=false`, `X3-08`)**.
  - Capture CPU flame graphs with **`0x v6.0.0`** (`W6-T04`) or Node's built-in `--cpu-prof` and allocation profiles with `--heap-prof` (note `--heap-prof` overhead is allocation-rate-dependent, `[UNVERIFIED — MEMORY]` exact `%` per `V1 §6`).
- **V8 Inline Cache & Deoptimization Inspection (`V3-CD08`, `X2-D30`, `X2-D31`):**
  ```bash
  # Correct V8 flag is --log-ic (NEVER --trace-ic)
  node --log-ic --trace-deopt --logfile=v8-ic.log dist/bench.js
  # Analyze v8-ic.log locally in V8's built-in Web Turbolizer / tools/system-analyzer
  # (NEVER install or recommend microsoft/deoptexplorer-vscode — Archived 2026-10-02!)
  ```
  Verify three Node/V8 invariants (`W6-A02`, `D07`, `X2-D30`, `X2-D31`):
  1. **V8 Pointer Compression is OFF by default in official Node.js** (`nodejs/node` `v26.15.0` `configure.py#L896-906` / `L2331`: `v8_enable_pointer_compression = 0`, unlike Chrome's `4 GiB` cage).
  2. `process.memoryUsage().external` **already includes `arrayBuffers`** (never sum `external + arrayBuffers`).
  3. **`Turboshaft`** is V8's optimizing compiler IR (not a 5th execution tier), and **`Array.prototype.fill`** is an explicit exception to V8's otherwise downward-only elements-kind lattice.
- **TypeScript `7.0.2` Build Performance (`X3-07`, `X2-D29`):** **`microsoft/typescript-go` was archived on `2026-08-31`** (consolidated into `microsoft/TypeScript`); **`tsgo` was strictly the historical preview binary**. Shipped **`npm typescript@7.0.2` (`2026-07-08`)** runs the native Go compiler directly via **`bin.tsc`** (`tsc --extendedDiagnostics`, plus `@ark/attest` for type-level complexity). Keep **strictly separate baselines** between legacy JS `tsc` (`5.x`/`6.x`) and native `TypeScript 7.0.2` `tsc` (`-6%` to `-26%` RAM across official repos).
- **Cross-Runtime Local Stacks:**
  - **Bun (`v1.4.5`, `JSC` LLInt/Baseline/DFG/FTL, `W6-T07`):** Emit agent-readable profiles via `bun --cpu-prof-md script.ts` and microbenchmark with `mitata`. Note `MIT` core + statically linked `LGPL` WebKit/JSC.
  - **Deno (`v2.9.9`, `W6-T08`):** Run `deno bench --json` and inspect V8 `--v8-flags=--log-ic`.
  - **Cloudflare `workerd` (`v1.20261208.1`, `W6-T09`):** Run local `wrangler dev`/`workerd` profiling measuring active `CPU-ms` per request; pre-instantiate Wasm modules during isolate cold-start so V8 `Liftoff` compilation completes outside per-request CPU budgets (`W4-Q5`).
  - **Ruby (`3.4` / `4.0` `YJIT`/`ZJIT`, `X2-D34`):** Profile with **`Vernier v1.12.0 (2026-10-26)`** (`W6-T18`, Firefox Profiler output showing `GVL` thread contention invisible to CPU-only profilers, `W6-A10`), `StackProf v0.2.28` (`W6-T19`), `rbspy v0.56.0 (2026-11-19)` (`W6-T20`), `benchmark-ips v2.15.1` (`W6-T21`), and `memory_profiler v1.1.0` (`W6-T22`). Note **`Ruby 4.0.0` removed `--rjit`**; distinguish `4.0.0`'s initial `ZJIT` (trailed `YJIT`) from late-2026 Shopify *Rails at Scale* `ZJIT` matching `YJIT` speed at `125 → 101 MiB` (`~19%` less JIT memory) and `Ruby 4.1.0-preview2` (Ractor local GC).
  - **PHP (`8.4` / `8.5+`, `X2-D34`):** Microbenchmark with **`PHPBench v1.7.1`** (`W6-T23`); profile locally with **`php-spx v0.4.22 (2025-10-14)`** (`W6-T25`, `GPL-3.0`), `Excimer` (`W6-T24`), or `longxinH/xhprof` (`Apache-2.0`, replacing archived `tideways/php-xhprof-extension`). Never benchmark with **`Xdebug`** loaded (`W6-A13`); explicitly set OPcache flags because `PHP 8.4/8.5` defaults `opcache.jit = disable`, `opcache.jit_buffer_size = 64M`, and `opcache.enable_cli = 0` (`W6-A14`). Note `BitOne/php-meminfo` (`W6-T27`) is `Slow-Maintenance` at `v1.1.1`.
  - **LuaJIT / OpenResty / Envoy Lua Filters (`V2 §6.7`):** Run `luajit -jv` (`jit.v`) or `jit.dump` to detect **NYI (Not Yet Implemented)** trace aborts (`pairs()`, string patterns, C-API crossings, `maxtrace`/`maxmcode` side-exits) causing `10×–50×` interpreter-fallback latency cliffs.

---

## Stage 2a — PR-Blocking Deterministic Gates (Shared CI Runners)

Zero wall-clock regressions block PRs on shared runners (`W12-A02`). Enforce fast deterministic budgets (`< 5 min`):
1. **Correctness, Idempotency & Duplicate-Delivery Contract (`X3 §6.2`):** Assert response/side-effect digests across multiple JSON shapes, **exact idempotent behavior on duplicate job delivery**, and CLI exit/child-process contracts. A skipped validation or early acknowledgment fails the oracle even if latency drops.
2. **Bundle & Package Size (`W7-T11` canonical, aliasing `W6-T06`):** Run **`size-limit v14.3.0 (2026-10-22)`** (`MIT`) tracking **both** compiled bundle/module imports and published `dist/` tarball Brotli size (`<= +5 kB` gate, `.size-limit.json`).
3. **Import Graph & Cold-Start Hygiene:** Gate deterministic module count loaded at CLI entry (preventing accidental barrel-import or `node_modules` tree-shake failures that inflate AWS Lambda `INIT` billing and CLI cold start).
4. **Structural `CountedWork` (`W3-M02`):** Assert per-handler JSON parses/serializations, SQL/HTTP/Redis calls (`Query Amplification Ratio <= 1`, `W9-M04`), emitted bytes per accepted job, regex ReDoS lint checks, and `tsc --extendedDiagnostics` instantiation-count caps.
5. **Dynamic Runtime Guards:** For Ruby/PHP, run deterministic allocation-count checks (`benchmark-memory` / `PHPBench` peak-memory assertions) and verify zero static global mutable state bleed across persistent worker requests (`W6-A12`).

---

## Stage 2b — Quiet-Host Timed Gates & Post-Merge Longitudinal CPD

- **Unified Cross-VM Warmup Protocol (`W6-Q2`, `W5-P01`, `W5-P02`, `W5-A01`, `X2-D26`):** Across V8, JSC, YJIT/ZJIT, and PHP IR-JIT, single-process runs hide bimodal JIT compilation (`Barrett 2017` `Krun` showed only `30.0%–43.5%` of runs reached steady state across **`7` VMs + `C/GCC` native baseline** = `8` configurations including PyPy `5.6.0`, zero CPython). Mandate:
  1. **`F >= 5` independent process forks** on an exclusively locked quiet host (`strict-exclusive` `flock` + `HostIdentity`, `W2-A08`, `CV <= 0.5%`), keeping CLI cold launches, warm workers, process lifetimes, and JIT phases strictly separate.
  2. Classify every fork via `PELT`/`CPT` changepoint check (`W3-P25`) into `{flat, warmup, slow, no-steady-state}` using a pre-test pilot or deterministic burn-in (never peeking at `A vs B` to stop warmup, `W5-Q4`).
  3. **Report `% non-steady-state forks`** as a first-class metric; if `> 10%`, trigger `--log-ic` + V8 `tools/system-analyzer` IC/deopt triage (`W6-M04`).
- **Paired Statistical Gating & Longitudinal CPD (`W3-Q3`, `W3-Q7`, `V3-MR03`, `V3-MR08`):**
  - Run interleaved paired `(A, B)` process-level blocks (`n >= 6` single metric, `n >= 12` under Holm `m <= 100`) driven by an external open-arrival rate generator, comparing intended-to-valid API response, enqueue-to-committed job, and invocation-to-exit distributions separately while logging `ELU`, `process.cpuUsage()`, and `monitorEventLoopDelay` `p99` together.
  - Pipe raw per-fork/per-block observations into the unified `W3` gate (`Holm–Bonferroni` + fixed product `SESOI` `TOST`/`ROPE` + studentized permutation `Brunner–Munzel` `W3-F10`). If using capped-horizon sequential early stopping at small $n$ (`n = 3..12`), use **scale-invariant $t$-test e-processes** or **empirical-Bernstein confidence sequences** — NOT known-$\sigma$ closed-form `mSPRT` (`V3-MR03`).
  - Feed post-merge scalar series into **`Apache Otava 0.8.1-incubating (2026-12-08)`** (`W12-T01`) or full $(\tau, \kappa)$ `E-Divisive` (`B >= 1,999`, `W12-F04`) + **`FACF`** noisy bisection (`W12-P09`, `W12-F02`). Note `W12-F01`'s `42×` speedup compares *unpaired* shared CI against *paired* quiet-host CI (`V3-MR08`).

---

## Stage 3 — Pre-Release Load, Soak, Backlog Drain & Unit-Economics (`$/goodput`, `SCI`)

- **Open-Loop Staircase, Fault Injection & Backlog-Drain Soak (`>= 60 min`, `W6-Q4`, `W3-A03`, `X3 §6.2`):** Drive API and job queues with an arrival staircase using open-loop `Nighthawk` (`W9-T02`) or `oha v1.17.0 --latency-correction` (`W9-T05`) (enforcing the fail-closed Generator Health Tuple, `W3-Q5`, and never using `Vegeta` for CO tails). Inside an isolated fixture, inject a **large payload**, **delayed dependency**, **client cancellation**, **duplicate job**, and **worker restart**, **then restore normal arrival rate and verify full backlog drain** (rising pending work with flat service time indicates constrained admission or downstream capacity; confirm no tenant blocking and zero duplicated side effects):
  - **Node.js / Deno / Bun:** Assert sustained **`ELU < 0.70`**, **`monitorEventLoopDelay p99 < 20 ms`**, bounded `socket.bufferedAmount` under slow WebSocket consumers (`W9-A12`), and zero monotonic V8 old-space / external Buffer / RSS OLS slope (`W2-A14`) across forced `--expose-gc` soak checkpoints (soak environment only).
  - **Ruby:** Assert **`GVL` wait `< 15%`** (`Vernier v1.12.0`, `W6-M11`) and zero `YJIT`/`ZJIT` code-cache exhaustion.
  - **PHP Persistent Workers (`FrankenPHP v1.14.1`/`RoadRunner`/`Swoole v6.3.1`):** Measure per-request heap leak slope $\ell$ (`W6-F04`), validate jittered `max_requests` (`±15%`) stays well below $R_{\max}$ with zero tail latency spikes during worker recycles, and verify clean tenant/request state isolation (`W6-A12`).
- **Serverless / Edge FinOps & `SCI` (`W11-Q4`, `W11-M10`):** Compare amortized **`$/1M SLO-compliant reqs`** across `workerd` (active `CPU-ms` + egress) vs AWS Lambda (`GB-s` including `2025-08-01` `INIT` duration) vs long-lived containers (checking `K8s` `cpu.max` `nr_throttled <= 1%` and `UV_THREADPOOL_SIZE` alignment, `W2-F04`, `§3.7`). Account for embodied + operational `SCI` (`W11-F02`).

---

## Stage 4 — Production Observability, `<1%` Profiling, Burn-Rate SLOs & Canaries

- **Hybrid Native + Scripting `< 1%` Continuous Profiling (`W6-Q1`, `V3-CD05`, `X1-D01`, `X1-D02`):** Deploy **`OTel eBPF Profiler`** (`W11-T11`), **`Parca`** (`W11-T13`), or **`Perforator`** (`W11-T15`) as a privileged host DaemonSet (`PARTIAL` on Containers/K8s and Cloud VMs per `V3-CD05`). Combine **FP / eBPF `.eh_frame` unwinding** for C/C++/Rust native addons (Linux `6.17`/`6.19` deferred FP `unwind_user`; no upstream in-kernel `SFrame`) with runtime eBPF walkers (Node `--perf-prof`/`--interpreted-frames-native-stack`, CRuby `--yjit-perf`/`rb_ec`, PHP `zend_execute_data` + OPcache JIT map) exported via **`OTLP v1.10+` Profiles**, using **`OTEP 4719`** for process-level resource attributes (`service.name`, `service.version`, etc. via anonymous `mmap`) alongside separate SDK span-context correlation.
- **Live Runtime Saturation & OOM Guardrails:** Segment canaries by route/job type, runtime, deploy, payload class, and queue age. Export real-time `ELU`, `process.cpuUsage()`, `monitorEventLoopDelay` Prometheus Native Histograms + **OpenMetrics Exemplars** (`W11-M13`), profile-drop counters, and V8 `v8.getHeapStatistics()` (`used_heap_size / heap_size_limit`); if RSS grows while live heap stays flat, inspect allocator/mapping evidence before blaming JS leaks.
- **SLOs & Canaries (`W11-F04`, `W11-A12`, `V3-MR06`):** Alert via multi-window burn rates (`e > e_thresh` guard), gate rollouts using `Argo Rollouts` (`W11-T22`) + anytime-valid **`mSPRT`** (`W11-P15`, replacing archived `spinnaker/kayenta`), and always confirm fixes with profiling disabled.

---

## Anti-Patterns & Traps Specific to `BP-03`

| Crime ID | Failure Mode | Binding Remedy |
| :--- | :--- | :--- |
| `W6-A01` / `W6-F01` | Treating Node `ELU = 1.0` as CPU saturation (`spawnSync` gives `ELU = 1.0` at `0%` CPU) | Always pair `eventLoopUtilization()` with `process.cpuUsage()` and `monitorEventLoopDelay` `p99` |
| `X3-07` / `X3-08` | Citing `tsgo` as the shipped TS `7.0.2` CLI, or using archived `benchmark.js` / unmaintained `Clinic.js` | Invoke TS `7.0.2` via `bin.tsc` (`microsoft/typescript-go` archived `2026-08-31`); use `mitata`/`tinybench` + `--cpu-prof`/`0x` |
| `V3-CD08` / `W6-A02` | Recommending archived `microsoft/deoptexplorer-vscode` (`2026-10-02`) or `--trace-ic` | Use `--log-ic` / `--trace-deopt` + V8 built-in `tools/system-analyzer` / Web Turbolizer |
| `W6-A02` / `D07` | Double-counting `external + arrayBuffers` or assuming V8 Pointer Compression is ON in Node | Remember `external` already includes `arrayBuffers` and Pointer Compression is OFF by default in Node (`configure.py#L896-906`) |
| `W6-A04` / `W9-A09` | Ignoring AWS Lambda `2025-08-01` `INIT` billing or equating `workerd` wall time with `CPU-ms` | Separate active `CPU-ms` budgets (`workerd`) from wall-clock `GB-s` + amortized `INIT` (`Lambda`) |
| `W6-A03` / `V2 §6.7` | Polymorphic/megamorphic JS shapes or `LuaJIT` NYI trace aborts (`10×–50×` proxy cliff) | Keep object layouts monomorphic (`--log-ic`); audit Lua filters with `luajit -jv` / `jit.dump` |
| `W6-A10` | Using CPU-only profilers on CRuby, missing `GVL` thread-contention stalls | Profile Ruby with `Vernier v1.12.0` (`W6-T18`) and gate `GVL` wait `< 15%` in soak |
| `W6-A12` / `W6-F04` | Unrecycled PHP persistent workers OOM-killing (`6.23 s`) or synchronized recycle herds | Measure OLS heap leak $\ell$, cap `max_requests < R_max`, and jitter recycle thresholds by `±15%` |
| `W6-A13` / `W6-A14` | Benchmarking PHP with `Xdebug` loaded or default `opcache.jit=disable` / `enable_cli=0` | Use `PHPBench v1.7.1`, `php-spx v0.4.22`, or `Excimer` with explicit OPcache JIT settings |

---

### Cross-Links

- **Layer Deep-Dives:** [Dynamic & Scripting Languages](../06-languages/dynamic-scripting.md) · [Backend, Distributed & Edge](../07-frameworks/backend-distributed-edge.md) · [Methodology & Statistics](../05-scientific-methodology-and-statistics.md)
- **Supporting Topics:** [Memory, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md) · [OSS Tools Catalog](../09-oss-tools-catalog.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md) · [Verification Ledger](../12-verification-ledger-and-cross-model-protocol.md)
- **Sibling Blueprints:** [Systems & Async APIs (`BP-01`/`02`)](./rust-apps.md) · [Full-Stack Web (`BP-04`)](./fullstack-web.md) · [Desktop, Mobile & Games (`BP-05`/`06`/`09`)](./desktop-mobile.md) · [Python, AI & GPU (`BP-07`)](./python-ai-gpu.md) · [Databases & Distributed (`BP-08`)](./databases-distributed.md)
