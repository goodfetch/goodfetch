[← Wiki Index](../index.md) | [Previous: Dynamic & Scripting](../06-languages/dynamic-scripting.md) | [Next: Mobile, Desktop & Games](./mobile-desktop-games.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# Frontend Web Frameworks, Browser Internals & Web UX

> **Quick Navigation & Key Takeaways**
> - **Cross-Engine Web Vitals Boundaries (`2026-12-09`):** `LCP` and `INP` reached 3-engine support (`Safari 26.2+`, `Firefox 122+/144+`, Chromium); `CLS`, `LoAF`, and `Soft Navigations` remain Chromium-only. W3C `LoAF` (`2026-04-28` WD §3.2.1) triggers at **`duration >= 50 ms`** (inclusive), ends before physical presentation, and emits `renderStart === 0` on non-rendering long frames; `web-vitals` caps `INP` candidate storage at `10` interactions (`min(9, floor(N/50))`) and treats zero-interaction visits as **INP-ineligible** (never `0`), while `CLS` keeps shifts in one window strictly under `< 1000 ms` gap AND `< 5000 ms` span.
> - **Framework & Styling Reality:** Evaluate React `19.3.1` / Next.js `16.5.0`, Vue `v3.5.47` (`v3.6.0-rc.18` RC + Vapor), Svelte `5`, Solid `2.0`, Angular `22.3.2`, Astro `5`, and Qwik `2.0` on full interactive journeys with verified DOM state—never `js-framework-benchmark` tables alone. Smaller initial bundles (Islands/Resumability) can defer work to first interaction rather than remove it; Edge SSR wins `TTFB` only when user-RTT savings beat $K_{\text{seq}} \cdot \text{RTT}_{\text{edge-DB}}$.
> - **Lab vs Field & Quarantine Discipline:** Replace archived **`google/tachometer` (`2026-09-04`)** with paired interleaved **`Playwright v1.65.2`** or **`Browsertime v29.6.0`** (`n >= 10` quiet / `n >= 20` shared CI), keep field `CrUX`/RUM `p75` strictly separate from synthetic traces (with device-mix cohort reweighting), note **`React Scan`** recommends **`React Doctor`** for static checks, and track client transfer carbon via **`SWDM v4`** (`0.300 kWh/GB`).
> - **Sections:** [§1 Browser Rendering Pipeline](#1-cross-engine-browser-rendering-pipeline) · [§2 Core Web Vitals, LoAF & Memory Leaks](#2-core-web-vitals-main-thread-responsiveness--memory-leaks) · [§3 Frameworks, CSS, Bundles, WebGPU & Workers](#3-frontend-frameworks-css-engines-bundles-webgpu--workers) · [§4 Field vs Lab, SWDM v4 & Tooling Matrix](#4-field-vs-lab-telemetry-web-sustainability-swdm-v4--tooling-matrix)

Modern frontend performance engineering spans six tightly coupled layers: browser rendering engines (`Blink`, `Gecko`, `WebKit`), user-perceived Core Web Vitals (`LCP`, `INP`, `CLS`) and frame-blocking telemetry (`TBT`, `LoAF`, Soft Navigations), framework execution models (VDOM + compilers, fine-grained signals, islands, resumability), styling engines, GPU/Web Worker off-main-thread architectures, and field-vs-lab statistical gating. Every canonical card ID (`W7-*`), formula, version, and license below reflects live-verified `2026-12-09` cross-model arbitrated ground truth.

---

## 1. Cross-Engine Browser Rendering Pipeline

All three browser engines transform network bytes into composited pixels through six canonical phases, diverging in parallelism, intermediate representations, and GPU handoff (`W7-P08`). Trace a real navigation or user interaction all the way through bytes, JS, style, layout, paint, composite, and visible state—giving every fixture a user-recognizable correctness assertion (e.g., the selected filter renders the expected rows and accepts the next input) under fixed device, viewport, connection/cache state, route, and data:

```text
Network & Parse (HTML/CSS/JS) -> Style Resolution -> Layout / Reflow -> Pre-Paint / Display List -> Paint & Raster -> GPU Compositing
```

| Pipeline Stage | Blink (Chromium / RenderingNG) | Gecko (Firefox / Quantum + WebRender) | WebKit (Safari / Core Animation) | Main-Thread Blocking & Optimization Lever |
| :--- | :--- | :--- | :--- | :--- |
| **1. Parse & Discovery** | Preload Scanner + HTML/CSS parser + V8 (`Ignition`/`Sparkplug`/`Maglev`/`TurboFan`, [Dynamic & Scripting](../06-languages/dynamic-scripting.md)) | HTML5 speculative parser + SpiderMonkey | `HTMLPreloadScanner` + JavaScriptCore (`LLInt`/`Baseline`/`DFG`/`FTL`) | `103 Early Hints` (`W7-P07`), `<link rel="preload">`, `fetchpriority="high"`, Speculation Rules (`W7-A04`). |
| **2. Style Recalculation** | `UpdateLayoutTree` (`ComputedStyle` / `RuleSet` matching) | **Stylo** (multi-threaded Rust CSS selector matching) | `RenderStyle` resolution | Eliminate runtime CSS-in-JS `<style>` mutations (`W7-A08`), cap DOM size (`W7-M10`), avoid deep descendant/`:has()` storms. |
| **3. Layout (Reflow)** | **LayoutNG** (immutable fragment tree) | **Frame Tree** (`nsIFrame` reflow) | **RenderTree** (`RenderObject`) / LFC | Eliminate Forced Synchronous Layout (`W7-A02`), use `content-visibility: auto` (`W7-P06`), reserve media `aspect-ratio` (`W7-M05`). |
| **4. Pre-Paint / Display IR** | **Pre-Paint** (transform, clip, effect, scroll property trees + invalidation) | **Display List** (sequential drawing primitives) | `RenderLayer` stacking contexts & display tree | Scope invalidations with `contain: layout style paint`; decouple paint from scroll/transform. |
| **5. Paint & Rasterization** | Paint chunks -> Skia display lists -> OOP-R tiled GPU rasterization | **WebRender** GPU scene graph (bypasses CPU bitmap tiles) | `GraphicsLayer` backing stores via Core Graphics / Skia tiles | Restrict animations to compositor-only properties (`transform`, `opacity`, `clip-path`, `filter`, `W7-A03`). |
| **6. Compositing & Display** | Compositor thread (`cc`) -> **Viz** display compositor | **WebRender** GPU batch compositor | **Core Animation** (`CALayer`) / platform compositor | Avoid GPU layer explosion from indiscriminate `will-change` (`W7-M11`, `W7-A03`). |

### Critical Rendering Primitives & Anti-Patterns

- **Forced Synchronous Layout (`FSL`, `W7-M10`, `W7-A02`):** Interleaving DOM/style writes (`el.style.width = ...`, `classList.add(...)`) with layout-geometry reads (`offsetHeight`, `clientWidth`, `scrollTop`, `getBoundingClientRect()`, `getComputedStyle()`) inside loops forces the engine to flush style and layout mid-task, turning an $O(1)$ per-frame pass into $O(N)$ synchronous reflows. Note that React component commit counts alone do **not** show downstream style/layout cost—pair framework traces with browser traces. Batch all reads before writes (or schedule writes in `requestAnimationFrame`), replace polling reads with `ResizeObserver`/`IntersectionObserver`, and monitor `PerformanceScriptTiming.forcedStyleAndLayoutDuration > 0` in `LoAF` (`W7-M07`). Lighthouse `13+` flags runtime recalc/layout blocks `> 40 ms`.
- **Compositor-Only Animations vs GPU Layer Explosion (`W7-M11`, `W7-A03`):** Animating layout/paint properties (`top`, `left`, `width`, `margin`, `box-shadow`) stalls on main-thread JS and triggers `CLS`. Conversely, applying `will-change: transform` indiscriminately across list cards promotes hundreds of GPU backing stores costing $M_{\text{gpu}} = \sum_l w_l \cdot h_l \cdot \text{DPR}^2 \cdot 4\text{ B}$ (`RGBA8888`): a single `1000×1000 CSS px` layer at `DPR = 3` consumes **`36 MB`** of VRAM, risking mobile tab kills (iOS `Jetsam` / Android `LMKD`, see [Memory, OS & Network](../04-memory-caches-os-io-network-energy.md)). Promote only actively animating elements and remove `will-change` on completion.
- **CSS Containment (`content-visibility: auto`, `W7-P06`):** Baseline Widely Available (Chrome `85+`, Firefox `125+`, Safari `18.0+`). Skips style, layout, and paint for off-screen subtrees while preserving accessibility and browser Ctrl+F search. Always pair with `contain-intrinsic-size` to prevent scrollbar jumps; for `> 2,000` interactive rows, prefer DOM virtualization (`W7-T22`) to cap memory.
- **Speculation Rules, `bfcache`, `fetchpriority`, and `103 Early Hints` (`W7-M01`, `W7-M14`, `W7-P07`, `W7-A04`, `W7-A13`):**
  - **Speculation Rules API** (`<script type="speculationrules">` prefetch/prerender on moderate/hover eagerness in Chromium) drives MPA navigation `TTFB`/`LCP` toward `~0 ms`; always compute `TTFB = max(0, responseStart - activationStart)` so prerendered pages are not misreported.
  - **`bfcache` (`W7-M14`, `W7-A13`):** Instant back/forward restores (`pageshow` with `event.persisted === true`, supported across all 3 engines; `notRestoredReasons` Chromium `125+` only). Never register `unload` listeners (use `pagehide`/`visibilitychange`), close WebSockets/IndexedDB locks on `pagehide`, reserve `Cache-Control: no-store` strictly for sensitive pages, and segment RUM by `navigationType === 'back-forward-cache'`.
  - **`fetchpriority="high"`** (Baseline across all 3 engines) elevates the SSR hero `<img>` or `<link rel="preload" as="image" fetchpriority="high">` ahead of scripts/secondary media; never set `loading="lazy"` on LCP candidates.
  - **HTTP `103 Early Hints` (`RFC 8297`, `W7-P07`):** Overlaps critical CSS/font/LCP-image preloads during origin SSR/DB think time over HTTP/2–3. Note that `103` does **not** advance `PerformanceNavigationTiming.responseStart` (only final `200` headers do) — measure its impact through `LCP` `ResourceLoadDelay` and `FCP`.

---

## 2. Core Web Vitals, Main-Thread Responsiveness & Memory Leaks

Cross-engine native alignment shifted materially in late `2025–2026`: `LCP` reached 3-engine support with **Safari `26.2`** (`2025-12`, joining Chromium and Firefox `122+`), and `INP`/Event Timing reached 3-engine support via **Firefox `144`** (`2025-10`) and **Safari `26.2`** (`2025-12`, with early scoring-inflation caveats). `CLS` (`layout-shift`), `LoAF`, `Soft Navigations`, and `notRestoredReasons` remain Chromium-only as of late `2026`. Always feature-detect entry types and record unsupported or uncollected signals distinctly from numeric `0`.

| Metric & Card | Definition & Exact Boundary | CrUX `p75` Good / Poor Thresholds | Engine Coverage (Late 2026) | Primary Measurement Trap |
| :--- | :--- | :--- | :--- | :--- |
| **`TTFB`** (`W7-M01`) | `max(0, responseStart - activationStart)` (`ms`; diagnostic loading milestone, not a CWV) | `<= 800 ms` / `> 1,800 ms` | All 3 engines | Includes redirects, DNS/TLS/PQC, SW boot; `103 Early Hints` does not move `responseStart`. |
| **`FCP`** (`W7-M02`) | `max(0, firstContentfulPaint.startTime - activationStart)` (`ms`; diagnostic, not a CWV) | `<= 1,800 ms` / `> 3,000 ms` (`10%` LH) | All 3 engines | An early blank spinner/shell satisfies `FCP` before useful content; filter background tabs (`visibilityState === 'visible'`). |
| **`LCP`** (`W7-M03`, `W7-F01`) | 4-part sum: `TTFB + LoadDelay + LoadDuration + RenderDelay` (`ms`) | `<= 2,500 ms` / `> 4,000 ms` (`25%` LH) | All 3 engines (Safari `26.2+`) | Cross-origin images without `Timing-Allow-Origin` hide `renderTime`; user input stops candidate updates; compare by navigation type, visibility, and route. |
| **`INP`** (`W7-M04`, `W7-F02`) | 3-part sum: `InputDelay + ProcessingDuration + PresentationDelay`; `web-vitals` index `k = min(9, floor(N/50))` | `<= 200 ms` / `> 500 ms` | Chromium, Firefox `144+`, Safari `26.2+` (caveats) | Visits with **zero eligible interactions have no `INP`** (never emit `0`; report visit eligibility rate); default cold Lighthouse emits no `INP`; `8 ms` Chromium rounding; mean hides spikes. |
| **`CLS`** (`W7-M05`, `W7-F03`) | Max session-window sum of `impact_frac * distance_frac` (`gap < 1000 ms` AND `span < 5000 ms`, strict `<`) | `<= 0.10` / `> 0.25` (`25%` LH) | Chromium-only | Equality at `1,000 ms` or `5,000 ms` starts a new window; cold lab misses post-load/scroll shifts; `hadRecentInput` excludes `< 500 ms` post-input shifts. |
| **`TBT`** (`W7-M06`) | $\sum_{i \in [\text{FCP}, \text{TTI}]} \max(0, d_i - 50\text{ ms})$ (`ms`) | Lab mobile: `<= 200 ms` / `> 600 ms` (`30%` LH) | Chromium lab trace (`~2–8%` overhead `[UNVERIFIED — MEMORY]`) | Strictly a **lab** responsiveness diagnostic (never field CWV); stops at `TTI`; Lantern scales tasks `4×` mathematically. |
| **`LoAF`** (`W7-M07`, `W7-P04`) | Animation frames with **`duration >= 50 ms`** (W3C `2026-04-28` WD §3.2.1) exposing `blockingDuration`, `renderStart`, `scripts[]` | Target `0` long animation frames `>= 50 ms` | Chromium `123+` only | **Duration ends before physical presentation**; non-rendering long frames can have **`renderStart === 0`**; multiple short tasks can combine into one long frame; cross-origin scripts without CORS omit `sourceFunctionName` & `sourceCharPosition`. |
| **Soft Navigations** (`W7-M08`) | `PerformanceSoftNavigation` + `InteractionContentfulPaint` keyed by `navigationId` | Experimental CrUX (`2026-10`–`2027-05`) | Chromium `151+` only | Hash-only or non-user-initiated SPA routers miss heuristics; must group RUM by `navigationId`. |

### End-to-End `TTFB` + `Server-Timing` + `LCP` 4-Part Attribution (`W7-F01`)

To prevent optimizing image compression when discovery delay or backend SQL N+1 owns the tail, propagate W3C `Server-Timing` (`edge;dur=…, db;dur=…;desc="q=3", ssr;dur=…`) and W3C `traceparent` from origin/edge responses into browser `web-vitals/attribution` (`W7-T01`) and backend OTel Exemplars ([Playbooks & Crimes](../11-playbooks-disambiguations-and-crimes.md)):

$$\text{LCP} = \underbrace{\text{TTFB}}_{\text{Part 1 (Server-Timing + PQC/Net)}} + \underbrace{\Delta_{\text{load\_delay}}}_{\text{Part 2 (<10\% target)}} + \underbrace{\Delta_{\text{load\_dur}}}_{\text{Part 3 (~40\% target)}} + \underbrace{\Delta_{\text{render\_delay}}}_{\text{Part 4 (<10\% target)}}$$

**Worked Verification (`W7-F01`):** Given `activation_start = 0 ms`, `response_start = 620 ms`, `resource_start = 1,860 ms`, `resource_end = 2,780 ms`, `lcp_render_time = 3,400 ms`:
- `TTFB = 620.0 ms` (`18.24%`), `ResourceLoadDelay = 1,240.0 ms` (`36.47%` — dominant bottleneck vs `< 10%` target), `ResourceLoadDuration = 920.0 ms` (`27.06%`), `ElementRenderDelay = 620.0 ms` (`18.24%`), total `LCP = 3,400.0 ms` (`Needs Improvement`).
- Hoisting the hero `<img>` into SSR HTML with `fetchpriority="high"` cuts `ResourceLoadDelay` from `1,240 ms` to `120 ms`, moving `LCP` directly to **`2,280.0 ms`** (`Good <= 2,500 ms`, `-1.12 s`) without changing backend code or image bytes.

### `INP` 3-Part Decomposition, Top-10 Cap & Cooperative Yielding (`W7-F02`, `W7-A05`)

For each discrete interaction (`click`, `tap`, `keypress` sharing an `interactionId`), total latency decomposes additively into `InputDelay + ProcessingDuration + PresentationDelay`. Over $N$ eligible interactions ranked descending $D_{(1)} \ge D_{(2)} \ge \dots \ge D_{(N)}$, the normative specification drops `floor(N / 50)` worst outliers (`~p98`; single worst when $N < 50$). **Chrome `web-vitals` Implementation Bound (`GoogleChrome/web-vitals` `src/lib/InteractionManager.ts`, `V3-MR06`):** To bound RUM memory on long-lived SPAs, `web-vitals` retains at most `MAX_INTERACTIONS_TO_CONSIDER = 10` longest interactions, selecting 0-based index:

$$k_{\text{web-vitals}} = \min\!\left(9,\; \left\lfloor \frac{N}{50} \right\rfloor\right) \quad \text{(caps outlier exclusion at } 9 \text{ for } N \ge 500\text{; } N = 0 \implies \text{INP ineligible, never } 0\text{)}$$

**Worked Verification (`W7-F02`):** Across $N = 120$ interactions where the top 5 are `(420, 180, 90) = 690 ms`, `(190, 260, 110) = 560 ms`, `(65, 195, 140) = 400 ms`, `230 ms`, `170 ms` and `115` fast interactions take `72 ms`:
- $k = \min(9, \lfloor 120/50 \rfloor) = 2 \implies \text{INP} = \mathbf{400.0\text{ ms}}$ (`16.25%` input delay, `48.75%` processing duration, `35.00%` presentation delay).
- Naive `max = 690.0 ms` (`Poor`), naive `mean = 86.08 ms` (masks severe jank completely), and at boundary $N = 49$ ($k = 0$), `INP = 690.0 ms`.
- **Yielding Remedy (`W7-A05`):** Break monolithic `>= 50 ms` tasks with `await scheduler.yield()` (Chrome `129+`, Firefox `142+`; inherits priority so continuations run ahead of queued third-party scripts, unlike `setTimeout(0)` which falls to the back of the macrotask queue; feature-detect `setTimeout(0)` fallback for Safari).

### `CLS` Strict Session-Window Inequality (`W7-F03`, `LayoutShiftManager.ts#L38-L39`)

Each unexpected shift (`hadRecentInput === false`, outside `500 ms` of discrete user input) contributes $s_j = \text{impact\_fraction}_j \times \text{distance\_fraction}_j$. Per `GoogleChrome/web-vitals` (`src/lib/LayoutShiftManager.ts#L38-L39`), a shift stays in the current session window **only when** inter-shift gap is **strictly `< 1,000 ms`** AND elapsed span from the window's first shift is **strictly `< 5,000 ms`**; equality (`== 1,000 ms` or `== 5,000 ms`) starts a new session window, and $\text{CLS} = \max_m \sum_{j \in W_m} s_j$.

In `W7-F03` (`360×800` mobile viewport, `11` shift events including `1` `hadRecentInput=True` exclusion, `1` gap split, and `1` `5 s` span split), the three windows sum to `[0.2125, 0.2500, 0.0900]`, giving exact **`CLS = 0.2500`** (boundary of `Needs Improvement`), whereas naive lifetime summation yields `0.5525` (`2.21×` inflation). The executable check below verifies both the `5,000 ms` strict-`<` boundary (`0.6` vs `0.7`) and the `INP` top-10 cap:

```python
def cls_session_windows(shifts: list[tuple[int, float, bool]]) -> float:
    """Exact GoogleChrome/web-vitals LayoutShiftManager.ts#L38-L39 grouping."""
    best, cur, first_t, last_t = 0.0, 0.0, None, None
    for t_ms, score, had_recent_input in shifts:
        if had_recent_input:
            continue
        if (
            first_t is not None
            and (t_ms - last_t) < 1000
            and (t_ms - first_t) < 5000
        ):
            cur += score
            last_t = t_ms
        else:
            cur = score
            first_t = last_t = t_ms
        best = max(best, cur)
    return round(best, 6)

# Strict '< 5000 ms' boundary witness: shift at t=5000 ms starts a NEW session
shifts_eq_5000 = [(0, 0.1, False), (900, 0.1, False), (1800, 0.1, False),
                  (2700, 0.1, False), (3600, 0.1, False), (4500, 0.1, False),
                  (5000, 0.1, False)]
assert cls_session_windows(shifts_eq_5000) == 0.6  # NOT 0.7 (t=5000 starts new window)

# Shift at t=4999 ms stays inside the initial window (< 5000 ms)
shifts_lt_5000 = shifts_eq_5000[:-1] + [(4999, 0.1, False)]
assert cls_session_windows(shifts_lt_5000) == 0.7

# web-vitals INP top-10 candidate cap (InteractionManager.ts)
inp_index = lambda n: None if n == 0 else min(9, n // 50)
assert inp_index(0) is None
assert inp_index(49) == 0 and inp_index(120) == 2 and inp_index(500) == 9 and inp_index(1000) == 9
```

### Detached-DOM & Retained-Heap Leak Auditing (`W7-M13`, `W7-A10`)

Cold-load audits miss multi-hour SPA leaks where a single detached `<div>` referenced by an unremoved listener, observer, or framework closure retains an entire DOM subtree and triggers escalating V8 Orinoco Major GC pauses ([Dynamic & Scripting](../06-languages/dynamic-scripting.md)). Defend in two tiers:
1. **Lab / Nightly CI:** Run **`fuite v5.0.9`** (`W7-T16`, `Apache-2.0`) for fast route-cycling checks (`N >= 7` cycles with forced GC) and **`MemLab v2.0.7`** (`W7-T15`, `MIT`, canonical repo `meta/memlab`, includes `@memlab/mcp-server`, `W7-P12`) for automated 3-snapshot heap-graph diffs $(S_{\text{tp}} \setminus S_{\text{bp}}) \cap S_{\text{fp}}$ with dominator-tree retainer clustering. Always force GC (`HeapProfiler.collectGarbage`) and never run heap snapshots inside timed latency trials.
2. **Field RUM:** Sample `await performance.measureUserAgentSpecificMemory()` (Chromium `89+`, strictly requires `COOP: same-origin` + `COEP: require-corp|credentialless` cross-origin isolation) over session duration instead of deprecated `performance.memory`.

---

## 3. Frontend Frameworks, CSS Engines, Bundles, WebGPU & Workers

### Framework Execution Models & Per-Model Diagnostic Probes (`W7-A06`, `W7-A07`)

Moving SSR/RSC from regional Node.js to Edge Isolates (`workerd`) shrinks user-to-edge RTT but amplifies Edge-to-Origin DB RTT across $K_{\text{seq}}$ sequential queries: Edge SSR lowers `TTFB` **only** when $\text{RTT}_{\text{user-origin}} - \text{RTT}_{\text{user-edge}} > K_{\text{seq}} \cdot \text{RTT}_{\text{edge-DB}}$ (co-locate read replicas/edge KV and eliminate ORM N+1 first; see [Backend & Distributed](./backend-distributed-edge.md)). Across all models, reproduce component-profiler wins in an uninstrumented production build before claiming user latency gains.

| Framework (Verified Late-2026 Line) | Reactivity / Execution Model | Hydration / Startup Profile | Streaming & Caching Primitives | Primary Perf Trap & Diagnostic Probe | Profiling & Optimization Lever |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **React `19.3.1` + Compiler `1.0`** | VDOM + compile-time auto-memo (`W7-T18`, `MIT`) | Full or selective (`<Suspense>`) hydration (`W7-M09`) | RSC, Streaming SSR, `<Activity mode="hidden\|visible" />` | Re-render cascades; RSC Flight payload bloat (`self.__next_f`, `W7-A06`). *Probe:* compare React Profiler commit work with browser layout/paint trace on the same release build. | `React Compiler 1.0`, **`React Doctor`** (recommended by `React Scan` README for static checks), `React Scan v0.5.7` (`W7-T17`, `MIT`), `<React.Profiler>`, `useTransition`, lean DTOs across `"use client"` |
| **Next.js `16.5.0`** | React `19.3.1` + App Router + **Turbopack** default | `0 B` client JS for RSCs; client islands hydrate | **Cache Components / PPR** (`cacheComponents: true`, `use cache`) | Passing whole ORM rows to client components; Edge->DB RTT; smaller server spans can shift work to browser hydration. *Probe:* compare identical cache/route states across stream chunks, JS transfer/parse, hydration, and first verified action. | Regional Node runtime near DB; Cache Components static shells + streaming |
| **Vue `v3.5.47` stable (`v3.6.0-rc.18` RC + Vapor) / Nuxt** | `alien-signals` VDOM + opt-in **Vapor** (pre-release in `3.6.0-rc.18`, no VDOM) | Standard SSR hydration / Vapor direct DOM mount | Nuxt Nitro hybrid route caching & streaming | Deep reactive proxies over large immutable datasets. *Probe:* split SSR hydration from single-prop updates and verify identical rendered output. | `<script setup vapor>` (`3.6` RC track), `shallowRef`, `v-once`/`v-memo` |
| **Svelte `5` (Runes)** | Compiler-generated fine-grained signals (`$state`/`$derived`) | Compact compiled hydration | SvelteKit streaming promises | Over-broad `$effect` loops triggering DOM layout reads. *Probe:* hold reactive dependency graph and input sequence fixed across updates. | Prefer `$derived` over `$effect`; fine-grained signal scoping |
| **SolidJS `2.0` (`2026-11`)** | Fine-grained signals + first-class async graph | Minimal compiled hydration (no VDOM) | Streaming SSR + `<Loading>` | Destructuring props breaks reactive tracking. *Probe:* distinguish initial hydration from fine-grained reactive DOM writes. | Read properties inside tracked scopes / `<For>` |
| **Angular `22.3.2`** | **Zoneless Signals default** (drops `Zone.js` `~18%` tax) | Incremental `@defer` hydration | Event Replay + SSR transfer cache | Legacy `Zone.js` / `Default` change detection. *Probe:* trace change-detection vs DOM writes and paint on a real interaction with fixed entity count and viewport. | Zoneless signals, `@defer (on viewport)`, `@for` with `track` |
| **Astro `5`** | Zero-JS static default + framework Islands | $O(\text{interactive islands})$ only | **Server Islands** (dynamic slots inside CDN shells) | Over-eager `client:load` on below-fold islands; smaller initial transfer can defer fetch/handler latency to first click. *Probe:* test cold and warm code caches on first deferred-island interaction. | `client:visible`/`client:idle` + CDN-cached static shells |
| **Qwik `2.0 RC` (`2026-10`)** | **Resumability** (`<script type="qwik/state">`) | $O(1)$ startup JS (no hydration walk) | Out-of-order HTML streaming | Cold interaction chunk fetch latency on first click. *Probe:* record QRL module fetch, handler start, and visible result under cold vs warm cache. | Service Worker / Speculation prefetching of interaction QRLs |

### CSS Styling Engine Tradeoffs (`W7-A08`)

Runtime CSS-in-JS (`styled-components`, `@emotion/styled`) serializes rules in JS and mutates `<style>` / `CSSStyleSheet` during render, invalidating browser `RuleSet` caches under React concurrent rendering and forcing `"use client"` boundaries that block RSC. Standardize on zero-runtime CSS extraction:
- **Tailwind CSS `v4` (`MIT`, Oxide/Lightning CSS)** and **`Lightning CSS v1.33.0` (`W7-T21`, `MPL-2.0`)** + CSS Modules: `0 B` runtime JS, full streaming SSR/RSC compatibility.
- **Vanilla Extract (`MIT`)** and **StyleX (`MIT`, Meta atomic compile-time CSS-in-JS)**: static build-time extraction with dynamic theming delegated to CSS Custom Properties (updating a variable avoids stylesheet rule invalidation).

### Critical Review of `krausest/js-framework-benchmark` (`W7-T20`, `W7-A09`)

`js-framework-benchmark` (`Apache-2.0`) measures strictly warm desktop Linux Chrome executing synthetic CRUD (`create/replace/swap/select/clear`) on a flat `1,000`–`10,000`-row `<table>` with zero network transfer, zero SSR/hydration, zero routing/forms, zero third-party contention, and heavily hand-tuned implementations. Treat it solely as a **lower-bound sanity check** on raw DOM reconciliation and per-row memory; evaluate real framework responsiveness using **`Speedometer 3`** (`W7-T19`, `BSD-3-Clause`, `W7-P10` — jointly governed by Apple, Google, Mozilla, and Microsoft across 20 interactive workloads including layout, paint, and async frame commit) paired with Slow-4G bundle/hydration budgets (`W7-F04`) and app-level `Browsertime`/`Lighthouse CI` flows.

### Mobile JS Bundle Transfer + Parse/Compile Budget (`W7-M12`, `W7-F04`)

Bundle bytes and request counts are deterministic only with pinned build, compression, entry route, and manifest. High Brotli compression hides the `3.5–4.5×` uncompressed expansion ratio $\gamma$ that governs main-thread V8/JSC parse, compile, and eval time (`W7-F04`):

$$T_{\text{transfer}} = k_{\text{rtt}}\cdot\text{RTT} + \frac{8\cdot 1024\cdot B_{\text{br}}}{R_{\text{net}}\cdot 1000}\cdot 1000, \qquad T_{\text{cpu}} = \frac{\gamma\cdot B_{\text{br}}}{r_{\text{cpu}}}, \qquad B_{\text{br,max}} = \frac{250\cdot r_{\text{cpu}}}{\gamma}$$

At Lighthouse Slow-4G (`R_net = 1,638.4 kbps`, `RTT = 150 ms`, `k_rtt = 1`), $\gamma = 3.8$, and a device-measured parse+compile rate `r_cpu = 1.25 KiB/ms`:
- An unoptimized **`250.0 KiB` Brotli** (`950.0 KiB` raw) bundle takes `1,400.0 ms` wire + `760.0 ms` CPU = **`2,160.0 ms`**, creating **`710.0 ms` single-task `TBT`** (`3.55×` over the `200 ms` Good cap).
- Keeping single-task `TBT <= 200 ms` (`T_cpu <= 250 ms`) enforces a hard ceiling of **`82.24 KiB` Brotli**. Splitting an optimized **`70.0 KiB` Brotli** bundle into `3` async chunks drops total cost to **`712.8 ms` (`-67.0%`)** and `TBT` to **`62.8 ms` (`Good`)**. Always budget compiled `dist/` bundles (not raw `.ts` sources) with `size-limit` (`W7-T11`), avoiding `kB` (`1000 B`) vs `KiB` (`1024 B`) unit drift (`2.4%`).

### WebGL / WebGPU Tiered Isolation & Web Workers (`W7-M15`, `W7-M16`, `W7-A11`, `W7-A12`, `W7-F05`)

- **Two-Tier GPU CI Isolation & 3-Cycle Leak Invariant (`W7-M15`, `W7-A11`):**
  1. **Tier A (`swiftshader` + `BlackholeLoopbackProxy` in PR CI):** Run deterministic functional rendering, DOM/axe checks, and the **single-context 3-cycle WebGL GPU resource leak check** — wrap `create/delete{Buffer,Texture,Program,Framebuffer,Renderbuffer,VertexArray}`, run 3 mount -> render -> unmount/dispose cycles, and fail if `live(cycle_3) - live(cycle_1) > 0` (JS GC does not promptly reclaim WebGL GPU allocations). **NEVER gate wall-clock FPS on `SwiftShader` CPU emulation.**
  2. **Tier B (Dedicated Hardware GPU Lab):** Gate real WebGL/WebGPU frame pacing via a **ring of $\ge 3$ in-flight async `timestamp-query` buffers** (`W7-P11`, never calling `glFinish` or `device.queue.onSubmittedWorkDone` per frame; note `timestamp-query` is optional and privacy-quantized to **`~100 µs`** in Chrome). Escalate regressions to `RenderDoc`, `Metal System Trace`, or `Nsight Graphics` ([Mobile, Desktop & Games](./mobile-desktop-games.md)). Enforce shared-path per-view harness ceilings (`launches`, `builds`, `server starts`, `script loads` per view).
- **Web Workers, `Transferable`, `SharedArrayBuffer`, `OffscreenCanvas` & Virtualization (`W7-M16`, `W7-A12`, `W7-F05`):**
  - Offload reduces main-thread blocking only when marshaling time $T_{\text{main,msg}} < T_{\text{work}}$. Under `structuredClone`, $T_{\text{main,clone}} = 2 c_{\text{clone}} S + 2 t_{\text{ipc}}$, yielding breakeven payload ceiling $S^*_{\text{clone}} = (T_{\text{work}} - 2 t_{\text{ipc}}) / (2 c_{\text{clone}})$. At `T_work = 40.0 ms`, `t_ipc = 0.5 ms`, `c_clone = 6.0 ms/MiB`, and `S = 4.0 MiB`, `structuredClone` costs **`49.0 ms`** (a **`+9.0 ms` regression** above `S*_clone = 3.25 MiB`), whereas zero-copy **`Transferable` `ArrayBuffer`** costs **`1.0 ms` (`-97.5%`)** and **`SharedArrayBuffer` + `Atomics`** (`COOP`/`COEP` required) achieves `0` copy.
  - Move heavy canvas/WebGL/WebGPU render loops off-thread via `OffscreenCanvas`, and virtualize DOM lists/grids `> 200–500` items with **`@tanstack/virtual` (`@tanstack/virtual-core v3.19.17`, `W7-T22`, `MIT`)**.

---

## 4. Field vs Lab Telemetry, Web Sustainability (`SWDM v4`) & Tooling Matrix

### Field vs Lab Methodology, Device-Mix Reweighting & Paired Browser CI Gate (`W7-A01`, `V2 W3-Q4 / W7-Q1`)

Field telemetry (**`CrUX`** `p75` 28-day rolling + **`web-vitals v6.2.3`** RUM) is production SLO truth (capturing auth states, `bfcache`, real devices, and `INP`), while Lab tools (`Lighthouse CI`, `sitespeed.io`/`Browsertime`, `Playwright`+CDP, `WebPageTest`) provide pre-merge regression control under a declared browser/profile.
- **Field Cohort Reweighting Guard:** A field `p75` shift can be caused purely by a traffic or device-mix shift (e.g., more low-end Android visits) without any code regression. Segment and reweight field cohorts by device class, browser engine, network class, route, navigation type, and visit eligibility before attributing a `p75` move to a release.
- **Lab Fidelity Guard:** Never mix Lighthouse Lantern `simulate` mode with live `devtools` or packet-shaped (`throttle`/`tc netem`) measurements in one series, and never treat an emulated mobile profile as establishing physical phone thermal or display behavior.
- **Authoritative Replacement for Archived `google/tachometer` (`W7-T10`):** Run interleaved paired `(A, B)` page-load/interaction blocks in **`Playwright v1.65.2` (`W7-T06`)** or **`Browsertime v29.6.0` (`W7-T05`)** with **`n >= 10` pairs** on a dedicated quiet host (`CV <= 2%`) or **`n >= 20` pairs** on shared CI runners (keeping Playwright `trace: "off"` on timed runs — disabling full traces saved `~94 s` and `~2.9 GiB` in Goodfetch `website/tests/pages-axe.spec.ts`). Test the 4 primary metrics (`LCP`, `INP`, `CLS`, `TBT`/`LoAF`, $m = 4$) using Holm–Bonferroni-adjusted studentized permutation Brunner–Munzel + fixed product `SESOI` (`+100 ms LCP`, `+20 ms INP`, `+0.02 CLS`, `+50 ms TBT`) via `TOST`/`ROPE` ([Methodology & Statistics](../05-scientific-methodology-and-statistics.md)).

### Web Sustainability & Client Transfer Carbon (`SWDM v4` / `W3C WSG`, `V2 §6.7`, `V3-MR09`)

The **Sustainable Web Design Model v4 (`SWDM v4`)**, implemented in **`@tgwf/co2 0.19.0 (2026-06-29)`** (`Apache-2.0`, Green Web Foundation) and aligned with `W3C Web Sustainability Guidelines`, estimates total energy per gigabyte transferred at **`0.300 kWh/GB`** = **`0.194 kWh/GB` operational** + **`0.106 kWh/GB` embodied**:
- **Data Centers:** `0.055` operational + `0.012` embodied = **`0.067 kWh/GB`** (operational scaled by verified green hosting).
- **Networks:** `0.059` operational + `0.013` embodied = **`0.072 kWh/GB`**.
- **User Devices:** `0.080` operational + `0.081` embodied = **`0.161 kWh/GB`** (**`53.7%`** of total energy).

Convert to `gCO2e` using global average grid intensity (**`494 gCO2e/kWh`** Ember default) or regional intensity ([Memory, OS & Network](../04-memory-caches-os-io-network-energy.md)), coupling directly to `size-limit` Brotli byte budgets (`W7-T11`). **Scope Caveat:** `SWDM v4` is a *transfer-proxy* model and does not measure post-download client JS CPU/GPU loops — pair with `W7-M11`/`W7-M12` and physical device `powermetrics`/`Batterystats` audits for compute-heavy SPAs.

### Active Frontend Tooling & Support Matrix

| Tool (Canonical ID) | Verified Release & Date | Exact SPDX / Cost Flag | Linux Bare-Metal | Linux Cloud / KVM VM | Containers / K8s | macOS (Apple Silicon) | Windows | Mobile (iOS / Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`web-vitals`** (`W7-T01`) | `v6.2.3` (`2026-10-05`) · `~3K` brotli (`+~1.5K` / `~4.5K` attribution) | `Apache-2.0` (`0-EUR-OSS`) | `UNSUPPORTED(browser JS library)` | `UNSUPPORTED(browser JS library)` | `UNSUPPORTED(browser JS library)` | `UNSUPPORTED(browser JS library)` | `UNSUPPORTED(browser JS library)` | `FULL` | `FULL` |
| **`Lighthouse`** (`W7-T02`) | `v13.7.0` (`2026-12-02`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `PARTIAL(noisy CI CPU affects TBT/unthrottled trace)` | `PARTIAL(headless Chromium; CPU throttle jitter)` | `FULL` | `FULL` | `HOST-ONLY(remote adb to Android Chrome)` | `PARTIAL(built into Chromium DevTools only)` |
| **`Lighthouse CI`** (`W7-T03`) | `v0.16.1` (`2026-11-11`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `PARTIAL(requires multi-run median & quiet runner)` | `PARTIAL(requires --shm-size & CPU pinning)` | `FULL` | `FULL` | `HOST-ONLY(drives Android via adb)` | `UNSUPPORTED(Node CLI orchestrator)` |
| **`sitespeed.io`** (`W7-T04`) | `v44.0.0` (`2026-11-30`) | `MIT` (`0-EUR-OSS`) | `FULL` | `PARTIAL(packet shaping works; VM CPU variance)` | `FULL` | `FULL` | `PARTIAL(Docker recommended; native throttle limited)` | `HOST-ONLY(Android adb / iOS SafariDriver)` | `UNSUPPORTED(host runner)` |
| **`Browsertime`** (`W7-T05`) | **`v29.6.0` (`2026-12-04`)** | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `PARTIAL(VM CPU variance)` | `FULL` | `FULL` | `PARTIAL(limited native tc/pfctl shaping)` | `HOST-ONLY(Android adb / iOS)` | `UNSUPPORTED(host browser driver)` |
| **`Playwright` + CDP** (`W7-T06`) | **`v1.65.2` (`2026-12-01`)** | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `PARTIAL(SwiftShader GPU unless GPU passthrough)` | `FULL` | `FULL` | `HOST-ONLY(experimental Android adb / mobile emulation)` | `UNSUPPORTED(external automation harness)` |
| **`size-limit`** (`W7-T11`, alias `W6-T06`) | `v14.3.0` (`2026-10-22`) | `MIT` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(Node build-time CI tool)` | `HOST-ONLY` |
| **`source-map-explorer`** (`W7-T14`) | `v2.5.3` (`2022-09-26`, `Slow-Maintenance`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(post-build CLI analyzer)` | `UNSUPPORTED(post-build CLI analyzer)` |
| **`webpack-bundle-analyzer`** (`W7-T12`) | `v5.4.3` (`2026-11-17`) | `MIT` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(build-time bundler plugin)` | `UNSUPPORTED(build-time bundler plugin)` |
| **`rollup-plugin-visualizer`** (`W7-T13`) | `v7.3.0` (`2026-11`) | `MIT` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(build-time bundler plugin)` | `UNSUPPORTED(build-time bundler plugin)` |
| **`MemLab`** (`W7-T15`, `meta/memlab`) | **`v2.0.7`** (git tag; no GitHub Release object) | `MIT` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(Linux/macOS primary CI target)` | `HOST-ONLY(Chromium/V8 heap snapshots only)` | `UNSUPPORTED(external Node+Puppeteer analyzer)` |
| **`fuite`** (`W7-T16`) | **`v5.0.9`** (git tag; `Slow-Maintenance`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(desktop headless Chromium CLI)` | `UNSUPPORTED(external Node+Puppeteer CLI)` |
| **`React Scan`** (`W7-T17`) | `v0.5.7` (`2026-05-27`; README recommends **`React Doctor`** for static checks) | `MIT` (`0-EUR-OSS`) | `HOST-ONLY(CLI wraps local dev browser)` | `HOST-ONLY(CLI wraps local dev browser)` | `UNSUPPORTED(interactive visual dev overlay)` | `HOST-ONLY(CLI wraps local dev browser)` | `HOST-ONLY(CLI wraps local dev browser)` | `PARTIAL(mobile web dev mode)` | `FULL` |
| **`Chrome DevTools MCP`** (`W10-T28`, alias `W7-T08`) | `v1.16.0` (`2026-12-09`) | `Apache-2.0` (`0-EUR-OSS`; **MUST pass `--no-performance-crux --no-usage-statistics`**) | `FULL` | `PARTIAL(headless/Xvfb Chromium)` | `PARTIAL(headless Chromium)` | `FULL` | `FULL` | `HOST-ONLY(remote adb Chromium)` | `HOST-ONLY(drives external Chromium via CDP)` |
| **`WebPageTest`** (`W7-T09`) | Rolling (`master` vs legacy **`apache`** branch) | **`PolyForm Shield 1.0.0`** on `master` (`NON-OSI-COMMERCIAL`); separate **`apache` branch** (`Apache-2.0`/BSD) | `PARTIAL(self-hosted agent; check master vs apache branch license)` | `PARTIAL(PolyForm Shield on master; VM jitter)` | `PARTIAL(Docker agent; PolyForm Shield on master)` | `PARTIAL(agent only)` | `PARTIAL(agent only)` | `HOST-ONLY(tethered Android / iOS Simulator via agent; physical iOS unverified)` | `UNSUPPORTED(external test harness)` |

*(In Goodfetch, `ADR 0137` permanently removed the web Console in favor of Rust Kennel `ADR 0141`; `chrome-devtools-mcp` and React/web skills apply strictly to `website/` and Collie-driven browser pages — never Node.js server heaps. See also canonical `Perfetto v59.1` `W8-T01` [aliasing `W7-T07`] in [Mobile, Desktop & Games](./mobile-desktop-games.md).)*

### Quarantined Archived / Retired Tools (Do NOT Recommend as Active)

| Tool / Repo | Card / Status | Quarantine Reason & Active Replacement |
| :--- | :--- | :--- |
| **`google/tachometer`** (`BSD-3-Clause`) | `W7-T10` · **`Archived (2026-09-04)`** | Read-only archived repo with unpatched WebDriver drift. Replace with interleaved paired `Playwright v1.65.2` (`W7-T06`) or `Browsertime v29.6.0` (`W7-T05`) (`n >= 10` quiet / `n >= 20` shared CI) or `Lighthouse CI` (`W7-T03`). |
| **Web Vitals Chrome Extension** | Retired (`EOL 2025-01-07`) | Deprecated and absorbed directly into Chromium DevTools Performance panel live metrics view. |

---

## Cross-Links

- [← Wiki Index](../index.md) · [Measurable Dimensions Matrix](../01-measurable-dimensions-matrix.md) · [OSS Tools Catalog](../09-oss-tools-catalog.md)
- **Language & Runtime Layer:** [Dynamic & Scripting Runtimes (V8, JSC, Orinoco, `workerd`)](../06-languages/dynamic-scripting.md) · [Systems Languages (Wasm / `WasmGC`)](../06-languages/systems.md)
- **Sibling Frameworks:** [Mobile, Desktop & Games](./mobile-desktop-games.md) · [Backend, Distributed & Edge](./backend-distributed-edge.md)
- **Methodology & Blueprints:** [Scientific Methodology & Statistics](../05-scientific-methodology-and-statistics.md) · [Full-Stack Web Blueprint (`BP-04`)](../08-e2e-app-blueprints/fullstack-web.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md)
