[← Wiki Index](../index.md) | [Previous: Frontend Web](./frontend-web.md) | [Next: Backend, Distributed & Edge](./backend-distributed-edge.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# Mobile, Desktop, Real-Time Games & Audio DSP

> **Quick Navigation & Key Takeaways**
> - **4-Timestamp Presentation Chain:** A frame queued by the application, completed by the GPU, composed by the OS, and physically displayed carries **four distinct timestamps**—never claim physical screen presentation from an application submit or window draw timer alone.
> - **Mobile & Power Metrology Walls (`2026-12-09`):** Gate `120 Hz` ProMotion (`8.33 ms` VSync, `W8-F02`) and physical Android devices with pinned ART Baseline Profiles (`CompilationMode.Partial(BaselineProfileMode.Require)`); remember **`iOS/iPadOS 26+` Instruments Power Profiler reports `0` while charging** (requires wireless battery profiling), **`MetricKit`** delivers diagnostics immediately (`iOS 15+`/`macOS 12+`) but metrics on a `24 h` daily window, and **`Flashlight`** is Android-primary with an experimental `iOS < 17` backend and Apple Silicon Rosetta note.
> - **Desktop & Native Collector Limits:** Never sum per-process `RSS` across Electron (`v45.7.0`) or Tauri (`v2.13.0`) (`+27.1716%` ratio distortion, `W8-F04`); check `GTK4` `Gdk.FrameTimings.get_presentation_time() == 0` (unavailable compositor timing), `Unity 6000.0` `FrameTimingManager` GPU-time omission on WebGL/Linux OpenGL, `Godot` editor profiler C# script omission, and `Bevy` `FrameTimeDiagnosticsPlugin` app-clock scope.
> - **Graphics & Audio DSP Hygiene:** Always aggregate frame times in `ms` (harmonic FPS + declared `1% Low` estimator), flag **`Intel GPA 2025.1` EOL** (discontinued 2026; use `VTune`/`PIX`/`RenderDoc`), note **`AMD RGP v2.7.1`** multi-component license (`MIT` root + Qt `LGPL v3` + RGA-only `amdvlk64` `EULA.txt` + Linux `RADV` capture difference), cap Audio DSP `<= 50%` with Clang `RTSan`, check `Oboe` `isXRunCountSupported()`, and track `Web Audio 1.1` `AudioPlaybackStats`.
> - **Sections:** [§1 iOS Native](#1-ios-native-performance-metrology) · [§2 Android Native](#2-android-native-performance-metrology) · [§3 Cross-Platform Mobile](#3-cross-platform-mobile-architectures-w8-a08) · [§4 Desktop & Native GUI](#4-desktop--native-gui-applications-w8-m09-w8-m10-w8-a07-w8-f04) · [§5 Games & 3D Graphics](#5-real-time-game-engines--3d-graphics-w8-m11w8-m13-w8-a01w8-a02-w8-a09w8-a10) · [§6 Real-Time Audio DSP](#6-real-time-audio-dsp-w8-m14-w8-m15-w8-a11-w8-f03) · [§7 On-Device ML](#7-on-device-ml-profiling-tie-in-v2-66-v3-mr09) · [§8 Tool Support Matrix](#8-mobile-desktop-games--audio-tool-support-matrix)

Interactive client and real-time systems are governed by **hard periodic display and audio deadlines**, aggressive OS memory reclaim (`Jetsam`, `LMKD`), passive SoC thermal throttling, and multi-process memory accounting rather than aggregate server throughput. Always tie every run to a user-visible outcome with explicit hardware, display refresh policy, thermal/power/charging state, input event, and the exact stage of the **4-timestamp presentation chain** (`app submit → GPU complete → OS compose → physical display`).

---

## 1. iOS Native Performance Metrology

- **Startup (`TTID` / `TTFD`, `W8-M02`):** Separate **first install**, **process-cold**, **resident process**, and **warm-data** launches independently. Measure both automatic Time to Initial Display (`TTID`) and explicit Time to Full Display (`TTFD`) via `XCTApplicationLaunchMetric(waitUntilResponsive: true)` and `os_signpost` intervals. Audit pre-`main()` `dyld` closure launches, dynamic framework count, and `+load` / C++ static initializers.
- **Animation Hitches (`HTR`, `ms/s`) & `120 Hz` ProMotion Cliff (`W8-M01`, `W8-A03`, `W8-F02`):**
  $$V(f) = \frac{1000}{f}\;[\text{ms}], \qquad h_i(f) = \begin{cases} (\lceil d_i / V(f) \rceil - 1)\cdot V(f) & d_i > V(f) \\ 0 & \text{otherwise} \end{cases}, \qquad \text{HTR}(f) = \frac{\sum_i h_i(f)}{T_{\text{anim}}}\;[\text{ms/s}]$$
  Apple's current official thresholds (`W8-P10`, superseding legacy WWDC20 `5/10 ms/s` numbers) are **`<= 10 ms/s` Good**, **`<= 25 ms/s` Warning**, **`<= 50 ms/s` Critical**, and **`> 50 ms/s` Immediate Attention**. Testing solely on `60 Hz` devices (`V = 16.67 ms`) creates lab blindness to **`120 Hz` ProMotion (`V = 8.33 ms`)** hitches: in `W8-F02` (`T_anim = 5.0 s`, `4` slow frames `[11.0, 14.0, 21.0, 35.0] ms`), `60 Hz` records `50.0 ms` total hitch -> **`HTR = 10.00 ms/s` (Good)**, while `120 Hz` records `66.67 ms` -> **`HTR = 13.33 ms` (Warning, `+33.3%`)** because `11 ms` and `14 ms` frames drop VSyncs. Always distinguish **Commit Hitches** (app main thread) from **Render Hitches** (`backboardd` / GPU offscreen passes).
- **Memory & `Jetsam` (`W2-M01`/`W2-M10` canonical; `W8-M03` app alias):** Gate **`phys_footprint`** (`proc_pid_rusage(RUSAGE_INFO_V4)` — dirty anonymous + compressed + `IOKit`/`IOSurface` + page tables, excluding clean `dyld` shared cache; never Mach `resident_size`) against **`os_proc_available_memory()`** headroom (`< 20%` remaining signals acute Jetsam termination risk).
- **Thermal States, Power Profiling, `MetricKit` & `XCTMetric` (`W8-M06`, `W8-T06`, `W8-A12`):**
  - Log `ProcessInfo.thermalState` (`nominal`, `fair`, `serious`, `critical`); in device-lab CI, enforce temperature-gated stabilization (`nominal` + battery `<= 32 °C`, `120 mm` airflow fan, `70%–80%` battery bypass avoiding fast-charge heating, `<= 60 s` cold-launch window, separate `10 min` thermal soak).
  - **iOS/iPadOS `26+` Instruments Power Profiler Charging-Zero Wall:** On iOS/iPadOS `26+`, the Instruments Power Profiler reports **`0` while the device is charging** — battery/power sweeps MUST run **wirelessly on battery** (not over a charging USB cable). Record unavailable/charging intervals distinctly from numeric `0`.
  - **`MetricKit` Cadence Split:** `MXMetricPayload` (`MXAnimationMetric`, `MXCPUMetric`, `MXMemoryMetric`) aggregates the previous **24 hours** and arrives at most daily, whereas `MXDiagnosticPayload` (hangs, crashes, CPU/disk exceptions) can arrive **immediately** starting in **`iOS 15+` / `macOS 12+`**.
  - **Critical `XCTMetric` Rule:** Run a Release test plan with coverage, sanitizers, and debugger disabled. Apple's default `iterationCount = 5` falls below the exact two-sided Wilcoxon floor ($2/2^5 = 0.0625 > 0.05$) — **always set `XCTMeasureOptions.iterationCount >= 10`** (`15` for noisy launch/UI runs; see [Methodology & Statistics](../05-scientific-methodology-and-statistics.md)). Use **`Xcode 27.2+` Instruments** (`W1-T12` canonical for `Metal System Trace` / GPU Frame Capture [aliasing `W8-T19`]; `W8-T06` canonical for `XCTMetric` / `MetricKit` / `Animation Hitches` / `SwiftUI`; plus `Xcode 16.3+` Apple Processor Trace).
- **SwiftUI Re-Evaluation Traps & `W^X` (`W8-M08`, `W8-A06`):** Broad `@Observable`/`@Environment` dependencies at root views cause cascading `body` re-evaluations (`Instruments` flags `Long View Body Updates > 500 µs`; diagnose with the **SwiftUI Cause & Effect Graph**, reserving `Self._printChanges()` strictly for debug). Under Apple `W^X` policy, App Store binaries cannot JIT WebAssembly — require AOT-precompiled Wasm (`Wasmtime`/`WAMR` AOT).

---

## 2. Android Native Performance Metrology

- **Startup (`TTID` / `TTFD`, `W8-M02`):** Android Vitals slow-startup thresholds are **Cold `>= 5,000 ms`**, **Warm `>= 2,000 ms`**, and **Hot `>= 1,500 ms`**. Always emit `Activity.reportFullyDrawn()` / Compose `ReportDrawnWhen` so empty splash screens do not disguise `TTFD` regressions. `Macrobenchmark` `StartupTimingMetric` kills/restarts the process and captures Perfetto traces (`~1–3%` trace capture overhead `[UNVERIFIED — MEMORY]`).
- **`Android Vitals`, `FrameMetrics` & `JankStats` (`W8-M04`, `W8-M05`, `W8-T05`):**
  - Slow frame: `> 16.67 ms` (`60 Hz`) or **`> 8.33 ms` (`120 Hz`)**; **Frozen frame: `> 700 ms`**; **ANR: `>= 5,000 ms`** main-thread input block (responsiveness watchdog criteria, distinct from frame jank). Play Console bad-behavior thresholds: **`0.47%`** user-perceived ANR (`8%` per-device model) and **`1.09%`** user-perceived crash (`8%` per-device).
  - Android `FrameMetrics` exposes per-frame pipeline stage durations on supported API levels; check API-level requirements for each field, skipped/dropped reports, and active rendering path—a window draw duration alone does not establish physical display presentation or input-to-photon latency.
  - Use **`Jetpack JankStats 1.0.0`** (`W8-T05`, `Apache-2.0`) in production to tag `FrameMetrics` with active route/scroll state (`PerformanceMetricsState`), complementing 28-day lagging Play Vitals.
- **Jetpack Benchmark (`1.5.0`), Baseline Profiles & ART Compilation Pinning (`W8-T02`, `W8-A04`, `W8-P11`):**
  - `Macrobenchmark` `FrameTimingMetric` reports `frameDurationCpuMs` (UI + `RenderThread`) and **`frameOverrunMs`** (API `31+`, `> 0` = missed VSync deadline including GPU; `FrameTimeline` requires Android `12+`).
  - **ART Pinning Mandate (`W8-A04`):** Never leave `CompilationMode` uncontrolled across runs (`~30%+` spurious variance). Pin **`CompilationMode.Partial(BaselineProfileMode.Require)`** alongside R8 minification (`~30%` first-launch code-execution win via `BaselineProfileRule`), comparing against `None()` and `Full()` when evaluating AOT/R8 changes. Never benchmark `debuggable=true` APKs (`W8-A05`) — use `profileable android:shell="true"` + `debuggable=false` on physical devices (emulators trigger a suppressible Macrobenchmark configuration error and cannot establish physical deadlines).
- **System Tracing, Kernel Pressure & Leaks (`W8-T01`, `W8-T03`, `W8-T04`, `W2-M10`):**
  - **`Perfetto v59.1 (2026-10-27)`** (`W8-T01` canonical, aliasing `W7-T07`, `Apache-2.0`): traces `SurfaceFlinger`, `FrameTimeline`, `Choreographer`, `Binder` IPC (`1 MiB` fixed shared per-process transaction buffer cliff, `W2-M10`/`W8-M07`), `LMKD` / `PSI` memory kills, `EAS`/`uclamp` big-core promotion, and Pixel `ODPM` power rails. Use Track & Flow events for causal cross-process linking.
  - **`Simpleperf`** (`W8-T03`, `Apache-2.0`, Android NDK) for native C/C++/Rust/JNI & ART CPU PMU flamegraphs (`4,000 Hz` default).
  - **`LeakCanary v2.14` / `v3.0-alpha-9`** (`W8-T04`, `Apache-2.0`, `debugImplementation` only — dumps `.hprof` causing multi-second pauses; never include in release or timed benchmarks).
  - **Compose Stability (`W8-A06`):** Rely on Strong Skipping Mode (default since Kotlin `2.0.20`), immutable collections, Compose Compiler stability metrics in PR CI, and deferred state reads in layout/draw lambdas (`Modifier.offset { ... }`).

---

## 3. Cross-Platform Mobile Architectures (`W8-A08`)

Do not apply obsolete pre-2024 cross-platform heuristics; profile each stack's actual `2026` runtime bottlenecks (`W8-P02`, `W8-P03`), using physical profile/release-like builds for diagnostics and unprofiled release builds for final confirmation:

| Stack (`2026` Line) | Runtime & Rendering Engine | Eliminated Legacy Bottleneck | Active `2026` Bottlenecks | Key Profiling & Gating Tools |
| :--- | :--- | :--- | :--- | :--- |
| **React Native New Arch (`0.82+`)** | **`Hermes`** AOT bytecode + **`JSI`** C++ host objects + **`Fabric`** C++ shadow tree + lazy `TurboModules` (legacy bridge removed) | Async JSON bridge serialization | JS-thread React re-renders (`W8-A06`), heavy synchronous JSI calls blocking UI layout, deep native view trees | **`Reassure 1.6.1`** (`W8-T07`, `MIT`, Jest PR render gate), **`Flashlight v0.21.0`** (`W8-T08`, `MIT` CLI / SaaS Cloud; Android CLI primary; experimental iOS backend strictly `< iOS 17` via `py-ios-device`; Apple Silicon Rosetta note; `~1–2%` adb polling `[UNVERIFIED — MEMORY]`), `Perfetto`, `Instruments` |
| **Flutter (`3.50.2` / Dart `3.14.2`)** | **`Impeller`** AOT precompiled engine shaders (Metal on iOS; Vulkan + Impeller GLES fallback on Android) | Skia runtime shader-compilation jank | Custom `FragmentProgram` warmup, Dart UI-thread widget rebuilds/GC, Raster-thread overdraw & backdrop filters | **`Flutter DevTools v2.63.0`** (`W8-T09`, `BSD-3-Clause`, `--profile` mode — never JIT `debug`!), `integration_test` `FrameTiming`, `Perfetto` |
| **Kotlin Multiplatform (`KMP`)** | Kotlin/Native concurrent tracing GC + native UI (`SwiftUI`/`UIKit`, `Compose`) | Legacy strict memory-freezing model | Fine-grained Objective-C bridge loops (until Direct Swift Export matures), nullable primitive boxing (`Int?` -> `KotlinInt`), GC↔ARC churn | `kotlinx-benchmark` (shared logic), `XCTMetric` / `Instruments` (iOS), `Macrobenchmark` / `Simpleperf` (Android) |

---

## 4. Desktop & Native GUI Applications (`W8-M09`, `W8-M10`, `W8-A07`, `W8-F04`)

### Multi-Process Memory Accounting & `W8-F04` Exact Distortion

Naively summing per-PID `RSS` across multi-process Chromium shells (`Electron v45.7.0`: Main, GPU, Network, $N$ Renderers) double-counts shared binaries/ICU pages `2×–5×`, while omitting out-of-process OS WebView helpers (`WebView2`, `WKWebView`, `WebKitWebProcess`) understates `Tauri v2.13.0`:

$$\text{RSS}_{\text{naive}} = \sum_{p \in \mathcal{P}} \left(\text{USS}_p + \sum_{j \in \text{shared}(p)} s_j\right), \qquad \text{PSS}_{\text{tree}} = \sum_{p \in \mathcal{P}} \left(\text{USS}_p + \sum_{j \in \text{shared}(p)} \frac{s_j}{k_j}\right)$$

**Worked Verification (`W8-F04`, exact to `1e-9`):**
- **Electron (5 processes):** `USS = [42, 58, 18, 68, 54] MiB` (`240 MiB`), `110 MiB` shared across all 5, `24 MiB` shared across 2 renderers -> naive `sum(RSS) = 838.0 MiB` vs true **`sum(PSS) = 374.0 MiB`** (**`+124.06%`** phantom overstatement, `2.24×`).
- **Tauri v2 (2 processes: Rust Core + OS WebView Helper):** `USS = [14, 46] MiB` (`60 MiB`), `80 MiB` shared OS WebView across `4` apps, `4 MiB` shared IPC ring -> naive `sum(RSS) = 148.0 MiB` vs true **`sum(PSS) = 84.0 MiB`** (`64.0 MiB` incremental exclusive footprint).
- **Cross-Framework Ratio Distortion:** True `PSS` ratio = **`4.4524×`**, naive `sum(RSS)` ratio = **`5.6622×`** — an exact **`+27.1716%`** relative distortion!

**Authoritative Cross-OS Process-Tree Accounting:**
- **Linux:** `sum(PSS)` via `/proc/<pid>/smaps_rollup` (`>= 4.14`) or `cgroup v2` `memory.peak`/`memory.stat` (never `VmHWM` due to `SPLIT_RSS_COUNTING`).
- **macOS:** Recursive `proc_listchildpids` + `proc_pid_rusage(RUSAGE_INFO_V4)` `ri_phys_footprint`.
- **Windows:** Win32 Job Object `PeakJobMemoryUsed` + periodic sum of `PROCESS_MEMORY_COUNTERS_EX2.PrivateWorkingSetSize` (`≈ USS`, distinct from `WorkingSetSize` `RSS` and `PrivateUsage` `CommitCharge`).

### Desktop Stacks, IPC & Native Toolkit Collector Limits

- **Electron (`v45.7.0`, `2026-12-09`, `MIT`) vs Tauri (`v2.13.0`, `Apache-2.0 OR MIT`):** Instrument dispatch-to-first-window, first useful paint, interactive readiness, and post-startup idle. Audit V8 startup snapshots and `MessagePort` transferable `ArrayBuffer`s in Electron; in Tauri, avoid passing `10–50 MiB` payloads through default Serde JSON `invoke()` (use raw binary `ipc::Response` / `ArrayBuffer`), test across **all three OS WebViews** (`WebView2` V8/Blink, `WKWebView` JSC/WebKit, `WebKitGTK`), match installed/download bytes and cache state, and never claim "cold" executable launch on macOS/Windows without disclosing warm OS page caches (`POSIX_FADV_DONTNEED` works unprivileged on Linux only). Synchronize web renderer `LoAF`/WebGPU traces with native host IPC spans (`os_signpost`/ETW/`Tracy`) inside `Perfetto` (`V2 W8-Q5`).
- **Native Desktop Toolkits & Exact Collector Boundaries:**
  - **GTK 4 / Mutter:** **`GNOME Sysprof 51.0`** (`W8-T22`, `GPL-3.0-or-later`; static capture library **`libsysprof-capture` is `BSD-2-Clause-Patent`**). **Collector Boundary:** `Gdk.FrameTimings.get_presentation_time()` returns **`0`** whenever compositor presentation timing is unavailable — record unavailable compositor timing distinctly from `0 ms` and collect real compositor evidence with explicit support flags.
  - **Qt / QML:** **`KDAB GammaRay v3.4.1`** (`W8-T23`, `GPL-2.0-or-later` / `OPEN-CORE-PAID-FEATURES` commercial Qt license) + Qt Creator QML Profiler (**measures JS and QML scene-graph activity only; native C++ executes outside its scope**).
  - **WinUI 3:** Windows `WPR`/`WPA` ETW (`randomascii/UIforETW v1.60`, never archived `google/UIforETW`) + DirectComposition.
  - **AppKit / SwiftUI:** Xcode `27.2+` Instruments (`SwiftUI`, `Animation Hitches`, `Time Profiler`, `Metal System Trace`). Remember a display VSync cap can mask lower CPU cost without changing frame rate.

---

## 5. Real-Time Game Engines & 3D Graphics (`W8-M11`–`W8-M13`, `W8-A01`–`W8-A02`, `W8-A09`–`W8-A10`)

### Frame-Time Invariance & `1%` / `0.1%` Low Disambiguation (`W8-F01`)

Never average instantaneous FPS arithmetically — by Jensen's inequality, $\frac{1}{N}\sum \frac{1000}{t_i} \ge \frac{1000}{\bar{t}}$ (the true time-weighted average FPS equals the **harmonic mean** of instantaneous FPS). Furthermore, always disclose the exact **`1% Low`** estimator, units, and repeated-frame handling (`W8-A02`): **worst-1%-slice tail mean (`CVaR`)** $1000 / \bar{t}_{\text{top }1\%}$ (used by PresentMon/FrameView summaries) vs **nearest-rank `p99` quantile** $1000 / Q_{0.99}(t)$ (which is blind to the severity of the slowest `0.9%` frames).

**Worked Verification (`W8-F01`):** Across `N = 1,000` frames (`989` at `8.0 ms` [`125 FPS`], `10` shader stutters at `50.0 ms` [`20 FPS`], `1` PSO freeze at `250.0 ms` [`4 FPS`]):
- Total time `= 8,662.0 ms`, mean frametime `= 8.662 ms` -> **True harmonic-mean FPS = `115.45 FPS`** vs naive arithmetic FPS **`123.83 FPS` (`+7.26%` overstatement)**.
- **`1% Low` (worst-1%-slice `CVaR` tail mean `70.0 ms`) = `14.29 FPS`** vs **`1% Low` (`p99` quantile `50.0 ms`) = `20.00 FPS`** (completely blind to the `250 ms` freeze!).
- **`0.1% Low = 4.00 FPS`** (`250.0 ms`).

### Engine Pipelining, Collector Limits, Cold PSO Pass, Click-to-Photon & Statistical Gating

- **3-Stage Pipeline & Cold PSO Pass (`W8-M13`, `W8-A09`, `W8-P12`):** Steady-state frame period is bounded by $\max(t_{\text{Game}}, t_{\text{Render/RHI}}, t_{\text{GPU}}) + t_{\text{sync\_bubble}}$. Always execute a dedicated **cold-shader-cache pass** (purging `~/.cache/mesa_shader_cache`, DXCache, NV_Cache) asserting `0` frames `> 3×` VSync after pre-warm; mitigate draw-time Pipeline State Object (`PSO`) compilation stalls (`10–250+ ms`) with **`VK_EXT_graphics_pipeline_library`** (`W8-P12`), DX12 PSO precache libraries, or Metal Binary Archives. Never benchmark inside Unity/Unreal/Godot Editor Play Mode (`W8-A05`).
- **Engine-Specific Collector Boundaries:**
  - **Unity `6000.0` (`6`):** `FrameTimingManager` gathers Player CPU/GPU frame timings, **but explicitly omits GPU time on WebGL and Linux OpenGL** (verify target backend before interpreting GPU timings).
  - **Godot `4.7.2-stable`:** The running game reports to the Godot Editor Profiler, **which omits C# script timing** (use native .NET profilers / `Tracy` for C# game scripts).
  - **Unreal Engine `5.x`:** Unreal Trace Server streams structured events to **Unreal Insights** (`Unreal EULA`, `NON-OSI-COMMERCIAL`).
  - **Bevy (Rust ECS):** **`FrameTimeDiagnosticsPlugin`** samples the **application clock** (does not prove GPU completion or OS display presentation; pair with `Tracy`/`PresentMon`/`MangoHud`).
- **GPU Vendor Profilers — License & EOL Updates (`2026-12-09`):**
  - **`AMD Radeon GPU Profiler (RGP v2.7.1, 2026-10-06)`:** The Windows Radeon Developer Tool Suite archive (`RadeonDeveloperToolSuite-2026-10-02-1872.zip`) ships root **`LICENSE.txt` (`AMD MIT License`)** + `RGP_NOTICES.txt` (incl. `Qt v6.7.0 LGPL v3`), while bundled `EULA.txt` applies specifically to the AMD Vulkan driver (`amdvlk64`) shipped with **RGA** (binary source unpublished; GitHub repo has no root license file). On Linux, Mesa **`RADV`** capture workflows differ from the AMD Developer Panel.
  - **`Intel GPA` — End-of-Life Warning (`2025.1` Final Release):** Intel GPA reached official EOL at **`2025.1`** with downloads discontinued in **`2026`** (no further updates or security fixes). Migrate GPU compute profiling to **`Intel VTune Profiler 2026.7.0`** and Direct3D 12 / Vulkan graphics captures to **`Microsoft PIX`** or **`RenderDoc v1.47`**.
- **Click-to-Photon, VRR & Render Queue Bloat (`W8-M12`, `W8-A10`, `W8-P07`–`W8-P09`):** `Spjut et al.` (`SIGGRAPH Asia 2019`, `W8-P07`) proved a `30 ms` system latency drop improves first-person aiming more than raising refresh rate above `60 Hz`; triple-buffered V-Sync under GPU-bound load fills `1–3` render-queue frames (`+20–50 ms` hidden lag). Pair **VRR** (G-Sync/FreeSync) with a frame cap slightly under max refresh or **NVIDIA Reflex** / Intel XeLL / AMD Anti-Lag pacing, measuring `MsBetweenDisplayChange` (not just `MsBetweenPresents`) and `MsClickToPhotonLatency` in **`Intel PresentMon v2.6.1`** (`W8-T12`, `MIT`) or headless **`MangoHud v0.8.4`** (`W8-T13`, `MIT`, `< 1%` headless logging overhead `[UNVERIFIED — MEMORY]` on `W8-M11`).
- **Statistical Frame-Time Inference (`V2 W8-Q3`):** Because frame times are autocorrelated and VSync-quantized, never run i.i.d. frame-level `t`-tests. Aggregate per-run scalars across `n >= 10` interleaved runs (using **circular stationary block bootstrap** with block length $L \approx \text{fps}$ for within-run CIs), then compare A vs B with studentized permutation Brunner–Munzel + fixed `SESOI` (`+1.0 ms` `1%` low, `+2 ms/s` `HTR`) via `TOST`.
- **Apple Silicon TBDR & Graphics Timestamps (`V3-CD06`):** On Apple Silicon TBDR GPUs, `device.supportsCounterSampling(.atDrawBoundary)` returns `false` — only `.atStageBoundary` (render-pass stage boundaries, no mid-pass per-draw timestamps) is supported, while select Android Vulkan queues report `timestampValidBits == 0`. Use `Metal System Trace` (`W1-T12`), `RenderDoc v1.47` (`W8-T11`), `Microsoft PIX` (`W8-T17`), or `NVIDIA Nsight Graphics` (`W8-T18`) strictly as on-demand diagnostic captures triggered on regression.

---

## 6. Real-Time Audio DSP (`W8-M14`, `W8-M15`, `W8-A11`, `W8-F03`)

Audio callbacks run under hard periodic deadlines $T_{\text{buf}} = (B / f_s) \times 1000\text{ ms}$, with headroom $H = T_{\text{buf}} - T_{\text{proc}} - J_{\text{sched}} - T_{\text{driver}}$ (any $H < 0$ risks an audible **xrun**; keep a slow callback distinct from an actual stream underrun/overrun counter reading on the active device) and round-trip latency $L_{\text{RT}} = (N_{\text{in}} + N_{\text{out}}) T_{\text{buf}} + L_{\text{ADC/DAC}}$ (`Lago & Kon`, `ICMC 2004`, `W8-P13`: `< 10 ms` live monitoring target, `20–30 ms` musical tolerance). For video/media playback, also record decoded, dropped, and presented frames plus A/V drift under matched codec, resolution, device, and output route.

- **Callback Utilization Ceiling (`<= 50%` safety budget, `W8-F03`):** At `f_s = 48,000 Hz`, `B = 128 frames` (`T_buf = 2.667 ms`, `N_in = 1`, `N_out = 2`, `L_ADC/DAC = 1.20 ms` -> `L_RT = 9.20 ms`), `T_proc = 1.65 ms` (`U_DSP = 61.875%`) plus `J_sched = 0.45 ms` and `T_driver = 0.20 ms` leaves only **`H = +0.367 ms`** headroom. A single `0.80 ms` `malloc` lock or page fault drops headroom to **`-0.433 ms` (guaranteed xrun)**, and halving to `B = 64` pushes `U_DSP` to **`123.75%`** (continuous xruns).
- **Mandatory Lock-Free / Alloc-Free Protocol, Platform Stream Counters & Clang `RTSan` (`W8-T21`, `W8-T24`, `W8-P14`):**
  1. Transfer UI↔audio state strictly via wait-free SPSC ring buffers padded to **`128 B`** on Apple Silicon (`64 B` + prefetcher on x86; see [Memory, OS & Network](../04-memory-caches-os-io-network-energy.md)). Collect lightweight atomic counters in the callback and export off-thread—never log or allocate inside the callback.
  2. Join OS real-time scheduling and check stream telemetry availability:
     - **Apple:** **`os_workgroup_t`** (prevents P/E-core demotion).
     - **Android:** **`Google Oboe 1.11.2`** (`W8-T24`, `Apache-2.0`, `AAudio` exclusive `MMAP` path + `OboeTester`). Always check **`AudioStream::isXRunCountSupported()`** before reading xrun deltas (record unsupported streams as unavailable, never `0`), and validate true physical round-trip latency via the **Android physical audio loopback** method (`source.android.com/docs/core/audio/latency/measure`; virtual sinks measure virtual routes only).
     - **Web Browsers:** Track the **W3C Web Audio `1.1` Working Draft (`2026-09-22`)** **`AudioPlaybackStats`** interface where supported (feature-detect and record unsupported browsers as unavailable).
     - **Linux / Windows:** `SCHED_FIFO`/PipeWire RT on Linux; WASAPI exclusive/MMCSS on Windows.
  3. Annotate audio entrypoints `[[clang::nonblocking]]` and gate CI with **both** static `-Wfunction-effects` and dynamic **Clang `RTSan` (`-fsanitize=realtime`, `W8-T21`, `Apache-2.0 WITH LLVM-exception`, Clang `20–23`, Linux & macOS/iOS)** exercising preset switches and voice stealing to enforce $V_{\text{RT}} = 0$.

---

## 7. On-Device ML Profiling Tie-In (`V2 §6.6`, `V3-MR09`)

When mobile/desktop apps embed local neural models, audit `% ops delegated to NPU` (confirming actual placed ops vs Core ML Compute Plan `preferred ≠ executed` cycles), `DMA H2D/D2H copy ms`, peak `phys_footprint`/`PSS` during model `mmap`, and `10 min` thermal-soak decay using `0 €` OSS runtimes: **`ExecuTorch v1.6.0 (2026-11-12)`** (`BSD-3-Clause`, `ETDump`), **`LiteRT v2.4.1 (2026-11-28)`** (`Apache-2.0`, formerly TensorFlow Lite, wired into `Perfetto`/`Macrobenchmark`), and **`ONNX Runtime v1.32.0 (2026-11-13)`** (`MIT`, QNN EP CSV/Perfetto export). See [AI & LLM Serving](./ai-llm-serving.md) and [GPU, NPU & Graphics](../03-gpu-npu-graphics-ai.md).

---

## 8. Mobile, Desktop, Games & Audio Tool Support Matrix

*All five desktop-host-UI profilers (`W8-T09`, `W8-T10`, `W8-T14`, `W8-T15`, `W8-T16`) enforce the binding `V3-CD09` Mobile host-UI downgrade, `RenderDoc` (`W8-T11`) reflects the Containers headless Vulkan boundary, and `Flashlight` (`W8-T08`) reflects the `X3-21` iOS `< 17` and Apple Silicon Rosetta audit.*

| Tool (Canonical ID) | Verified Release & Date | Exact SPDX / Cost Flag | Linux Bare-Metal | Linux Cloud / KVM VM | Containers / K8s | macOS (Apple Silicon) | Windows | Mobile (iOS / Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`Perfetto`** (`W8-T01`, alias `W7-T07`) | `v59.1` (`2026-10-27`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `PARTIAL(userspace SDK FULL; ftrace needs host kernel privileges)` | `PARTIAL(userspace Track Events & Trace Processor FULL; no Linux ftrace)` | `PARTIAL(ETW/userspace SDK & Trace Processor)` | `PARTIAL(Android 9+ native FULL; iOS userspace SDK only)` | `FULL` |
| **`Jetpack Benchmark`** (`W8-T02`) | `1.5.0` (`2026`) | `Apache-2.0` (`0-EUR-OSS`) | `HOST-ONLY(adb driver)` | `HOST-ONLY(adb driver)` | `HOST-ONLY(adb driver)` | `HOST-ONLY(adb driver)` | `HOST-ONLY(adb driver)` | `PARTIAL(Android physical devices FULL; iOS unsupported)` | `UNSUPPORTED(AndroidX harness)` |
| **`Simpleperf`** (`W8-T03`) | Rolling AOSP / NDK | `Apache-2.0` (`0-EUR-OSS`) | `PARTIAL(host scripts & Linux binary)` | `HOST-ONLY(adb scripts)` | `HOST-ONLY(adb scripts)` | `HOST-ONLY(adb scripts)` | `HOST-ONLY(adb scripts)` | `PARTIAL(Android FULL; iOS unsupported)` | `UNSUPPORTED(Android NDK profiler)` |
| **`LeakCanary`** (`W8-T04`) | `v2.14` / `v3.0-alpha-9` (`2026-06-25`) | `Apache-2.0` (`0-EUR-OSS`, debug-only) | `PARTIAL(Shark CLI offline hprof)` | `PARTIAL(Shark CLI)` | `PARTIAL(Shark CLI)` | `PARTIAL(Shark CLI)` | `PARTIAL(Shark CLI)` | `PARTIAL(Android debug/test builds; iOS unsupported)` | `UNSUPPORTED(ART heap tool)` |
| **`JankStats`** (`W8-T05`) | `1.0.0` (`2026`) | `Apache-2.0` (`0-EUR-OSS`) | `UNSUPPORTED(AndroidX API)` | `UNSUPPORTED(AndroidX API)` | `UNSUPPORTED(AndroidX API)` | `UNSUPPORTED(AndroidX API)` | `UNSUPPORTED(AndroidX API)` | `PARTIAL(Android API 16+/24+; iOS unsupported)` | `UNSUPPORTED(Android-only)` |
| **`Xcode Instruments` / `XCTMetric` / `MetricKit`** (`W8-T06`; `Metal Trace` canon `W1-T12`) | `Xcode 27.2` (`2026-10-29`) | Proprietary Apple SLA (`NON-OSI-COMMERCIAL`) | `UNSUPPORTED(Apple hardware exclusive)` | `UNSUPPORTED(Apple hardware exclusive)` | `UNSUPPORTED(Apple hardware exclusive)` | `FULL` | `UNSUPPORTED(Apple hardware exclusive)` | `PARTIAL(iOS/iPadOS via Xcode/MetricKit; Power Profiler 0 while charging; Android unsupported)` | `UNSUPPORTED(native Apple SDK)` |
| **`Reassure`** (`W8-T07`) | `1.6.1` (`2026-10-21`) | `MIT` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `HOST-ONLY(measures RN JS components in Node/Jest)` | `PARTIAL(React web components in Jest/jsdom)` |
| **`Flashlight`** (`W8-T08`) | `v0.21.0` (`2026-11-13`) | `MIT` CLI (`FREEMIUM-SAAS` Cloud) | `HOST-ONLY(drives Android device via adb)` | `HOST-ONLY(drives Android device via adb)` | `HOST-ONLY(drives Android device via adb)` | `HOST-ONLY(drives Android device via adb; documented Rosetta requirement on Apple Silicon)` | `HOST-ONLY(drives Android device via adb)` | `PARTIAL(Android CLI FULL; experimental iOS backend strictly < iOS 17 via py-ios-device)` | `UNSUPPORTED(mobile-only CLI)` |
| **`Flutter DevTools`** (`W8-T09`) | `v2.63.0` (`2026-12-03`; Flutter `3.50.2`) | `BSD-3-Clause` (`0-EUR-OSS`) | `FULL` | `PARTIAL(host profiler UI; GPU raster needs real GPU)` | `PARTIAL(headless integration_test lacks GPU parity)` | `FULL` | `FULL` | `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)` | `PARTIAL(Flutter Web CPU/mem; no Impeller Raster thread)` |
| **`Tracy Profiler`** (`W8-T10`, alias `W4-T14`) | `v0.15.0` (`2026-11-05`) · `~2.25 ns`/zone | `BSD-3-Clause` (`0-EUR-OSS`) | `FULL` | `PARTIAL(userspace zones FULL; kernel/PMU limited in VM)` | `PARTIAL(userspace zones FULL; CAP_PERFMON for HW sampling)` | `FULL` | `FULL` | `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)` | `UNSUPPORTED(no native TCP/RDTSC/PMU in browser)` |
| **`RenderDoc`** (`W8-T11`, alias `W1-T09`) | `v1.47` (`2026-10-31`) | `MIT` (`0-EUR-OSS`) | `FULL` | `PARTIAL(requires GPU passthrough or software Vulkan/Mesa)` | `PARTIAL(headless Vulkan capture via EGL/GPU device mount; no interactive swapchain)` | `UNSUPPORTED(no Metal support; legacy GL only)` | `FULL` | `PARTIAL(Android Vulkan/GLES via adb; iOS Metal unsupported)` | `PARTIAL(captures Chromium/ANGLE GPU process on Win/Linux)` |
| **`AMD RGP`** (`W1-T08`) | `v2.7.1` (`2026-10-06`) | Multi-component: `MIT` root + Qt `LGPL-3.0` (`EULA.txt` scopes strictly to RGA's `amdvlk64`; binary source unpublished) | `PARTIAL(AMD GPUs; Mesa RADV capture differs from AMD Dev Panel)` | `PARTIAL(AMD GPU passthrough only)` | `UNSUPPORTED(host GPU driver/panel required)` | `UNSUPPORTED(no AMD GPUs on Apple Silicon)` | `PARTIAL(AMD Radeon GPUs only)` | `UNSUPPORTED(desktop/workstation AMD GPUs)` | `UNSUPPORTED(native GPU APIs)` |
| **`Intel PresentMon`** (`W8-T12`) | `v2.6.1` (`2026-12-04`) | `MIT` (`0-EUR-OSS`) | `UNSUPPORTED(Windows DXGI/DWM ETW provider)` | `UNSUPPORTED(Windows DXGI/DWM ETW provider)` | `UNSUPPORTED(Windows DXGI/DWM ETW provider)` | `UNSUPPORTED(Windows DXGI/DWM ETW provider)` | `FULL` | `UNSUPPORTED(Windows-only)` | `PARTIAL(captures Chromium/Edge swapchain on Windows)` |
| **`MangoHud`** (`W8-T13`) | `v0.8.4` (`2026-05-27`) | `MIT` (`0-EUR-OSS`) | `FULL` | `PARTIAL(requires GPU passthrough for real GPU telemetry)` | `UNSUPPORTED(requires display compositor + GPU device)` | `UNSUPPORTED(Linux Vulkan/GL layer)` | `UNSUPPORTED(use PresentMon W8-T12)` | `UNSUPPORTED(Linux desktop/SteamOS layer)` | `PARTIAL(hooks Linux Chromium GL/Vulkan process)` |
| **`Godot Engine Profiler`** (`W8-T14`) | `4.7.2-stable` (`2026-08-18`; omits C# scripts) | `MIT` (`0-EUR-OSS`) | `FULL` | `PARTIAL(headless CI skips GPU Visual Profiler)` | `PARTIAL(headless server benchmarks only)` | `FULL` | `FULL` | `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)` | `PARTIAL(Web export limited remote counters)` |
| **`Unreal Insights`** (`W8-T15`) | UE `5.x` rolling | Unreal EULA (`NON-OSI-COMMERCIAL`, `5%` royalty > `$1M` / `$1,850/seat` enterprise) | `FULL` | `PARTIAL(CPU/server traces FULL; GPU needs passthrough)` | `PARTIAL(dedicated server CPU/net traces only)` | `FULL` | `FULL` | `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)` | `UNSUPPORTED(native Unreal targets only)` |
| **`Unity Profiler`** (`W8-T16`) | Unity `6` (`6000.0`; `FrameTimingManager` omits GPU time on WebGL & Linux GL) | Proprietary (`NON-OSI-COMMERCIAL`; **Unity Pro `~$2,310/seat/yr >= $200k`**) | `PARTIAL(FrameTimingManager omits Linux OpenGL GPU time)` | `PARTIAL(headless server builds only)` | `PARTIAL(headless server builds only)` | `FULL` | `FULL` | `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)` | `PARTIAL(Unity WebGL omits GPU time & limits thread/mem telemetry)` |
| **`Microsoft PIX`** (`W8-T17`) | Rolling Microsoft builds | Proprietary Freeware (`NON-OSI-COMMERCIAL`) | `UNSUPPORTED(Windows/Xbox Direct3D 12 exclusive)` | `UNSUPPORTED(Windows/Xbox Direct3D 12 exclusive)` | `UNSUPPORTED(Windows/Xbox Direct3D 12 exclusive)` | `UNSUPPORTED(Windows/Xbox Direct3D 12 exclusive)` | `FULL` | `UNSUPPORTED(Windows/Xbox exclusive)` | `UNSUPPORTED(native D3D12 apps)` |
| **`NVIDIA Nsight Graphics`** (`W8-T18`) | Rolling NVIDIA builds | Proprietary Freeware (`NON-OSI-COMMERCIAL`) | `FULL` | `PARTIAL(requires NVIDIA GPU passthrough and counter perms)` | `PARTIAL(requires NVIDIA Container Toolkit + GPU counter perms)` | `UNSUPPORTED(no NVIDIA GPUs on Apple Silicon)` | `FULL` | `UNSUPPORTED(desktop/workstation NVIDIA GPUs)` | `UNSUPPORTED(native GPU APIs)` |
| **`Superluminal`** (`W8-T20`) | Rolling commercial | Paid Commercial (`NON-OSI-COMMERCIAL`, **€289/seat/yr Business / €59 Personal**) | `FULL` | `PARTIAL(VM vPMU limits kernel sampling)` | `PARTIAL(requires host perf/ptrace privileges)` | `UNSUPPORTED(Win/Linux/PS/Xbox only)` | `FULL` | `UNSUPPORTED(not supported on iOS/Android)` | `UNSUPPORTED(native binary profiler)` |
| **`Clang RTSan`** (`W8-T21`) | `llvmorg-23.1.7` (`2026-12-02`, Clang `20+`) | `Apache-2.0 WITH LLVM-exception` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(no Windows/MSVC interceptors in Clang 20-23)` | `PARTIAL(iOS Apple Clang; Android NDK needs Clang 20+ runtime)` | `UNSUPPORTED(Wasm lacks POSIX interceptors)` |
| **`GNOME Sysprof`** (`W8-T22`) | `51.0` (`2026-09-13`) | `GPL-3.0-or-later` (`libsysprof-capture` **`BSD-2-Clause-Patent`**) | `FULL` | `PARTIAL(perf_event_open limited by VM vPMU)` | `PARTIAL(requires host perf privileges / sysprofd)` | `UNSUPPORTED(Linux/GNOME profiler)` | `UNSUPPORTED(Linux/GNOME profiler)` | `UNSUPPORTED(Linux desktop/embedded only)` | `UNSUPPORTED(native Linux profiler)` |
| **`KDAB GammaRay`** (`W8-T23`) | `v3.4.1` (`2026-09-23`) | `GPL-2.0-or-later` (`OPEN-CORE-PAID-FEATURES`) | `FULL` | `FULL` | `PARTIAL(remote probe mode over TCP)` | `FULL` | `FULL` | `PARTIAL(remote probe on Android/embedded Qt; limited iOS)` | `UNSUPPORTED(native Qt C++/QML runtime)` |
| **`Google Oboe`** (`W8-T24`) | `1.11.2` (`2026-11-23`) | `Apache-2.0` (`0-EUR-OSS`) | `UNSUPPORTED(Android AAudio/OpenSL wrapper)` | `UNSUPPORTED(Android wrapper)` | `UNSUPPORTED(Android wrapper)` | `UNSUPPORTED(use Core Audio Workgroups)` | `UNSUPPORTED(use WASAPI/ASIO)` | `PARTIAL(Android FULL; check isXRunCountSupported(); iOS unsupported)` | `UNSUPPORTED(Android NDK C++ library)` |

### Retired / End-of-Life Graphics Tools (Do NOT Recommend as Active)

| Tool | Status | Replacement |
| :--- | :--- | :--- |
| **`Intel GPA`** (`W1-T11`) | **`EOL (2025.1 Final Release; discontinued 2026)`** | Migrate GPU compute to **`Intel VTune Profiler 2026.7.0`** and Direct3D 12 / Vulkan frame captures to **`Microsoft PIX`** (`W8-T17`) or **`RenderDoc v1.47`** (`W8-T11`). |

---

## Cross-Links

- [← Wiki Index](../index.md) · [Measurable Dimensions Matrix](../01-measurable-dimensions-matrix.md) · [OSS Tools Catalog](../09-oss-tools-catalog.md)
- **Hardware & OS Layers:** [GPU, NPU & Graphics Silicon](../03-gpu-npu-graphics-ai.md) · [Memory, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md) · [Systems Languages (C++, Rust, Swift, Wasm)](../06-languages/systems.md)
- **Sibling Frameworks:** [Frontend Web](./frontend-web.md) · [AI & LLM Serving (On-Device ML)](./ai-llm-serving.md)
- **Blueprints & Crimes:** [Desktop, Mobile & Games Blueprint (`BP-05`, `BP-06`, `BP-09`)](../08-e2e-app-blueprints/desktop-mobile.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md)
