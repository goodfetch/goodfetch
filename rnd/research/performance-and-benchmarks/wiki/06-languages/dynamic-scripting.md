# 06c — Dynamic & Scripting Languages (JS/TS, Python, Ruby, PHP, LuaJIT & Extended Families)

[← Wiki Index](../index.md) | [Previous: 06b Managed, JIT & GC](./managed-jit-gc.md) | [Next: 07a Frontend & Web Frameworks](../07-frameworks/frontend-web.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

> **Quick Navigation & Key Takeaways**
> - **JS/TS & TypeScript `7.0.2` Ground Truth:** Pin **`Node 24.24.0` (`V8 13.6.233.17`)** and **`Node 26.15.0` (`V8 14.6.202.34`)** (`configure.py#L896-L906` / `L2331`: pointer compression OFF by default); **`Turboshaft`** is V8's compiler IR (not a 5th tier) and `Array.prototype.fill` is an exception to downward-only elements-kind transitions. **`microsoft/typescript-go` is `Archived` (`2026-08-31`)** — `tsgo` was preview-only and shipped **`npm typescript@7.0.2` exposes `bin.tsc` directly**. Quarantine `bestiejs/benchmark.js` (`Archived`), `microsoft/deoptexplorer-vscode` (`Archived 2026-10-02`), and unmaintained `Clinic.js`.
> - **CPython `3.11–3.16` Precision:** `16 KiB` `pymalloc` pools began in **`v3.10.0+`** on the 64-bit `WITH_PYMALLOC_RADIX_TREE` path (`4 KiB` fallback / `1 MiB` arena; `256 KiB` 32-bit); `PEP 744` frozen (`2026-06-05`) & `PEP 836` withdrawn (`2026-10-19`), yet `v3.16.0a2` and `main` (`2026-12-09`) still retain `Python/jit.c` (`_PyJIT_Compile`); **`Scalene 2.0+` supports full Windows memory profiling**.
> - **Ruby `4.0`–`4.1` & PHP `8.4`–`8.5` Defaults:** `Ruby 4.0.0` removed `--rjit`; initial `4.0.0` `ZJIT` trailed YJIT, whereas late-2026 Shopify *Rails at Scale* `ZJIT` matched YJIT while cutting JIT memory `125 → 101 MiB` (`Ruby 4.1.0-preview2` adds Ractor local GC & Windows YJIT). PHP `8.4`/`8.5` defaults are `opcache.jit = disable`, `opcache.jit_buffer_size = 64M`, and `opcache.enable_cli = 0`; pin `FrankenPHP v1.14.1` & `Swoole v6.3.1`.
> - **Extended Execution Models:** Covers **`LuaJIT`** NYI trace-abort cliffs (`10×–50×`) plus an actionable reference matrix for **`Julia`, `R`, `Fortran/MPI/OpenMP 6.0`, `Haskell/GHC`, `OCaml` (`memtrace`), `Dart`, `Perl`, `Shell`, `MATLAB/Octave`, `Embedded`**, and JVM/CLR hosted languages.
> - **Sections:** [1. Shared Dynamic-Runtime Failure Modes](#1-architecture-overview--shared-dynamic-runtime-failure-modes) · [2. JS/TS & TypeScript 7.0.2](#2-javascript--typescript-runtimes-v8-jsc-node-2426-bun-deno-workerd-ts-702) · [3. Python & 21 PEPs](#3-python-cpython-311316-free-threading-pypy-pyo3--arrow) · [4. Ruby 3.3–4.1](#4-ruby-cruby-3341-yjit-zjit-truffleruby) · [5. PHP 8.3–8.5](#5-php-8385-opcache-ir-jit-persistent-workers) · [6. LuaJIT & Additional Execution Models](#6-luajit-trace-abort-cliff--additional-language--execution-models) · [7. Matrices, Quarantine & Epistemic Ledger](#7-decision-matrices-support-matrix-quarantines--epistemic-ledger)

---

> **Canonical Scope (`W6`):** Dynamic web, backend, scientific, and embedded-proxy runtimes — **JavaScript/TypeScript (`Node 24.24.0`/`26.15.0`, `Bun 1.4.5`, `Deno 2.9.9`, `workerd v1.20261208.1`, `TypeScript 7.0.2`)**, **Python (`CPython 3.11–3.16`, Free-Threading, `PyPy`, `PyO3`/Arrow)**, **Ruby (`CRuby 3.3–4.1`, `YJIT`/`ZJIT`, `TruffleRuby`)**, **PHP (`8.3–8.5`, OPcache, IR JIT, Persistent Workers)**, **`LuaJIT`**, and **Additional Language & Execution Models**. Cross-model verified (`2026-12-09`), preserving all `21` Python PEPs and `6` honest `[UNVERIFIED — MEMORY]` workload-dependent overhead tags.

## 1. Architecture Overview & Shared Dynamic-Runtime Failure Modes

Dynamic runtimes pay performance taxes along four recurring physical boundaries: **(1) speculative object-shape / inline-cache (`IC`) polymorphism and trace/deopt cliffs** (V8 ICs, YJIT/ZJIT side-exits, `PEP 659` quickening, `LuaJIT` NYI trace aborts), **(2) single-thread lock / event-loop serialization** (Node `ELU`, Python `GIL`, CRuby `GVL`), **(3) allocator / CoW / off-heap memory opacity** (`external` vs `arrayBuffers`, `pymalloc` vs `mimalloc`, `fork` `ob_refcnt` CoW page-dirtying, glibc arenas, persistent PHP worker drift), and **(4) FFI / IPC boundary crossing costs**. All multi-tier JIT engines below inherit the [Unified Cross-VM Warmup Protocol](./managed-jit-gc.md) (`F >= 5` forks, `PELT`/`CPT` classification, zero silent discard of non-converging forks) and the two-layer native (deferred FP / eBPF `.eh_frame`) + eBPF runtime-walker unwinding contract ([`04-memory-caches-os-io-network-energy.md`](../04-memory-caches-os-io-network-energy.md)).

```mermaid
flowchart TB
    subgraph L4["Dynamic Language Runtimes"]
        JS["JS/TS: V8 4-Tier (Node 24.24/26.15 / Deno 2.9.9 / workerd) | JSC (Bun 1.4.5) | TS 7.0.2 tsc"]
        PY["Python: CPython PEP 659 / 3.14t mimalloc | PyPy 8.1 | PyO3 / Arrow"]
        RB["Ruby: CRuby 4.0/4.1 (YJIT LBBV / ZJIT SSA, no --rjit) | TruffleRuby"]
        PH["PHP: Zend 8.5 (Core OPcache + IR JIT) | FPM vs FrankenPHP 1.14.1 / Swoole 6.3.1"]
        LUA["LuaJIT & Extended: OpenResty/Envoy NYI Cliff | Julia / R / Fortran / GHC / OCaml / Dart"]
    end
    subgraph Probes["Low-Distortion Metrology"]
        P1["Event Loop & Locks: ELU / ELD / GVL (Vernier) / GIL Hold"]
        P2["Sampling Profilers: 0x / --cpu-prof-md / Tachyon / py-spy / rbspy / Excimer"]
        P3["Memory & CoW: heapUsed+external / Memray / Scalene 2.4 / smaps_rollup / php-meminfo"]
        P4["Harnesses: mitata / cronometro / deno bench / pyperf / benchmark-ips / PHPBench"]
    end
    JS & PY & RB & PH & LUA --> P1 & P2 & P3 & P4
```

---

## 2. JavaScript & TypeScript Runtimes (V8, JSC, Node `24`/`26`, Bun, Deno, `workerd`, `TS 7.0.2`)

### 2.1 V8 Internals, Diagnostic Hygiene & Archived-Tool Quarantine

- **V8 4-Tier Pipeline, `Turboshaft` IR & `Array.prototype.fill` Exception (`W6-M04`, `W6-P01`, `W6-P02`, `W6-A03`):** V8's published 4 execution tiers are `Ignition` (bytecode interpreter) → `Sparkplug` (non-optimizing baseline) → `Maglev` (mid-tier SSA JIT) → `TurboFan` (top-tier optimizing). **`Turboshaft` is V8's optimizing compiler IR** (`v8.dev/blog/leaving-the-sea-of-nodes`, replacing Sea-of-Nodes; paired with `Turbolev` Maglev→Turboshaft frontend) — it does NOT add a 5th execution tier. Property lookups rely on **Hidden Classes (`Maps`)** (`Chambers et al. OOPSLA '89`) and **Inline Caches (`ICs`)** (`Hölzle et al. ECOOP '91`): `uninitialized → monomorphic (1) → polymorphic (2–4) → megamorphic (> 4)`. Mixing object shapes or `Elements Kinds` (`PACKED_SMI_ELEMENTS → HOLEY_DOUBLE_ELEMENTS`) inside one benchmark isolate pollutes ICs and triggers deopt loops (`W6-A03`); note V8 documents an explicit **`Array.prototype.fill` exception** to its otherwise downward-only elements-kind lattice (`v8.dev/blog/elements-kinds`). Note `SlicedString::kMinLength = 13`.
- **Mandatory V8 Diagnostic Flags & Quarantine (`W6-A02`, `D07`):**
  - Always capture IC logs with **`--log-ic`** — **NEVER** the obsolete/non-existent flag `--trace-ic`.
  - **QUARANTINED:** **`microsoft/deoptexplorer-vscode` (`W6-T05`) was ARCHIVED on `2026-10-02`** (final release `v1.1.2`, `2023-05-31`). Do **NOT** recommend `Deopt Explorer` (or legacy `Deoptigate`) as active tooling — analyze `--log-ic --trace-deopt --trace-opt` traces using **V8's built-in `tools/system-analyzer` (Web Turbolizer / `Indicium`)**!
- **V8 Pointer Compression & `Orinoco` GC (`W6-M03`, `W6-A02`, `D07`):** V8's `4 GiB` `IsolateGroup` Pointer Compression (`31`-bit SMI, `4 B` tagged pointers) is **ON in Chrome, but OFF by default in official Node.js builds** (`nodejs/node@v26.15.0/configure.py#L896-L906` & `L2331`: `v8_enable_pointer_compression = 0`, `8 B` pointers in 64-bit Node). `Orinoco` combines generational `Scavenger`/`MinorMS` with concurrent/incremental tri-color mark-sweep-compact.

### 2.2 Node.js `24.24.0`/`26.15.0` LTS Metrology, Alternative Runtimes & `TypeScript 7.0.2`

- **Node.js `24.24.0` (`V8 13.6.233.17`, `Krypton`) & `26.15.0` (`V8 14.6.202.34`, `Lithium`) (`2026-12-07`, `AsyncContextFrame` default since Node 24):**
  - **`ELU` (`W6-M01`, `W6-A01`, `D25`, `W6-F01`):** `performance.eventLoopUtilization()` computes `active / (active + idle)` via `libuv` (`< 1 µs`; zero elapsed interval is undefined). **Disambiguation:** `ELU` measures **event-loop blocking, NOT CPU saturation** — `spawnSync('sleep', ['5'])` drives **`ELU = 1.0`** at **`~0%` (`0.04%`) CPU**, while a saturated 4-core `libuv` worker pool (`crypto.scrypt`) gives `ELU = 0.05` at `95%` host CPU (`W6-F01`). Always report the triad: `ELU` + `monitorEventLoopDelay` + OS CPU accounting.
  - **`monitorEventLoopDelay()` (`W6-M02`, `W8-F02`):** Internal C++ `HdrHistogram` exposing **nanosecond** durations (`2,500,000 ns = 2.5 ms`) while its sampling resolution option uses milliseconds. Setting `resolution: 1 ms` creates `1,000 Hz` wakeups preventing C-state sleep; Windows defaults to coarse `15.6 ms` timer resolution unless raised.
  - **Memory Double-Counting Trap (`W6-M03`, `W6-A02`):** In `process.memoryUsage()`, **`external` ALREADY includes `arrayBuffers`** ($\text{arrayBuffers} \subseteq \text{external}$). Compute managed + external bytes as `heapUsed + external` (never `+ arrayBuffers`). **Preserved Epistemic Caveat (`W6-M03`):** Node.js `--heap-prof` allocation sampling adds low runtime overhead whose exact `%` varies by allocation rate (`[UNVERIFIED — MEMORY]`).
- **JS/TS Active Benchmarking & Profiling Tools:**
  - **`mitata` (`W6-T01`, `MIT`, npm `v1.0.34` `2025-02-04` / GitHub `v1.0.23` `2024-12-25`):** Cross-runtime (Node/Bun/Deno) harness with `do_not_optimize()` DCE prevention and GC awareness.
  - **`tinybench` (`W6-T02`, `MIT`, `v6.2.5` `2026-11-23`) / `vitest bench`:** Lightweight timing integrated into Vitest (`--outputJson --compare`).
  - **`cronometro` (`W6-T03`, `ISC`, `v7.0.1` `2026-10-02`):** Spawns one isolated Node.js `worker_thread` per case + `HdrHistogram`, preventing cross-case V8 IC pollution (`W6-A03`).
  - **`0x` (`W6-T04`, `MIT`, `v6.0.0` `2025-07-07`):** Interactive CPU flame graphs via V8 tick logs or Linux `perf`. Replaces **`Clinic.js` (`npm 13.0.0`, `clinicjs/node-clinic`)**, whose README explicitly disclaims active maintenance (*"results you get may not be accurate"* despite `archived: false`), and **`bestiejs/benchmark.js` (`archived: true`)**.
  - *(Note: `size-limit` canonical owner is `W7-T11`, `MIT`, `v14.3.0` `2026-10-22`, Browser `HOST-ONLY(measures browser bundle budgets from Node CI host)`; see [`../07-frameworks/frontend-web.md`](../07-frameworks/frontend-web.md).)*
- **Alternative JS/TS Runtimes:**
  - **`Bun` (`W6-T07`, `bun-v1.4.5` `2026-11-19`, `MIT` core + statically linked `LGPL-2.0-or-later` WebKit JSC):** Runs JSC's 4-tier pipeline (`LLInt → Baseline JIT → DFG → FTL/B3`), native `bun:ffi`/`bun:sqlite`, and **`--cpu-prof-md`** emitting concise CLI/LLM-readable Markdown profiles.
  - **`Deno` (`W6-T08`, `v2.9.9` `2026-12-09`, `MIT`):** V8 isolates (`Deno.version.v8`) with precompiled `CLI_SNAPSHOT.bin` startup snapshots and built-in **`deno bench --json`**.
  - **Cloudflare `workerd` / Edge Isolates (`W6-M06`, `W6-T09`, `Apache-2.0`, `v1.20261208.1` `2026-12-09`, `W6-A04`, `D26`):** Enforces strict **active `CPU-ms`** budgets (`10 ms` Free; `30 s`–`5 min` Paid) separate from unbounded HTTP **`wall-ms`** during awaited network I/O, a hard **`128 MiB` per-isolate RAM cap** across all tiers (requiring `TransformStream` streaming), and **TLS `ClientHello`/SNI pre-warming** (`0 ms` visible HTTPS cold start vs synthetic loopback). Edge SSR beats origin `TTFB` only when $\text{RTT}_{\text{user-origin}} - \text{RTT}_{\text{user-edge}} > K_{\text{seq}} \cdot \text{RTT}_{\text{edge-DB}}$.
- **`TypeScript 7.0.2` Native Go Compiler (`bin.tsc`, `W6-M05`):**
  - **Archival & CLI Name Ground Truth:** **`tsgo` was preview-only**; the staging repo **`microsoft/typescript-go` was `Archived` on `2026-08-31`** and upstream development moved into `microsoft/TypeScript`. Shipped **`npm typescript@7.0.2` (`2026-07-08`, `Apache-2.0`; `7.1.0-beta` / `7.1.1-rc` active)** invokes directly via **`bin.tsc` (`tsc`)**.
  - Measure clean, incremental, and watch modes separately on fixed project references (`--extendedDiagnostics` / `@ark/attest` `Instantiations`, `Check time`, peak RAM, `--singleThreaded` for deterministic runs). Verified official `TS 7.0.2` RAM drops span **`6%–26%` across 5 benchmark repos** (`Sentry -6%`, `Playwright -11%`, `tldraw -15%`, `VS Code -18%`, `Bluesky -26%`) — never claim a universal `50%`, and never confuse build-time typecheck speed with runtime JS latency.

### 2.3 Worked Formula `W6-F01` — Node.js `ELU` vs CPU Saturation Counterexamples & `ELD` Units

$$\mathrm{ELU} = \frac{t_{\text{active}}}{t_{\text{active}} + t_{\text{idle}}} \quad (\text{undefined when } t_{\text{active}} + t_{\text{idle}} = 0), \qquad U_{\text{CPU,host}} = \frac{t_{\text{user}} + t_{\text{sys}}}{C \cdot t_{\text{wall}}}$$

| Counterexample Scenario | `t_active` / `t_idle` | CPU Time (`user+sys`) / Cores | **`ELU`** | **Host CPU Util** | Operational Diagnosis |
| :--- | :--- | :--- | ---: | ---: | :--- |
| **A: `spawnSync('sleep', ['5'])` (pure 5 s)** | `5000 ms` / `0 ms` | `2 ms` / `1` core (`5000 ms`) | **`1.000000`** | **`0.04%`** (`0.0004`) | Completely wedged event loop at near-zero CPU. |
| **B: `sleep 5` + `10 ms` idle setup** | `5000 ms` / `10 ms` | `2 ms` / `1` core (`5010 ms`) | **`0.998004`** | **`0.04%`** (`0.000399`) | Blocking syscall masquerades as saturation. |
| **C: 4-core `libuv` `crypto.scrypt` pool** | `50 ms` / `950 ms` | `3800 ms` / `4` cores (`1000 ms`) | **`0.050000`** | **`95.00%`** (`0.9500`) | Responsive main loop on a saturated host. |

```python
# W6-F01 + W8-F01/F02 executable verification (Python 3 stdlib)
import math
elu = lambda act, idl: (act / (act + idl)) if (act + idl) > 0 else None
cpu = lambda c, w, cores=1: c / (cores * w)
assert elu(0.0, 0.0) is None and math.isclose(elu(30.0, 70.0), 0.30)
assert math.isclose(elu(5000.0, 0.0), 1.0, rel_tol=1e-6) and math.isclose(cpu(2.0, 5000.0, 1), 0.0004, rel_tol=1e-6)
assert math.isclose(elu(5000.0, 10.0), 0.998003992, rel_tol=1e-6)
assert math.isclose(elu(50.0, 950.0), 0.05, rel_tol=1e-6) and math.isclose(cpu(3800.0, 1000.0, 4), 0.95, rel_tol=1e-6)
assert math.isclose(2_500_000 * 1e-6, 2.5)  # W8-F02 monitorEventLoopDelay ns -> ms
```

---

## 3. Python (`CPython 3.11–3.16`, Free-Threading, `PyPy`, `PyO3` / Arrow)

### 3.1 CPython Memory (`WITH_PYMALLOC_RADIX_TREE`), Free-Threading, `PEP 744` / `3.16` JIT Status & GC Invariants

- **`pymalloc` `16 KiB` Pools From `v3.10.0+` (`W6-A05`, `D03`):** On 64-bit platforms with **`WITH_PYMALLOC_RADIX_TREE`** enabled, `USE_LARGE_POOLS` (`16 KiB` pools, `POOL_BITS=14`, `1 MiB` arenas) began in **CPython `v3.10.0+`** (`Objects/obmalloc.c#L900-L950`, merely moved to `pycore_obmalloc.h` in `3.12.0` — **NEVER state `3.12+`!**). On `v3.10.0`, disabling `WITH_PYMALLOC_RADIX_TREE` on 64-bit falls back to **`4 KiB` pools** while keeping `1 MiB` arenas; on 32-bit platforms, arenas are **`256 KiB`**.
- **Free-Threading (`PEP 703` / `PEP 779`, `3.13t`/`3.14t`/`3.15t`, `W6-P12`, `W6-A05`):** Uses `PYTHON_GIL=0`, Biased/Deferred Reference Counting, and mandatory per-thread **`mimalloc`** for `MEM`/`OBJ` domains. **Critical Trap:** **`PYTHONMALLOC=malloc` does NOT apply to free-threaded builds** (use `Memray` for allocator-transparent profiling across both GIL and free-threaded builds). Verify C-extension support (`Py_MOD_GIL_NOT_USED` / `PEP 803` `abi3t`): e.g., `orjson` still lacked free-threaded wheels in late `2026`, whereas `msgspec` and `uvloop` ship `3.15t` wheels.
- **`PEP 744` Tier-2 Copy-and-Patch JIT Freeze & `3.16` Source Presence (`W6-P04`, `W6-A06`, `D27`):** The Python Steering Council **froze `PEP 744` Tier-2 JIT development on `2026-06-05`**, and **`PEP 836` (*JIT Go Brrr*) was withdrawn on `2026-10-19`**, targeting experimental JIT removal for `3.16`. **Live Source Status (`2026-12-09`):** Both tagged **`v3.16.0a2`** and **`main` (`9566d7c`)** still contain `Python/jit.c` (`_PyJIT_Compile`) and the experimental configure switch, so final `3.16` removal remains policy-scheduled/open; always log `sys._jit.is_available()` and `sys._jit.is_enabled()` (`3.14+`). Rely on `PEP 659` Tier-1 adaptive specialization (`W6-M07`), the `3.14+` tail-calling interpreter, free-threading, or native extensions (`PyO3`/`Cython`/`mypyc`/`Numba`/`PyPy 8.1.1`). Remember: `Barrett et al. (2017)` `Krun` (`30.0%–43.5%`) tested `7` VMs + `C/GCC` (`PyPy 5.6.0` included, **zero CPython**).
- **`CPython 3.14.5` Incremental GC Revert (`W6-A05`):** **`CPython 3.14.5` (and `3.15`) reverted default-build incremental GC back to classic 3-generation cyclic GC** due to production memory pressure (free-threaded builds maintain a separate collector scanning all containers). Pin exact patch versions (`3.14.5+`) in `HostIdentity`; in distributed PyTorch training, disable automatic cyclic GC during steps and call barrier-synchronized `gc.collect()` across ranks to eliminate stragglers.
- **Lazy Imports (`PEP 810`, `W6-M08`, `W6-P13`):** CPython `3.15+` adds explicit opt-in `lazy import` (replacing rejected implicit `PEP 690`). Audit startup imports with `python -X importtime` (evicting OS page cache for cold starts) — **Preserved Epistemic Caveat (`W6-M08`):** exact `%` timestamp-logging overhead of `-X importtime` is module-graph-dependent (`[UNVERIFIED — MEMORY]`).

### 3.2 Profiling, Benchmarking, CoW Amplification & Native FFI/IPC

- **Profiling Stack & `cProfile` / `py-spy` Traps (`W6-A07`):**
  - **`cProfile` (`profiling.tracing`) distorts `PEP 659` specialization** and artificially inflates call-dense Python leaf helpers relative to C/Rust calls — reserve it strictly for deterministic call counts in unit tests; use `sys.monitoring` (`PEP 669`) for selective hooks.
  - **`Tachyon` (`W6-T17`, `PEP 799` `profiling.sampling`, `PSF-2.0`, CPython `3.15+`, via `PEP 768`):** First-party out-of-process statistical sampler (**`1 kHz` default / `1 MHz` max**), preserving `PEP 659` specialization with `wall`/`cpu`/`gil`/`exception` and `<GC>` frame tagging.
  - **`Memray` (`W6-T13`, `Apache-2.0`, `v1.21.0` `2026-11-26`) + `pytest-memray`:** Exact Python + native C/Rust (`--native`) memory/leak tracking with free-threaded fixes and deterministic CI byte gates (`Linux`/`macOS` only).
  - **`Scalene` (`W6-T14`, `Apache-2.0`, `v2.4.0` `2026-10` with Apple M4+ SME fix; `W6-P05` OSDI '23, `W6-M09`):** Triangulates Python vs native C/Rust vs GPU time plus Python↔C **`memcpy` copy volume (`MB/s`)**. **Starting with `Scalene 2.0+`, Windows supports full memory profiling** (`plasma-umass/scalene` `README.md` L580). **Preserved Epistemic Caveat (`W6-M09`):** exact OSDI '23 geometric-mean overhead `%` is workload/feature-dependent (`~10%–35%` reported across workloads rather than one universal constant, `[UNVERIFIED — MEMORY]`).
  - **`py-spy` (`W6-T15`, `MIT`, `v0.4.4`) & `Austin` (`W6-T16`, `GPL-3.0-or-later`, `v4.1.0`, dev CLI copyleft caution):** Out-of-process samplers (`--gil`, `--native`). **Critical Trap (`W6-A07`):** **`py-spy --subprocesses` follows Python child processes ONLY** — it is completely blind to standalone native Rust/C/Go child processes (use `-X perf_jit` + `perf inject --jit` + RPC correlation IDs / Perfetto Flow Events for polyglot attribution).
- **Benchmarking Harnesses:** **`pyperf v2.11.0 (2026-11-08)`** (`W6-T10`, `MIT`, `-p 20` isolated subprocesses + randomized `PYTHONHASHSEED`), **`pytest-benchmark v5.3.1 (2026-11-01)`** (`W6-T11`, `BSD-2-Clause`), and **`asv v0.6.6 (2026-06-27)`** (`W6-T12`, `BSD-3-Clause`).
- **Native Boundary & Scientific Stack (`W6-M16`, `W6-A09`, `W6-P14`):** Use **`Apache Arrow PyCapsule`** (`__arrow_c_array__` / `__arrow_c_stream__`) for zero-copy Polars/PyArrow/DuckDB/NumPy exchange; **`PyO3 0.30.1`** (`abi3t` `PEP 803`, always call **`py.detach()`** on kernels `> 5 µs` to release GIL), `Cython 3.3.2` (`with nogil:`), `mypyc 2.4.1`, `Numba 0.68.1` (`@njit(nogil=True)`), `PyPy 8.1.1` (`2026-12-03`), and `winloop` (`MIT/Apache-2.0` Windows asyncio loop).

### 3.3 Worked Formulas `W6-F02` (FFI vs IPC) & `W6-F03` (`fork` CoW Refcount Blowup)

#### `W6-F02` — `PyO3`/Cython FFI vs NDJSON IPC Breakeven Model (`W6-M16`, `W6-A09`)

$$T_{\text{FFI}}(N) = N(c_{\text{ffi}} + t_{\text{work}}), \qquad T_{\text{IPC}}(N, B) = \left\lceil \frac{N}{B} \right\rceil c_{\text{ipc}} + N(c_{\text{ser}} + t_{\text{work}}), \qquad t_{\text{work}}^*(\delta) = \frac{c_{\text{ipc}} + c_{\text{ser}} - (1 + \delta)c_{\text{ffi}}}{\delta}$$

With $c_{\text{ffi}} = 0.25\ \mu\text{s}$, $c_{\text{ipc}} = 45.0\ \mu\text{s}$, $c_{\text{ser}} = 4.0\ \mu\text{s}$, $N = 10{,}000$, and max unbatched tolerance $\delta = 5\%$:
- **Unbatched breakeven payload work:** **`t_work* = 974.75 µs`** (`~0.975 ms`).
- **Fine-grained (`5 µs`):** $T_{\text{FFI}} = 52.50\text{ ms}$ vs unbatched $T_{\text{IPC}}(B=1) = 540.00\text{ ms}$ (**`10.2857×` slower**); batching $B = 100$ cuts IPC to `94.50 ms` (`1.80×`).
- **Coarse-grained (`2,000 µs`, e.g., CDP/DB call):** unbatched IPC adds only **`+2.44%`** (`1.024372×`), preserving pure-Python `py3-none-any` wheel portability.

```python
# W6-F02 executable verification (Python 3 stdlib)
import math
c_ffi, c_ipc, c_ser, N, d = 0.25, 45.0, 4.0, 10_000, 0.05
t_star = (c_ipc + c_ser - (1.0 + d) * c_ffi) / d
t_ffi = lambda w: N * (c_ffi + w) / 1000.0
t_ipc = lambda w, B: (math.ceil(N / B) * c_ipc + N * (c_ser + w)) / 1000.0
assert math.isclose(t_star, 974.75, rel_tol=1e-6)
assert math.isclose(t_ipc(5.0, 1) / t_ffi(5.0), 10.2857142857, rel_tol=1e-6)
assert math.isclose(t_ipc(5.0, 100) / t_ffi(5.0), 1.8, rel_tol=1e-6)
assert math.isclose(t_ipc(2000.0, 1) / t_ffi(2000.0), 1.0243719535, rel_tol=1e-6)
```

#### `W6-F03` — Python `fork` Copy-on-Write (`CoW`) Refcount Page-Dirtying Amplification (`W6-M10`, `W6-A08`)

Python `3.14` switched Linux `multiprocessing` default from `fork` to **`forkserver`** (banning silent `fork` with large Python objects in PyTorch `DataLoader` pools). Every read of a pre-forked `PyObject` mutates `ob_refcnt` (`Py_INCREF`/`Py_DECREF`), triggering `4 KiB` CoW faults:

$$P_{\text{total}} = \left\lceil \frac{M \cdot s_{\text{obj}}}{S_{\text{page}}} \right\rceil, \qquad \mathbb{E}[f_{\text{dirty}}] = 1 - \left(1 - \frac{1}{P_{\text{total}}}\right)^K, \qquad \mathrm{RAM}_{\text{total}} = \mathrm{RAM}_{\text{parent}} \cdot \bigl(1 + W \cdot \mathbb{E}[f_{\text{dirty}}]\bigr)$$

With $M = 2^{21} = 2{,}097{,}152$ objects × `128 B` = **`256.00 MiB`** (`65,536` `4 KiB` pages, `32` objects/page) across $W = 8$ forked workers each reading only **`5%`** of objects ($K = 104{,}857$):
- **Unmitigated `fork`:** Uniform with-replacement sampling yields $\mathbb{E}[f_{\text{dirty}}] =$ **`79.81%`** (`0.798104`) of OS pages dirtied per worker → total RAM explodes to **`1,890.52 MiB`** (**`7.3848×`** amplification; exact distinct-object without-replacement hypergeometric sampling is even worse at **`80.63%`** / **`7.45×`**, and `2 MiB` THP multiplies fault granularity by `512×`!).
- **Mitigated (flat Arrow/`mmap` + `gc.freeze()` + `PEP 683`, `0.5%` metadata dirty):** total RAM = **`266.24 MiB`** (`1.0400×`), saving **`1,624.28 MiB`**.

```python
# W6-F03 executable verification (Python 3 stdlib)
import math
M, s_obj, s_page, W = 2**21, 128, 4096, 8
ram_p = (M * s_obj) / (1024**2)
P_tot = math.ceil((M * s_obj) / s_page)
K = int(0.05 * M)
f_dirty = 1.0 - (1.0 - 1.0 / P_tot) ** K
# Exact hypergeometric without-replacement check: 1 - prod_{j=0}^{31} (M - K - j) / (M - j)
p_clean_hyp = math.prod((M - K - j) / (M - j) for j in range(s_page // s_obj))
f_dirty_hyp = 1.0 - p_clean_hyp
ram_unmit = ram_p * (1.0 + W * f_dirty)
ram_mit = ram_p * (1.0 + W * 0.005)
assert math.isclose(f_dirty, 0.798104098, rel_tol=1e-6)
assert math.isclose(f_dirty_hyp, 0.806273, rel_tol=1e-4)
assert math.isclose(ram_unmit, 1890.517193, rel_tol=1e-6)
assert math.isclose(ram_unmit / ram_p, 7.38483279, rel_tol=1e-6)
assert math.isclose(ram_mit, 266.24, rel_tol=1e-9)
```

### 3.4 Complete `21` Cited Python PEPs Reference Table (Sorted Numerically)

| PEP | Title, Target Version & Verified Late-2026 Status | Official Specification URL |
| :---: | :--- | :--- |
| **`PEP 412`** | Key-Sharing Dictionary | `https://peps.python.org/pep-0412/` |
| **`PEP 552`** | Deterministic `.pyc` Files | `https://peps.python.org/pep-0552/` |
| **`PEP 562`** | Module `__getattr__` and `__dir__` (Python `3.7`) | `https://peps.python.org/pep-0562/` |
| **`PEP 604`** | Union Types `X \| Y` (`types.UnionType` runtime `isinstance()`, Python `3.10+`) | `https://peps.python.org/pep-0604/` |
| **`PEP 649`** | Deferred Evaluation of Annotations Using Descriptors (Python `3.14`) | `https://peps.python.org/pep-0649/` |
| **`PEP 659`** | Specializing Adaptive Interpreter (Python `3.11`, Final) | `https://peps.python.org/pep-0659/` |
| **`PEP 669`** | Low Impact Monitoring for CPython (`sys.monitoring`, Python `3.12`, Final) | `https://peps.python.org/pep-0669/` |
| **`PEP 683`** | Immortal Objects Using a Fixed Refcount (Python `3.12`, Final) | `https://peps.python.org/pep-0683/` |
| **`PEP 684`** | A Per-Interpreter GIL (Python `3.12`, Accepted) | `https://peps.python.org/pep-0684/` |
| **`PEP 688`** | Making the Buffer Protocol Accessible in Python (Python `3.12`) | `https://peps.python.org/pep-0688/` |
| **`PEP 690`** | Implicit Lazy Imports (**Rejected**; superseded by explicit `PEP 810`) | `https://peps.python.org/pep-0690/` |
| **`PEP 703`** | Making the Global Interpreter Lock Optional in CPython (`3.13` exp. / `3.14` supported) | `https://peps.python.org/pep-0703/` |
| **`PEP 734`** | Multiple Interpreters in the Stdlib (Python `3.14`, Accepted) | `https://peps.python.org/pep-0734/` |
| **`PEP 744`** | JIT Compilation (**Frozen `2026-06-05`** by Steering Council; `Python/jit.c` still in `3.16.0a2`/`main` as of `2026-12-09`) | `https://peps.python.org/pep-0744/` |
| **`PEP 768`** | Safe External Debugger Interface for CPython (Python `3.14`, Final) | `https://peps.python.org/pep-0768/` |
| **`PEP 779`** | Criteria for Supported Status for Free-Threaded Python (Python `3.14`, Final) | `https://peps.python.org/pep-0779/` |
| **`PEP 799`** | Dedicated Profiling Package (`profiling.sampling` / `Tachyon`, `1 kHz` def. / `1 MHz` max, Python `3.15`) | `https://peps.python.org/pep-0799/` |
| **`PEP 803`** | Stable ABI for Free-Threaded Builds (`abi3t`, Python `3.15+`, `PyO3 0.30.1`) | `https://peps.python.org/pep-0803/` |
| **`PEP 810`** | Explicit Lazy Imports (`lazy import`, Python `3.15`, Accepted) | `https://peps.python.org/pep-0810/` |
| **`PEP 836`** | JIT Go Brrr (**Withdrawn `2026-10-19`**; removal policy-scheduled for `3.16`) | `https://peps.python.org/pep-0836/` |
| **`PEP 3118`** | Revising the Buffer Protocol (Python `3.0`) | `https://peps.python.org/pep-3118/` |

---

## 4. Ruby (`CRuby 3.3–4.1`, `YJIT`, `ZJIT`, `TruffleRuby`)

- **`Ruby 4.0.0` (`2025-12-25`) → `Ruby 4.1.0-preview2` — `YJIT` (`LBBV`) vs `ZJIT` (SSA) vs `TruffleRuby` (`W6-M12`, `W6-A11`, `W6-P07`–`P10`):**
  - **`--rjit` Removed:** **`Ruby 4.0.0` removed `--rjit` (`ruby/rjit`)** — drop stale `--rjit` benchmark flags or experiments will fail or silently alter behavior.
  - **`YJIT`** (Shopify, Rust, **Lazy Basic Block Versioning `LBBV`**, ECOOP '15 / VMIL '21 / MPLR '23): production default in Ruby `3.4`/`4.0` and Rails 8 (`Ruby 4.1.0-preview2` adds Windows YJIT & Ractor local GC). Monitor `ratio_in_yjit`, `side_exit_count`, and `invalidation_count` (method redefinition / `eval` / `OpenStruct` storms), and bound per-worker executable RSS via `--yjit-mem-size` (never leave `--yjit-stats` on during timing runs).
  - **`ZJIT` Evolution (`4.0.0` Launch vs Late-2026 Progress):** Introduced experimentally in **`Ruby 4.0.0`** (`2025-12-25`, `--zjit`, SSA method-based JIT in Rust `1.85+`), initial `4.0.0` `ZJIT` beat the interpreter but trailed YJIT. By **late 2026**, Shopify's *Rails at Scale* engineering update reported `ZJIT` **matching YJIT throughput while cutting JIT memory `125 → 101 MiB`** on Storefront Renderer (`SFR`). Gate `--zjit` behind paired steady-state canary A/B tests tagged with exact CRuby commit/version (`W6-A11`).
  - **`TruffleRuby`** (GraalVM partial evaluation, PLDI '17): highest peak throughput on long-running pure-Ruby compute, trading heavier startup/memory footprint and C-extension compatibility friction.
- **`GVL` Contention vs `Ractor` Parallelism (`W6-M11`, `W6-A10`):** CRuby's Global VM Lock (`GVL`) serializes Ruby execution per Ractor. **CPU-only profilers (`StackProf` CPU mode) completely hide `GVL_wait`**, showing flat CPU flame graphs while multi-threaded Puma/Sidekiq `p99` explodes (`< 15%` GVL wait target in soak gates). Offload blocking C extensions via `rb_thread_call_without_gvl` and parallelize CPU work via Ruby `4.0+` **`Ractor::Port`** + `4.1` Ractor-local GC.
- **Heap Layout, `GC.compact`, `VWA` & `MALLOC_ARENA_MAX` (`W6-M13`, `W6-A11`):** Ruby `3.3+` uses **Variable Width Allocation (`VWA`)** multi-size pools (`40/80/160/320/640 B`, inspected via `GC.stat_heap`). Call `GC.compact` once in Puma `before_fork` to pack CoW pages (never on hot request paths). On glibc Linux, set **`MALLOC_ARENA_MAX=2`** or preload **`jemalloc`** (`unarchived 2026-03-02`, `W2-T01`) to stop `8 × cores` arena RSS bloat.
- **Verified Ruby Tooling Stack:**
  - **`Vernier v1.12.0 (2026-10-26)`** (`W6-T18`, `MIT`): Requires Ruby `3.3+`; GVL-aware sampler using CRuby `rb_internal_thread_add_event_hook` exporting `running` vs `stalled (GVL wait)` vs `idle` timelines to Firefox Profiler. **Preserved Epistemic Caveat (`W6-M11`):** exact `%` overhead of `Vernier` GVL thread hooks is workload-dependent (`[UNVERIFIED — MEMORY]`).
  - **`StackProf v0.2.28 (2026-02-13)`** (`W6-T19`, `MIT`): Lightweight `SIGPROF`/`SIGALRM`/object sampling for single-threaded scripts. **Preserved Epistemic Caveat (`W6-T19`):** exact `%` overhead at `1 kHz` default is workload-dependent (`[UNVERIFIED — MEMORY]`).
  - **`rbspy v0.56.0 (2026-11-19)`** (`W6-T20`, `MIT`): Out-of-process Rust `100 Hz` sampler for live production attachment without code edits.
  - **`benchmark-ips v2.15.1 (2026-05-21)`** (`W6-T21`, `MIT`) & **`memory_profiler v1.1.0 (2024-09-17)`** / `benchmark-memory v0.2.0 (2021-11-03)` (`W6-T22`, `MIT`; high allocation-hook overhead — run strictly in separate passes from wall timing).

---

## 5. PHP (`8.3–8.5`, OPcache, IR JIT, Persistent Workers)

- **`PHP 8.5.0` (`2025-11-20`) Core OPcache & Interned Strings Cliff (`W6-M14`, `W6-A14`):** `PHP 8.5` statically compiled **OPcache into core (always enabled)**. Tune **`opcache.preload`**, disable `opcache.validate_timestamps=0` in production, and raise **`opcache.interned_strings_buffer`** from the `8 MiB` default (which saturates on large Symfony/Laravel codebases) to `32–64 MiB` **while simultaneously increasing `opcache.memory_consumption`** (`>= 256 MiB`, since interned strings carve out of the same pool and trigger `oom_restarts`). Inspect via `opcache_get_status(false)` (never pass `true` on hot paths).
- **PHP `8.4`/`8.5` OPcache & IR JIT Defaults (`W6-A14`):** `PHP 8.4`/`8.5` introduced the **IR JIT framework** and set exact defaults: **`opcache.jit = disable`**, **`opcache.jit_buffer_size = 64M`**, and **`opcache.enable_cli = 0`**. Setting only `opcache.jit_buffer_size` silently leaves JIT OFF, and CLI microbenchmarks leave OPcache OFF unless `opcache.enable_cli=1` is passed — explicitly configure and log `opcache_get_status(false)['jit']` in benchmark metadata.
- **PHP-FPM vs Persistent Workers (`FrankenPHP`, `RoadRunner`, `Swoole`, `W6-M15`, `W6-T28`, `W6-A12`, `W6-F04`):**
  - **`FrankenPHP v1.14.1`** (`2026-12-03`, `W6-T28`, `MIT`, Go/Caddy + PHP ZTS), **`RoadRunner`** (`MIT`, v3, Go supervisor + process-isolated workers over Goridge IPC), and **`Swoole v6.3.1`** (`2026-12-07`, `Apache-2.0`, native Win32/IOCP) eliminate per-request cold-boot overhead (`3.85×` gain in `W6-F04`), **but introduce state bleed and linear memory drift $\hat{\beta}_{\text{leak}}$ (`KiB/request`)**.
  - **Soak-Gate & Jitter Rule:** Measure OLS slope $\hat{\beta}_{\text{leak}}$ across steady-state requests (`W6-M15`) for both Zend heap (`memory_get_usage(true)`) and OS `RSS` (capturing ZTS C-extension leaks), enforce bounded `max_requests`/`max_jobs` (`W6-F04`), and **jitter worker recycle thresholds by `±15%`** so workers never restart simultaneously in a thundering herd.
- **Verified PHP Profiling & Benchmarking Stack:**
  - **`PHPBench v1.7.1 (2026-11-21)`** (`W6-T23`, `MIT`): Isolated subprocess PHP microbenchmarking with OPcache/JIT matrix control and `--assert` regression checks.
  - **`Excimer v1.2.7 (2026-07-30)`** (`W6-T24`, `Apache-2.0`, canonical repo `wikimedia/php-excimer`): Wikimedia's POSIX `timer_create` production sampling profiler (`< 1%` overhead, ZTS/FrankenPHP-safe, OTel/Speedscope/flamegraph output).
  - **`SPX v0.4.22 (2025-10-14)`** (`W6-T25`, `GPL-3.0-or-later`, pushed `2026-11-18`, dev/staging copyleft caution): `22` built-in metrics + zero-dependency web timeline UI (RSS & I/O counters Linux-only).
  - **`XHProf` (`longxinH/xhprof`, `W6-T26`, `Apache-2.0`):** Active PHP 7/8 fork replacing **ARCHIVED `tideways/php-xhprof-extension` (`v5.0.4`)**.
  - **`php-meminfo v1.1.1 (2021-02-17)`** (`W6-T27`, `MIT`, **`Slow-Maintenance`**, last push `2024-02-18`): Offline Zend symbol-table leak graph analyzer (`meminfo_dump()`).
  - **`Xdebug` Slowdown Trap & Commercial Boundary (`W6-A13`):** Leaving `zend_extension=xdebug` loaded invalidates every timing/JIT benchmark (`php -m | grep -i xdebug` preflight ban). **Preserved Epistemic Caveat (`W6-A13`):** exact `Xdebug` slowdown multiplier across PHP `8.4`/`8.5` modes is call-density-dependent (`[UNVERIFIED — MEMORY]`). Commercial **`Blackfire`** (`NON-OSI-COMMERCIAL` SaaS — published open SDK/integration code does not make the service libre) is segregated from `0 €` OSS stacks.

### 5.1 Worked Formula `W6-F04` — PHP-FPM vs Persistent Worker Throughput & Recycle Tradeoff

$$X_{\text{FPM}} = \frac{W}{t_{\text{boot}} + t_{\text{req}}}, \qquad X_{\text{pers}}(R) = \frac{W}{t_{\text{req}} + t_{\text{restart}} / R}, \qquad R_{\max} = \left\lfloor \frac{M_{\text{budget}}/W - M_{\text{base}}}{\ell} \right\rfloor, \qquad M_{\text{peak}}(R) = W(M_{\text{base}} + \ell R)$$

With $W = 16$ workers, $t_{\text{boot}} = 18\text{ ms}$, $t_{\text{req}} = 6\text{ ms}$, $t_{\text{restart}} = 120\text{ ms}$, $M_{\text{base}} = 45\text{ MiB}$, leak $\ell = 0.08\text{ MiB/req}$, budget $M_{\text{budget}} = 2{,}048\text{ MiB}$:
- **PHP-FPM:** `666.67 req/s`, stable `720.00 MiB`.
- **Unrecycled Persistent ($R \to \infty$):** `2,666.67 req/s` theoretical ceiling, but **OOM-kills at `1,038` reqs/worker (`6.23 s` of full load!)**.
- **Max Safe Recycle (`R_max = 1,037`):** `2,616.21 req/s` (`3.9243×` FPM), `2,047.36 MiB`.
- **Conservative Recycle (`R_safe = 500`, jittered `±15%` = `425–575`):** **`2,564.10 req/s`** (**`3.8462×` FPM**, retaining **`96.15%`** of $X_\infty$) while capping RAM at **`1,360.00 MiB`** (`33.59%` safety headroom).

```python
# W6-F04 executable verification (Python 3 stdlib)
import math
w, tb, tr, tre, mb, leak, bud = 16, 0.018, 0.006, 0.120, 45.0, 0.08, 2048.0
x_fpm, x_inf = w / (tb + tr), w / tr
r_max = math.floor((bud / w - mb) / leak)
x_safe = w / (tr + tre / 500)
m_safe = w * (mb + leak * 500)
assert math.isclose(x_fpm, 666.666667, rel_tol=1e-6) and r_max == 1037
assert math.isclose(((r_max + 1) * w) / x_inf, 6.228, rel_tol=1e-6)
assert math.isclose(x_safe, 2564.102564, rel_tol=1e-6) and math.isclose(x_safe / x_inf, 0.961538, rel_tol=1e-6)
assert math.isclose(m_safe, 1360.0, rel_tol=1e-9)
```

---

## 6. `LuaJIT` Trace-Abort Cliff & Additional Language & Execution Models

### 6.1 `LuaJIT` / OpenResty / Envoy Lua Filter Trace-Abort Cliff

In **NGINX/OpenResty**, **Kong API Gateway**, **Envoy Lua HTTP filters**, and **Valkey Lua scripting**, **`LuaJIT`** (`github.com/LuaJIT/LuaJIT`, `MIT`, active push `2026-11-28`) compiles hot execution loops via a **trace compiler** rather than a method JIT.
- **NYI Trace-Abort Cliff (`10×–50×` Tail Penalty):** `LuaJIT` delivers near-C throughput *only* while execution stays on recorded traces. Encountering a single **NYI (Not Yet Implemented)** bytecode or C-API boundary inside a hot path (such as `pairs()` iteration on hashes, Lua pattern matching `string.find`/`gsub` instead of `ngx.re` PCRE, un-FFI'd C calls, or exceeding `maxtrace`/`maxmcode` side-exit budgets) triggers **trace aborts and silent interpreter fallback (`10×–50×` latency cliff)** — structurally analogous to V8 IC megamorphism (`W6-M04`) and CRuby YJIT side-exits (`W6-M12`).
- **Mandatory Audit Workflow:** Before blaming upstream network I/O in OpenResty/Envoy proxies, inspect live trace compilation and abort reasons with **`jit.v`** (trace log) and **`jit.dump`** (IR + emitted machine code), then correlate live interpreter vs compiled-trace CPU shares using **`openresty/stapxx`** (`ngx-lj-lua-stacks`) or Linux **`perf`** flame graphs.

### 6.2 Additional Language & Execution Models Reference Table

For scientific, HPC, functional, scripting, and hosted-VM workloads outside the primary families above, hold the exact execution invariants fixed and pair local microbenchmarks with uninstrumented end-to-end validation:

| Language / Execution Model | What Must Be Held Fixed | Experiment Design & Canonical OSS Reference |
| :--- | :--- | :--- |
| **`Julia`** | Julia/compiler revision, method specialization, first-invocation compilation, global vs interpolated inputs (`$x`) | Separate compilation/TTFX from hot numeric kernels; interpolate external values to prevent global type instability (`JuliaCI/BenchmarkTools.jl`, `MIT`). |
| **`R`** | Interpreter version, input materialization, `ALTREP`/lazy state, GC, and native BLAS thread count | Retain equality checks alongside allocation/GC columns (`r-lib/bench`, `MIT`); native BLAS calls can spawn hidden worker threads. |
| **`Fortran`, C/Fortran `MPI` & `OpenMP 6.0`** | Compiler flags, column/row array layout, rank/thread placement, collective barriers, and clock scope | Separate per-rank compute from collective barrier wait; report rank distributions and whole-job elapsed time (`MPI_Wtime`, OpenMP 6.0 spec). |
| **`Haskell/GHC` & `OCaml`** | Forcing/evaluation depth (`NFData`/strict evaluation), GC mode, data shape, and RTS options | Force the exact result consumed by the caller and retain the correctness oracle (`Bodigrim/tasty-bench` `MIT` or `haskell/criterion` `BSD-3-Clause` — replacing **archived `vincenthz/hs-gauge`**; GHC profiling cost centres alter optimization; OCaml **`janestreet/memtrace`** samples allocations). |
| **`Dart`** | Debug/JIT vs Profile vs Release/AOT build mode, target platform, and Impeller/Skia rendering backend | Correlate Dart DevTools CPU profiles with frame timing and uninstrumented release journeys ([`../07-frameworks/mobile-desktop-games.md`](../07-frameworks/mobile-desktop-games.md)). |
| **`Lua`/`LuaJIT` & `Perl`** | VM selection, native extensions, tracing JIT state (`LuaJIT`), and interpreter/worker lifetime | Inspect `jit.v`/`jit.dump` / `luajit.org/ext_profiler.html` or Perl `Devel::NYTProf`, then confirm externally with collection off. |
| **`Shell` & Subprocess Pipelines** | Shell startup, builtins vs external binaries, pipes, parsing, locale (`LC_ALL=C`), OS page cache, and full child tree | Measure the entire command including startup and wait for every pipeline stage (`sharkdp/hyperfine v2.0.0`, `MIT OR Apache-2.0`); isolate shell spawn cost on short commands. |
| **`MATLAB` / `Octave`** | Backend, vectorization, copy-on-write, startup, data transfer, and numerical precision | Compare fixed inputs at matched numerical tolerance (`timeit` / Octave `profile`); `MATLAB` is proprietary (`NON-OSI-COMMERCIAL`) — verify semantic equivalence before substituting Octave. |
| **Embedded Firmware & Real-Time** | Board, firmware, compiler, hardware timer (`DWT->CYCCNT`), interrupts, SRAM/Flash placement, power rail, and physical I/O | Separate task deadline traces, processor throughput (`eembc/coremark`), and certified `WCET` ([`../02-silicon-binary-compiler-formal.md`](../02-silicon-binary-compiler-formal.md)). |
| **JVM/CLR Hosted Languages (`Clojure`, `F#`, `IronPython`)** | Underlying host VM (`HotSpot` / `CoreCLR`), JIT/GC configuration, and host interop marshaling | Specify the host implementation explicitly: `Clojure` inherits JVM `JMH`/`JFR`/`async-profiler`; `F#` and `IronPython` inherit `.NET` RyuJIT/GC/`BenchmarkDotNet` rules ([`managed-jit-gc.md`](./managed-jit-gc.md)). |

---

## 7. Decision Matrices, Support Matrix, Quarantines & Epistemic Ledger

### 7.1 Cross-Ecosystem Selection Matrix (`W6`)

| Ecosystem | Production Runtime / Acceleration | Primary Microbench | Production Sampling | Dev Deep-Dive & Memory Audit | #1 Structural Cliff |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **JS / TS** | Node `24.24.0` / `26.15.0` LTS (V8 `13.6`/`14.6`), Bun `v1.4.5` (JSC), Deno `v2.9.9`, `workerd v1.20261208.1`, `TypeScript 7.0.2` (`bin.tsc`) | `mitata 1.0.34` (`W6-T01`), `cronometro 7.0.1` (`W6-T03`), `deno bench` (`W6-T08`) | `0x 6.0.0` (`W6-T04`), `bun --cpu-prof-md` (`W6-T07`), Node `--cpu-prof` | V8 `tools/system-analyzer` (`Indicium`) + `--log-ic --trace-deopt` *(NOT archived `deoptexplorer-vscode`)* | `ELU`≠CPU (`W6-F01`), `external` includes `arrayBuffers`, Node Pointer Comp OFF, `workerd` `CPU-ms`/`128 MiB` cap. |
| **Python (`3.11–3.16`)** | CPython `3.14.5+`/`3.15` (`PEP 659`/`703`/`779`), Arrow `PyCapsule`, `PyO3 0.30.1` (`abi3t`), `Cython`/`mypyc`/`Numba`/`PyPy 8.1.1` | `pyperf 2.11.0` (`W6-T10`), `pytest-benchmark 5.3.1` (`W6-T11`), `asv 0.6.6` (`W6-T12`) | `Tachyon` (`3.15+`, `W6-T17`), `py-spy 0.4.4` (`W6-T15`), `Austin 4.1.0` (`W6-T16`) | `Memray v1.21.0` (`W6-T13`), `Scalene v2.4.0` (`W6-T14`, Windows mem since `2.0+`), `smaps_rollup` | `PEP 744` frozen (`jit.c` still in `3.16` dev); `3.14.5` GC revert; `PYTHONMALLOC=malloc` ignored on free-threaded; `fork` CoW `7.38×` blowup (`W6-F03`); `cProfile` distorts `PEP 659`. |
| **Ruby (`3.3–4.1`)** | CRuby `4.0`/`4.1-preview2` + **YJIT** (`--yjit-mem-size`, no `--rjit`); canary-gate **ZJIT** (`--zjit`) | `benchmark-ips 2.15.1` (`W6-T21`) + `benchmark-memory` (`W6-T22`) | `Vernier v1.12.0` (`W6-T18`), `rbspy v0.56.0` (`W6-T20`) | `Vernier` GVL timeline, `memory_profiler` (`W6-T22`), `StackProf v0.2.28` (`W6-T19`) | GVL invisible to CPU-only profilers; glibc arena RSS bloat (`MALLOC_ARENA_MAX=2` / `jemalloc`); `GC.compact` pre-fork. |
| **PHP (`8.3–8.5`)** | PHP `8.5` core OPcache; PHP-FPM vs `FrankenPHP v1.14.1` / `RoadRunner` / `Swoole v6.3.1` | `PHPBench v1.7.1` (`W6-T23`, zero `Xdebug`) | `Excimer v1.2.7` (`W6-T24`, `< 1%`) | `SPX v0.4.22` (`W6-T25`), `longxinH/xhprof` (`W6-T26`), `php-meminfo v1.1.1` (`W6-T27`) | `opcache.jit=disable`, `64M` buffer & `enable_cli=0` defaults; `8 MiB` interned strings exhaustion; persistent worker leak/state bleed (`W6-F04`). |
| **`LuaJIT`** | OpenResty / Kong / Envoy Lua (`LuaJIT/LuaJIT`, `MIT`) | `wrk2` / `Nighthawk` (`W9-T02`/`T04`) | `openresty/stapxx`, Linux `perf` | `jit.v`, `jit.dump` | NYI opcode / C-API trace aborts (`10×–50×` fallback cliff). |

### 7.2 Reconciled 7-Column OS / VM / HW Support Matrix (`W6`)

| Canonical Tool (`ID`) | Linux Bare-Metal | Linux Cloud/KVM VM | Containers/K8s | macOS (Apple Silicon) | Windows | Mobile (iOS/Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mitata 1.0.34`** (`W6-T01`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(CLI JS runtime harness)` | `PARTIAL(browser bundle; coarsened timer)` |
| **`cronometro 7.0.1`** (`W6-T03`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(requires Node worker_threads)` | `UNSUPPORTED(requires Node worker_threads)` |
| **`0x 6.0.0`** (`W6-T04`) | `FULL` | `PARTIAL(kernel-tracing needs paranoid<=1)` | `PARTIAL(V8 tick native; kernel-tracing needs CAP_PERFMON)` | `FULL` | `PARTIAL(V8 tick mode only; no Linux perf)` | `UNSUPPORTED(Node CLI profiler)` | `UNSUPPORTED(use Chrome DevTools/Perfetto)` |
| **`Bun v1.4.5`** (`W6-T07`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(server/CLI runtime)` | `UNSUPPORTED(server/CLI runtime)` |
| **`workerd v1.20261208.1`** (`W6-T09`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(local dev builds; Linux primary prod)` | `UNSUPPORTED(edge/server runtime)` | `UNSUPPORTED(edge/server runtime)` |
| **`pyperf 2.11.0`** (`W6-T10`) | `FULL` | `PARTIAL(system tune blocked in VM)` | `PARTIAL(system tune needs host privs)` | `PARTIAL(no Linux system tune/pinning)` | `PARTIAL(no Linux system tune)` | `UNSUPPORTED(multi-process CLI harness)` | `UNSUPPORTED(no OS subprocess spawning)` |
| **`Memray v1.21.0`** (`W6-T13`) | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(Linux and macOS only)` | `UNSUPPORTED(Linux and macOS only)` | `UNSUPPORTED(native POSIX allocator hooks)` |
| **`Scalene v2.4.0`** (`W6-T14`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(CPU and full memory profiling supported since Scalene 2.0+; native/GPU features platform-specific)` | `UNSUPPORTED(desktop/server Python)` | `UNSUPPORTED(native signal/allocator hooks)` |
| **`py-spy 0.4.4`** (`W6-T15`) | `FULL` | `FULL` | `PARTIAL(requires SYS_PTRACE)` | `PARTIAL(requires root/sudo for task_for_pid)` | `FULL` | `UNSUPPORTED(host memory read APIs)` | `UNSUPPORTED(host memory read APIs)` |
| **`Tachyon`** (`W6-T17`) | `FULL` | `FULL` | `PARTIAL(PID attach needs SYS_PTRACE)` | `PARTIAL(PID attach needs Mach privs)` | `FULL` | `UNSUPPORTED(out-of-process attach unavailable)` | `UNSUPPORTED(out-of-process attach unavailable)` |
| **`Vernier v1.12.0`** (`W6-T18`) | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(POSIX pthread/signal CRuby profiler)` | `UNSUPPORTED(CRuby server profiler)` | `UNSUPPORTED(CRuby server profiler)` |
| **`rbspy v0.56.0`** (`W6-T20`) | `FULL` | `FULL` | `PARTIAL(requires SYS_PTRACE)` | `PARTIAL(requires root/sudo for task_for_pid)` | `PARTIAL(Windows x64; CRuby offsets lag Linux)` | `UNSUPPORTED(host memory sampler)` | `UNSUPPORTED(host memory sampler)` |
| **`Excimer v1.2.7`** (`W6-T24`) | `FULL` | `FULL` | `FULL` | `PARTIAL(Linux POSIX timer_create primary)` | `UNSUPPORTED(requires POSIX timer_create)` | `UNSUPPORTED(PHP server extension)` | `UNSUPPORTED(PHP server extension)` |
| **`FrankenPHP v1.14.1`** (`W6-T28`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(Windows builds added 2026; Linux prod)` | `UNSUPPORTED(server runtime)` | `UNSUPPORTED(server runtime)` |

### 7.3 Archived, Unmaintained & Commercial Non-Recommendation Quarantine

| Quarantined Tool | License / Model | Verified Status (`2026-12-09`) | Approved Active Replacement |
| :--- | :--- | :--- | :--- |
| **`microsoft/typescript-go`** | `Apache-2.0` | **`Archived (2026-08-31)`** (`tsgo` preview-only) | Shipped **`npm typescript@7.0.2`** (`bin.tsc`) in `microsoft/TypeScript`. |
| **`bestiejs/benchmark.js`** | `MIT` | **`Archived (pushed 2022-12-22)`** | `mitata 1.0.34`, `tinybench 6.2.5` (`vitest bench`), or `cronometro 7.0.1`. |
| **`microsoft/deoptexplorer-vscode`** (`W6-T05`) | `MIT` | **`Archived (2026-10-02)`** (final `v1.1.2`, `2023-05-31`) | **V8 built-in `tools/system-analyzer` (Turbolizer / `Indicium`)** + CLI `--log-ic --trace-deopt`. |
| **`google/tachometer`** (`W7-T10`) | `BSD-3-Clause` | **`Archived (2026-09-04)`** | Paired `Playwright v1.65.2`/`Browsertime v29.6.0` or `mitata 1.0.34`. |
| **`vincenthz/hs-gauge`** | `BSD-3-Clause` | **`Archived (pushed 2022-08-30)`** | `Bodigrim/tasty-bench` (`MIT`) or `haskell/criterion` (`BSD-3-Clause`). |
| **`Clinic.js`** (`clinicjs/node-clinic`) | `MIT` | **Unmaintained** (`archived=false`, explicit README disclaimer) | `0x v6.0.0` (`W6-T04`), Node `--cpu-prof`/`--heap-prof`, `ELU`/`ELD`. |
| **`Deoptigate`** (`thlorenz/deoptigate`) | `MIT` | **Superseded** | V8 `tools/system-analyzer` (`Indicium`) + `--log-ic --trace-deopt`. |
| **`tideways/php-xhprof-extension`** | `Apache-2.0` | **`Archived (v5.0.4)`** | `longxinH/xhprof` (`W6-T26`) or Wikimedia `Excimer v1.2.7` (`W6-T24`). |
| **`Blackfire`** (Platform.sh / Upsun) | **`NON-OSI-COMMERCIAL`** | Active commercial SaaS/APM (OSS SDK ≠ libre product) | Segregated from `0 €` OSS stacks; use `Excimer` + `SPX` + `PHPBench`. |
| **`Xdebug`** (Profiler mode) | `Xdebug-1.03` | Debug tool ONLY (`W6-A13`) | **Hard-banned from timed benchmarks**; use `Excimer`/`SPX`/`XHProf`. |

### 7.4 Preserved `[UNVERIFIED — MEMORY]` Epistemic Index (`6` Workload-Dependent Overhead Ranges)

1. **`W6-M03` (Node.js `--heap-prof` overhead `%`):** Exact allocation-rate-dependent sampling overhead percentage for `--heap-prof` (`[UNVERIFIED — MEMORY]`).
2. **`W6-M08` (CPython `-X importtime` overhead `%`):** Exact module-graph-dependent per-import timestamp logging overhead on cold imports (`[UNVERIFIED — MEMORY]`).
3. **`W6-M09` (`Scalene` geometric-mean overhead `%`):** Exact single OSDI '23 geometric-mean overhead across workloads (paper/docs report `~10%–35%` across workloads rather than one universal SPEC constant, `[UNVERIFIED — MEMORY]`).
4. **`W6-M11` (`Vernier` GVL hook overhead `%`):** Exact native CRuby thread-hook overhead percentage from `jhawthorn/vernier` (`[UNVERIFIED — MEMORY]`).
5. **`W6-T19` (`StackProf` sampling overhead `%`):** Exact `1 kHz` default sampling overhead percentage (`[UNVERIFIED — MEMORY]`).
6. **`W6-A13` (`Xdebug` slowdown multiplier):** Exact measured slowdown factor across PHP `8.4`/`8.5` workloads for `xdebug.mode=profile` vs `develop` vs unloaded (`[UNVERIFIED — MEMORY]`).

---

## 8. Cross-Links

- **Up & Foundations:** [Index](../index.md) · [Measurable Dimensions Matrix](../01-measurable-dimensions-matrix.md) · [Memory, OS, I/O & Network](../04-memory-caches-os-io-network-energy.md) · [Scientific Methodology & Statistics](../05-scientific-methodology-and-statistics.md)
- **Sibling Language Pages:** [Systems & Portable Compilation Languages](./systems.md) · [Managed, JIT & GC Languages](./managed-jit-gc.md)
- **Downstream Frameworks & Blueprints:** [Frontend Web (V8/CWV/LoAF)](../07-frameworks/frontend-web.md) · [Backend, Distributed & Edge (workerd/PHP/LuaJIT)](../07-frameworks/backend-distributed-edge.md) · [AI & LLM Serving (Python/Arrow/CoW)](../07-frameworks/ai-llm-serving.md) · [Node/TS Apps Blueprint](../08-e2e-app-blueprints/node-ts-apps.md) · [Full-Stack Web Blueprint](../08-e2e-app-blueprints/fullstack-web.md) · [Python/AI/GPU Blueprint](../08-e2e-app-blueprints/python-ai-gpu.md)
- **Reference Registers:** [Master OSS Tools Catalog](../09-oss-tools-catalog.md) · [Industrial Case Studies](../10-industrial-case-studies-and-agentic-perf.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md) · [Verification Ledger](../12-verification-ledger-and-cross-model-protocol.md)
