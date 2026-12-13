[← Wiki Index](../index.md) | [Previous: BP-04: Full-Stack Web](./fullstack-web.md) | [Next: BP-07: Python, AI & GPU](./python-ai-gpu.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# E2E Blueprints: Desktop (`BP-05`), Mobile + Edge ML (`BP-06`) & Games / Audio DSP (`BP-09`)

> **Quick Navigation & Key Takeaways**
> - **Proposed-Experiment Disclaimer:** All three blueprints (`BP-05`, `BP-06`, `BP-09`) are **proposed experimental designs and budget templates** grounded in primary-verified OS/GPU/audio metrology—concrete launch, frame-time, thermal, and xrun budgets MUST be measured live on target physical devices, displays, and audio routes.
> - **End-to-End Persistence, Launch & Log-Split Contracts (`X3 §6.2`):** In `BP-05`, open a **signed release build** with a versioned document, verify contents, apply an edit, save, and verify the persisted file after reopen. In `BP-06`, separate **first install**, **process-cold**, **resident**, and **warm-data** launches, and split **OS system termination (`Jetsam`/`LMKD`) from app-level crashes** in device logs.
> - **Arbitrated 2026 Client/Power/GPU Catches:** **`Electron v45.7.0`** (`W8-F04` `+27.1716%` `sum(RSS)` distortion); **`LoAF >= 50 ms`**; **`iOS/iPadOS 26+` Instruments Power Profiler reports `0` while charging** (requires wireless battery profiling); **`powermetrics(1)` is within-device only** (`sudo` required); **`MetricKit`** delivers diagnostics immediately (`iOS 15+`/`macOS 12+`) vs `24 h` daily metrics; **`Flashlight`** is Android-primary with experimental `iOS < 17` backend + Apple Silicon Rosetta note; **`Intel GPA 2025.1` is EOL** (use `VTune`/`PIX`/`RenderDoc`); **`AMD RGP v2.7.1`** uses multi-component licensing (`MIT` root + Qt `LGPL v3` + RGA-only `amdvlk64` `EULA.txt`); **`KDE/heaptrack`** builds `HOST-ONLY` GUI/print on macOS.
> - **Complete `BP-09` Games / 3D Graphics & Audio DSP Coverage (`X3-25`):** Preserves the full 4-stage `BP-09` pipeline (Cold+Warm PSO pass, `W8-F01` harmonic FPS & `1% Low` CVaR vs `p99`, `L=fps` circular block bootstrap, `Unity 6000.0`/`Godot`/`Bevy`/`GTK4` collector boundaries, `W8-F03` Audio DSP `<= 50%` + Clang `RTSan` + `Oboe` `isXRunCountSupported()` + `Web Audio 1.1` `AudioPlaybackStats`).
> - **Sections:** [BP-05 Desktop Apps](#bp-05--desktop-application-tauri-vs-electron--native-qt--gtk4--winui--appkit) · [BP-06 Mobile & Edge ML](#bp-06--mobile-application-ios-swiftui--android-compose--rn-new-arch--flutter-impeller--kmp--edge-ml) · [BP-09 Real-Time Games, 3D & Audio DSP](#bp-09--real-time-games--3d-graphics--low-latency-audio-dsp)

This page covers all three client-heavy, frame-paced, and hardware-coupled archetypes with complete 4-stage (Stage 2a/2b split) lifecycles: **`BP-05`** (Cross-Platform & Native Desktop: Tauri `v2.13.0` vs Electron `v45.7.0` / Qt / GTK4 / WinUI / AppKit), **`BP-06`** (Mobile: iOS SwiftUI / Android Compose / React Native New Architecture / Flutter `3.50.2` Impeller / KMP + On-Device Edge ML), and **`BP-09`** (Real-Time Games / 3D Graphics & Low-Latency Audio DSP).

```mermaid
flowchart LR
    S1["Stage 1: Local Dev\nPerfetto, Instruments, Tracy v0.15.0, RenderDoc, RTSan"]
    S2A["Stage 2a: PR Blocking (Shared CI)\nSave/reopen, asset/draw-call CountedWork, RTSan, SwiftShader 3-cycle"]
    S2B["Stage 2b: Physical Device / GPU Lab\nThermal-gated <=32C, Cold+Warm PSO, paired A/B, Otava CPD"]
    S3["Stage 3: Pre-Release Soak\n10-60 min thermal soak, wireless battery/ODPM, Jetsam/LMKD, F_FULLFSYNC"]
    S4["Stage 4: Field Telemetry\nMetricKit, Android Vitals, frametime/hitch & xrun histograms"]

    S1 --> S2A --> S2B --> S3 --> S4
    S4 -. "Device-tier hitches, OOMs & PSO stutters -> lab replays" .-> S1
```

---

## `BP-05` — Desktop Application *(Tauri vs Electron / Native Qt / GTK4 / WinUI / AppKit)*

**Canonical Crosswalk:** `BP-05` (`W12 §8.1` Blueprint 5 · Primary annexes: `W2`, `W3`, `W4`, `W6`, `W7`, `W8`, `W11`, `W12`).

**Operational Contract (`X3 §6.2`):** Open a **signed release build** with a versioned recent document, assert expected rendered contents, apply a deterministic edit, save, and **verify the persisted file after a fresh reopen**. Record **launch**, **first window**, **useful paint**, **first accepted action**, and **successful save** as separate milestones, preserving shell/WebView/Chromium versions and IPC costs across OS-matched hardware.

### Target Archetype, SLOs, Key Metrics & Budget Formulas

| Metric Domain | Canonical ID(s) | Typical Production / CI Budget Template | Primary Measurement Mechanism |
| :--- | :--- | :--- | :--- |
| **Cold Start to First Interactive Paint** | `W8-M02`, `W7-M03` | `<= 500 ms` (Tauri / Native Qt / WinUI / AppKit); `<= 1.5 s` (Electron `v45.7.0`) | Automated cold-cache (`purge`/drop_caches) OS matrix runs |
| **Multi-Process Tree Memory** | `W8-M09`, `W2-M01`, `W8-F04` | Process-tree `sum(PSS)` / `phys_footprint` / Job Object slope `~0` over `1,000+` cycles | Linux `smaps_rollup` `PSS`, macOS `proc_pid_rusage` `phys_footprint`, Windows Job Objects |
| **Host↔WebView IPC Round-Trip** | `W8-M10`, `W6-F02` | `< 0.5 ms` small payloads; zero-copy/binary (`ipc::Response` / SharedArrayBuffer) `> 1 MB` | Dual-side correlated `Perfetto v59.1` (`W8-T01`) spans (`W8-Q5`) |
| **UI Frame Pacing & Idle Power** | `W8-M01`, `W7-M07`, `W11-M01` | `<= 16.67 ms` (`60 Hz`) / `<= 8.33 ms` (`120 Hz`); `0` `LoAF >= 50 ms`; `< 0.5%` idle CPU | `LoAF`, `os_signpost`/`ETW`, `macmon`/`sudo powermetrics` (within-device), Windows `E3` |

**Core Budget Formula (`W8-F04`, `V1` exact value, `D31`):**
$$\text{RSS}_{\text{naive}} = \sum_{p \in \mathcal{P}} \left(\text{USS}_p + \sum_{j \in \text{shared}(p)} s_j\right), \qquad \text{PSS}_{\text{tree}} = \sum_{p \in \mathcal{P}} \left(\text{USS}_p + \sum_{j \in \text{shared}(p)} \frac{s_j}{k_j}\right)$$
Summing per-process `RSS` across an Electron `5`-process tree (`Main + GPU + Network + 2 Renderers`: `838 MiB` naive `sum(RSS)` vs `374 MiB` true `sum(PSS)`) against a Tauri v2 `2`-process tree (`148 MiB` naive `sum(RSS)` vs `84 MiB` true `sum(PSS)`) produces an exact **`+27.1716%` relative ratio distortion** (`5.66×` apparent Electron/Tauri ratio vs `4.45×` true `PSS` ratio)! Always aggregate multi-process desktop memory via **`sum(PSS)` (Linux)**, **`proc_pid_rusage` `phys_footprint` across process groups (macOS)**, or **Win32 Job Objects `PeakJobMemoryUsed` (Windows)** (`W8-A07`) — never `sum(RSS)` or `/proc/pid/status` `VmHWM` (`W2-A01`).

### Stage 1 — Local Developer Profiling & Microbenchmarking

- **Synchronized Dual-Side `Perfetto` Timelines (`W8-Q5`, `W8-T01` `v59.1`):** Replay a fixed document/interaction and record a single correlated timeline merging **renderer Web events** (`LoAF >= 50 ms` `W7-M07`, `INP` `W7-M04`, WebGPU timestamps `W1-M15`/`W7-M15`) with **native host spans** (Rust Tauri / Electron main, renderer, GPU, and helper processes via `os_signpost` on macOS, `ETW` on Windows, `Tracy v0.15.0` `W8-T10` or Perfetto SDK on Linux) keyed by an injected IPC correlation ID so UI hitches are unambiguously attributed to renderer JS/layout, IPC JSON serialization (`W8-M10`), or main-process blocking.
- **Native OS & Toolkit Profilers (`0 €` OSS):** macOS `Xcode 27.2+ Instruments` (`Time Profiler`, `Allocations`, `Metal System Trace` `W1-T12`) + `samply --save-only` (`W4-T06`); Windows `WPR`/`WPA` (`ETW`) + **`randomascii/UIforETW v1.60`** (`W2-T24` — NEVER archived `google/UIforETW` `2025-05-29` per `V3-CD08`); Linux `Perfetto` + `perf` + **`KDE/heaptrack v1.5.0`** (`W4-T15`; macOS supports `HOST-ONLY` offline `heaptrack_gui`/`heaptrack_print` via Homebrew); GTK4 `GNOME Sysprof 51.0` (remember **`Gdk.FrameTimings.get_presentation_time()` returns `0` when compositor timing is unavailable**); Qt Creator QML Profiler (**JS/scene-graph only; native C++ outside scope**) + `KDAB GammaRay v3.4.1`.

### Stage 2a — PR-Blocking Deterministic Gates (Shared CI Runners)

1. **Edit/Save/Reopen Persistence & IPC Correlation:** Assert edit correctness, persisted file digest after reopen, and inter-process response correlation—a skipped persistence step, hidden first view, or untracked helper process invalidates the benchmark.
2. **Binary, Installer & Renderer Bundle Budgets:** Separate download vs installed bytes (`DMG`/`MSI`/`AppImage` under matched compression), `size-limit v14.3.0` (`W7-T11`) on WebView/renderer bundles, and Rust/C++ `dhat-rs`/`gungraun` micro-gates (`W4-T01`, `W4-T05`).
3. **Deterministic `CountedWork` (`W3-M02`):** IPC round-trip and payload-byte counts per fixed document action, startup module/DLL load count, and local SQLite query count per view.
4. **`SwiftShader` Tier-1 GPU Leak Check (`W7-Q3`, `W7-M15`):** Run `3`-cycle WebGL/WebGPU view mount/unmount checks verifying zero leaked GPU textures/buffers/pipelines under headless `SwiftShader` (never gating FPS on `SwiftShader`).

### Stage 2b — Quiet Dedicated OS Matrix Runners & Post-Merge CPD

- **Physical OS Matrix (`strict-exclusive`):** Run dedicated Apple Silicon macOS, Windows bare-metal/VM, and Linux hosts executing randomized independent app launches separating empty vs returning profiles, cold vs warm data, and launch vs steady interaction across `n >= 10` interleaved `(A, B)` pairs.
- **Unified `W3` Stats & CPD (`V3-MR03`):** Apply Holm-adjusted studentized permutation `Brunner–Munzel` (`W3-F10`) + fixed-`SESOI` `TOST` (`W3-F09`) (or scale-invariant $t$-e-process / empirical-Bernstein CS for small-$n$ early stopping), feeding longitudinal series into **`Apache Otava 0.8.1-incubating`** (`W12-T01`) or `Conbench` (`W12-T10`) + `FACF` bisection (`W12-P09`). Confirm fixes with profiling/tracing turned off.

### Stage 3 — Pre-Release GUI Soak, IPC Stress & Idle Power

- **Multi-Cycle GUI Leak & Failure-Recovery Soak:** Automate `1,000+` edit/save/reopen and multi-window cycles (Playwright Electron / WebDriver Tauri / Accessibility drivers), inject slow disk or failed IPC on disposable files to verify saved-state integrity, and assert zero leaked windows/helpers/handles, zero positive OLS slope (`W2-A14`) on process-tree `PSS`/`phys_footprint`/Job Object memory, and zero GPU texture leaks on real hardware GPUs (`W7-Q3`).
- **Large-Blob IPC & Idle Battery Audit (`X1-D19`):** Stream `100 MB+` files across native↔WebView IPC verifying zero UI-thread **`LoAF >= 50 ms`**; measure idle CPU (`< 0.5%`) and wakeups/sec via **`macmon` (`IOReport`, unprivileged model-based)** or **`sudo powermetrics`** (strictly requires `sudo` AND per macOS `powermetrics(1)` man page is **estimated within-device only — never valid for cross-device watt comparisons**), `EMI`/`E3` on Windows, and `turbostat`/`EnergiBridge` (`W11-T01`, `W11-T10`) on bare-metal Linux.

### Stage 4 — Production Field Telemetry & Hang Watchdogs

- Opt-in telemetry segmented by OS, WebView/Chromium revision, hardware, document size, and build collecting failed opens/saves, startup milestones (`main → window-ready → interactive`), main-thread hang watchdogs (`> 250 ms` stack dumps), and periodic multi-process footprint histograms (`PSS`/`phys_footprint`/`PrivateWorkingSetSize`). Retain the smallest non-sensitive document reproducing any regression.

### Anti-Patterns & Traps Specific to `BP-05`

| Crime ID | Failure Mode | Binding Remedy |
| :--- | :--- | :--- |
| `W8-A07` / `W8-F04` | Comparing Electron (`v45.7.0`) vs Tauri via `sum(RSS)` (`+27.1716%` ratio distortion) | Always aggregate process trees with `sum(PSS)` (Linux), `phys_footprint` (macOS), or Win32 Job Objects |
| `W8-M10` | Sending large binary payloads over JSON-serialized IPC on the main thread | Use Tauri raw `ipc::Response` bytes / Electron `SharedArrayBuffer` / binary streams off main thread |
| `V3-CD07` / `X1-D19` | Claiming macOS `/usr/bin/powermetrics` runs unprivileged or comparing its watts across devices | Use `macmon`/`zeus[apple]` unprivileged, or `sudo powermetrics` strictly for within-device comparisons |
| `V3-CD08` | Citing archived `google/UIforETW` (`2025-05-29`) for Windows ETW capture | Use actively maintained `randomascii/UIforETW` (`W2-T24`) alongside `WPR`/`WPA` |

---

## `BP-06` — Mobile Application *(iOS SwiftUI / Android Compose / RN New Arch / Flutter Impeller / KMP + Edge ML)*

**Canonical Crosswalk:** `BP-06` (`W12 §8.1` Blueprint 6 + `V2 §6.6` On-Device ML · Primary annexes: `W1`, `W2`, `W3`, `W4`, `W8`, `W11`, `W12`).

**Operational Contract (`X3 §6.2`):** Cold-launch to an expected first useful screen, scroll a fixed list, and complete a persisted edit—confirming item identities/order, visible state, and persisted result after background/foreground. Keep **four launch states strictly separate**: (1) **first install**, (2) **process-cold**, (3) **resident process**, and (4) **warm-data**, and keep cross-platform JS/UI/native or Flutter UI/raster tracks distinct.

### Target Archetype, SLOs, Key Metrics & Budget Formulas

| Metric Domain | Canonical ID(s) | Typical Production / CI Budget Template | Primary Measurement Mechanism |
| :--- | :--- | :--- | :--- |
| **4-State Launch (`TTID`/`TTFD`)** | `W8-M02`, `W8-M04` | Process-cold `< 500–800 ms` target (`Android Vitals` bad threshold `5 s`); `< 2%` lab CV | `XCTApplicationLaunchMetric` (`W8-T06`), `Jetpack Macrobenchmark 1.5.0` (`W8-T02`) |
| **`120 Hz` ProMotion & Android Jank** | `W8-M01`, `W8-M05`, `W8-F02` | iOS `HTR < 5 ms/s` at `120 Hz` (`8.33 ms` VSync); Android slow `< 5%`, frozen `> 700 ms` `< 0.1%`, ANR `< 0.47%` | `XCTMetric`, `JankStats` (`W8-T05`), `MetricKit`, `Android Vitals` |
| **Memory Headroom & IPC (`Jetsam`/`LMKD`/`Binder`)** | `W2-M01`, `W2-M10` *(aliases `W8-M03`, `W8-M07`)* | `os_proc_available_memory() > 20%` headroom; `0` Binder `1 MiB` buffer overflows | `XCTMemoryMetric`, `Perfetto v59.1` (`W8-T01`), `LeakCanary` (`W8-T04`) |
| **Thermal Soak & Battery Energy** | `W8-M06`, `W11-M01`, `W11-M05` | `<= 15%` sustained throughput/hitch decay over `10–15 min` thermal soak | `Monsoon`, wireless iOS `26+` Power Profiler (battery only!), Android `ODPM`/`Batterystats` |
| **On-Device Edge ML Inference** | `V2 §6.6`, `W1-M14`, `W1-A10` | High `% ops delegated to NPU` (actual placed ops), bounded DMA H2D/D2H ms, `0` Jetsam/LMKD mmap kills | `ExecuTorch v1.6.0`, `LiteRT v2.4.1`, `ONNX Runtime v1.32.0` |

**Core Budget Formula (`W8-F02`, `W8-A03` — `60 Hz` vs `120 Hz` ProMotion Deadline Cliff):**
$$V(f) = \frac{1000}{f}\;[\text{ms}], \qquad h_i(f) = \begin{cases} (\lceil d_i / V(f) \rceil - 1)\cdot V(f) & d_i > V(f) \\ 0 & \text{otherwise} \end{cases}, \qquad \text{HTR}(f) = \frac{\sum_i h_i(f)}{T_{\text{anim}}}\;[\text{ms/s}]$$
Four slow frames (`[11, 14, 21, 35] ms`) during a `5 s` scroll produce `HTR(60 Hz) = 10.00 ms/s` (Apple **Good**, `<= 10 ms/s`), yet on a `120 Hz` ProMotion display (`8.33 ms` VSync) those identical frames trigger `HTR(120 Hz) = 13.33 ms/s` (crossing into Apple **Warning**) — proving `60 Hz` testing is blind to `120 Hz` hitches.

### Stage 1 — Local Developer Profiling & Microbenchmarking

- **iOS (`Swift 6.4+` / SwiftUI):** Profile on physical hardware with **`Xcode 27.2+ Instruments`** (`App Launch`, `Animation Hitches`, `Allocations`, `Energy Log`, `os_signpost`, `Xcode 16.3+ Processor Trace`, `W8-T06` / `W1-T12`). Remember **iOS/iPadOS `26+` Instruments Power Profiler reports `0` while charging** — run wireless battery captures for power audits (`X1-D19`). Eliminate SwiftUI body re-evaluation storms (`W8-A06`), Swift `any P` `> 24 B` existential boxing (`11.125×` slowdown, `W4-F04`), and surprise CoW array copies (`W4-M08`, `W4-M09`). Note Apple `W^X` policy blocks JIT Wasm in App Store binaries — require AOT precompiled Wasm (`Wasmtime` AOT / `WAMR` AOT, `W4-Q7`).
- **Android (`Kotlin` / Jetpack Compose):** Trace system-wide scheduling, `EAS`/`uclamp` big-core promotion, `LMKD` `PSI` stalls, and `Binder` transactions (`1 MiB` per-process shared buffer cliff, `W2-Q6`) using **`Perfetto v59.1`** (`W8-T01`) + **`Simpleperf`** (`W8-T03`). Catch Activity/Fragment leaks with **`LeakCanary`** (`W8-T04`, debug builds only), audit Compose compiler stability reports, and verify `R8` shrinking + **Baseline Profiles** (`W8-T02`, `W8-A04`).
- **Cross-Platform Frameworks (`W8-A08`, `D32`, `X3-21`):**
  - **React Native (New Architecture `JSI`/`Fabric`/`Hermes`):** Gate render counts with `Reassure 1.6.1` and measure runtime FPS/CPU with **`Flashlight v0.21.0`** (`W8-T08`, Android CLI primary; experimental iOS backend strictly `< iOS 17` via `py-ios-device`; Apple Silicon macOS CLI requires Rosetta; adb polling overhead `[UNVERIFIED — MEMORY]` exact `%`).
  - **Flutter (`3.50.2` / `Impeller`):** Profile raster/UI threads in `--profile` mode with `Flutter DevTools v2.63.0` (`W8-T09`, `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)` per `V3-CD09`); confirm final wins in unprofiled release builds.
  - **Kotlin Multiplatform (`KMP`):** Share native logic with native UI; profile Kotlin/Native ARC/GC interop boundaries separately on iOS (`Instruments`) and Android (`Perfetto`).
- **On-Device Edge ML Profiling Stack (`V2 §6.6`, `V3-MR09`):**
  - **`ExecuTorch v1.6.0 (2026-11-12)`** (`BSD-3-Clause`): AOT `torch.export()` `.pte` targeting Qualcomm Hexagon HTP (QNN), Apple ANE, Arm Ethos-U; use `ETDump` to audit NPU delegate partition boundaries vs CPU fallback (`W1-M14`, `W1-A10`).
  - **`LiteRT v2.4.1 (2026-11-28)`** (`Apache-2.0`, PyPI `ai-edge-litert 2.4.1`, formerly TFLite): Compiled Model API + NPU partition inspection wired into `Perfetto`/`Macrobenchmark` and `Instruments`.
  - **`ONNX Runtime v1.32.0 (2026-11-13)`** (`MIT`): `sess_options.enable_profiling = True`, `onnxruntime_perf_test` → Perfetto JSON, and Qualcomm QNN EP `qnn-profiling-data.csv`.
  - **Mandatory Audit Tuple:** Always record `% ops delegated to NPU` (remember Core ML Compute Plan `preferred ≠ executed cycles`), `DMA H2D/D2H copy ms`, peak `phys_footprint`/`PSS` during model `mmap`/init, and `10 min` thermal-soak decay.

### Stage 2a — PR-Blocking Deterministic Gates (Shared CI Runners)

1. **Content & Persistence Correctness:** Validate screen content, list item identity/order, and persisted edits; count item binds, image decodes, network/bridge calls, and shipped asset bytes on fixed data. Avoid physical deadline verdicts from simulator/emulator timing.
2. **Binary & Asset Ceilings:** `APK`/`AAB`/`IPA` download + install size, `DEX` method counts, and Baseline Profile diff verification (`W8-A04`).
3. **Deterministic UI & Code Gates:** React Native `Reassure` render-count regressions, Jetpack Compose stability compiler reports, Swift `size_of` / `ordo-one/benchmark 1.43.2` allocation checks (`W4-T21`), and strict exclusion of Debug builds from timed benchmarks (`W8-A05`).
4. **SQLite Durability Check (`W2-Q6`, `W2-A09`):** Verify local iOS/macOS SQLite databases enforce `PRAGMA fullfsync = ON` (`F_FULLFSYNC`, since macOS/iOS `fsync()` does not flush volatile drive caches).

### Stage 2b — Temperature-Gated Physical Device Farm & Post-Merge CPD

**NEVER use emulators or simulators for mobile timing gates.** Run USB-attached physical reference devices (flagship `120 Hz` iOS + mid-tier Android) under the **mandatory `W12-Q4` Temperature-Gated Stabilization Protocol** (NOT blind fixed sleep timers!), separating **first-install**, **process-cold**, **resident**, and **warm-data** blocks with counterbalanced build order:
1. **Active Cooling & Battery Bypass:** Mount devices in an active airflow jig (`120 mm` fan) with battery pinned at **`70%–80%` via USB power bypass** (eliminating Li-ion charging heat; switch to **wireless battery mode** for iOS `26+` Power Profiler runs!).
2. **Pre-Trial Thermal Gate:** Before every paired `(A, B)` trial, poll OS thermal sensors until skin/battery temperature **`<= 32 °C`** AND **`THERMAL_STATUS_NONE`** (Android `ThermalManager` / `/sys/class/thermal/thermal_zone*/temp`) or **`ProcessInfo.thermalState == .nominal`** (iOS + `ideviceinfo`/lab thermistor). Record display refresh, brightness, battery/charging, and network state.
3. **Exact Harness Settings:**
   - **iOS (`W8-T06`, `W4-Q3`):** Override `XCTMetric`'s invalid `n = 5` default (`p_min = 0.0625 > 0.05`) to **`XCTMeasureOptions.iterationCount >= 10`** (or `15` for cold launch) in a Release test plan, gating `120 Hz` `HTR` (`W8-F02`) and `phys_footprint` (`W2-M01`).
   - **Android (`W8-T02`, `W8-A04`):** Pin **`StartupMode.COLD`** and **`CompilationMode.Partial(BaselineProfileMode.Require)`** (never uncontrolled JIT state); bound cold-launch trials to `<= 60 s`.
4. **Statistical Decision & CPD (`W8-Q3`, `V3-MR03`):** Keep iOS and Android metrics platform-specific; feed per-run scalars across `n >= 10` interleaved runs into studentized permutation `Brunner–Munzel` + fixed-`SESOI` `TOST` (`+2 ms/s` `HTR`), tracking post-merge series via **`Apache Otava 0.8.1-incubating`** (`W12-T01`) or `PerfCompare` (`MWU` + `Cliff's delta`). Confirm final wins observer-off.

### Stage 3 — Pre-Release Thermal Soak, Power & Chaos

- **Sustained Thermal Soak (`10–15 min` minimum; `30–60 min` media/scroll, `W11-Q5`, `W8-A12`):** Run sustained scroll/navigation until thermal transitions appear; assert frame pacing / `HTR` and Edge ML throughput degrade **`<= 15%`** at steady thermal state compared to cold start while tracking `ProcessInfo.thermalState` / Android `PowerManager.thermalStatus`.
- **Hardware Power, Background/Restore & System-Termination Log Split (`X3 §6.2`):** Measure baseline Joules/session via **`Monsoon` power monitor** (`HOST-ONLY`), Android **`ODPM`** / `Batterystats` (`W11-M01`), or wireless battery iOS `26+` Power Profiler checking wake-locks. Exercise background/restore with network interruption (`Network Link Conditioner` / `tc netem`) and memory pressure on a disposable account; **explicitly inspect device logs to separate OS system terminations (`Jetsam`/`LMKD`) from app-level crashes** while validating persisted state.

### Stage 4 — Production Field Telemetry & Burn-Rate SLOs

- **OS-Native Production Pipelines (`W8-T06`, `W8-M04`, `W11-Q5`, `X3-24`):** Ingest **Apple `MetricKit`** (`MXMetricPayload` `24 h` daily metrics + **`MXDiagnosticPayload` immediate diagnostics on `iOS 15+`/`macOS 12+`**: launch histograms, `HTR`, hang diagnostics, `Jetsam` exit reasons, `thermalState`) and **Google Play `Android Vitals`** (`TTID`/`TTFD`, slow/frozen frames, ANRs, excessive wakeups, stuck wake-locks), supplemented by OTel Mobile RUM spans segmented by device model, OS, refresh policy, user flow, and missing-telemetry eligibility, alerted via multi-window burn-rate SLOs (`W11-F04`). Reproduce regressions on one genuinely affected physical model before generalizing across refresh or thermal regimes.

### Anti-Patterns & Traps Specific to `BP-06`

| Crime ID | Failure Mode | Binding Remedy |
| :--- | :--- | :--- |
| `W8-A12` / `W12-Q4` | Running back-to-back mobile benchmarks on hot charging phones or iOS `26+` Power Profiler on cable | Enforce `<= 32 °C` (`THERMAL_STATUS_NONE`/`.nominal`), `120 mm` fan, `70–80%` USB bypass; run iOS `26+` Power Profiler wirelessly on battery |
| `W4-Q3` / `W3-F08` | Leaving `XCTMetric` at default `iterationCount = 5` (below exact Wilcoxon `n >= 6` floor) | Set `XCTMeasureOptions.iterationCount >= 10` (`15` for noisy launch/UI metrics) |
| `W8-A04` | Running Android benchmarks without pinning ART compilation mode | Always pin `CompilationMode.Partial(BaselineProfileMode.Require)` in `Macrobenchmark` |
| `W8-A03` / `W8-F02` | Validating scroll fluidity only at `60 Hz` (`10 ms/s` Good hides `13.33 ms/s` `120 Hz` Warning) | Gate animation `HTR` on physical `120 Hz` ProMotion / high-refresh Android reference devices |
| `V3-CD09` | Assuming `Flutter DevTools`/`Tracy`/`Unreal`/`Unity` UIs execute natively on device | All 5 are `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)` |
| `W2-A09` | Assuming `fsync()` guarantees SQLite power-loss durability on iOS/macOS | Explicitly enable `PRAGMA fullfsync = ON` (`F_FULLFSYNC`) on APFS |

---

## `BP-09` — Real-Time Games / 3D Graphics & Low-Latency Audio DSP

**Canonical Crosswalk:** `BP-09` (`V2 §6.2` full expansion of `W12 Addendum 8.1.9` · Primary annexes: `W1`, `W2`, `W3`, `W4`, `W8`, `W11`, `W12`).

**Operational Contract:** Replay a versioned scene and deterministic camera path at a named resolution, API, refresh policy, and shader/asset cache state, explicitly distinguishing the **4-timestamp presentation chain** (`app submit → GPU complete → OS compose → physical display`). For real-time audio/media, fix route, sample rate, buffer size, and codec, separating slow callback deadlines from device-reported xrun counters and physical loopback round-trip latency.

### Target Archetype, SLOs, Key Metrics & Budget Formulas

| Metric Domain | Canonical ID(s) | Typical Production / CI Budget Template | Primary Measurement Mechanism |
| :--- | :--- | :--- | :--- |
| **Frame Time & `1%`/`0.1%` Lows** | `W8-M11`, `W8-F01`, `W8-A02` | Report **`ms = 1000/FPS`** (NEVER arithmetic-mean FPS); `<= 16.67 ms` (`60 Hz`) / `<= 8.33 ms` (`120 Hz`) | `PresentMon v2.6.1` (`W8-T12` `MIT`), `MangoHud v0.8.4` (`W8-T13` `MIT`), `Tracy v0.15.0` (`W8-T10`) |
| **Click-to-Photon & PSO Stutter** | `W8-M12`, `W8-M13`, `W8-A09` | Bounded render queue (Reflex/VRR, `W8-A10`); **`0` frames `> 3×` target VSync** after PSO pre-warm | `PresentMon`, Cold Shader Cache pass (`VK_EXT_graphics_pipeline_library`, `W8-P12`) |
| **Audio DSP Callback & RT Safety** | `W8-M14`, `W8-M15`, `W8-F03` | **`<= 50%`** of `T_buf = B/f_s` (e.g., `<= 1.33 ms` for `128 samples @ 48 kHz`); **`0` xruns**, **`0` RT violations** | Clang `RTSan` (`-fsanitize=realtime`, `W8-T21`), `Oboe 1.11.2` (`isXRunCountSupported()`, `W8-T24`), `Web Audio 1.1` `AudioPlaybackStats` |

**Core Budget Formulas:**
- **Frame-Time vs FPS Harmonic-Mean Trap & `1% Low` Disambiguation (`W8-F01`, `W8-A01`, `W8-A02`, `D30`):**
  $$\bar{F}_{\text{true}} = \frac{1000}{\bar{t}} \le \bar{F}_{\text{arith}} = \frac{1}{N}\sum_{i=1}^{N}\frac{1000}{t_i}, \qquad F_{1\%\text{,mean}} = \frac{1000}{\frac{1}{k}\sum_{j=1}^{k} t_{(N-j+1)}}$$
  On `1,000` frames (`989` at `8 ms`, `10` at `50 ms`, `1` PSO freeze at `250 ms`), arithmetic FPS overstates rate by **`+7.26%`** (`123.83` vs `115.45` harmonic FPS), while nearest-rank `p99` (`50 ms` = `20.0 FPS`) completely ignores the `250 ms` freeze unlike worst-`1%`-slice mean (`70 ms` = `14.29 FPS`). Always aggregate in **milliseconds** and declare the exact `1% Low` estimator, units, and repeated-frame handling.
- **Audio DSP Callback Deadline & Xrun Cliff (`W8-F03`):**
  $$T_{\text{buf}} = \frac{B}{f_s}\times 1000, \qquad H = T_{\text{buf}} - T_{\text{proc}} - J_{\text{sched}} - T_{\text{driver}}, \qquad L_{\text{RT}} = (N_{\text{in}} + N_{\text{out}})T_{\text{buf}} + L_{\text{ADC/DAC}}$$
  At `48 kHz` and `128` frames (`T_buf = 2.667 ms`, `L_RT = 9.20 ms < 10 ms` live-monitoring budget), `T_proc = 1.65 ms` + `J_sched = 0.45 ms` + `T_driver = 0.20 ms` leaves only `H = +0.367 ms` headroom — a single accidental `0.80 ms` `malloc` lock or page fault drives `H = -0.433 ms < 0` (**guaranteed audible xrun**). Keep steady-state DSP utilization **`<= 50%`** of `T_buf`.

```python
import math

# W8-F01: Harmonic FPS vs arithmetic FPS bias + 1% Low CVaR vs p99
frames = [8.0] * 989 + [50.0] * 10 + [250.0]
harmonic_fps = 1000.0 / (sum(frames) / len(frames))
arith_fps = sum(1000.0 / t for t in frames) / len(frames)
top_1pct = sorted(frames, reverse=True)[:10]
low_1pct_cvar = 1000.0 / (sum(top_1pct) / len(top_1pct))
low_1pct_p99 = 1000.0 / sorted(frames)[989]
assert abs(harmonic_fps - 115.4468) < 1e-3 and abs((arith_fps / harmonic_fps - 1) * 100 - 7.26) < 0.02
assert abs(low_1pct_cvar - 14.2857) < 1e-3 and abs(low_1pct_p99 - 20.0) < 1e-6

# W8-F02: 60 Hz vs 120 Hz ProMotion HTR cliff
slow = [11.0, 14.0, 21.0, 35.0]
htr = lambda hz: sum((math.ceil(d / (1000.0 / hz)) - 1) * (1000.0 / hz) for d in slow if d > 1000.0 / hz) / 5.0
assert abs(htr(60) - 10.0) < 1e-6 and abs(htr(120) - 13.3333) < 1e-3

# W8-F03: Audio DSP callback headroom & malloc xrun cliff
t_buf = (128 / 48_000) * 1000.0
headroom = t_buf - 1.65 - 0.45 - 0.20
assert abs(headroom - 0.3667) < 1e-3 and (headroom - 0.80) < -0.43

# W8-F04: Electron vs Tauri sum(RSS) relative ratio distortion
pss_ratio = 374.0 / 84.0
rss_ratio = 838.0 / 148.0
assert abs((rss_ratio / pss_ratio - 1.0) * 100.0 - 27.1716) < 1e-3
```

### Stage 1 — Local Developer Profiling & Microbenchmarking

- **CPU/GPU Timeline, Engine Collector Limits & Vendor GPU Tools (`0 €` OSS vs Commercial/EOL Flags):**
  - Instrument Game, Render, and GPU threads with **`Tracy Profiler v0.15.0 (2026-11-05)`** (`W8-T10`, `BSD-3-Clause`, `~2.25 ns` per `ZoneScoped`; `PARTIAL` `HOST-ONLY` viewer on Mobile per `V3-CD09`) and engine profilers (**`Godot 4.7.2` Editor Profiler** `W8-T14` `MIT` — **omits C# script timing**; **`Unreal Insights`** `W8-T15`; **`Unity 6000.0` Profiler** `W8-T16` — **`FrameTimingManager` omits GPU time on WebGL & Linux OpenGL**; **`Bevy`** `FrameTimeDiagnosticsPlugin` — **application clock only**; `Unity Pro` and `Superluminal` `W8-T20` are `NON-OSI-COMMERCIAL`).
  - **Non-Stalling GPU Timestamps (`W1-Q4`, `W1-M15`, `V3-CD06`, `X3-09`, `X3-10`):** Read back GPU pass timings via a **ring of `>= 3` in-flight query buffers** (never `vkDeviceWaitIdle`/`glFinish` per frame). Escalate draw-call/overdraw/TBDR/bank-conflict spikes to **`RenderDoc v1.47`** (`W8-T11` `MIT`), **`Microsoft PIX`** (`W8-T17`), **`NVIDIA Nsight Graphics`** (`W8-T18`), **`AMD RGP v2.7.1`** (`MIT` root + Qt `LGPL v3`, RGA-only `amdvlk64` `EULA.txt`, Mesa `RADV` capture difference on Linux), or **`Metal System Trace`** (`W1-T12`). **Do NOT adopt `Intel GPA` (`2025.1` EOL, discontinued `2026`)** — migrate to `VTune` / `PIX` / `RenderDoc`. **Critical Silicon Caveat (`V3-CD06`):** Apple Silicon TBDR GPUs return `false` for `device.supportsCounterSampling(.atDrawBoundary)` and support **`.atStageBoundary` only**, and select Android Vulkan queues report `timestampValidBits == 0`.
- **Real-Time Audio Safety (`W8-T21`, `W8-A11`):**
  ```bash
  # Compile Audio DSP test harness with Clang RealtimeSanitizer (LLVM)
  clang++ -O2 -fsanitize=realtime -g dsp_callback_bench.cpp -o dsp_rtsan && ./dsp_rtsan
  ```
  `RTSan` immediately traps any `malloc`, `free`, `pthread_mutex_lock`, or blocking syscall inside `[[clang::nonblocking]]` / `__rtsan_realtime_enter()` audio render callbacks. Never log or allocate inside the callback; collect atomic counters and export off-thread.

### Stage 2a — PR-Blocking Deterministic Gates (Shared CI Runners)

1. **Asset & Scene `CountedWork` (`W3-M02`):** Enforce deterministic ceilings on draw-call counts, triangle/meshlet counts, texture VRAM footprint, shader-variant permutation counts, and static PSO pre-warm manifest coverage (`W8-A09`).
2. **Audio DSP Deterministic Gates:** Run **`RTSan`** (`-fsanitize=realtime`, `W8-T21`) asserting `0` real-time violations + **`gungraun`** (`W4-T01`) deterministic `Ir` regression budgets on DSP inner loops. **Ban Debug/Editor builds** from every timed benchmark (`W8-A05`).

### Stage 2b — Dedicated Physical GPU/Audio Lab (Cold + Warm Passes) & CPD

- **Mandatory Two-Pass Deterministic Flythrough on Physical GPUs (`V2 §6.2`, `W8-A09`, `W8-Q3`):**
  1. **Pass 1 — Cold Shader Cache Pass:** Wipe GPU driver shader/pipeline cache before launch; verify PSO pre-warm / `VK_EXT_graphics_pipeline_library` (`W8-P12`) keeps stutter frames `> 3×` target VSync strictly at **`0`**.
  2. **Pass 2 — Warm Steady-State Pass:** Record headless `PresentMon v2.6.1` (`W8-T12`) / `MangoHud v0.8.4` (`W8-T13`) frame-time logs (overhead hardware/interval-dependent, `[UNVERIFIED — MEMORY]` exact `%`) across **`n >= 10` interleaved runs**.
- **Autocorrelated Frame-Time Statistics (`W8-Q3`, `V3-CD03`, `V3-MR03`):** Never run naive i.i.d. `t`-tests across individual frames. Compute within-run uncertainty via **circular stationary block bootstrap** (block length **`L = fps`**, i.e., `1 s` blocks preserving scene correlation), and compare per-run scalars (`1%` Low, `0.1%` Low, `HTR`) across runs via **studentized permutation `Brunner–Munzel`** (`W3-F10`) + **fixed product `SESOI`** (`+1.0 ms` `1%` low) via `TOST` (`W3-F09`). Track longitudinal series in **`Apache Otava 0.8.1-incubating`** (`W12-T01`) + `FACF` bisect. For long soak tail extrapolation (`W3-F11`, `V3-CD03`), distinguish marginal quantiles ($\hat{\zeta}_u = N_u^{\text{raw}}/n$) from declustered cluster-maximum return levels ($N_c/n = \hat{\theta}\hat{\zeta}_u$).

### Stage 3 — Pre-Release Thermal Soak & Hardware-Tier Matrix

- Run `30–60 min` sustained gameplay/audio soaks across low/mid/high GPU tiers and handheld/laptop thermal envelopes (`W8-A12`, `W11-A03`, `W11-Q7`), verifying sustained clock floors (`NVML`/`sudo powermetrics` [within-device]/`macmon`), zero VRAM leak OLS slope (`W2-A14`), **`0` audio xruns** under concurrent asset streaming (checking **`Oboe 1.11.2`** `isXRunCountSupported()` + physical loopback on Android; `Web Audio 1.1` `AudioPlaybackStats` in supporting browsers), and A/V sync drift for media pipelines.

### Stage 4 — Production Field Telemetry

- Collect anonymous client frame-time histograms (`HdrHistogram` buckets: `% frames > 8.33 / 16.67 / 33.33 ms`), GPU vendor/driver/device-tier hitch attribution, PSO stutter spike counters, VRAM OOM/eviction events, and audio buffer underrun (xrun) counters (`W8-M14`, distinguishing unsupported stream counters from `0`).

### Anti-Patterns & Traps Specific to `BP-09`

| Crime ID | Failure Mode | Binding Remedy |
| :--- | :--- | :--- |
| `W8-A01` / `W8-F01` | Reporting arithmetic-mean FPS (`+7.26%` inflation hiding `250 ms` PSO freezes) | Aggregate in milliseconds (`ms`), report harmonic FPS + declared `1%`/`0.1%` Low estimator |
| `W8-A09` | Measuring only warm shader-cache runs, missing cold-launch PSO stutters | Mandate a Cold Shader Cache pass (`0` frames `> 3×` VSync) alongside the Warm Steady-State pass |
| `V3-CD06` / `W1-A09` | Calling `.atDrawBoundary` on Apple Silicon Metal TBDR or `vkDeviceWaitIdle` per frame | Use `.atStageBoundary` on Apple TBDR and a `>= 3`-frame async query ring buffer |
| `X3-10` / `X3-24` | Adopting EOL `Intel GPA 2025.1` or misreading `Unity 6000.0` WebGL/Linux-GL / `Godot` C# omissions | Use `VTune`/`PIX`/`RenderDoc`/`AMD RGP v2.7.1`; validate engine collector coverage per target API |
| `W8-Q3` | Running frame-level i.i.d. `t`-tests on autocorrelated VSync-quantized frames | Use `L = fps` circular block bootstrap within runs and cross-run `Brunner–Munzel` (`n >= 10`) |
| `W8-A11` / `W8-F03` | Calling `malloc`, locks, or syscalls inside audio callbacks (`-0.43 ms` xrun cliff) | Enforce Clang `RTSan` (`-fsanitize=realtime`) in Stage 2a PR CI and cap DSP load `<= 50%` |
| `W8-A05` | Benchmarking Debug/Editor builds or assuming `Superluminal`/`Unity Pro` are `0 €` OSS | Gate strictly on Release/Shipping builds; use `0 €` OSS `Tracy`/`RenderDoc`/`PresentMon`/`Godot`/`RTSan` |

---

### Cross-Links

- **Layer Deep-Dives:** [Mobile, Desktop & Games](../07-frameworks/mobile-desktop-games.md) · [GPU, NPU, Graphics & AI](../03-gpu-npu-graphics-ai.md) · [Silicon, Binary & Compiler](../02-silicon-binary-compiler-formal.md)
- **Supporting Topics:** [Memory, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md) · [Methodology & Statistics](../05-scientific-methodology-and-statistics.md) · [OSS Tools Catalog](../09-oss-tools-catalog.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md)
- **Sibling Blueprints:** [Systems & Async APIs (`BP-01`/`02`)](./rust-apps.md) · [Node/TS & Scripting (`BP-03`)](./node-ts-apps.md) · [Full-Stack Web (`BP-04`)](./fullstack-web.md) · [Python, AI & GPU (`BP-07`)](./python-ai-gpu.md) · [Databases & Distributed (`BP-08`)](./databases-distributed.md)
