# 02 — CPU Silicon, Microarchitecture, Binary, Compiler, Formal Bounds & Embedded RTOS

[← Wiki Index](./index.md) | [Previous: 01 Measurable Dimensions Matrix](./01-measurable-dimensions-matrix.md) | [Next: 03 GPU, NPU, Graphics & AI](./03-gpu-npu-graphics-ai.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

> **Quick Navigation & Key Takeaways**
> - **Serialized Timestamps & `RDTSCP`:** Per Intel SDM Vol. 2, `RDTSCP` waits for prior loads/instructions but **not** global store visibility — use **`MFENCE; RDTSCP; LFENCE`** (never `SFENCE`) when store visibility matters, and pin threads because equal start/end `IA32_TSC_AUX` misses A→B→A migrations.
> - **PMU Multiplexing, Top-Down & `CARM`:** Pin ratio events in one `perf` group, treat `t_running == 0` as `unavailable` (never `0`), use vendor-specific trees (Intel `TMAM` + `intel/perfmon`, AMD `uProf 6.0` Guide `57368`, Arm Spec `109542/02` Stage 1/2 via `topdown-tool v1.0.0`), and report `MLP` in `transaction·cycles` with explicit all-cycle vs busy-cycle denominators.
> - **Binary Layout & Unwinding:** `LLD` `--shuffle-sections` / `--randomize-section-padding` exist **only in ELF `ld.lld`** (`llvmorg-23.1.7`; absent in Mach-O/COFF); mainline `torvalds/linux` (`v6.17`–`v7.4-rc6`) merges deferred **FP** unwinding (`UNWIND_USER_TYPE_FP`) only, while `OTel eBPF Profiler` unwinds FP-less ELF binaries via `.eh_frame`.
> - **Constant-Time & Static/DBI Provenance:** Active **`binsec/binsec 0.11.3`** (`2026-08-26`, `LGPL-2.1`) integrates `checkct`/`relse`; `tls-attacker/RTLF`, `tls-attacker/SILENT` (Springer LNCS DOI `10.1007/978-3-032-38692-2_1`), and `binsec/rel_bench` ship **no root `LICENSE` file**; `DynamoRIO` (`LGPL-2.1`/`drsyms` `LGPL-3.0`) and `rr` (`GPL-2.0` `zen-pmu-workaround`) carry mixed-license subtrees.
> - **Sections:** [1. CPU Silicon & Hardware PMU](#1-cpu-silicon--hardware-pmu-metrology) · [2. 14 CPU µarch Hazards](#2-all-14-critical-cpu-microarchitectural-hazards) · [3. Binary Anatomy, Layout & FDO](#3-binary-anatomy-layout-bias--feedback-directed-optimization-l2-binarycompiler) · [4. Static Analyzers & DBI](#4-static-analyzers-dbi-simulators--compiler-barriers) · [5. Formal Bounds & Constant-Time](#5-formal-resource-bounds-complexity-fuzzing-constant-time--security-mitigations) · [6. Embedded Cortex-M](#6-embedded--bare-metal-mcu--rtos-profiling-arm-cortex-m-no_std) · [7. Support Matrices](#7-support-matrices--selection-guide)

---

> **Scope & Architectural Layers:** `L1-Silicon/HW` (CPU PMU, hardware tracing, `TMAM`/Arm `109542/02`/AMD `uProf 6.0`, Roofline/`CARM`, `14` microarchitectural hazards, hardware security mitigations, embedded Cortex-M CoreSight) and `L2-Binary/Compiler` (ELF/Mach-O/PE layout, `DT_RELR`, `-fno-plt`, Layout Bias, `PGO`/`LTO`/`BOLT`/`Propeller`, deferred `unwind_user`/`.eh_frame`, static throughput analyzers, `DBI`/simulators, `WCET`/`AARA`, complexity fuzzing, and constant-time verification). Primary canonical cards: `W1-M01`–`W1-M07`, `W1-M16`–`W1-M18`, `W1-T01`–`W1-T04`, `W1-T14`–`W1-T22`, `W1-P01`–`W1-P02`, `W1-P06`–`W1-P18`, `W1-A01`–`W1-A06`, `W1-A11`–`W1-A15`, `W1-F01`, `W1-F03`, `W1-F05` (with GPU/NPU/TPU/WebGPU silicon covered in [03-gpu-npu-graphics-ai.md](./03-gpu-npu-graphics-ai.md)).

---

## 1. CPU Silicon & Hardware PMU Metrology

Wall-clock timings conflate retired instructions, out-of-order (`OoO`) pipeline stalls, dynamic frequency scaling (`DVFS`/turbo), hypervisor steal time, and hidden binary layout bias. Hardware-grounded CPU attribution rests on serialized ISA timers, hardware performance monitoring units (`PMU`), and analytical bottleneck models.

### 1.1 Serialized Timestamps & Core-Cycle Attribution (`W1-M01`, `W1-M02`, `W1-A01`)

| Mechanism | Canonical ISA Sequence | Physical Meaning | Key Trap & Mandatory Guard |
| :--- | :--- | :--- | :--- |
| **x86-64 Entry/Exit Bracket (`W1-M01`)** | Entry: `LFENCE; RDTSC; LFENCE` (or `CPUID; RDTSC`)<br>Exit: `RDTSCP; LFENCE` *(or **`MFENCE; RDTSCP; LFENCE`** when prior store global visibility is required)* | Wall-clock elapsed time $\Delta t = (\text{TSC}_{\text{end}} - \text{TSC}_{\text{start}})/f_{\text{ref}}$ | Bare `RDTSC` reorders across `OoO` windows. Per **Intel 64 and IA-32 SDM Vol. 2 (`RDTSCP`)**, `RDTSCP` waits until all previous instructions have executed and all previous **loads** are globally visible, **but does NOT wait for previous stores to be globally visible** — insert **`MFENCE; RDTSCP`** (NEVER `SFENCE`, which only orders stores relative to later stores) when global store visibility matters, plus trailing `LFENCE` to stop subsequent speculation. Equal start/end `IA32_TSC_AUX` (`ECX`) **cannot rule out an A→B→A round-trip migration** mid-interval; pin threads with `sched_setaffinity` and verify zero migrations/context switches. |
| **ARMv8 / AArch64 (`W1-M01`)** | `ISB; MRS Xn, CNTVCT_EL0; ISB` | Fixed virtual counter scaled by `CNTFRQ_EL0` | `CNTVCT_EL0` resolution varies by SoC (e.g., Apple Silicon `24 MHz` = `41.67 ns` tick); cannot resolve sub-tick kernels without loop batching. |
| **Core Cycles & Effective Frequency (`W1-M02`)** | `CPU_CLK_UNHALTED.THREAD` & `APERF`/`MPERF` | Effective clock $f_{\text{eff}} = f_{\text{base}} \cdot \frac{\Delta\text{APERF}}{\Delta\text{MPERF}}$ | **Invariant TSC ≠ core clock cycles (`W1-A01`).** Invariant TSC runs at fixed nominal reference frequency even during turbo boost or thermal throttling; reading `APERF`/`MPERF` MSRs requires privileged access and is typically hidden in KVM cloud guests. |

> **Overhead Epistemic Note (`W1-M01`):** A serialized `RDTSC` bracket costs roughly `~20–40` cycles on modern x86-64 (`CPUID` adds `~100–250` cycles) `[UNVERIFIED — MEMORY]` — exact latency is microarchitecture-dependent; consult `uops.info` (`W1-T16`) and Intel White Paper `324264-001` (Paoloni 2010) for target silicon.

### 1.2 `perf_event_open(2)`, Precise Sampling & Hardware Control-Flow Traces (`W1-M03`, `W1-M06`, `W1-A02`)

Linux `perf` (`W1-T01`, `GPL-2.0-only`, canonical owner aliasing `W2-T11`; paired with `andikleen/pmu-tools` `toplev`/`ocperf` `GPL-2.0-only` + `jevents` `BSD-3-Clause`) interfaces with hardware counters through `perf_event_open(2)`:

1. **`precise_ip` (`0..3`) vs Intel `PDist` (`W1-A02`):**
   - `0` = arbitrary interrupt skid; `1` (`:p`) = constant skid; `2` (`:pp`) = requested zero skid; `3` (`:ppp`) = mandatory zero skid (`PEBS`).
   - **Critical Disambiguation (`D13`):** `precise_ip=3` zeroes IP skid so samples land on the triggering instruction, **but does NOT remove sampling shadow/selection bias** across instructions. Unbiased statistical distribution requires Intel **`PDist`** (Precise Distribution of Instructions Retired).
2. **AMD `IBS` Dual-Unit Semantics (`W1-M06`, `W1-A02`):**
   - AMD Instruction-Based Sampling (`IBS`) comprises **two completely independent hardware units**: **`ibs_fetch`** (frontend fetch, `L1i`/`iTLB` misses) and **`ibs_op`** (execution/memory pipeline).
   - **`ibs_op` tags a µop at dispatch and emits NO record if that µop is aborted/squashed** — it does *not* trace an instruction continuously from fetch to retirement. Never merge `ibs_fetch` and `ibs_op` into one stream, and never interpret missing `ibs_op` samples on mispredicted paths as zero-cost code.
3. **ARM `SPE`, `BRBE`, RISC-V `CTR`, Intel `PT`, Apple Processor Trace & Hybrid CPUs (`W1-M06`, `W1-M07`, `W1-M13`):**
   - **Intel `LBR`** (`16–32` branch stack depth), **Armv9.2 `BRBE`** (Linux `6.17+`, AWS Graviton4 Neoverse V2 with `SVE2` & `ARM SPE` `AUX` records), and **RISC-V `CTR`** (`16–256` entries) capture low-overhead (`< 1%`) branch stacks for `AutoFDO`/`BOLT`.
   - **Intel `PT`** (`TNT`/`TIP`/`CYC` packets), **ARM CoreSight `ETM`** (`OpenCSD`), and **`Xcode 16.3+` Apple Processor Trace** (hardware branch/control-flow tracing on supported Apple Silicon) capture full control-flow traces at `~2–5%` execution overhead plus high ring-buffer bandwidth.
   - **Heterogeneous CPUs:** Intel Arrow Lake exposes separate `cpu_core` and `cpu_atom` PMUs (Granite Rapids adds server `AMX`); Apple Silicon `M1`–`M4` exposes separate P-core and E-core `kpc`/`kperf` counters (`/usr/share/kpep/as4.plist`). Never average P-core and E-core `IPC` or cache misses into a single figure (`W1-M13`).
4. **PMU Multiplexing, `t_running == 0` Guard & `Tintin` (`W1-M03`, `W1-P06`, `W1-F03`):**
   - Physical programmable PMCs are scarce (`4–8` per SMT logical thread on x86-64). Exceeding them triggers silent time multiplexing (`perf_event_mux_interval_ms`, default `1 ms`), where Linux linearly scales $\hat{C}_{\text{lin}} = C_{\text{raw}} \cdot (t_{\text{enabled}}/t_{\text{running}})$.
   - **Mandatory `t_running == 0` Contract:** When `t_running == 0`, the counter was never scheduled on hardware — record the scaled value as **`unavailable` (`None`)**, NEVER divide-by-zero or coerce to `0` (enforcing the Missing-vs-Zero axiom from [01-measurable-dimensions-matrix.md](./01-measurable-dimensions-matrix.md)).
   - **Compatible-History Ambiguity:** Even when `t_running > 0`, `120` observed events across `60` of `100 ms` yield $\hat{C}_{\text{lin}} = 200$, yet two unobserved-gap histories consistent with the exact same observation have true totals `120` (zero events while off) and `240` (`3×` rate while off).
   - **`Tintin` (Li et al., USENIX OSDI 2025, `W1-P06`)** proves uniform linear scaling suffers `> 100%` error on bursty workloads; always pin ratio numerator/denominator events in the same `perf_event_open` group (`{ev1,ev2}`) so $f_{\text{mux}} = 100\%$, or bound/interpolate unmonitored gaps $[b_1, a_2]$ via continuous rate interpolation (`W1-F03`).

#### `W1-F03` — PMU Multiplexing Distortion, `t_running == 0` Guard & `Tintin` Rate Interpolation

$$\hat{C}_{\text{lin}} = \begin{cases} C_{\text{raw}} \cdot \frac{t_{\text{enabled}}}{t_{\text{running}}} & t_{\text{running}} > 0 \\ \text{unavailable} & t_{\text{running}} = 0 \end{cases}, \qquad C_{\text{true}} \in \big[C_{\text{raw}} + r_{\min} t_{\text{off}},\; C_{\text{raw}} + r_{\max} t_{\text{off}}\big], \qquad \Delta\hat{x}_{\text{Tintin}} = \int_{b_1}^{a_2} r(t)\,dt$$

On a `1.0 s` workload (`0.20 s` burst at $500 \times 10^6\text{ ev/s}$ + `0.80 s` steady at $50 \times 10^6\text{ ev/s}$, true $C_{\text{true}} = 140 \times 10^6$) multiplexed at `25%` coverage ($t_{\text{running}} = 0.25\text{ s}$):
- **Slice A** `[0, 0.25 s]`: $\hat{C}_{\text{lin}} = 410.0 \times 10^6$ (**`+192.86%` error**).
- **Slice B** `[0.30, 0.55 s]`: $\hat{C}_{\text{lin}} = 50.0 \times 10^6$ (**`-64.29%` error**), deterministic envelope $[50.0 \times 10^6,\; 387.5 \times 10^6]$.
- **`Tintin` linear rate interpolation** between $I_1 = [0.0, 0.2\text{ s}]$ ($500\text{M/s}$) and $I_2 = [0.5, 0.7\text{ s}]$ ($50\text{M/s}$) estimates $\Delta\hat{x}_{\text{Tintin}} = 82.5 \times 10^6$ across the gap `[0.2, 0.5 s]`.
- **Unscheduled Guard & Compatible Histories:** `scale_pmu(0, 100, 0) is None`; `scale_pmu(120, 100, 60) == 200.0` is compatible with true totals `120` and `240`.

```python
# W1-F03 executable verification (Python 3 stdlib)
import math

def scale_pmu(c_raw: float, t_enabled: float, t_running: float) -> float | None:
    return c_raw * (t_enabled / t_running) if t_running > 0.0 else None

assert scale_pmu(0, 100.0, 0.0) is None
assert math.isclose(scale_pmu(120, 100.0, 60.0), 200.0, rel_tol=1e-12)

t_enabled, t_running = 1.0, 0.25
t_off = t_enabled - t_running
r_burst, r_steady = 500e6, 50e6
c_true = 0.20 * r_burst + 0.80 * r_steady

c_scaled_a = scale_pmu(0.20 * r_burst + 0.05 * r_steady, t_enabled, t_running)
c_scaled_b = scale_pmu(0.25 * r_steady, t_enabled, t_running)
c_min_b = 0.25 * r_steady + r_steady * t_off
c_max_b = 0.25 * r_steady + r_burst * t_off

# Tintin linear rate interpolation across gap [b1, a2]
a1, b1, r1 = 0.0, 0.2, 500e6
a2, b2, r2 = 0.5, 0.7, 50e6
m1, m2 = 0.5 * (a1 + b1), 0.5 * (a2 + b2)
slope = (r2 - r1) / (m2 - m1)
gap_est = 0.5 * ((r1 + slope * (b1 - m1)) + (r1 + slope * (a2 - m1))) * (a2 - b1)

assert math.isclose(c_true, 140e6, rel_tol=1e-9)
assert math.isclose((c_scaled_a - c_true) / c_true, 270.0 / 140.0, rel_tol=1e-9)
assert math.isclose((c_scaled_b - c_true) / c_true, -90.0 / 140.0, rel_tol=1e-9)
assert math.isclose(c_min_b, 50e6, rel_tol=1e-9) and math.isclose(c_max_b, 387.5e6, rel_tol=1e-9)
assert math.isclose(gap_est, 82.5e6, rel_tol=1e-9)
```

### 1.3 `instructions:u` Non-Determinism, Zen 5 Errata & KVM vPMU Ceilings (`W1-P07`, `W1-A04`, `W1-A05`)

- **Weaver, Terpstra & Moore (IEEE ISPASS 2013, `10.1109/ISPASS.2013.6557172`, `W1-P07`):** Hardware `instructions:u` total counts exhibit non-deterministic **overcounting** from `iret`, interrupted `rep movsb`, page faults, and hardware errata — distinct from sampling `skid`, with **no universal `0.1–1%` error bound**.
- **AMD Zen 5 Turin Silicon Counterexample (`W1-P07`):** AMD Family 1Ah Models 00h–0Fh Revision Guide `58251` (Rev 1.10, Mar 2025) documents erratum **`1583`** (`PMCx18E` overcounts L1 ICache) and erratum **`1587`** (`PMCx188` undercounts `IBS Fetch`).
- **Empirical Gate Tolerances:** Calibrate tolerances per `(CPU stepping, kernel, workload)` via A/A runs ([05-scientific-methodology-and-statistics.md](./05-scientific-methodology-and-statistics.md)):
  - Deterministic Valgrind `Callgrind` `Ir` (`W1-T18`): **`±0.05%–0.1%`**
  - Bare-metal `perf stat instructions:u` (after filtering Zen 5 errata `1583`/`1587`): **`±0.5%–1.0%`**
  - Restricted KVM cloud guests (e.g., Hetzner CCX53 EPYC-Milan exposing only `7` basic vPMU events, `perf_event_paranoid=4`, `kvm-clock`, `0` `thermal_zone*`, zero `PEBS`/`IBS`/`LBR`/`PT`/`RAPL`/`topdown`): **`±1.5%–2.5%`**.
- **3-Tier Restricted KVM Fallback Rule (`W1-A05`):** When cloud KVM masks advanced PMUs: (a) replace `perf c2c` false-sharing detection with `Valgrind Cachegrind` / `DynamoRIO drcachesim` + `pahole` + `128 B` alignment; (b) replace `LBR` unwinding with `-fno-omit-frame-pointer` (paired with Linux `6.17`/`6.19` deferred `UNWIND_USER_TYPE_FP`) or eBPF `.eh_frame` unwinding; (c) marginalize ELF layout bias with link-time `ld.lld --shuffle-sections` (zero PMU dependency).

### 1.4 Vendor Top-Down Analysis (`Intel TMA`, `AMD uProf 6.0`, `Arm 109542/02`) & Roofline / `CARM` (`W1-M04`, `W1-M05`, `W1-P01`, `W1-P02`, `W1-A03`, `W1-A06`)

**Intel `TMAM` / `TMA` (Yasin, IEEE ISPASS 2014, `10.1109/ISPASS.2014.6844459`, `W1-P01`):** Classifies pipeline allocation slots of an Intel core of width $W$ (`4` Skylake, `5` Ice Lake, `6` Golden Cove) mutually exclusively into 4 Level-1 pillars summing to `100%`, with model-specific formulas authored in **`intel/perfmon`** JSON descriptors:

$$\text{Total Slots (per logical thread)} = W \times \text{CPU\_CLK\_UNHALTED.THREAD} \quad \text{(or fixed counter \texttt{TOPDOWN.SLOTS} / \texttt{IA32\_FIXED\_CTR3} on Ice Lake+)}$$

1. **`Retiring`** — Useful retired µops; includes **`Microcode Sequencer`**, under which **Yasin (2014) classifies floating-point subnormal `FP Assists`** (NOT under `Bad Speculation`, despite the pipeline flush — mandatory non-regression invariant `W1-A03`). High `Retiring%` can still mask unvectorized scalar loops or heavy microcode.
2. **`Bad Speculation`** — `Branch Mispredicts` + `Machine Clears` (memory ordering nukes, self-modifying code — excluding `FP Assists`).
3. **`Frontend Bound`** — `Fetch Latency` (`ICache`, `iTLB`, branch resteers, `LCP`, `DSB` switches) + `Fetch Bandwidth` (`MITE`, `DSB`, `LSD`).
4. **`Backend Bound`** — `Memory Bound` (L1/L2/L3/DRAM/Store) + `Core Bound` (execution port saturation, divider, dependency chains).

> **Vendor Top-Down Portability & SMT Guard (`W1-A03`):**
> - **SMT Double-Counting Trap:** **Never naively sum** `Total Slots` of two sibling SMT threads on one physical core (double-counts shared pipeline slots). Read `TOPDOWN.SLOTS` (`IA32_FIXED_CTR3`) on Ice Lake+ or run `nosmt`.
> - **AMD Zen 4/5/6 (`AMD uProf 6.0`, User Guide `57368`, `2026-11-05`):** Use **`AMDuProfPcm -m pipeline_util`** (tracking AMD's own pipeline utilization tree and explicit **`SMT Contention`** metrics) rather than projecting Intel `TMA` formulas onto AMD silicon.
> - **Arm Neoverse / Graviton4 (`Arm Spec 109542` Issue `02`):** Arm defines a **2-stage methodology (`Stage 1` top-down metrics + `Stage 2` microarchitecture events)** distinct from Intel's 4-level TMA. Collect via **`Arm Telemetry Solution` `topdown-tool v1.0.0`** (`W1-T02`, umbrella release **`2026.09`**, commit `ea533b7...`, `Apache-2.0` core; **license caution:** the bundled `STREAM` microbenchmark carries a separate publication-restricted license).
> - **Cross-Vendor Instrumentation:** Use **`LIKWID`** (`W1-T03`, `GPL-3.0-or-later`, `v5.4.1`/`v5.5.2`) for topology/pinning/Roofline calibration, and **`PAPI 7.2.0`** (`W1-T04`, `BSD-3-Clause`, `2025-06-26`, adding `topdown` and `rocp_sdk`) for in-process counter instrumentation.

**Roofline, `CARM` & `MLP` Dimensional Hygiene (`W1-M05`, `W1-P02`, `W1-A06`, `W1-F01`):**
Williams, Waterman & Patterson (*CACM* 2009, `10.1145/1498765.1498785`) bound attainable throughput $P_{\max}(I) = \min(\Pi_{\text{peak}}, \beta \cdot I)$ with Ridge Point $I^* = \Pi_{\text{peak}}/\beta$ (DRAM traffic abscissa). `CARM` (Ilic, Pratas & Sousa, *IEEE CAL* 2014, `10.1109/L-CA.2013.6`) expresses intensity $I$ relative to core↔L1 bytes with slopes $\beta_{\text{L1}}, \beta_{\text{L2}}, \beta_{\text{L3}}, \beta_{\text{DRAM}}$. **Latency-Ceiling Trap (`W1-A06`):** A point far below the Roofline ceiling is *not* automatically missing SIMD vectorization — pointer-chasing with memory-level parallelism $\text{MLP} = 1$ caps DRAM throughput to $\beta_{\text{lat}} = (\text{MLP} \times \text{CL})/L_{\text{DRAM}}$.

**Exact `MLP` Units & Denominator Hygiene (`W1-M10`):** Integrating the count of outstanding memory transactions over elapsed cycles yields **`transaction·cycles`** (an occupancy integral, NOT a dimensionless count). Dividing by included cycles gives mean outstanding transactions — and **all elapsed cycles vs busy cycles yield distinct averages** (e.g., an occupancy trace `[0, 0, 1, 1, 1, 1, 3, 3, 3, 3]` integrates to **`16 transaction·cycles`**, yielding **`1.6`** outstanding transactions across all `10` elapsed cycles vs **`2.0`** across the `8` busy cycles). Always declare whether idle cycles are included in the denominator and verify alignment with Little's Law (`N × bytes/txn ÷ avg_s/txn`).

#### `W1-F01` — CPU `CARM` Ridge Points, `MLP = 1` Pointer-Chasing Ceiling & `MLP` Denominator Split

$$I^*_L = \frac{\Pi_{\text{peak}}}{\beta_L}, \qquad P_{\max,L}(I) = \min\big(\Pi_{\text{peak}},\; \beta_L \cdot I\big), \qquad \beta_{\text{lat}} = \frac{\text{MLP} \times \text{CL}}{L_{\text{DRAM}}}, \qquad \overline{\text{MLP}} = \frac{\sum_t O_t}{T_{\text{denom}}}$$

For a single core with FP64 peak $\Pi_{\text{peak}} = 96.0\text{ GFLOP/s}$, $\beta_{\text{L1/L2/L3/DRAM}} = 384/192/96/32\text{ GB/s}$, kernel $I = 1.5\text{ FLOP/B}$, and pointer chasing ($\text{MLP}=1$, $\text{CL}=64\text{ B}$, $L_{\text{DRAM}}=80\text{ ns}$): ridge points are $I^*_{\text{L1/L2/L3/DRAM}} = 0.25/0.50/1.00/3.00\text{ FLOP/B}$; $P_{\max,\text{DRAM}}(1.5) = 48.0\text{ GFLOP/s}$ (`50%` peak, memory-bound) vs $P_{\max,\text{L2}}(1.5) = 96.0\text{ GFLOP/s}$ (compute-bound); **`MLP = 1` stalls at $\beta_{\text{lat}} = 0.8\text{ GB/s}$ (`2.5%` of DRAM peak)**; and on the 10-cycle occupancy trace `[0,0,1,1,1,1,3,3,3,3]`, integral = `16 transaction·cycles`, $\overline{\text{MLP}}_{\text{all}} = 1.6$ vs $\overline{\text{MLP}}_{\text{busy}} = 2.0$.

```python
# W1-F01 executable verification (Python 3 stdlib)
import math

peak_gflops = 96.0
bw_l1, bw_l2, bw_l3, bw_dram = 384.0, 192.0, 96.0, 32.0
ai_kernel = 1.5

ridge_l1, ridge_l2 = peak_gflops / bw_l1, peak_gflops / bw_l2
ridge_l3, ridge_dram = peak_gflops / bw_l3, peak_gflops / bw_dram
p_dram = min(peak_gflops, bw_dram * ai_kernel)
p_l2 = min(peak_gflops, bw_l2 * ai_kernel)
bw_lat_gbs = (1 * 64) / 80.0  # bytes / ns == GB/s

# MLP transaction*cycles integral: all elapsed cycles vs busy cycles
occ = [0, 0, 1, 1, 1, 1, 3, 3, 3, 3]
txn_cycles = sum(occ)
mlp_all = txn_cycles / len(occ)
mlp_busy = txn_cycles / sum(1 for x in occ if x > 0)

assert math.isclose(ridge_l1, 0.25) and math.isclose(ridge_l2, 0.50)
assert math.isclose(ridge_l3, 1.00) and math.isclose(ridge_dram, 3.00)
assert math.isclose(p_dram, 48.0) and math.isclose(p_l2, 96.0)
assert math.isclose(bw_lat_gbs, 0.8) and math.isclose(bw_lat_gbs / bw_dram, 0.025)
assert txn_cycles == 16 and math.isclose(mlp_all, 1.6) and math.isclose(mlp_busy, 2.0)
```

---

## 2. All 14 Critical CPU Microarchitectural Hazards

Every low-level native benchmark must audit these `14` microarchitectural hazards (`W1-M07`, `W1-A13`):

| # | Hazard | Mechanism & Performance Impact | PMU Counter & Concrete Mitigation |
| :-: | :--- | :--- | :--- |
| **1** | **`IPC` / `CPI` Illusion** | High `IPC` masks spin-wait loops, redundant scalar instructions, or bloated code paths. | Always cross-check wall time, retired `instructions`, and `TMAM` (`W1-M02`). |
| **2** | **`DSB` / `µop Cache` Thrashing** | `DSB` associativity overflow forces fallback to legacy `MITE` decoders. | `DSB2MITE_SWITCHES.PENALTY_CYCLES`; align hot blocks and moderate loop unrolling. |
| **3** | **Loop Stream Detector (`LSD`)** | Tight loops (`< ~64 µops`) lock inside `LSD`, powering down the frontend; adding 1 µop drops out of `LSD`. | `LSD.UOPS`; parameterize loop body size during microbenchmarks. |
| **4** | **`BTB` Aliasing** | Collisions on low branch-address bits trigger frontend branch resteers. | `BACLEARS.ANY`; marginalize via ELF `ld.lld --shuffle-sections` / padding (`W1-A11`). |
| **5** | **Store-to-Load Forwarding (`STLF`)** | Load not fully contained in a preceding queued store stalls `~10–15` cycles. | `LD_BLOCKS.STORE_FORWARD`; avoid mixed access widths (e.g., `2×u32` store → `u64` load). |
| **6** | **`4K` Aliasing** | Load/store virtual addresses matching on bits `0–11` (stride $k \times 4096\text{ B}$) trigger `~5`-cycle false conflict. | `LD_BLOCKS_PARTIAL.ADDRESS_ALIAS`; offset sibling arrays by `64 B`. |
| **7** | **Memory Disambiguation** | Mis-speculated store–load independence causes a full pipeline *machine clear*. | `MACHINE_CLEARS.MEMORY_ORDERING`; use `restrict` / Rust `&mut` `noalias`. |
| **8** | **Split Loads** | Load straddling a `64 B` cache line or `4 KiB` page halves throughput (`÷ 2`). | `MEM_INST_RETIRED.SPLIT_LOADS`; align structs and sweep input offsets `0..63`. |
| **9** | **Denormal / Subnormal Floats** | Microcoded `FP Assist` (`100–200+` cycles, `−10×` to `−100×`), classified under **`Retiring → Microcode Sequencer`**. | `FP_ASSIST.ANY`; test $10^{-310}$ (`f64`) inputs; enable `FTZ`/`DAZ` when numerically permissible. |
| **10** | **`AVX` Downclocking (`W1-M07`)** | Core (and SMT sibling) frequency drop under heavy SIMD — severe on Skylake-X, drastically reduced on Ice Lake+/Granite Rapids & AMD Zen 4/5. | `CORE_POWER.LVL{0,1,2}_TURBO_LICENSE`, `APERF/MPERF`; benchmark scalar interleaved; emit `vzeroupper`. |
| **11** | **Intel `JCC Erratum` (`SKX102`, `W1-A13`)** | Hardware defect on jumps crossing **`64 B`** lines; microcode workaround excludes **`32 B`** boundaries from `DSB` (`0–4%` typical, higher in microbenches). | Pass **`-mbranches-within-32B-boundaries`** (`as`/LLVM — **distinct from GCC `-falign-loops`**); inspect via `llvm-objdump -d`. |
| **12** | **`SMT` Contention** | Sibling logical threads contend for shared `L1`, `DSB`, `BTB`, `ROB`, and execution ports. | Measure both physically isolated (`nosmt`) **and** under controlled co-location. |
| **13** | **`DVFS` / Turbo / `C-states` / `RAPL`** | Thermal/power frequency drift and deep `C6` wake latency (tens of µs). | `performance` governor, `no_turbo=1`, thermal pre-soak, invalidate on throttling ([04-memory-caches-os-io-network-energy.md](./04-memory-caches-os-io-network-energy.md)). |
| **14** | **`Spectre` / `Meltdown` / `ITS` Mitigations** | `KPTI`, `Retpoline`, `eIBRS`, `LFENCE`, `Retbleed`, Linux `6.15/6.16` `ITS` (`CVE-2024-28956`) tax syscalls & indirect branches (heavily CPU-gen dependent). | Log `/sys/devices/system/cpu/vulnerabilities/*` in `HostIdentity`; batch syscalls (`W1-F05`). |

---

## 3. Binary Anatomy, Layout Bias & Feedback-Directed Optimization (`L2-Binary/Compiler`)

### 3.1 ELF/Mach-O/PE Code Locality, `-fno-plt` & `DT_RELR` (`W1-M16`, `W1-T15`, `W1-A13`)

- **Code Splitting & Fault-Around:** Group hot functions via `.text.hot`/`.text.unlikely`, call-graph clustering (`Pettis-Hansen`, `HFSort`/`C3` Ottoni & Maher CGO 2017 `10.1109/CGO.2017.7863743`, `ext-TSP` Newell & Pupyrev IEEE TC 2020 `10.1109/TC.2020.2982888`), and `--symbol-ordering-file` to defeat Linux's `64 KiB` fault-around window (Goodfetch cut touched `.text` pages `9.6 → 8.3 MiB`).
- **Exact Binary Mechanics (`W1-A13`, Disambiguation `D14`):**
  - **`-fno-plt`** eliminates the lazy PLT stub by emitting an **indirect call through the GOT** (`CALL *func@GOTPCREL(%rip)`) — **NOT a direct call**. Under `CET`/`IBT` or `Retpoline`, validate empirically on target silicon before enabling.
  - **`DT_RELR`** (`-Wl,--pack-dyn-relocs=relr` / `-z pack-relative-relocs`): each 64-bit ELF64 bitmap word encodes at most **`63`** consecutive relative relocation slots (1 tag bit distinguishes address vs bitmap; after an address word at offset `0`, bitmap word 0 spans byte offsets `8..504`, word 1 starts at `512`); size savings scale with relative relocation density.
  - **Hexadecimal Diffing:** Run `llvm-objdump -d` (prints raw instruction hex by default) to catch silent encoding inflation (`REX`, `disp32` vs `disp8`, `jne rel32` `6 B` vs `rel8` `2 B`, `VEX` vs `EVEX`, missing `vzeroupper`) that overflows `DSB`/`L1i` without altering source LOC.
- **Binary Size Tools & Archived Quarantine:** Use **`Google Bloaty`** (`W1-T15`, `Apache-2.0`, ELF/Mach-O/PE/Wasm), `cargo-bloat`/`cargo-llvm-lines`, `wasm-opt`, and `wasm-tools`.
  > **Quarantine Notice:** **`rustwasm/twiggy`** (redirected to `AlexEne/twiggy`) was **archived on `2026-03-14`** (`archived=true`, last push `2026-02-18`). Do **NOT** recommend `twiggy` as an active tool; use **`wasm-opt`**, **`bloaty`**, or **`wasm-tools`** for WebAssembly size attribution.

### 3.2 Binary Layout Bias (`Mytkowicz 2009`), `STABILIZER` & ELF-Only `LLD` Randomization (`W1-P08`, `W1-A11`)

- **Mytkowicz et al. (ACM ASPLOS 2009, `10.1145/1508244.1508275`, `W1-P08`):** Changing `envp` byte size or `.o` link order creates systematic microarchitectural bias invisible to fixed-layout confidence intervals: mean `envp` bias is **`1%`** (Core 2) and **`4%`** (Pentium 4); published `-O3`/`-O2` speedups span **`0.92–1.10`** (link order) and **`0.91–1.07`** (`envp`), with worst-case **`lbm`** swinging from **`+9%` true to `-12%` apparent** (`0.88–1.09`). *(Never quote exaggerated "15–40%" figures.)*
- **`STABILIZER` (Curtsinger & Berger, ACM ASPLOS 2013, `10.1145/2451116.2451141`):** Periodically randomized function, stack, and heap placement to convert bias into zero-mean random variance restoring the CLT — **frozen at LLVM 3.1**.
- **Modern CI Substitution & Strict ELF-Only Scope (`W1-A11`):** Disabling OS ASLR via `setarch -R` merely **freezes** hidden layout bias. Instead, link $K \ge 5$ distinct randomized binaries per commit (sized via Kalibera–Jones outermost-level budget/SE rules in [05-scientific-methodology-and-statistics.md](./05-scientific-methodology-and-statistics.md), using $K \ge 6$ paired blocks for $m=1$ or $K \ge 12$ for $m=100$ Holm when $\sigma_{\text{build}} > 0.5\%$):
  - **Strict ELF-Only Linker Scope (`llvmorg-23.1.7` `lld/{ELF,MachO,COFF}/Options.td`):** Both **`--shuffle-sections=<section-glob>=<seed>`** (seed `-1` reverses section order; seed `0` chooses a random seed) and **`--randomize-section-padding=<seed>`** exist **exclusively in ELF `ld.lld`** — they are **absent in `lld/MachO` and `lld/COFF`**. On macOS (Mach-O) and Windows (COFF), generate format-native randomized symbol order files (`-order_file` / `/ORDER`) rather than passing unsupported ELF flags.
  - **Rust (ELF Linux):** `RUSTFLAGS="-C link-arg=-fuse-ld=lld -C link-arg=-Wl,--shuffle-sections=*=SEED -C link-arg=-Wl,--pack-dyn-relocs=relr"` (plus `-C link-arg=-Wl,-z,relro,-z,now` for full RELRO).
  - **C/C++ (Clang on ELF Linux):** `-fuse-ld=lld -Wl,--shuffle-sections=*=SEED -Wl,--randomize-section-padding=SEED -Wl,--pack-dyn-relocs=relr -mbranches-within-32B-boundaries`.
  - **Zig (ELF Linux):** `-Doptimize=fast -fllvm` (`Zig 0.17+`; legacy `-Doptimize=ReleaseFast` on `<= 0.16` — LLVM backend required for `ld.lld` layout flags; self-hosted x86-64 targets Debug).

### 3.3 `PGO`, `LTO`, `BOLT`, `Propeller` & Deferred `unwind_user` vs `.eh_frame`/`SFrame` (`W1-T14`, `W1-P09`, `W1-A12`)

| Technique | Mechanism & Phase | Verified Results, Limits & 2026 Toolchain State |
| :--- | :--- | :--- |
| **`IR PGO` / Instrumented `CS-PGO`** | LLVM IR edge counters; **`Clang -fcs-profile-generate`** adds a 2nd **instrumented** pass after inlining (**distinct from `CSSPGO`**). | `20%–200%` instrumented training overhead; vulnerable to **Profile Overfitting** without mechanical train/test disjointness (`W1-A12`). |
| **`AutoFDO` / `CSSPGO`** | Production `< 1%` `PMU`/`LBR` sampling; **`CSSPGO`** (`llvm-profgen` + Meta **pseudo-probes**) is **sample-based**, NOT two-pass instrumented `-fcs-profile-generate`. | Sensitive to `skid` & debuginfo loss; mitigated across commits via **`Stale Profile Matching`** (ACM CC 2024, `10.1145/3640537.3641573`). |
| **`ThinLTO` / `Fat LTO`** | Parallel selective cross-module import (`Thin`) vs monolithic IR merge (`Fat`). | Balances link RAM/time against global devirtualization & cross-crate inlining (in Cargo, `lto = false` still enables thin local LTO, whereas `lto = "off"` disables it — see [06-languages/systems.md](./06-languages/systems.md)). |
| **`LLVM BOLT` (`W1-T14`, `W1-P09`)** | Post-link binary rewriter (`--emit-relocs`, `HFSort`/`ext-TSP`, Panchenko CGO 2019 `10.1109/CGO.2019.8661201`). | Up to **`7.0%`** (`8.0%` ext.) on LTO datacenter apps; **`20.4%`** on FDO+LTO GCC/Clang (`52.1%` without). **Late-2026 Milestone:** **`LLVM 23.1.0`** (`2026-08-26`, latest patch **`llvmorg-23.1.7`** `2026-12-02`, `Apache-2.0 WITH LLVM-exception`) landed **PR `#204475`** (closing `#201371`, static-PIE entry-point instrumentation). Earlier `LLVM 21` `BOLT` crashed static-PIE RELR binaries (`SIGSEGV`, `#90388`) and regressed non-PIE wall time by **`+19.3%` / `+14.9%`** when fed non-LBR `perf2bolt -nl` profiles (`100%` CFG flow-conservation error, `W1-A12`). |
| **`Propeller`** | `Basic Block Sections` + distributed relinking in `lld` (ASPLOS 2023 `10.1145/3575693.3575727`). | Far lower build-time RAM than monolithic `BOLT` at comparable basic-block locality. |
| **Deferred `unwind_user` (Linux `6.17`/`6.19`) vs `.eh_frame` & Out-of-Tree `SFrame`** | `torvalds/linux` `v6.17`–`v7.4-rc6` builds `kernel/unwind/{user,deferred}.o` with **`UNWIND_USER_TYPE_FP` only** (`task_work`, wired to `perf` in `6.19`, commit `c69993ecdd`). | **In-kernel `.sframe` parsing is NOT merged in mainline `torvalds/linux` as of `v7.4-rc6` (`2026-12-06`).** For FP-less AOT ELF binaries, `OTel eBPF Profiler` and `Parca` parse **`.eh_frame`** tables into eBPF maps; `.sframe` (`-Wa,--gsframe`) remains out-of-tree in the kernel, and JIT frames (HotSpot, V8, YJIT, RyuJIT) always require FP or runtime walkers ([04-memory-caches-os-io-network-energy.md](./04-memory-caches-os-io-network-energy.md)). |

---

## 4. Static Analyzers, DBI, Simulators & Compiler Barriers

### 4.1 Static Throughput Analyzers & Translation Validation (`W1-T14`, `W1-T16`, `W1-T17`, `W1-P10`, `W1-P11`)

| Tool | Repo, Version & Exact SPDX License | Scope & Published Accuracy | Operational Caution |
| :--- | :--- | :--- | :--- |
| **`uops.info` & `nanoBench` (`W1-T16`)** | `andreas-abel/nanoBench` (`AGPL-3.0-only`) | Empirical per-operand-pair latency, throughput & port usage for **Intel AND AMD Zen 4** (ASPLOS 2019 `10.1145/3297858.3304062`, ISPASS 2020 `10.1109/ISPASS48437.2020.00014`). | **`AGPL-3.0` caution (`D01`, `W1-A14`):** Do NOT confuse with `MIT` `martinus/nanobench` (`ankerl::nanobench`). Kernel module blocked on KVM. |
| **`uiCA` (`W1-T16`)** | `andreas-abel/uiCA` (`Slow-Maintenance`, last push `2024-01-14`, `AGPL-3.0-only`) | Highest-accuracy static basic-block simulator: **`0.38%–1.51%` MAPE** (ICS 2022, DOI **`10.1145/3524059.3532396`**). | **Intel x86-64 only** (Sandy Bridge → Rocket Lake); assumes L1 hits; `AGPL-3.0` offline dev use only. |
| **`llvm-mca` (`W1-T14`)** | `llvm/llvm-project` (`llvmorg-23.1.7`, `Apache-2.0 WITH LLVM-exception`) | Multi-architecture static pipeline simulator (x86, ARM64, RISC-V). | **`12%–28%` error** for `llvm-mca-10` on `BHive` `300,000+` real basic blocks (`9%–36%` across all analyzers, IISWC 2019 `10.1109/IISWC47752.2019.9042166`). |
| **`OSACA` (`W1-T17`)** | `RRZE-HPC/OSACA` (GitHub release `v0.4.0`, git tag **`v0.7.1`** `2025-09-08`, `AGPL-3.0-only`) | Static port pressure & loop-carried dependency (`LCD`) analysis on **Intel, AMD, AND ARM64**. | `AGPL-3.0` offline analysis only; install from tag `v0.7.1` / PyPI rather than stale GitHub Release `v0.4.0`. |
| **`Alive2` (`W1-T14`, `W1-P11`)** | `AliveToolkit/alive2` (`MIT`) | Bounded SMT translation validation of LLVM IR passes (`undef`/`poison` soundness, PLDI 2021 `10.1145/3453483.3454030`). | Validates LLVM IR transforms only, not backend lowering or hardware timing. |

### 4.2 Dynamic Binary Instrumentation (`DBI`), Simulators & Compiler Barriers (`W1-T18`–`W1-T20`, `W1-A14`)

- **`Valgrind` (`W1-T18`):** Relicensed to **`GPL-3.0-or-later`** starting in **`3.26.0` (`2025-10-24`)** (latest `3.28.0`, `2026-10`; public client-request headers BSD-style). `Callgrind` (`10×–50×` slowdown, VEX IR in-order model) provides bit-reproducible `Ir` instruction counts powering Rust `gungraun` inside noisy KVM CI runners. **Flag Trap (`D15`, `W1-A14`):** `Cachegrind` defaults to **`--cache-sim=no`** since `Valgrind 3.21.0` — pass `--cache-sim=yes` explicitly if cache-miss simulation is intended.
- **`DynamoRIO` & `QEMU TCG` (`W1-T19`):**
  - **`DynamoRIO`** stable **`release_11.3.0`** (beware GitHub Latest pointing to automated `cronbuild-11.92.20791`): **`BSD-3-Clause` core**, **`LGPL-2.1-only`** extensions (`drsyscall`, `drwrap`, `drutil`, Dr. Memory), **`LGPL-3.0`** static `elfutils` linking in Linux `drsyms`, plus `libelftc` BSD notice. `drcachesim` simulates memory/cache traces on x86/ARM64/RISC-V.
  - **`QEMU`** **`11.1.4`** (`2026-11-28`) / `11.2.0-rc3` (`GPL-2.0-only` repository containing **`BSD`/`MIT` TCG** components; cross-ISA TCG `icount` plugins).
  - Overhead ranges: `DynamoRIO ~1.2×–10×` depending on client (`0–30%` base on SPEC per Bruening 2004); `QEMU TCG + plugins ~5×–30×` emulation `[UNVERIFIED — MEMORY]` (workload/client-dependent).
- **`Intel Pin 4.4`, `gem5` & `rr 5.10.0` (`W1-T20`):**
  - **`Intel Pin 4.4 kit 99977`** (`2026-09-10`, Pin 3.x EOL): proprietary ISSL binary (`NON-OSI-COMMERCIAL`) + **`MIT` sample scripts/headers**; Windows requires `clang-cl`.
  - **`gem5`** provides cycle-accurate full-system microarchitectural simulation at `10^4×–10^6×` slowdown.
  - **`rr 5.10.0`** (`2026-10-15`, O'Callahan et al. 2017): **`MIT` principal grant** + `BSD-2-Clause` + **`third-party/zen-pmu-workaround` under `GPL-2.0`** + `third-party/gdb` notices + `src/test/dlchecksum.c` zlib-style notice. Uses hardware retired-conditional-branch PMUs for deterministic user-space record-and-replay (may fail on restricted KVM vPMUs).
- **Compiler Barrier ≠ Hardware Fence (`W1-A14`, Disambiguation `D15`):** `std::hint::black_box`, Google Benchmark `DoNotOptimize`, and `asm volatile("" ::: "memory")` emit **`0` hardware fence instructions** (blocking only compiler `DCE`/`LICM` reordering), whereas `LFENCE`/`MFENCE`/`DMB`/`ISB` serialize hardware pipelines at `5–40+` cycles per call. Never place hardware fences inside microbenchmark inner loops unless explicitly testing memory ordering or bracketing `RDTSC`.

---

## 5. Formal Resource Bounds, Complexity Fuzzing, Constant-Time & Security Mitigations

### 5.1 `WCET`, `pWCET` & `AARA` (`W1-M17`, `W1-P12`, `W1-P13`)

- **Static `WCET` via `IPET` (`W1-P12`):** Maximizes $\text{WCET} = \max \sum_i c_i x_i$ via integer linear programming over CFG flow-conservation and loop-bound constraints (Li & Malik 1995 `10.1145/216633.216666`; Wilhelm et al., *ACM TECS* 2008 `10.1145/1347375.1347389`). **Limit:** Superscalar `OoO` **Timing Anomalies** (a local cache hit triggering a longer global schedule than a miss) invalidate naive compositional static bounds on complex server CPUs.
- **Probabilistic `pWCET` (`EVT`, `W1-P12`):** Fits Extreme Value Theory (`GEV`/`GPD`) to measurement traces ($P(T > t_{\text{bound}}) \le p_{\text{crit}}$, Cucu-Grosjean et al., ECRTS 2012 `10.1109/ECRTS.2012.31`), though i.i.d. and domain-of-attraction assumptions remain hazardous on shared-cache multicores.
- **Automatic Amortized Resource Analysis (`AARA`, `W1-P13`):** Type-level potential annotations solved via LP derive symbolic upper bounds on allocations, steps, or stack depth (`RaML`, Hoffmann & Jost 2022 `10.1017/S0960129521000487`). **`RaRust`** (Lian & Wang, *PACMPL* OOPSLA 2025 `10.1145/3720492`) extends `AARA` directly to Rust's mutable/shared borrow and ownership model (bounds abstract language cost semantics, not silicon cache stalls).

### 5.2 Algorithmic Complexity Fuzzing & Empirical `Big-O` (`W1-T21`, `W1-P14`)

- **`SlowFuzz`** (Petsios et al., ACM CCS 2017 `10.1145/3133956.3134073`): Evolutionary fuzzer uncovering Algorithmic Complexity Vulnerabilities (`ACV`: `HashDoS`, `ReDoS`, pathological sorts) guided by **8-bit `SanitizerCoverage` edge counters**.
- **`PerfFuzz`** (`W1-T21`, Lemieux et al., ACM ISSTA 2018 `10.1145/3213846.3213874`, `Apache-2.0`, `Inactive` research artifact): Maximizes execution counts across **every CFG edge independently** (multidimensional feedback), escaping local optima that trap total-instruction fuzzers. Complemented by `Singularity` (2018) and `HotFuzz` (JVM, 2020).
- **Empirical `Big-O` (`trend-prof`, `10.1145/1287624.1287681`):** Fit power-law complexity strictly on deterministic `CountedWork` or Callgrind `Ir` — fitting on wall time mistakes L1→L2→L3→DRAM cache-capacity cliffs for superlinear algorithmic slopes.

### 5.3 Constant-Time Verification & Silicon Breakers (`W1-M18`, `W1-T22`, `W1-P15`–`W1-P17`, `W1-A15`)

| Defense Layer | Canonical Tools, Licenses & Papers | Exact Guarantee & Blind Spot |
| :--- | :--- | :--- |
| **IR Formal Verification** | **`ct-verif`** (Almeida et al., USENIX Sec 2016) | **Sound but incomplete on optimized LLVM IR** (SMACK/Boogie 2-safety); **pre-backend blind spot** — compiler backends still introduce secret-dependent branches in `7.5%` of `5,716` binaries (AsiaCCS 2025). |
| **Binary Formal Verification** | **`binsec/binsec 0.11.3`** (`2026-08-26`, `LGPL-2.1`, integrated **`checkct` / `relse`** in `src/sse/plugin/binsec_sse_checkct.ml` & `doc/sse/relse.md`; supersedes `0.11.0` & historical S&P 2020 `binsec/Rel` `10.1109/SP40000.2020.00074`). *Caution: `binsec/rel_bench` has NO root `LICENSE` file (`reuse unverified`).* | Relational symbolic execution **directly on the compiled x86/ARM machine binary**, catching backend-injected leaks; holds strictly under the modeled PC/address leakage contract. |
| **Empirical Silicon Testing** | **`dudect`** (`W1-T22`, `MIT`, DATE 2017 `10.23919/DATE.2017.7927267`), **`RTLF`** (`tls-attacker/RTLF`, **NO `LICENSE` file — reuse unverified**, USENIX Sec 2024 `10.5281/zenodo.10817685`), **`SILENT`** (`tls-attacker/SILENT`, **NO `LICENSE` file — reuse unverified**, Springer LNCS DOI **`10.1007/978-3-032-38692-2_1`** `2026-10-08` & `arXiv:2504.19821`), `Microwalk` (2018). *(Note: `agl/ctgrind` also carries `0` license files.)* | Black-box fix-vs-random cycle testing; `dudect` lacks strict Type-I error bounds under multi-threshold cropping (solved by `RTLF`/`SILENT`). Empirical refutation only — never a proof of security. |
| **Microarchitectural Breakers** | **`Hertzbleed`** (Wang et al., *IEEE Micro* 2023 `10.1109/MM.2023.3274619`) & **`GoFetch`** (Chen et al., USENIX Sec 2024) | Break formally constant-time binaries via power-induced **`DVFS` frequency leaks** (`Hertzbleed`) and Apple Silicon's **Data Memory-Dependent Prefetcher (`DMP`)** (`GoFetch`); require hardware `DIT`/`DOIT` mode bits and input blinding. |

### 5.4 Quantified Hardware Security Mitigation Overhead (`W1-P18`, `W1-F05`)

- **Primary Evidence (`W1-P18`):** **Herzog et al.** (*The Price of Meltdown and Spectre*, ACM EuroSec 2021, DOI **`10.1145/3447852.3458721`**) quantify execution and energy overhead of `KPTI`/`Retpoline`/`IBRS`; **`KFuse`** (Kuo et al., ACM EuroSys 2022 `10.1145/3492321.3519562`) shows indirect-branch mitigations heavily penalize modular eBPF dispatch; **`Retbleed`** (Wikner & Razavi, USENIX Sec 2022) broke Retpoline via `RET` speculation; **`Capacity`** (Duy, Cho, Noh & Lee, **ACM CCS 2023**, DOI **`10.1145/3576915.3623079`**) evaluates ARM `PAC` capability enforcement; Linux `6.15/6.16` added **`ITS`** (`CVE-2024-28956`) mitigations.
- **Amdahl Regime Sensitivity (`W1-F05`):** With local mitigation slowdowns $k_s = 1.60$ (syscall entry/exit) and $k_b = 1.25$ (indirect branch), total slowdown $S = 1 + f_s(k_s-1) + f_b(k_b-1)$ is only **`+1.60%`** on compute kernels ($f_s=0.01, f_b=0.04$), but jumps to **`+24.75%` latency (`19.84%` throughput loss)** on syscall-heavy proxies ($f_s=0.35, f_b=0.15$). Batching syscalls (`io_uring` / eBPF merging cutting $f_s: 0.35 \to 0.05$) cuts slowdown to `+6.75%` (**`1.1686×` net speedup** without disabling defenses).

```python
# W1-F05 executable verification (Python 3 stdlib)
import math

k_sys, k_br = 1.60, 1.25
slowdown = lambda fs, fb: 1.0 + fs * (k_sys - 1.0) + fb * (k_br - 1.0)

s_compute = slowdown(0.01, 0.04)
s_proxy = slowdown(0.35, 0.15)
s_proxy_opt = slowdown(0.05, 0.15)

assert math.isclose(s_compute, 1.016, rel_tol=1e-9)
assert math.isclose(s_proxy, 1.2475, rel_tol=1e-9)
assert math.isclose(1.0 - 1.0 / s_proxy, 0.198397, rel_tol=1e-5)
assert math.isclose(s_proxy / s_proxy_opt, 1.168618, rel_tol=1e-6)
```

---

## 6. Embedded / Bare-Metal MCU & RTOS Profiling (`ARM Cortex-M`, `no_std`)

On bare-metal microcontrollers and RTOS targets (`ARMv7-M`/`ARMv8-M`, `no_std` Rust/C, FreeRTOS, Zephyr) where Linux `perf` and OS virtual memory do not exist:

- **Zero-OS-Overhead CoreSight Hardware Primitives:**
  - **`DWT->CYCCNT`:** 32-bit cycle-accurate counter in the Data Watchpoint and Trace unit (Cortex-M3/M4/M7/M33/M55). **Exact 32-bit wraparound math:** at `168 MHz`, $2^{32} / (168 \times 10^6\text{ Hz}) = 25.5653\text{ s}$ (**`~25.6 s`** — always handle unsigned wraparound explicitly).
  - **`ITM` & `SWO`:** Instrumentation Trace Macrocell hardware stimulus FIFOs streaming compact binary events over the Single Wire Output (`SWO`) pin via ST-Link/J-Link/CMSIS-DAP — **`~1,000×` lower ISR perturbation than UART `printf`**.
  - **`ETM`:** Embedded Trace Macrocell parallel instruction trace enabling exact hardware-grounded `WCET` path verification (`W1-M17`).
- **`0 €` Open-Source Trace Pipeline → `Perfetto`:** Enable FreeRTOS (`configUSE_TRACE_FACILITY` / `traceTASK_SWITCHED_IN`) or Zephyr (`CONFIG_TRACING`) hooks emitting `DWT->CYCCNT`-timestamped markers over `ITM`/`SWO` (or RAM ring buffer) → decode via **`orbuculum`** (`github.com/orbcode/orbuculum`, **`V2.2.0` `2024-09-21`**, verbatim **`BSD-3-Clause`**) / CTF translators → inspect ISR preemption latency, task scheduling, and idle ratios in **Perfetto** (`W8-T01`). *(Commercial alternatives: `SEGGER SystemView` and `Percepio Tracealyzer` — `NON-OSI-COMMERCIAL`.)*
- **Mandatory Embedded Pitfalls:** Flash wait-states and XIP cache misses dominate hot-loop variance (pin latency-critical ISRs in **`ITCM`/`SRAM`**); combine static stack high-water-mark watermarking with `WCET`/`IPET` (`W1-P12`).

---

## 7. Support Matrices & Selection Guide

### 7.1 Environment Support Matrix (`L1` CPU Silicon & `L2` Binary/Compiler)

| Card / Capability | Linux Bare-Metal | Linux Cloud/KVM VM | Containers/K8s | macOS (Apple Silicon) | Windows | Mobile (iOS/Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`W1-M01` Serialized `RDTSC`/`CNTVCT`** | `FULL` | `PARTIAL(kvm-clock/TSC scaling; no constant_tsc guarantee)` | `PARTIAL(inherits host/VM TSC; pinning needs cpuset)` | `PARTIAL(CNTVCT_EL0 via mach_absolute_time; coarsened)` | `FULL` | `PARTIAL(CNTVCT_EL0 readable; thermal/migration)` | `UNSUPPORTED(coarsened performance.now only)` |
| **`W1-M02`/`W1-T01` Linux `perf` & `IPC`** | `FULL` | `PARTIAL(7 vPMU events on CCX53; no APERF/MPERF)` | `PARTIAL(needs CAP_PERFMON or perf_event_paranoid<=1)` | `UNSUPPORTED(Linux perf_event_open only; use kpc/Instruments)` | `UNSUPPORTED(use ETW PMC / VTune / WindowsPerf)` | `PARTIAL(Android simpleperf only; iOS uses unrelated Xcode/kpc)` | `UNSUPPORTED(no HW PMU)` |
| **`W1-M04` `TMAM`/Arm `109542/02`/AMD `uProf 6.0`** | `FULL` | `PARTIAL(absent on KVM lacking topdown MSRs e.g. CCX53)` | `PARTIAL(requires host topdown PMU + CAP_PERFMON)` | `PARTIAL(Apple custom topdown via Instruments/kpc)` | `PARTIAL(Intel VTune/PMC requires admin/driver; AMD uProf/Arm WindowsPerf separate)` | `PARTIAL(Arm topdown-tool on rooted Android; Xcode iOS)` | `UNSUPPORTED(no HW PMU)` |
| **`W1-M06` `PEBS`/`IBS`/`SPE`/`LBR`/`PT`** | `FULL` | `PARTIAL(most clouds strip IBS/PT/LBR)` | `PARTIAL(needs CAP_PERFMON + host PMU)` | `PARTIAL(Xcode 16.3+ Apple Processor Trace; no PEBS/IBS/standard SPE)` | `PARTIAL(Intel PT/LBR via VTune/ETW bare-metal)` | `PARTIAL(ARM SPE/ETM on select unlocked Android SoCs)` | `UNSUPPORTED(no HW trace units)` |
| **`W1-T14` `LLVM` (`BOLT`/`lld`/`mca`)** | `FULL` | `PARTIAL(lld/mca native; BOLT needs LBR or LLVM 23+ inst.)` | `PARTIAL(build tools native; LBR depends on host)` | `PARTIAL(Clang/lld/mca native; --shuffle-sections/--randomize-section-padding ELF-only; BOLT ELF/Linux primary)` | `PARTIAL(Clang/lld/mca native; --shuffle-sections/--randomize-section-padding ELF-only; BOLT ELF/Linux primary)` | `HOST-ONLY(cross-compile PGO/ThinLTO/BOLT)` | `HOST-ONLY(Wasm compilation via Clang/lld)` |
| **`W1-T16` `uiCA`/`nanoBench` (`AGPL-3.0`)** | `FULL` | `PARTIAL(uiCA static native; nanoBench module blocked)` | `PARTIAL(uiCA static native; module needs host)` | `PARTIAL(uiCA static x86 sim only)` | `PARTIAL(uiCA static native; nanoBench Linux-primary)` | `UNSUPPORTED(x86-64 only)` | `UNSUPPORTED(offline native/Python)` |
| **`W1-T18` `Valgrind` (`GPL-3.0-or-later`)** | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(no upstream Apple Silicon port)` | `UNSUPPORTED(Linux/Unix only)` | `PARTIAL(Android ARM64 builds fragile)` | `UNSUPPORTED(native binary DBI)` |
| **`W1-T22` `dudect` & `binsec 0.11.3`** | `FULL` | `PARTIAL(binsec native; dudect noisy under KVM)` | `PARTIAL(binsec native; dudect needs dedicated core)` | `PARTIAL(dudect on Apple Silicon; binsec analyzes ELF)` | `PARTIAL(dudect builds; binsec Linux-primary)` | `HOST-ONLY(binsec analyzes cross-compiled ARM)` | `UNSUPPORTED(coarsened timers)` |

### 7.2 First-Line Silicon & Binary Triage Matrix

| Target Hardware / Environment | First-Line Timeline / Counter Tool | Deep µarch / Binary Analyzer | Mandatory Blind-Spot Guard |
| :--- | :--- | :--- | :--- |
| **Linux x86-64 Bare-Metal (Intel)** | `perf record -e cycles:ppp` (`W1-T01`) | `toplev` + `intel/perfmon`, `VTune 2026.7.0` (`W1-T11`), `uiCA` (`W1-T16`), `LIKWID` (`W1-T03`) | Use `TOPDOWN.SLOTS` on SMT (`W1-A03`); check `SKX102` (`W1-A13`) & `PDist` (`W1-A02`). |
| **Linux x86-64 Bare-Metal (AMD Zen 4/5/6)** | `perf` + `IBS` (`ibs_fetch`, `ibs_op`) | `AMD uProf 6.0` (`AMDuProfPcm -m pipeline_util`), `OSACA v0.7.1` (`W1-T17`), `uops.info` (`W1-T16`) | Keep `ibs_fetch`/`ibs_op` separate; filter Turin `58251` errata `1583`/`1587` (`W1-A04`). |
| **Linux Cloud / KVM VM (e.g., CCX53)** | `samply` / `7` vPMU events | `Valgrind Callgrind Ir` (`W1-T18`), `CountedWork`, ELF `ld.lld --shuffle-sections` | Never run `perf --topdown`, `perf c2c`, or non-LBR `BOLT 21` (`W1-A05`, `W1-A12`). |
| **Linux Arm64 (Graviton4 / Neoverse V2)** | `perf` + `ARM SPE` + `BRBE` (`6.17+`) | `Arm topdown-tool v1.0.0` (`2026.09`, Spec `109542/02`), `OSACA v0.7.1`, `llvm-mca` | Verify `CNTVCT_EL0` `ISB` bracketing (`W1-A01`), `SVE2` ratio (`W1-M07`), & `STREAM` license carve-out. |
| **Embedded ARM Cortex-M (`no_std`/RTOS)** | `DWT->CYCCNT` + `ITM`/`SWO` → `orbuculum V2.2.0` | `Perfetto` (`W8-T01`), `ETM` trace, `IPET` `WCET` | Handle `~25.6 s` 32-bit wrap at `168 MHz`; pin ISRs in `ITCM`/`SRAM`; ban UART `printf`. |

---

## Cross-Links

- **Dimension Taxonomy:** [01-measurable-dimensions-matrix.md](./01-measurable-dimensions-matrix.md)
- **GPU, NPU, TPU & ML Silicon:** [03-gpu-npu-graphics-ai.md](./03-gpu-npu-graphics-ai.md)
- **Memory, Caches, OS, Unwinding (`unwind_user`/`.eh_frame`), Energy & `RAPL`:** [04-memory-caches-os-io-network-energy.md](./04-memory-caches-os-io-network-energy.md)
- **Kalibera–Jones Multi-Build Allocation & Statistical Rigor:** [05-scientific-methodology-and-statistics.md](./05-scientific-methodology-and-statistics.md)
- **Native Language Compiler Flags & Microbench Harnesses:** [06-languages/systems.md](./06-languages/systems.md)
- **Systems CLI / Compiler E2E Blueprint (`BP-01`):** [08-e2e-app-blueprints/rust-apps.md](./08-e2e-app-blueprints/rust-apps.md)
- **Complete OSS Tool Catalog & Archived Quarantine:** [09-oss-tools-catalog.md](./09-oss-tools-catalog.md)
- **Playbooks, Disambiguations & Benchmarking Crimes:** [11-playbooks-disambiguations-and-crimes.md](./11-playbooks-disambiguations-and-crimes.md)
- **Verification Ledger & Cross-Model Protocol:** [12-verification-ledger-and-cross-model-protocol.md](./12-verification-ledger-and-cross-model-protocol.md)
