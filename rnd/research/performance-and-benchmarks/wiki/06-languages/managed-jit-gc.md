# 06b — Managed, JIT & Garbage-Collected Languages (JVM, .NET, Go, BEAM)

[← Wiki Index](../index.md) | [Previous: 06a Systems Languages](./systems.md) | [Next: 06c Dynamic & Scripting](./dynamic-scripting.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

> **Quick Navigation & Key Takeaways**
> - **Cross-VM Warmup & Unwinding:** Across **`7` VMs + `C/GCC` native baseline** (`Krun`, Barrett et al. 2017; `PyPy 5.6.0` included, zero `CPython`), only `30.0%–43.5%` reach peak steady state — require `F >= 5` forks and `PELT` classification without silent discard. Mainline Linux (`v6.17`–`v7.4-rc6`) merges deferred FP unwinding (`UNWIND_USER_TYPE_FP`) only (no upstream in-kernel `SFrame`); JIT frames require `-XX:+PreserveFramePointer`, `+JPperf true`, `jitdump`/`perfmap`, or eBPF runtime walkers.
> - **2026 Runtime Ceilings & Exact GC Definitions:** **`OpenJDK 27` GA (`27.0.1.1`)**, **`.NET 11.0.1`** (`.NET 10` LTS), **`Go 1.27.5`** (`1.26` Green Tea GC default + `#73137` fix), **`OTP-29.2`** (`Benchee 1.5.1`). Define **`LBO`** via empirical Minimum Distilled Cost **`MDC = min_g(C_g - E_g)`** (`W7-F02`, Cai et al. ISPASS '22) and track all `4` `HotSpot safepoint.cpp` phases (`reaching`, `at`, `leaving`, `total` — covering non-GC VM ops too!).
> - **`BenchmarkDotNet v0.15.8` Platform Reality:** Upstream `DisassemblyDiagnoser.cs` explicitly **rejects macOS** for CoreCLR disassembly, and `[HardwareCounters]` (`BenchmarkDotNet.Diagnostics.Windows`) is **Windows 8+ Admin ETW ONLY** (never available on Linux or macOS).
> - **BEAM Exposure-Weighted Utilization:** Compute aggregate BEAM scheduler utilization strictly as **`sum(Δactive) / sum(Δtotal)`** (`49/110 = 44.55%`, never unweighted `65%` across unequal scheduler exposures, `W7-F04`).
> - **Sections:** [1. Cross-VM Warmup & Unwinding](#1-runtime-architecture-overview--cross-vm-metrology-rules) · [2. JVM (Java 21–27)](#2-jvm-java-2127-kotlin-scala) · [3. .NET 8–11](#3-net-811-c--clr) · [4. Go 1.23–1.27](#4-go-123127) · [5. BEAM (OTP 27–29)](#5-beam-erlangotp-2729-elixir) · [6. Comparison, Support Matrix & Epistemic Ledger](#6-cross-ecosystem-comparison-support-matrix--epistemic-ledger)

---

> **Canonical Scope (`W5`):** Managed and concurrent server runtimes — **JVM (`Java 21–27`, Kotlin, Scala)**, **`.NET 8–11` (C#/CLR)**, **Go (`1.23–1.27`)**, and **BEAM (`Erlang/OTP 27–29`, Elixir)** — plus the **Unified Cross-VM Warmup Protocol** and **Two-Layer Native vs JIT Frame-Unwinding Contract**. Cross-model verified (`2026-12-09`), preserving `2` honest `[UNVERIFIED — MEMORY]` workload-dependent overhead tags (`W5-M09`, `W5-M12`).

## 1. Runtime Architecture Overview & Cross-VM Metrology Rules

Managed runtimes decouple source code from machine execution across three active subsystems: **(1) Dynamic JIT / AOT / PGO Compilation**, **(2) Automatic Memory Management (`GC`) & Object Layout**, and **(3) M:N User-Space Concurrency Schedulers**. Two universal cross-VM contracts govern every runtime on this page (and extend to dynamic JIT engines on [`dynamic-scripting.md`](./dynamic-scripting.md)):

### 1.1 Unified Cross-VM Warmup Protocol (`W5-A01`, `W5-P01`, `W5-P02`, `W5-P07`)

- **Empirical Ground Truth (`Barrett et al., OOPSLA 2017 — Krun`, `W5-P01`, `10.1145/3133876`):** Across **`7` VMs + `C/GCC` native comparison baseline** (`8` configurations total: `Graal`, `HHVM`, `HotSpot`, `JRuby+Truffle`, `LuaJIT`, **`PyPy 5.6.0`**, `V8` + `C/GCC` — **zero CPython**), only **`30.0%–43.5%`** of `<VM, benchmark>` pairs reach a steady state at peak performance; the remaining `56.5%–70.0%` land on slower plateaus, oscillate, or suffer late slowdowns. **Traini et al. (EMSE 2023, `W5-P02`, `10.1007/s10664-022-10247-x`)** confirmed that standard `JMH` warmup defaults fail to guarantee steady state across open-source Java projects, extending **Georges et al. (OOPSLA 2007, `W5-P07`, `10.1145/1297027.1297033`)**.
- **Binding Protocol (Applies to HotSpot, RyuJIT, V8, JSC, PyPy, YJIT/ZJIT, TruffleRuby, PHP IR-JIT):**
  1. **Separate Startup (`TTFR`, `W5-M14`) from Steady State:** Measure cold startup in isolated single-shot processes; never mix cold compilation noise into steady-state distributions.
  2. **Minimum `F >= 5` Independent Process Forks:** Single-fork benchmarks (`@Fork(0)` / `@Fork(1)`) hide bimodal JIT inlining and Dynamic PGO compilation plans (`W5-A01`). Pin heap sizing (`-Xms == -Xmx` on JVM) to eliminate heap-expansion drift.
  3. **Changepoint Classification (`PELT` / `CPT`, `W3-P25`):** Classify every fork's iteration series into `{flat, warmup, slow, no-steady-state}`. **Never silently discard non-steady-state forks** — report `% non-steady-state forks` as a first-class metric and trigger IC/deopt triage (`W5-M06`, `W6-M04`).
  4. **Decouple Warmup Stopping from Hypothesis Testing:** Identify warmup cutoff $t_0$ using an independent pre-test pilot or deterministic burn-in schedule — **never peek at the A-vs-B delta to terminate warmup**. Feed raw per-fork summaries to the unified `W3` gate (fixed paired-block `TOST`/`ROPE` + `Holm`, or scale-invariant $t$-test e-processes when $\sigma$ is estimated at small $n$).

### 1.2 Two-Layer Native vs JIT Frame-Unwinding Rule & Container `cpu.max` Alignment

- **Two-Layer Production Unwinding (`< 1%` CPU):** Mainline `torvalds/linux` (`v6.17`–`v7.4-rc6`) merges deferred user-space **frame-pointer** unwinding (`UNWIND_USER_TYPE_FP`) only — **in-kernel `.sframe` parsing is NOT merged upstream as of `v7.4-rc6`**. For FP-less native AOT ELF binaries (C, C++, Rust, Go), `OTel eBPF Profiler` (`W11-T11`) and `Parca` (`W11-T13`) unwind via **`.eh_frame`** tables parsed into eBPF maps. **JIT-generated code (HotSpot `C2`, `.NET` RyuJIT, `BeamAsm`, V8, YJIT/ZJIT) has no static ELF unwind tables** and MUST pair native unwinding with `-XX:+PreserveFramePointer`, `+JPperf true`, `jitdump`/`perfmap`, or eBPF runtime-specific frame walkers ([`04-memory-caches-os-io-network-energy.md`](../04-memory-caches-os-io-network-energy.md)).
- **Container `cpu.max` Throttling & `EEVDF`:** Coordinated multi-threaded GC/JIT bursts exhaust a pod's `100 ms` `cgroup v2` `cpu.max` quota in milliseconds (`W2-F04`), stretching sub-millisecond JVM `TTSP` (`W5-M02`) and Go `/sched/latencies:seconds` (`W5-M11`) into `50–95 ms` stalls and oscillating `.NET DATAS` active heap counts (`W5-M09`). Unset K8s `limits.cpu` (or use `Guaranteed` QoS + `CPU Manager = static` / `cpu.max.burst >= 1×` period) and alert on `nr_throttled / nr_periods > 1%` (`W2-M07`).

---

## 2. JVM (`Java 21–27`, Kotlin, Scala)

### 2.1 Execution Tiers, Object Layout, Safepoints & Project Loom

- **Release Line:** **`JDK 25 LTS`** (`2025-09-16`), **`JDK 26`** (`2026-03-17`), and **`JDK 27` GA (`2026-09-15`, latest patch `27.0.1.1` `2026-11-17`)**.
- **Tiered JIT, `OSR`, Inlining & Escape Analysis (`W5-M05`, `W5-M06`, `W5-T06`, `W5-P12`):** HotSpot progresses from Template Interpreter → `C1` (Tiers 1–3 profiling) → `C2` or `Graal` (Tier 4 optimizing) with On-Stack Replacement (`OSR`) for hot loops. Inspect inlining failures (`FreqInlineSize = 325 B`, `MaxInlineSize = 35 B`) and uncommon-trap deoptimizations via **`JITWatch`** (`W5-T06`, `BSD-2-Clause`, `v1.7.0` `2025-09-22`). **Graal** uses branch-sensitive **Partial Escape Analysis (`PEA`, Stadler et al. CGO '14, `10.1145/2581122.2544157`)**, outperforming `C2`'s all-or-nothing escape analysis on lambdas, `Optional`, and Kotlin/Scala wrappers. Control call-site receiver polymorphism (`monomorphic` $k = 1$ → `polymorphic` $k \in \{2..4\}$ [HotSpot bimorphic $k = 2$] → `megamorphic` $k > 4$, `W5-M06`).
- **HotSpot Safepoint 4-Phase Decomposition (`W5-M02`, `W7-F05`):** OpenJDK `src/hotspot/share/runtime/safepoint.cpp` breaks every global safepoint into **`reaching`** (`TTSP`, time waiting for all Java threads to hit poll sites), **`at`** (actual VM operation duration), **`leaving`** (resuming mutators), and **`total`** (e.g., timestamps `[10, 13, 18, 19] ms` $\implies$ `[3, 5, 1, 9] ms`). **Critical Scope Rule:** Global safepoints fire for **non-GC VM operations too** (deoptimization sweeps, thread dumps, JVMTI/JFR operations, biased-lock/monitor cleanup) — inspect the VM operation name before blaming GC!
- **Object Layout, `JOL`, Compressed OOPs & `JEP 519` (`W5-M07`, `W5-T04`, `W5-F03`):** Inspect exact header/padding layouts via OpenJDK **`JOL`** (`W5-T04`, `0.17`, `GPL-2.0-only WITH Classpath-exception-2.0`). Crossing **`-Xmx32g`** silently disables 32-bit Compressed OOPs (widening references `4 B → 8 B` and headers `12 B → 16 B`, so a `33 GiB` heap holds fewer objects than `31 GiB`!). **JDK 25 `JEP 519` Compact Object Headers** (product, opt-in `-XX:+UseCompactObjectHeaders`) shrinks headers from `12 B → 8 B` (`W5-F03`).
- **Project Loom Virtual Threads Carrier Pinning (`W5-M08`, `W5-A05`):**
  - On JDK 21–23, blocking inside `synchronized` pins the OS carrier thread in `ForkJoinPool`, causing catastrophic pool starvation.
  - **JDK 24 `JEP 491`** eliminates `synchronized` pinning, **but pinning still occurs inside `JNI`/FFM native frames, `<clinit>` class initializers, and unyielding CPU loops**. Audit continuously with JFR `jdk.VirtualThreadPinned` (`threshold=0ms` in staging).
  - **Downstream DB Pool Explosion:** Virtual threads remove accidental OS thread-pool backpressure; cap concurrent downstream DB calls with explicit bulkheads (`Semaphore` sized via Little's Law $L_{\max} = \lambda_{\text{peak}} W_{\text{db,p95}}$, `W3-F02`) to prevent metastable retry cascades ([`../07-frameworks/databases-storage-data.md`](../07-frameworks/databases-storage-data.md)).
- **Kotlin & Scala Accidental Boxing (`W5-A06`, `W5-T08`):** Kotlin `@JvmInline value class` and Scala `AnyVal` silently heap-box (`16–24 B`) across erased generics (`List<UserId>`), interfaces, or nullable primitives (`UserId?`). Prefer **Scala 3 `opaque type`** and audit Kotlin with `javap -c` + **`kotlinx-benchmark v0.5.0 (2026-09-01)`** (`v0.6.0-rc2` `2026-11-26`, `Apache-2.0`) or **`sbt-jmh v0.4.8 (2025-09-29)`** (`Apache-2.0`) using `-prof gc`.

### 2.2 JVM GC Matrix, Exact `LBO` Distillation (`MDC`), `DaCapo Chopin` & Linux `THP`

- **Exact `LBO` Distillation (`W5-A03`, `W7-F02`, `D23`):** **`LBO`** (**Lower Bound Overhead**, Cai et al., ISPASS 2022 `10.1109/ISPASS55109.2022.00005`, Defs. 3.1–3.5) measures **total collector execution tax** (STW pauses + concurrent GC threads + read/write barriers + mutator cache-locality loss) relative to the **empirical Minimum Distilled Cost $\text{MDC} = \min_g(C_g - E_g)$** across evaluated collectors (where $C_g$ is total time and $E_g$ is isolated collector execution time), **NOT** an unobservable idealized zero-GC baseline or STW pause ms alone! For example, two collectors with total costs `C = [130, 150] ms` and isolated GC costs `E = [20, 50] ms` yield distilled costs `[110, 100] ms`, $\text{MDC} = 100\text{ ms}$, lower-bound extra costs **`[30, 50] ms`**, and baseline-inclusive ratios **`[1.3, 1.5]`** (`W7-F02`).
- **`DaCapo Chopin` (`W5-P06`, Blackburn et al. ASPLOS '25, `10.1145/3669940.3707217`):** Proved that JVM GCs consume `~15%` of total CPU cycles even under favorable conditions, with concurrent low-latency collectors (`Gen ZGC`, `Shenandoah`) incurring up to **`63%` CPU cycle overhead in generous heaps** and up to **`17×` in tight heaps**.
- **Mandatory Multi-Heap-Ratio Sweep (`W5-A12`):** Never evaluate a GC at a single heap size. Measure $H_{\min}$, sweep **`{1.5×, 2×, 4×} H_min`** (extended `{1.5×, 2×, 3×, 4×, 6×} H_min` in lab studies) with `-Xms == -Xmx`, and evaluate a **2D `(p99.9 Latency, $/1M reqs & SCI)` Pareto frontier** ([`../04-memory-caches-os-io-network-energy.md`](../04-memory-caches-os-io-network-energy.md)).
- **Linux `THP` Policy (`W2-A02`):** Set host **`THP = madvise` + `defrag = defer`** (**NEVER `defer+madvise`**, which triggers synchronous compaction stalls inflating `TTSP`) and pass `-XX:+UseTransparentHugePages` for `G1` / `Gen ZGC`.

| Collector / Startup Mode (`JDK 21–27`) | Pause Latency (`MMU`/`TTSP`) | Total CPU / `LBO` Tax | Heap Headroom | Best-Fit Workload & Key Trade-Off |
| :--- | :--- | :--- | :--- | :--- |
| **`Parallel GC`** (`-XX:+UseParallelGC`) | High STW (`10s–100s ms`) | **Lowest** (no concurrent barriers) | Low (`1.5×–2× H_min`) | Offline batch compute where `p99` pauses are irrelevant. |
| **`G1 GC`** (default, `W5-P09`) | Moderate STW (`10–100 ms` soft target) | Moderate (post-write barrier + `RSet`) | Moderate (`2×–3×`) | Balanced server workloads; guard humongous objects (`> 50%` region size). |
| **`Generational ZGC`** (`-XX:+UseZGC`, sole mode JDK 24 `JEP 490`, `W5-P10`) | **Sub-millisecond (`< 1 ms`)**, heap-size independent | Higher (load + store barriers, `15%–63%` `LBO`) | Higher (`2.5×–4×+`) | Strict `p99.9` services & large heaps (`> 32 GiB` where Compressed OOPs is off). |
| **`Generational Shenandoah`** (`JEP 521` product JDK 25, `W5-P11`) | Low (`~1–5 ms`), heap-size independent | Higher (`LRB` + concurrent evacuation) | Moderate-High (`2×–3.5×`) | Latency-sensitive `< 32 GiB` heaps retaining Compressed OOPs + concurrent compaction. |
| **Project Leyden AOT Cache** (`JEP 483/514/515`, JDK 24–25+) & **`AppCDS`** | Standard JVM pauses | **Full `C2` peak throughput** | Standard JVM heap | Fast startup + warm AOT profiles with zero closed-world reflection limits; requires representative training run (`W5-M14`). |
| **`CRaC`** (Coordinated Restore at Checkpoint) | Standard JVM pauses | **Full `C2` peak throughput** | Standard heap + snapshot | Ultra-fast Linux restore (`10s ms`); requires Linux `CRIU` (`CAP_CHECKPOINT_RESTORE`) and FD/RNG/clock sanitization. |
| **`GraalVM Native Image`** | Low (`Serial`/`G1` native GC) | `10%–30%` lower peak unless **PGO** used | **Lowest RSS** (no JIT/CodeCache) | Serverless / CLI / dense containers; closed-world reflection/proxy config required (`W5-M14`). |

### 2.3 JVM Benchmarking, Profiling & Suites (`JMH`, `async-profiler v4.6`, `JFR`, `jcstress`, `DaCapo`/`Renaissance`)

- **`JMH` (`W5-T01`, `1.37`, `GPL-2.0-only WITH Classpath-exception-2.0`):** Auto-enables **Compiler Blackholes** (`-XX:CompileCommand=blackhole`, JMH `1.34+` on JDK `17+`), defeating DCE without pure-Java register-spilling tax (`W5-A04`, `W5-P08` Costa et al. TSE '21). Never write inner `for` loops inside `@Benchmark`; read inputs from non-final `@State` fields; attach `-prof gc`, `-prof perfasm`, `-prof async`, or `-prof jfr`.
- **`async-profiler v4.6` (`2026-10-19`, `W5-T02`, `Apache-2.0`, Linux/macOS only):** Uses VMStructs (`--cstack vm` default in `v4.2+`, replacing fragile `AsyncGetCallTrace`), adds `-e nativemem`, OTLP export, `--trace`, and `--proc`. **KVM Cloud VM Rule:** When hardware `perf_events` PMU interrupts are masked on KVM guests, **`ctimer`** (`timer_create(CLOCK_THREAD_CPUTIME_ID)`) remains **safepoint-bias-free** at `< 1%–2%` overhead (strictly superior to `itimer`, whose `SIGPROF` skews toward thread 0 under concurrency).
- **`JFR` (`W5-T03`, bundled JDK `25 LTS`–`27.0.1.1`, `GPL-2.0-only WITH Classpath-exception-2.0`):** Continuous `~1%` `default.jfc` budget. **JDK 25+** adds **`JEP 518` Cooperative Sampling** (safepoint-bias-free, crash-safe), **`JEP 509` CPU-Time Profiling** (Linux `CLOCK_THREAD_CPUTIME_ID` — safepoint-bias-free even on KVM!), and **`JEP 520` Method Timing & Tracing**.
- **`jcstress` (`W5-T05`, `0.16`, `GPL-2.0-only WITH Classpath-exception-2.0`):** Proves Java Memory Model (`JMM`) correctness of lock-free/fenced optimizations *before* benchmarking ("fast because racy" guard).
- **`DaCapo Chopin` & `Renaissance` (`W5-T07`, `W5-P13`):** `DaCapo Chopin 23.11-MR2` (`Apache-2.0` harness) and **`Renaissance v0.16.2` (`2026-10-07`)** — **exact SPDX split:** full `renaissance-gpl` bundle & repo are **`GPL-3.0-only`**, while only the **`renaissance-mit` subset bundle is `MIT`**.

### 2.4 Worked Formulas `W5-F01`, `W7-F02`/`F05`, `W5-F03` & `W5-F04`

#### `W5-F01` — Exact Continuous-Time `MMU(w)` (`W5-P04`, Cheng & Blelloch PLDI '01) + `W7-F02` `LBO` & `W7-F05` Safepoints

$$\text{MMU}(w) = \min_{t_0 \in [0,\, T - w]} \frac{w - \sum_{[s_i, e_i] \in \mathcal{P}} \max\bigl(0,\, \min(t_0 + w, e_i) - \max(t_0, s_i)\bigr)}{w}$$

Over $T = 200\text{ ms}$ with pauses $\mathcal{P} = \{[20,32], [60,68], [110,125], [135,145]\}$ (`45 ms` total GC, `77.5%` average mutator utilization, `15 ms` max single pause): back-to-back pauses `[110,125]` + `[135,145]` drop **`MMU(50 ms) = 0.500`** (`MMU(10) = 0.0`, `MMU(15) = 0.0`, `MMU(25) = 0.40`, `MMU(100) = 0.67`, `MMU(200) = 0.775`). Note that pause-only `MMU(w)` excludes concurrent GC CPU tax (`LBO` `W7-F02`).

```python
# W5-F01 (general continuous-time MMU) + W7-F02 (LBO MDC) + W7-F05 (safepoint 4-phase)
import math

def exact_mmu(T, pauses, w):
    cands = {0.0, T - w} | {x for s, e in pauses for x in (s, e, s - w, e - w) if 0.0 <= x <= T - w}
    return (w - max(sum(max(0.0, min(t0 + w, e) - max(t0, s)) for s, e in pauses) for t0 in cands)) / w

pauses_a = [(20.0, 32.0), (60.0, 68.0), (110.0, 125.0), (135.0, 145.0)]
for w, exp in [(10.0, 0.0), (15.0, 0.0), (25.0, 0.40), (50.0, 0.50), (100.0, 0.67), (200.0, 0.775)]:
    assert math.isclose(exact_mmu(200.0, pauses_a, w), exp, rel_tol=1e-9, abs_tol=1e-9)
assert math.isclose(exact_mmu(12.0, [(2.0, 4.0), (5.0, 7.0)], 5.0), 0.20, rel_tol=1e-9)

# W7-F02: Empirical MDC = min_g(C_g - E_g) & baseline-inclusive LBO ratios
C, E = [130, 150], [20, 50]
mdc = min(c - e for c, e in zip(C, E))
assert mdc == 100 and [c - mdc for c in C] == [30, 50] and [c / mdc for c in C] == [1.3, 1.5]

# W7-F05: HotSpot safepoint.cpp 4-phase breakdown [reaching, at, leaving, total]
b = [10, 13, 18, 19]
assert [b[1] - b[0], b[2] - b[1], b[3] - b[2], b[3] - b[0]] == [3, 5, 1, 9]
```

#### `W5-F03` — `JEP 519` Compact Object Headers (`12 B → 8 B`) Nursery & Promotion Relief

$$R_{\text{alloc}} = \lambda_{\text{obj}} S_{\text{obj}}, \quad f_{\text{TLAB}} = \frac{R_{\text{alloc}}}{S_{\text{TLAB}}}, \quad T_{\text{young}} = \frac{E_{\text{eden}}}{R_{\text{alloc}}}, \quad T_{\text{old}} = \frac{O_{\text{headroom}}}{p \cdot R_{\text{alloc}}}$$

At $\lambda_{\text{obj}} = 25\times 10^6\text{ obj/s}$, `16 B` payload (`8 B` align), $S_{\text{TLAB}} = 256\text{ KiB}$, $E_{\text{eden}} = 512\text{ MiB}$, $p = 0.05$, $O_{\text{headroom}} = 1{,}024\text{ MiB}$: cutting `4 B` header crosses an alignment boundary (**`32 B → 24 B/obj`**), cutting $R_{\text{alloc}}$ (`762.94 → 572.20 MiB/s`) and $f_{\text{TLAB}}$ (`3,051.76 → 2,288.82/s`) by `25%` and extending both $T_{\text{young}}$ (`0.6711 → 0.8948 s`) and $T_{\text{old}}$ (`26.844 → 35.791 s`) by **`+33.33%`** (`4/3×`).

```python
# W5-F03 executable verification (Python 3 stdlib)
import math
def metrics(hdr):
    sz = ((hdr + 16 + 7) // 8) * 8
    r = 25_000_000 * sz
    return sz, r / (1024**2), r / (256 * 1024), (512 * 1024**2) / r, (1024 * 1024**2) / (r * 0.05)
s12, s8 = metrics(12), metrics(8)
assert s12[0] == 32 and s8[0] == 24
assert math.isclose(s8[3] / s12[3], 4.0 / 3.0, rel_tol=1e-9)
assert math.isclose(s8[4] / s12[4], 4.0 / 3.0, rel_tol=1e-9)
```

#### `W5-F04` — Safepoint Bias & Hot-Spot Rank Inversion (`W5-P03`, Mytkowicz et al. PLDI '10)

For cycle $C = T_A + T_B$ where counted loop `A` ($T_A = 8.5\text{ ms}$) has `0` internal safepoints and helper `B` ($T_B = 1.5\text{ ms}$) has dense safepoints under a coalescing safepoint-flag sampler at $\Delta t = 1.0\text{ ms}$ (`1,000 Hz`) with random phase $\phi \sim U(0, \Delta t)$:

$$s_{A,\text{true}} = \frac{T_A}{T_A + T_B} = 85.0\%, \qquad s_{A,\text{biased}} = \frac{1}{1 + T_B / \Delta t} = 40.0\%, \qquad s_{B,\text{biased}} = 60.0\%$$

Even crediting the exit safepoint generously to `A`, safepoint bias **completely inverts the ranking** (`A` is `5.667×` hotter in reality, yet `B` reports `1.50×` hotter!) while effective sampling collapses `1,000 Hz → 250 Hz` (**`75%` of ticks silently dropped**). If the first reachable safepoint is `B`'s entry prologue, `A` drops to **`0.0%`** and `B` hits **`100.0%`**.

```python
# W5-F04 executable verification (Python 3 stdlib)
import math
T_A, T_B, dt = 8.5, 1.5, 1.0
biased_A = 1.0 / (1.0 + T_B / dt)
eff_hz = (1.0 + T_B / dt) / ((T_A + T_B) / 1000.0)
assert math.isclose(T_A / (T_A + T_B), 0.85, rel_tol=1e-9)
assert math.isclose(biased_A, 0.40, rel_tol=1e-9)
assert math.isclose(eff_hz, 250.0, rel_tol=1e-9)
```

---

## 3. `.NET 8–11` (C# / CLR)

- **Verified Release Line:** **`.NET 8`** (LTS), **`.NET 9`**, **`.NET 10`** (LTS), and **`.NET 11.0.1`** (GA **`2026-12-09`**).
- **RyuJIT Tiered Compilation, Dynamic PGO & Startup Modes (`W5-A07`, `W5-M14`):**
  - **Dynamic PGO is enabled by default since `.NET 8`**: Tier-0 QuickJit collects branch/type profiles and promotes hot methods to Tier-1 with guarded devirtualization; **`.NET 9–11`** expand conditional escape analysis and stack allocation for short-lived arrays, delegates/closures, and interface enumerators. **Never disable `TieredCompilation=0` in steady-state benchmarks** — doing so silently turns off Dynamic PGO.
  - Separate cold-start benchmarks comparing JIT vs **`ReadyToRun` (`R2R`)** vs **`NativeAOT`** (slashing `TTFR` by an order of magnitude at lower peak throughput on long-running polymorphic workloads unless PGO is applied — remembering Native AOT still carries managed runtime & GC costs).
- **Server vs Workstation GC, `DATAS` & Zero-Alloc Primitives (`W5-M09`, `W5-A07`):**
  - **`DATAS` (Dynamic Adaptation To Application Sizes):** Enabled **by default on Server GC since `.NET 9`** (`DOTNET_GCDynamicAdaptationMode=1`), dynamically scaling active managed heap count $H_{\text{active}} \in [1, N_{\text{cores}}]$ to slash bursty container RSS. **Critical Trap:** explicitly setting **`DOTNET_GCHeapCount` silently disables `DATAS`**! Always log both `DOTNET_gcServer` and `DOTNET_GCDynamicAdaptationMode` when comparing `.NET 8` vs `.NET 9–11` (and enable host Linux `THP = madvise` + `defrag = defer` on multi-GB Server GC heaps).
  - Objects $\ge 85{,}000\text{ B}$ allocate directly on the non-compacting-by-default **Large Object Heap (`LOH`)** alongside the Pinned Object Heap (`POH`). Use **`Span<T>`**, **`Memory<T>`**, **`ArrayPool<T>`**, **`ValueTask`** (never await twice or call `.AsTask()` on hot paths), and SIMD **`SearchValues<T>`**, verified with `0 B` `[MemoryDiagnoser]` assertions.
- **Benchmarking, Diagnostics & Hard Platform Walls (`BenchmarkDotNet v0.15.8`):**
  - **`BenchmarkDotNet` (`W5-T09`, `v0.15.8` `2025-11-30`, `MIT`) + `Perfolizer` (`W3-T09`, `MIT`):** Gold-standard multi-process `.NET` harness with `[MemoryDiagnoser]` (note `GcStats.cs` uses process-wide `GC.GetTotalAllocatedBytes` on modern runtimes), `[DisassemblyDiagnoser]`, `[HardwareCounters]`, `[EventPipeProfiler]`, and `Perfolizer` statistical diagnostics (pipe raw per-iteration exports to `W3` Holm+SESOI gates for multi-benchmark CI suites).
    - **Upstream `v0.15.8` Platform Reality (`DisassemblyDiagnoser.cs` L137/L145 & `diagnosers.md` L93–96):** (1) CoreCLR **`DisassemblyDiagnoser` explicitly rejects macOS** (supported on Windows and Linux only); (2) **`[HardwareCounters]` (`BenchmarkDotNet.Diagnostics.Windows`) is Windows 8+ Administrator ETW ONLY** (requires no Hyper-V; completely unavailable on Linux and macOS!). Never mark `BenchmarkDotNet` `Linux Bare-Metal = FULL` or claim macOS CoreCLR disassembly support.
  - **`dotnet/diagnostics` (`W5-T10`, `MIT`, `v10.0.750501` `2026-10-08`, tags through `v11.0.100`):** Cross-OS Diagnostic IPC CLI (`dotnet-counters` `1 Hz` negligible overhead, `dotnet-trace`, `dotnet-dump`, and `dotnet-gcdump` — caution: `dotnet-gcdump` triggers a **Gen2 GC pause**!). **Preserved Epistemic Caveat (`W5-M09`):** exact `%` overhead ceiling of `.NET` `GCVerbose` EventPipe tracing on high-allocation Server GC workloads is allocation-rate-dependent (`[UNVERIFIED — MEMORY]`).
  - **`PerfView` (`W5-T11`, `MIT`, `v4.0.2` `2026-11-20`):** Deepest `GCStats` (`DATAS` heap transitions, `LOH` reasons, `TTSP`/suspend reasons) and Windows ETW + managed stack analyzer; analyzes Linux `.nettrace` captures `HOST-ONLY` on Windows.
  - **`dotnet/performance` (`W5-T12`, `MIT`, rolling `main`):** Reference industrial CI blueprint (`> 1,000` `BenchmarkDotNet` microbenches, `> 10` runs/day, `perf-autofiling-issues` + weekly human sheriffing). *(Note: `PragmaticFlow/NBomber` uses **`NBomber License Agreement 3.2`** — free for personal/academic use only, paid commercial license required for organizations — excluded from `0 €` OSS stacks.)*

---

## 4. Go (`1.23–1.27`)

- **2025–2026 Runtime Milestones (`Go 1.27.5` `2026-12-08`, `W5-M10`, `W5-M11`, `W5-T13`, `W5-T15`):**
  - **`Go 1.24` (`2025-02-11`):** Introduced **`for b.Loop()`**, **Swiss Tables** `map` (`GOEXPERIMENT=noswissmap`), and spinbit mutexes (`GOEXPERIMENT=nospinbitmutex`).
  - **`Go 1.25.0` (`2025-08-12`):** Native **Linux cgroup-aware `GOMAXPROCS`** with periodic updates (`GODEBUG=containermaxprocs=0,updatemaxprocs=0` to revert — superseding `uber-go/automaxprocs` on Linux containers and eliminating Go `<= 1.24` K8s `cpu.max` throttling cliffs, `W5-A08`), stdlib **`runtime/trace.FlightRecorder`**, and `testing/synctest`.
  - **`Go 1.26.0` (`2026-02-10`) → `Go 1.27.5` (`2026-12-08`):** Enabled page-centric (**`8 KiB` spans**) **Green Tea GC by default** (`GOEXPERIMENT=nogreenteagc` opt-out), cutting GC CPU by **`10%–40%`** on small-object workloads with SIMD vector scanning (Ice Lake+ / Zen 4+). **Linux `mTHP` Guidance:** Because Green Tea manages `8 KiB` spatial spans, `2 MiB` THP can inflate sparse-heap RSS on `MADV_DONTNEED` splitting — prefer host `THP = madvise` + `defrag = defer` with Linux `6.8+` **`mTHP` (`16 KiB` / `64 KiB` orders)**.
- **`for b.Loop()` Disambiguation (`W5-A09`, `D24`):** Go `1.24`'s `for b.Loop()` auto-excludes setup and stops DCE without global sinks, **but implemented DCE protection by disabling inlining of direct function calls inside the loop body (`golang/go#73137`)**, breaking interprocedural escape analysis and injecting spurious `allocs/op`. **Go `1.26+` (`1.27.5`) fixes `#73137`** via compiler keepalive semantics that preserve inlining — use `for b.Loop()` by default on Go `1.26+`, and audit `-gcflags='-m=2'` on Go `1.24–1.25`.
- **Profiling, Tracing & Scheduler Metrology:**
  - **`testing.B` + `benchstat` (`W5-T13`, `BSD-3-Clause`, `golang/perf` rolling `main`):** Run `go test -bench=. -benchmem -count=10`. Note `benchstat` runs unpaired **`Mann–Whitney U` (testing stochastic equality $\theta = 0.5$, NOT medians**, unadjusted across $m$ benchmarks — pipe `-count=10` raw runs to `W3` Holm+SESOI gates for CI).
  - **`runtime/pprof` (`BSD-3-Clause` stdlib) & `google/pprof` (`Apache-2.0`) (`W5-T14`):** `100 Hz` `SIGPROF` CPU sampling, `512 KiB` Poisson heap sampling (`runtime.MemProfileRate`), `mutex`/`block` profiles, and differential flame graphs (`-diff_base`). Note that under `GOOS=js/wasip1` (Browser/Wasm), OS CPU sampling hooks are empty (`no SIGPROF`) — only heap/alloc profiles work.
  - **`fgprof` (`W5-T16`, `MIT`, `v0.9.5` `2024-08-30`):** Unified On-CPU + Off-CPU wall-clock `99 Hz` profiler via `runtime.GoroutineProfile` (brief STW stack scan scales with goroutine count $N_G$ — safe `< 10k`, hazardous `> 50k` goroutines).
  - **`go tool trace` & `runtime/trace.FlightRecorder` (`W5-T15`, `BSD-3-Clause`):** `~1–2%` CPU overhead since Go `1.22+` (down from `10–20%` pre-1.21); continuously maintains an in-memory ring buffer to snapshot causal scheduler, mark-assist, syscall, and netpoller timelines exclusively on `p99.9` breaches.
  - **`runtime/metrics` (`W5-M10`, `W5-M11`):** Export **`/sched/latencies:seconds`** (runnable goroutine wait histogram), `/cpu/classes/gc/mark/assist:cpu-seconds`, and `/gc/limiter/last-enabled:gc-cycle`.

### 4.1 Worked Formula `W5-F02` — Go `GOGC` / `GOMEMLIMIT` `50%` GC CPU Limiter Thrash Cliff

$$H_{\text{target}} = \min\!\Bigl(L \cdot \bigl(1 + \tfrac{\text{GOGC}}{100}\bigr),\; \text{GOMEMLIMIT} - M_{\text{nonheap}}\Bigr), \quad f_{\text{GC}} = \frac{A}{\max(H_{\text{target}} - L, \epsilon)}, \quad u_{\text{GC,eff}} = \min\!\left(\frac{f_{\text{GC}} (c_{\text{fixed}} + c_{\text{scan}} L)}{P},\; 0.50\right)$$

With $L = 400\text{ MiB}$, $M_{\text{nonheap}} = 50\text{ MiB}$, $A = 200\text{ MiB/s}$, `GOMAXPROCS` $P = 4$, `GOGC = 100`, mark cost `0.202 CPU-s/cycle`:

| Regime | `GOMEMLIMIT` | $H_{\text{target}}$ | Headroom ($H_{\text{target}}-L$) | $f_{\text{GC}}$ (`cycles/s`) | Raw GC CPU | Effective GC CPU & Limiter State |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| **Healthy** | `900 MiB` | `800 MiB` | `400 MiB` | `0.5000` | `2.5250%` | `2.5250%` (limiter OFF) |
| **Tight** | `520 MiB` | `470 MiB` | `70 MiB` | `2.8571` | `14.4286%` | `14.4286%` (`5.71×` GC CPU, limiter OFF) |
| **Thrash Cliff** | **`465 MiB`** (`-10.6%` RAM) | `415 MiB` | **`15 MiB`** (`-78.6%`) | **`13.3333`** | **`67.3333%`** | **`50.00%` LIMITER ENGAGED** (`2 * GOMAXPROCS` window; heap breaches limit → OOMKill risk!) |

```python
# W5-F02 executable verification (Python 3 stdlib)
import math
L, M_nh, A, P, mark_cpu = 400.0, 50.0, 200.0, 4.0, 0.002 + 0.0005 * 400.0
for lim, exp_u, exp_trip in [(900.0, 0.02525, False), (520.0, (200.0/70.0)*mark_cpu/P, False), (465.0, 0.50, True)]:
    ht = min(L * 2.0, lim - M_nh)
    u_raw = (A / (ht - L)) * mark_cpu / P
    assert (u_raw > 0.50) is exp_trip and math.isclose(min(u_raw, 0.50), exp_u, rel_tol=1e-9)
```

---

## 5. BEAM (`Erlang/OTP 27–29`, Elixir)

- **Verified Releases & JIT (`W5-T18`):** `OTP 27` (`2024-05-20`, added `tprof`), `OTP 28` (`2025-05-21`, `EEP 76` `alias([priority])` priority messages, stack-preserving `erlang:hibernate/0`, rewritten alias analysis, `PCRE2`, `zstd`), and **`OTP 29.0` (`2026-05-13`) / `OTP-29.2` (`2026-12-09`)** (`Apache-2.0`). *(Release-Channel Trap: GitHub's `releases/latest` returned maintenance backport `OTP-28.5.0.10` published the same day despite `OTP-29.2` being current major!)* **`BeamAsm`** compiles Erlang bytecode to native `x86-64`/`aarch64` machine code at load time (zero speculative deopt warmup) and emits Linux `perf` frame pointers + `$module:fun/arity` symbols under **`+JPperf true`**.
- **Preemptive Reduction Scheduling & Exposure-Weighted Scheduler Utilization (`W5-M12`, `W5-A11`, `W7-F04`):** Every BEAM process yields after **`CONTEXT_REDS = 4000` reductions** (`erts/emulator/beam/erl_vm.h`). **Never trust OS `top` CPU `%` on BEAM** — schedulers busy-wait (`+sbwt`) before sleeping, overstating true load; always measure **`erlang:statistics(scheduler_wall_time)`** (`:recon.scheduler_usage/1`).
  - **Exposure-Weighting Rule (`W7-F04`):** When aggregating scheduler wall-time ratios across online/offline or dirty schedulers with unequal total exposure windows, compute **`sum(Δactive) / sum(Δtotal)`**, NEVER the unweighted arithmetic average of per-scheduler fractions! Witness: Scheduler 1 (`40 / 100 = 0.40`) + Scheduler 2 (`9 / 10 = 0.90`) yield true exposure-weighted utilization **`49 / 110 = 0.445455`** (`44.55%`), whereas naive unweighted averaging fabricates **`0.65` (`65.0%`)**!
- **Per-Process Heaps vs Off-Heap Refc Binary Leaks (`W5-M13`, `W5-A10`):** Binaries `<= 64 B` live on private per-process heaps (`HeapBin`); binaries **`> 64 B`** allocate in a global reference-counted heap (`ProcBin`). A tiny `sub_binary` slice held by an idle process anchors a multi-megabyte parent binary indefinitely until that process GCs (`erlang:memory(binary)` grows while `erlang:memory(processes)` stays flat). Remedy: copy extracted slices via **`binary:copy/1`**, audit live nodes with **`:recon.bin_leak/1`**, and compact idle processes via **OTP 28 `erlang:hibernate/0`**.
- **Dirty Schedulers / NIF Blocking & `ETS` vs `persistent_term` Storms (`W5-A11`, `W5-F05`):**
  - Any unmarked non-dirty C/Rust (`Rustler`) NIF running **`> 1 ms`** bypasses reduction preemption and freezes its scheduler thread (`W5-F05`). Always tag native work `> 1 ms` or blocking I/O with **`ERL_NIF_DIRTY_JOB_CPU_BOUND`** or **`ERL_NIF_DIRTY_JOB_IO_BOUND`**.
  - **`persistent_term`** delivers $O(1)$ lock-free zero-copy reads from a global literal area, **but any `put/2` or `erase/1` schedules a node-wide literal-area GC pass scanning every process on the node** and forcing fullsweep GCs/copies on holders! Restrict `persistent_term` strictly to boot-time config; use **`ETS` (`{write_concurrency, auto}` / `{read_concurrency, true}`)** or `:atomics`/`:counters` for mutable shared state.
- **BEAM Profiling & Benchmarking Stack:**
  - **`tprof` & `msacc` (`W5-T18`, `Apache-2.0`):** `tprof` (OTP 27+, replacing `cprof`/`eprof`) adds **`call_memory`** (per-function heap word allocations) alongside `call_count` and `call_time` (keep heavy `fprof` strictly off production). `msacc` breaks scheduler states into `emulator`/`gc`/`bif`/`nif`/`sleep` — **Preserved Epistemic Caveat (`W5-M12`):** exact `%` overhead ceiling of `msacc` on saturated multi-scheduler nodes is scheduler-load-dependent (`[UNVERIFIED — MEMORY]`).
  - **`Benchee` (`W5-T17`, `v1.5.1` `2026-06-06`, `MIT`):** Isolated warmup + timing + separate `memory_time` / `reduction_time` passes (never mix memory/reduction tracing into timed passes).
  - **`:recon` (`v2.5.6` `2024-08-31`, `BSD-3-Clause`) & `observer_cli` (`v2.0.0` `2026-07-14`, `MIT`) (`W5-T19`):** Rate-limited production triage (`:recon_trace`, `:recon.bin_leak/1`, `:recon.scheduler_usage/1`, `:recon_alloc`) and zero-X11 terminal live dashboards.

### 5.1 Worked Formula `W5-F05` & `W7-F04` — BEAM Reduction-Preemption Wait & Exposure-Weighted Utilization

$$W_{\text{normal}} = N_{\text{ready}} \cdot \frac{\text{CONTEXT\_REDS}}{r}, \qquad W_{\text{with\_NIF}} = (N_{\text{ready}} - 1) \cdot \frac{\text{CONTEXT\_REDS}}{r} + T_{\text{NIF}}, \qquad U_{\text{BEAM}} = \frac{\sum_i \Delta\text{active}_i}{\sum_i \Delta\text{total}_i}$$

At `CONTEXT_REDS = 4000`, $r = 40{,}000\text{ red/ms}$ ($t_{\text{slice}} = 0.10\text{ ms}$), $N_{\text{ready}} = 20$ competing processes on one scheduler: pure Erlang worst-case wait is **`2.00 ms`**, whereas replacing **1** process with an unmarked `15.0 ms` NIF inflates wait for unrelated processes to **`16.90 ms` (`8.45×` inflation)**. Moving the NIF to `ERL_NIF_DIRTY_JOB_CPU_BOUND` restores normal scheduler wait to **`1.90 ms`**.

```python
# W5-F05 (BEAM NIF wait) + W7-F04 (exposure-weighted BEAM utilization) executable verification
import math
t_slice = 4000.0 / 40_000.0
w_norm, w_nif = 20 * t_slice, 19 * t_slice + 15.0
assert math.isclose(w_norm, 2.00, rel_tol=1e-9)
assert math.isclose(w_nif, 16.90, rel_tol=1e-9)
assert math.isclose(w_nif / w_norm, 8.45, rel_tol=1e-9)

# W7-F04: Equal exposure (0.65) vs unequal exposure (49/110 = 0.445455 vs erroneous 0.65)
assert math.isclose((40 + 90) / (100 + 100), 0.65)
assert math.isclose((40 + 9) / (100 + 10), 49.0 / 110.0)
assert math.isclose((40 / 100 + 9 / 10) / 2.0, 0.65)  # erroneous unweighted average!
```

---

## 6. Cross-Ecosystem Comparison, Support Matrix & Epistemic Ledger

### 6.1 Managed Runtime Metrology Comparison (`W5`)

| Dimension | JVM (`Java 21–27`, Kotlin, Scala) | `.NET` (`8–11`, C#/CLR) | Go (`1.23–1.27`) | BEAM (`OTP 27–29`, Elixir) |
| :--- | :--- | :--- | :--- | :--- |
| **Compilation / Warmup** | Multi-tier `C1→C2/Graal`, `OSR`; Leyden AOT / `CRaC` / GraalVM Native Image | Tiered RyuJIT + **Dynamic PGO** (default `.NET 8+`); `R2R` / `NativeAOT` | Static AOT (`gc`); zero JIT warmup; `-gcflags='-m'` escape analysis | Load-time native JIT (`BeamAsm`); zero multi-tier deopt |
| **GC & 2025–2026 Default** | `G1` (def.), `Gen ZGC` (`JEP 490`), `Gen Shenandoah` (`JEP 521`), `JEP 519` `8 B` headers | Workstation vs Server GC + **`DATAS`** (def. `.NET 9+`, disabled by `GCHeapCount`) | Concurrent mark-sweep; `GOGC`/`GOMEMLIMIT`; **Green Tea GC default Go 1.26–1.27** (`8 KiB` spans) | Per-process isolated heaps + off-heap refc binaries (`> 64 B`) |
| **Linux `THP` Policy** | `madvise` + `defrag=defer` (`-XX:+UseTransparentHugePages`) | `madvise` + `defrag=defer` (Server GC `> 4 GiB`) | `madvise` + `defrag=defer` + **`mTHP` (`16/64 KiB`)** for Green Tea | Standard host policy (`never` if minimizing fork/RSS variance) |
| **Microbenchmark** | `JMH 1.37` (`W5-T01`), `kotlinx-benchmark` / `sbt-jmh` (`W5-T08`) | `BenchmarkDotNet v0.15.8` (`W5-T09`) + `Perfolizer` (`W3-T09`) | `testing.B` (`for b.Loop()` Go 1.26+) + `benchstat` (`W5-T13`) | `Benchee 1.5.1` (`W5-T17`) |
| **Prod Profiler** | `async-profiler v4.6` (`ctimer` KVM-safe, `W5-T02`), `JFR` (`JEP 509/518`, `W5-T03`) | `dotnet-trace`/`counters` (`W5-T10`), `PerfView v4.0.2` (`W5-T11`) | `pprof` (`W5-T14`), `FlightRecorder` (`W5-T15`), `fgprof` (`W5-T16`) | `BeamAsm +JPperf`, `tprof` (`W5-T18`), `:recon`/`observer_cli` (`W5-T19`) |
| **#1 Production Trap** | Safepoint bias, `TTSP` (GC + non-GC), `32 GiB` Compressed OOPs cliff, JNI Virtual Thread pinning | `GCHeapCount` disabling `DATAS`, `LOH >= 85 KB`, `TieredCompilation=0`, BDN macOS/Linux walls | `GOMEMLIMIT` `50%` CPU limiter thrash (`W5-F02`), Go `< 1.25` cgroup `GOMAXPROCS` | `> 64 B` `sub_binary` leaks, `persistent_term` writes, `> 1 ms` non-dirty NIFs, unweighted sched avg |

### 6.2 Reconciled 7-Column OS / VM / HW Support Matrix (`W5`)

| Canonical Tool (`ID`) | Linux Bare-Metal | Linux Cloud/KVM VM | Containers/K8s | macOS (Apple Silicon) | Windows | Mobile (iOS/Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`JMH 1.37`** (`W5-T01`) | `FULL` | `PARTIAL(-prof perfasm needs vPMU/perf)` | `PARTIAL(-prof perfasm needs perf caps)` | `PARTIAL(-prof dtraceasm needs SIP/root; core native)` | `PARTIAL(-prof xperfasm via ETW; core native)` | `UNSUPPORTED(JVM bytecode harness; use Jetpack W8)` | `UNSUPPORTED(no HotSpot JVM in browser)` |
| **`async-profiler v4.6`** (`W5-T02`) | `FULL` | `PARTIAL(ctimer/itimer fallback if vPMU blocked)` | `PARTIAL(ctimer fallback without CAP_PERFMON; --proc host-scoped)` | `PARTIAL(wall/alloc/nativemem/itimer; no Linux perf_events)` | `UNSUPPORTED(Linux/macOS HotSpot only; use JFR)` | `UNSUPPORTED(HotSpot-specific; use simpleperf/Perfetto)` | `UNSUPPORTED(no HotSpot JVM in browser)` |
| **`JFR`** (`W5-T03`) | `FULL` | `FULL` | `FULL` | `PARTIAL(JEP 509 CPU-time profiler Linux-only; core JFR native)` | `PARTIAL(JEP 509 CPU-time profiler Linux-only; core JFR native)` | `UNSUPPORTED(Android ART lacks HotSpot JFR)` | `UNSUPPORTED(no HotSpot JVM in browser)` |
| **`BenchmarkDotNet v0.15.8`** (`W5-T09`) | `PARTIAL(core + Memory/CoreCLR Disasm native; [HardwareCounters] Windows-only ETW)` | `PARTIAL(core + Memory/Disasm [ptrace-gated]; [HardwareCounters] Windows-only ETW)` | `PARTIAL(core + Memory/Disasm [ptrace-gated]; [HardwareCounters] Windows-only ETW)` | `PARTIAL(core + Memory native; CoreCLR DisassemblyDiagnoser rejects macOS & [HardwareCounters] Windows-only)` | `FULL` | `PARTIAL(Android/iOS harness via host driver)` | `PARTIAL(Wasm job via Node/V8)` |
| **`dotnet/diagnostics`** (`W5-T10`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `HOST-ONLY(via dotnet-dsrouter IPC bridge)` | `UNSUPPORTED(no EventPipe socket in browser)` |
| **`PerfView v4.0.2`** (`W5-T11`) | `HOST-ONLY(analyze Linux .nettrace/perf.data on Windows)` | `HOST-ONLY(analyze .nettrace on Windows)` | `HOST-ONLY(analyze .nettrace on Windows)` | `HOST-ONLY(analyze .nettrace on Windows)` | `FULL` | `HOST-ONLY(analyze forwarded traces on Windows)` | `UNSUPPORTED(Windows .NET desktop analyzer)` |
| **`testing.B` / `benchstat`** (`W5-T13`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(cross-compiled via go_android_exec)` | `PARTIAL(GOOS=js/wasip1 via Node/Wasmtime)` |
| **`runtime/pprof` & `pprof`** (`W5-T14`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(lower Windows CPU timer precision vs SIGPROF)` | `PARTIAL(net/http/pprof export)` | `PARTIAL(heap/alloc profiles only; GOOS=js/wasip1 OS CPU sampling hooks empty / no SIGPROF)` |
| **`go tool trace` / `FlightRecorder`** (`W5-T15`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(trace export + host go tool trace)` | `UNSUPPORTED(browser Wasm trace UI external)` |
| **`tprof` / `msacc` / `+JPperf`** (`W5-T18`) | `FULL` | `PARTIAL(+JPperf subject to KVM vPMU; tprof/msacc native)` | `PARTIAL(+JPperf needs CAP_PERFMON; tprof/msacc native)` | `PARTIAL(tprof/msacc/Observer native; +JPperf Linux-only)` | `PARTIAL(tprof/msacc/Observer native; +JPperf Linux-only)` | `UNSUPPORTED(BEAM not standard on mobile)` | `UNSUPPORTED(BEAM not native in browser)` |

### 6.3 Preserved `[UNVERIFIED — MEMORY]` Epistemic Index (`2` Workload-Dependent Overhead Ranges)

1. **`W5-M09` (`.NET` `GCVerbose` EventPipe overhead ceiling):** Exact `%` overhead ceiling of `GCVerbose` EventPipe tracing on high-allocation `.NET` Server GC workloads scales with allocation rate and has no universal published constant (`[UNVERIFIED — MEMORY]`).
2. **`W5-M12` (Erlang/OTP `msacc` overhead ceiling):** Exact `%` overhead ceiling of `msacc` microstate accounting on saturated multi-scheduler BEAM nodes scales with scheduler state-transition frequency and has no universal published constant (`[UNVERIFIED — MEMORY]`).

---

## 7. Cross-Links

- **Up & Foundations:** [Index](../index.md) · [Measurable Dimensions Matrix](../01-measurable-dimensions-matrix.md) · [Silicon, Binary & Compiler](../02-silicon-binary-compiler-formal.md) · [Memory, OS, I/O & Network (THP/cgroups/unwinding)](../04-memory-caches-os-io-network-energy.md) · [Scientific Methodology & Statistics (Warmup/Holm/TOST)](../05-scientific-methodology-and-statistics.md)
- **Sibling Language Pages:** [Systems & Portable Compilation Languages](./systems.md) · [Dynamic & Scripting Languages](./dynamic-scripting.md)
- **Downstream Frameworks & Blueprints:** [Backend, Distributed & Edge](../07-frameworks/backend-distributed-edge.md) · [Databases, Storage & Data](../07-frameworks/databases-storage-data.md) · [Databases & Distributed Blueprint](../08-e2e-app-blueprints/databases-distributed.md)
- **Reference Registers:** [Master OSS Tools Catalog](../09-oss-tools-catalog.md) · [Industrial Case Studies (.NET Sheriffing)](../10-industrial-case-studies-and-agentic-perf.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md) · [Verification Ledger](../12-verification-ledger-and-cross-model-protocol.md)
