[← Wiki Index](../index.md) | [Previous: BP-03: Node/TS Apps](./node-ts-apps.md) | [Next: BP-05, BP-06 & BP-09: Desktop, Mobile & Games](./desktop-mobile.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# E2E Blueprint: Full-Stack Web Application (`BP-04`)

> **Quick Navigation & Key Takeaways**
> - **Proposed-Experiment Disclaimer:** This blueprint is a **proposed experimental design and budget template** grounded in primary-verified web standards and formulas—route JS ceilings, CWV thresholds, and release gates MUST be calibrated live on the actual target application, user cohorts, and hardware.
> - **End-to-End Semantic & Eligibility Contracts (`X3 §6.2`):** Script an authenticated journey (open catalog -> verify rendered content -> filter -> add known item -> confirm persisted cart state & next-interaction readiness). Verify **HTTP `200` semantic content** (a broken/empty `200` shell fails even when fast), report **no-interaction visits as INP-ineligible** (never `0`), and apply **field `p75` device-mix cohort reweighting** in production before blaming a release.
> - **Arbitrated Late-2026 Standards & Versions (`X3-04`–`X3-06`, `X3-22`, `X3-31`):** W3C `LoAF` (`2026-04-28` WD §3.2.1) triggers at **`duration >= 50 ms`** (inclusive; ends before physical presentation; `renderStart === 0` for non-rendering frames); **`Playwright v1.65.2`** (replaces archived `google/tachometer` `2026-09-04`); **`Browsertime v29.6.0`**; **`MemLab v2.0.7`**; **`fuite v5.0.9`**; `React 19.3.1` / `Next.js 16.5.0` / `Angular 22.3.2` / `Vue v3.5.47` (`v3.6.0-rc.18` RC + Vapor); `React Scan` recommends **`React Doctor`** for static checks; `OTEP 4719` carries process-level resource attributes via `mmap`.
> - **Sections:** [Target SLOs & Formulas](#target-archetype-slos-key-metrics--budget-formulas) · [Stage 1 Local Dev](#stage-1--local-developer-profiling--microbenchmarking) · [Stage 2a PR Gates](#stage-2a--pr-blocking-deterministic-gates-shared-ci-runners) · [Stage 2b Quiet Lab & CPD](#stage-2b--quiet-host-timed-lab-gates--post-merge-longitudinal-cpd) · [Stage 3 Pre-Release & SWDM v4](#stage-3--pre-release-load-soak-chaos--web-sustainability-swdm-v4) · [Stage 4 Production RUM](#stage-4--production-rum-trace-correlation-burn-rate-slos--canaries) · [Anti-Patterns](#anti-patterns--traps-specific-to-bp-04)

This page defines **`BP-04`**, the end-to-end 4-stage (with Stage 2a/2b split) performance engineering lifecycle for **Full-Stack Web SaaS Applications** built with **React `19.3.1` / Next.js `16.5.0` (SSR + RSC)**, with cross-framework engineering notes for **Vue `v3.5.47` (`v3.6.0-rc.18` RC + Vapor), Svelte `5` (Runes), Solid `2.0`, Angular `22.3.2`, Astro `5` (Islands), and Qwik `2.0` (Resumability)**, fully correlated to backend APIs, Edge runtimes, and databases.

**Canonical Crosswalk:** `BP-04` (`W12 §8.1` Blueprint 4 · Primary annexes: `W3`, `W6`, `W7`, `W9`, `W11`, `W12`).

```mermaid
flowchart LR
    S1["Stage 1: Local Dev\nDevTools LoAF >=50ms, React Doctor/Scan, Turbopack, EXPLAIN"]
    S2A["Stage 2a: PR Blocking (Shared CI)\nsize-limit v14.3.0, semantic DOM + SSR CountedWork, SwiftShader 3-cycle"]
    S2B["Stage 2b: Quiet Lab + Post-Merge\nPaired Playwright v1.65.2 / Browsertime v29.6.0, LHCI, Otava CPD"]
    S3["Stage 3: Pre-Release\nHW GPU + 4G netem, MemLab v2.0.7 / fuite v5.0.9, miss-storm, SWDM v4"]
    S4["Stage 4: Production RUM + OTel\nweb-vitals v6.2.3 + Server-Timing + traceparent + cohort-reweighted CrUX"]

    S1 --> S2A --> S2B --> S3 --> S4
    S4 -. "CrUX/RUM p75 outliers + LoAF scripts -> Stage 2 fixtures" .-> S1
```

---

## Target Archetype, SLOs, Key Metrics & Budget Formulas

**Operational Decision Contract:** Verify whether a release improves user navigation and interaction for identical route, authenticated data, device, and network state: open a catalog, assert expected semantic DOM values, filter it, add a known item, and confirm persisted cart state + next-interaction readiness. Record separate milestones for first byte, useful streamed segment, render, hydration, and verified action, preserving console/network/accessibility state on failure.

| Metric Domain | Canonical ID(s) | Good Field SLO (`p75`) / CI Budget Template | Primary Measurement Mechanism |
| :--- | :--- | :--- | :--- |
| **Largest Contentful Paint (`LCP`)** | `W7-M03`, `W7-F01` | `<= 2.5 s` (`TTFB <= 800 ms`, `resource_load_delay < 10%` of LCP) | `web-vitals v6.2.3` (`W7-T01`), `CrUX`, `Browsertime v29.6.0` (`W7-T05`) |
| **Interaction to Next Paint (`INP`) & `LoAF`** | `W7-M04`, `W7-M07`, `W7-F02` | `INP <= 200 ms` across all 3 sub-parts (`N=0` visits ineligible); **`0` `LoAF` frames `>= 50 ms`** | `web-vitals` attribution, Chrome DevTools `PerformanceLongAnimationFrameTiming` |
| **Cumulative Layout Shift (`CLS`)** | `W7-M05`, `W7-F03` | `<= 0.10` (max session window: strictly `< 1 s` gap AND `< 5 s` span; `hadRecentInput` excluded) | `web-vitals v6.2.3`, `Lighthouse CI v0.16.1` (`W7-T03`) |
| **SPA Transitions (`Soft Navigations`)** | `W7-M08`, `W7-M09` | Soft-LCP `<= 2.5 s`; `0` detached DOM/fiber leaks across transitions | `Soft Navigations` API, `MemLab v2.0.7` (`W7-T15`), `fuite v5.0.9` (`W7-T16`) |
| **JS Bundle & Hydration Budget** | `W7-M12`, `W7-T11`, `W7-F04` | Initial route JS `<= 70–82 KiB` Brotli (`+5 kB` PR ratchet); `TBT <= 200 ms` (separate first-load vs client-nav budgets) | `size-limit v14.3.0` (`2026-10-22`), `@next/bundle-analyzer` |
| **SSR DB Amplification & Multi-Tier Tail** | `W9-M04`, `W9-F01`, `W12-M10`, `W12-F03` | `Query Amplification Ratio <= 1` (`0` tolerance on measured reads/screen) | Deterministic `CountedWork`, `EXPLAIN (ANALYZE, BUFFERS)`, `Server-Timing` |
| **Client Transfer Sustainability (`SWDM v4`)** | `V2 §6.7`, `W11-M06` | Track `gCO2e / page-view` (`0.300 kWh/GB`, `53.7%` user device share) | `@tgwf/co2 0.19.0` (`2026-06-29`) paired with `size-limit` |

**Core Budget Formulas:**
- **Additive End-to-End `LCP` → `Server-Timing` Chain (`W7-F01`, `V2 §3.3`, `W7-Q4`):**
  $$T_{\text{LCP}} = \underbrace{\text{DNS/TCP/TLS(PQC)} + \text{Edge/API} + \sum_{k=1}^{Q_{\text{seq}}} t_{\text{DB/RPC},k} + t_{\text{SSR}}}_{\text{Part 1: TTFB (W7-M01, propagated via Server-Timing)}} + \underbrace{\Delta_{\text{load\_delay}} + \Delta_{\text{load\_dur}} + \Delta_{\text{render\_delay}}}_{\text{Parts 2–4: Resource Discovery, Download & Paint (W7-M03)}}$$
  In `W7-F01`, a `3,400 ms` `LCP` breaks into `620 ms` TTFB (`18.24%`), `1,240 ms` resource discovery delay (`36.47%` — dominant), `920 ms` download (`27.06%`), and `620 ms` render delay (`18.24%`); SSR `<img>` + `fetchpriority="high"` alone drops `LCP` to `2,280 ms` (`Good`) with zero backend changes.
- **Edge SSR (`workerd`) vs Origin DB N+1 Inequality (`V2 W7-Q2`, `W9-F01`):** Moving SSR/RSC to Edge Isolates (`W6-T09`) reduces user→edge RTT, **but amplifies Edge→Origin DB RTT** across $K_{\text{seq}}$ sequential queries. Edge SSR improves `TTFB` *strictly when*:
  $$\text{RTT}_{\text{user-origin}} - \text{RTT}_{\text{user-edge}} > K_{\text{seq}} \cdot \text{RTT}_{\text{edge-DB}}$$
  With `N = 50` N+1 queries, `W9-F01` proves a **`9.00×`** intra-AZ (`54.0` vs `6.0 ms`) and **`14.25×`** cross-AZ (`125.4` vs `8.8 ms`) latency blowup — eliminate N+1 queries and co-locate read replicas / Edge KV / `103 Early Hints` (`W7-P07`) before deploying Edge SSR.
- **`INP` 3-Part Breakdown & Chrome Top-10 Cap (`W7-F02`, applying `V3-MR06`):**
  $$D_i = d_{\text{input}, i} + d_{\text{proc}, i} + d_{\text{pres}, i}, \qquad k = \min\!\left(9,\; \left\lfloor \frac{N}{50} \right\rfloor\right), \qquad \text{INP} = D_{(k+1)}$$
  Chrome `web-vitals` ignores `1` worst outlier per `50` interactions, **capped at the top `10` longest interactions (`index = min(9, floor(N/50))` for $N \ge 500$, `V3-MR06`)**, and visits with $N = 0$ eligible interactions have **no `INP`** (report eligibility rate; never `0`). Mean interaction latency (`86.1 ms`) hides a `400.0 ms` `INP` regression (`W7-F02`). For an E2E `200 ms` `INP` budget (`W12-F03`), `55 ms` client work + `35 ms` network leaves `B_srv = 110.0 ms` server headroom — a single 20-query N+1 pushes server tail to `135.0 ms` (`225 ms` `INP` breach).
- **Slow-4G JS Transfer + Mobile Parse/Compile Budget (`W7-F04`):** Under Lighthouse Slow-4G (`150 ms` RTT, `1,638.4 kbps`), Brotli expansion ratio $\gamma = 3.8$, and mid-tier mobile parse rate $r_{\text{cpu}} = 1.25\text{ KiB/ms}$ (device-specific measured input), `250 KiB` Brotli JS (`950 KiB` raw) consumes `1,400 ms` wire + `760 ms` CPU = `2,160 ms` (`710 ms` `TBT`). The maximum single-task Brotli budget for `TBT <= 200 ms` (`T_cpu <= 250 ms`) is **`82.24 KiB`** (`70 KiB` across `3` chunks cuts `TBT` to `62.8 ms`).
- **Web Worker Offload Breakeven (`W7-F05`):** Offloading `40 ms` work via `structuredClone` (`6.0 ms/MiB`) regresses main-thread blocking above **`S*_clone = 3.25 MiB`** (`49 ms` at `4 MiB`), whereas `Transferable` `ArrayBuffer`s cut main-thread blocking to **`1.0 ms` (`-97.5%`)**.

---

## Stage 1 — Local Developer Profiling & Microbenchmarking

- **Browser Pipeline & Framework Profiling (`0 €` OSS):**
  - Build in production mode; script new navigation, client transition, and user interaction separately in a real browser under explicit warm and cold caches, then reproduce in a clean extension-free session.
  - Inspect Chrome DevTools Performance panel for **`LoAF` (`duration >= 50 ms` per W3C `2026-04-28` WD §3.2.1; ends before physical presentation; `renderStart === 0` for non-rendering frames)**, `scripts[]` attribution, Forced Synchronous Layout (`W7-A02`), non-composited animations (`W7-A03`), and V8 `Orinoco` GC pauses (`W6-M03`).
  - **React `19.3.1` / Next.js `16.5.0`:** Run **`React Doctor`** (recommended by `aidenybai/react-scan` README for static checks) alongside `React Scan v0.5.7` (`W7-T17`) and `React.Profiler`; audit RSC payload serialization (`W7-A06`) and build cold-start with **Next.js `16` Turbopack + persistent FS cache** (`.next/cache/turbopack`: `4×–5×` local cold-start `7–15 s → 1–2.5 s`, `~38%` lower build RAM).
  - **Cross-Framework Execution Model Notes (`W7-A07`, `W7-A09`, `D29`):**
    - *VDOM + Compiler (`React 19.3.1` + React Compiler):* eliminate manual memoization churn and move static subtrees into RSC to cut client JS & hydration.
    - *Fine-Grained Signals (`Solid 2.0`, `Svelte 5` Runes, `Vue v3.5.47` / `v3.6.0-rc.18` RC Vapor, `Angular 22.3.2` zoneless Signals):* bypass full-tree VDOM diffing; watch for accidental signal-graph diamond recomputation and coarse reactive object wrappers.
    - *Resumability (`Qwik 2.0`) & Islands (`Astro 5`):* target near-zero eager hydration (`TBT ≈ 0`); audit lazy listener chunk waterfalls on slow networks (`RTT` amplification).
  - **Wasm in Browser (`W4-Q6`):** Load Wasm strictly via `WebAssembly.instantiateStreaming()` off the `LCP` critical path and execute kernels `> 5 ms` in a **Web Worker** using `Transferable` / COOP+COEP `SharedArrayBuffer` so `Liftoff → Turboshaft` tier-up or `WasmGC` collections never trigger `LoAF` (`W7-M07`).
  - **SSR Database & Agent-Assisted Profiling:** Inspect SSR/Server Action SQL with `EXPLAIN (ANALYZE, BUFFERS)` (`W9-M05`). When using **`chrome-devtools-mcp v1.16.0 (2026-12-09)`** (`W10-T28` canonical, aliasing `W7-T08`, `Apache-2.0`), **always pass mandatory privacy flags (`D11`)**:
    ```bash
    npx chrome-devtools-mcp@1.16.0 --no-performance-crux --no-usage-statistics
    ```

---

## Stage 2a — PR-Blocking Deterministic Gates (Shared CI Runners)

Shared runners forbid wall-clock CWV gating (`W12-A02`); run fast deterministic assertions (`< 5 min`) on every PR:
1. **Semantic DOM, Route Data & Persisted Action Assertions (`X3 §6.2`):** Verify semantic DOM state, expected route data, and persisted mutation state—a missing widget or broken empty route can shrink bundle bytes while breaking the product.
2. **Per-Route Brotli Bundle Budgets (`W7-T11`, `W7-F04`):** Run **`size-limit v14.3.0 (2026-10-22)`** (`MIT`, `HOST-ONLY` measuring browser bundles from Node CI host) on `.size-limit.json` capping initial route JS (`<= 70–82 KiB` Brotli, `+5 kB` delta ceiling) with **separate budgets for first load vs client navigation**, tracking client-module counts, critical request initiators, and runtime CSS-in-JS regressions (`W7-A08`).
3. **Deterministic SSR `CountedWork` (`W3-M02`, `W9-M04`):** Assert exact per-screen serial data calls and database read counts (zero tolerance on measured figures; unmeasured emits `?`, never `0`), sharded **`Playwright v1.65.2`** (`W7-T06`) runs backed by disposable PostgreSQL **`CREATE DATABASE ... TEMPLATE`** clones (`847 → 180 ms/db`, `-54%` CI time, `W12-A08`), and deterministic DOM node/request-count budgets.
4. **Static UI & `SwiftShader` Tier-1 GPU Leak Gate (`W7-Q3`, `W7-A11`, `W7-M15`):** Run `React Doctor` / lint rules blocking non-composited animations and `bfcache`-disqualifying `unload` handlers (`W7-A13`). For WebGL/WebGPU views, run headless **`SwiftShader`** strictly for functional correctness + a **3-cycle mount/unmount GPU resource leak check** (zero leaked textures/buffers/pipelines) — **NEVER gate wall-clock FPS on `SwiftShader`**.

---

## Stage 2b — Quiet-Host Timed Lab Gates & Post-Merge Longitudinal CPD

- **Paired Interleaved Browser Lab Replacing Archived `google/tachometer` (`W3-Q4`, `W7-Q1`, `V3-CD08`):** **`google/tachometer` was archived on `2026-09-04`** and must never be recommended. Replace it with **interleaved paired `(A, B)` runs** across independently reset browser sessions in **`Playwright v1.65.2`** (`W7-T06`) or **`Browsertime v29.6.0` / `sitespeed.io v44.0.0`** (`W7-T05`, `MIT`/`Apache-2.0`) plus **`Lighthouse CI v0.16.1 (2026-11-11)`** (`W7-T03`, `Apache-2.0`), pinning browser, viewport, CPU/network policy, location, user state, and CDN/cache cohort:
  ```bash
  # Paired interleaved Browsertime v29.6.0 capture on locked quiet host (n >= 10 pairs)
  browsertime --iterations 10 --connectivity.profile 4g --visualMetrics \
    --chrome.collectLongTasks --outputFolder ./lab-out https://staging.local/dashboard
  # Lighthouse CI run (v0.16.1) with median + IQR reporting
  lhci autorun --collect.numberOfRuns=5 --assert.preset=lighthouse:no-pwa
  ```
- **Sample Sizing & Unified `W3` Statistical Decision (`W3-Q4`, `W7-Q1`, `V3-MR03`):**
  - Run **`n >= 10` paired interleaved blocks** on a dedicated quiet host (`strict-exclusive` `flock` + `HostIdentity`, `CV <= 2%`) or **`n >= 20` pairs** on shared CI runners (or capped sequential early-stopping up to `n_max = 30` using **scale-invariant $t$-test e-processes** or **empirical-Bernstein CS** — NEVER known-$\sigma$ `mSPRT` at small $n$, per `V3-MR03`).
  - Report **no-interaction visits as INP-ineligible** (never `0`). Test the `4` primary CWV/blocking metrics (`LCP`, `INP`, `CLS`, `TBT`/`LoAF`, $m = 4$) with **Holm–Bonferroni-adjusted studentized permutation `Brunner–Munzel`** (`W3-F10`) + **fixed product `SESOI` `TOST`/`ROPE`** (`+100 ms` `LCP`, `+20 ms` `INP`, `+0.02` `CLS`, `+50 ms` `TBT`, `W3-F09`).
- **Post-Merge Longitudinal CPD:** Feed quiet-lab medians and p75s into **`Apache Otava 0.8.1-incubating`** (`W12-T01`) + **`FACF`** auto-bisection (`W12-P09`, `W12-F02`). Note `W12-F01` `42×` compares *unpaired* shared CI against *paired* quiet-host CI (`V3-MR08`).

---

## Stage 3 — Pre-Release Load, Soak, Chaos & Web Sustainability (`SWDM v4`)

- **Two-Tier Browser & Hardware-GPU Isolation (`W7-Q3`, `W12 §8.1`):** Run physical hardware-GPU lab hosts (separate from Stage 2a `SwiftShader`) under kernel-emulated Slow-4G/3G (`tc netem` + `IFB` ingress, `W2-A10`) to validate streaming SSR `<Suspense>` boundaries, `103 Early Hints`, Speculation Rules, `bfcache` eligibility (`W7-A13`), and non-stalling ring-buffered WebGPU `timestamp-query` (acknowledging browser `100 µs` quantization, `W1-M15`, `W1-A09`).
- **SPA Memory Leak Soak (`W7-T15`, `W7-T16`):** Execute automated multi-navigation user journeys (`100+` route switches) with **`MemLab v2.0.7`** (`MIT`, `meta/memlab`) and **`fuite v5.0.9`** (`Apache-2.0`) verifying zero detached DOM trees, leaked event listeners, or uncollected closures, plus `3`-cycle WebGL/WebGPU resource leak verification.
- **Origin SSR Cache-Miss Storm, Semantic `200` Checks & SSE/WS Stress (`W12-F03`, `W9-Q5`, `X3 §6.2`):** Run a **separate protocol load** against SSR/API endpoints with open-loop `Nighthawk` (`W9-T02`) / `oha v1.17.0 --latency-correction` (`W9-T05`) alongside controlled browser journeys—protocol load tests server capacity but cannot measure browser layout or interaction completion. Exercise cache warm, isolated cache-miss bursts, slow downstream dependencies, asset failures, and concurrent revalidations, **verifying useful semantic response content even when HTTP status is `200`**. Verify **HTTP/2 or HTTP/3** for Server-Sent Events (lifting HTTP/1.1's `6`-connection-per-origin browser cap that otherwise starves `LCP` subresources) with `requestAnimationFrame`-coalesced DOM updates (`W9-Q5`).
- **Web Sustainability & Cross-Tier Unit Economics (`SWDM v4`, `V2 §6.7`, `W11-Q4`, `V3-MR09`):** Evaluate client/network carbon using **`@tgwf/co2 0.19.0 (2026-06-29)`** (`SWDM v4`, `W3C WSG`): **`0.300 kWh/GB`** (`0.194` operational + `0.106` embodied: Data Centers `0.067` + Networks `0.072` + User Devices `0.161` [`53.7%`]) × `494 gCO2e/kWh` Ember global default (or regional intensity `W11-M07`). Because `SWDM v4` is strictly a **transfer-proxy model**, pair it with physical reference-device CPU/GPU energy (`W7-M12`, `W11-M01`) and normalized **`$/1M SLO-compliant user journeys`** across origin `GB-s` (incl. Lambda `INIT`), Edge `CPU-ms`, and CDN egress (`W11-Q4`).

---

## Stage 4 — Production RUM, Trace Correlation, Burn-Rate SLOs & Canaries

- **Zero-Vendor-Lock-In Browser-to-Backend Schema (`W7-Q4`, `W7-Q5`, `W12-Q7`, `X1-D02`):**
  1. **Browser RUM (`web-vitals v6.2.3`, `2026-10-05`, `W7-T01`):** Ship the `attribution` build (`~4.5K` brotli total = `~3K` standard + `~1.5K` attribution) emitting `LCP` 4-part, `INP` 3-part (top-10 cap; zero-interaction visits marked ineligible), `CLS` (`< 1 s` gap / `< 5 s` span), `LoAF` (`duration >= 50 ms`, `blockingDuration`, `renderStart`, `scripts[].sourceURL`), and `Soft Navigations` beacons.
  2. **End-to-End Trace Correlation:** Backend responses emit `Server-Timing` (`edge;dur=…, db;dur=…;desc="q=3", ssr;dur=…, cache;desc="MISS"`) + W3C `traceparent` (`<meta name="traceparent">`). RUM beacons attach `traceparent` as OTLP `Logs`/`Spans`, linking client `p75`/`p95` UX tails directly to backend **Prometheus Native Histogram Exemplars** (`W11-M13`) and **`OTLP v1.10+` Profiles** (`OTEP 4719` supplies process-level resource attributes via `mmap`, paired with SDK span-context correlation; `OTel eBPF Profiler` `W11-T11` / `Parca` `W11-T13`, privileged DaemonSet `PARTIAL` per `V3-CD05`).
- **Field Cohort Reweighting & Lab Governance (`W7-A01`, `W11-A10`, `D28`, `X3 §6.2`):** Monitor **`CrUX`** 28-day origin/URL `p75` alongside concurrent rollout cohorts segmented by route, device/browser, network class, geography, navigation type, release, and consent/telemetry eligibility. **Because a field `p75` shift can be caused purely by a device-mix shift, reweight or inspect matched cohorts and replay the affected journey before declaring a regression.** Alert via multi-window burn-rate SLOs (`W11-F04`, `e > e_thresh` guard) and gate frontend/SSR rollouts via `Argo Rollouts` + anytime-valid **`mSPRT`** (`W11-P15`).

---

## Anti-Patterns & Traps Specific to `BP-04`

| Crime ID | Failure Mode | Binding Remedy |
| :--- | :--- | :--- |
| `V3-CD08` / `W7-T10` | Using archived `google/tachometer` (`2026-09-04`) for browser A/B benchmarking | Run interleaved paired `Playwright v1.65.2`/`Browsertime v29.6.0` (`n>=10` quiet / `n>=20` shared) + `Holm` + `TOST` |
| `W7-A01` / `D28` | Treating a `100` Lighthouse lab score as proof of `Good` field `CrUX`/`INP`, or ignoring device-mix shifts | Gate field UX on cohort-reweighted `web-vitals v6.2.3` RUM + `CrUX` `p75`; report `N=0` visits as INP-ineligible |
| `W7-Q2` / `W9-F01` | Moving chatty N+1 SSR routes to Edge `workerd` (amplifying Edge→Origin DB RTT `14×`) | Enforce SSR `CountedWork` `Query Amplification <= 1` and verify Edge RTT inequality before migrating |
| `W7-A11` / `W7-Q3` | Gating WebGL/WebGPU frame rate on headless `SwiftShader` software rendering | Limit `SwiftShader` CI to functional checks + `3`-cycle GPU resource leak assertions; time FPS on real HW GPUs |
| `W7-F05` / `W7-A12` | Passing `> 3.25 MiB` objects to Web Workers via `structuredClone` (worsening `INP`) | Use zero-copy `Transferable` `ArrayBuffer`s or COOP/COEP `SharedArrayBuffer` |
| `W7-A02` / `W7-A03` | Forced synchronous layout reads after DOM writes or animating `top`/`left`/`width` | Batch DOM reads/writes, animate `transform`/`opacity` on compositor, yield long tasks (`>= 50 ms`) via `scheduler.yield()` |
| `W7-A14` / `D11` | Running `chrome-devtools-mcp` with default external telemetry/CrUX uploads | Always pass `--no-performance-crux --no-usage-statistics` (`W10-T28`) |
| `W9-Q5` | Serving SSE over HTTP/1.1 (`6`-connection per-origin browser limit starves `LCP`) | Enforce HTTP/2 or HTTP/3 for SSE and coalesce high-frequency stream updates inside `requestAnimationFrame` |

---

### Cross-Links

- **Layer Deep-Dives:** [Frontend & Web Frameworks](../07-frameworks/frontend-web.md) · [Dynamic & Scripting](../06-languages/dynamic-scripting.md) · [Methodology & Statistics](../05-scientific-methodology-and-statistics.md)
- **Supporting Topics:** [Backend, Distributed & Edge](../07-frameworks/backend-distributed-edge.md) · [Memory, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md) · [OSS Tools Catalog](../09-oss-tools-catalog.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md)
- **Sibling Blueprints:** [Systems & Async APIs (`BP-01`/`02`)](./rust-apps.md) · [Node/TS & Scripting (`BP-03`)](./node-ts-apps.md) · [Desktop, Mobile & Games (`BP-05`/`06`/`09`)](./desktop-mobile.md) · [Python, AI & GPU (`BP-07`)](./python-ai-gpu.md) · [Databases & Distributed (`BP-08`)](./databases-distributed.md)
