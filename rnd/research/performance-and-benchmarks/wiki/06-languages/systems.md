# 06a — Systems & Portable Compilation Languages (Rust, C/C++, Zig, Swift, WebAssembly/WASI)

[← Wiki Index](../index.md) | [Previous: 05 Scientific Methodology & Statistics](../05-scientific-methodology-and-statistics.md) | [Next: 06b Managed, JIT & GC](./managed-jit-gc.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

> **Quick Navigation & Key Takeaways**
> - **Dual-Gate Native Discipline:** Pair deterministic CI counters (`gungraun 0.20.1` Callgrind `Ir`, `dhat-rs`, `Counting<A>`, `std::pmr::null_memory_resource()`, Wasm `fuel`) with quiet-host real-silicon gates (`tango-bench v0.9.0`, `Google Benchmark v1.10.0`, `ankerl::nanobench v4.6.0` Active, `poop 0.5.0`, `ordo-one/benchmark 1.43.2`); hard-ban sanitizers from timed runs.
> - **Critical 2026 Toolchain Updates:** **`Rust 1.100.1`** (`[profile.bench]` inherits `release`, default `codegen-units = 16` unless overridden; `Tokio 1.54.1` metrics require `64`-bit atomics); **`tango-bench v0.9.0`** uses a **concurrent lock-step shared-memory commpage barrier** (with Windows CI `windows-2022`); **`Zig 0.17.1`** (`2026-11-02`) renamed `lang.Optimize` modes to **`debug`/`safe`/`fast`/`small`**; **`KDE/heaptrack v1.5.0`** is **`HOST-ONLY`** on macOS (builds `heaptrack_gui`/`heaptrack_print` offline).
> - **Linker, Unwinding & Wasm Boundaries:** `LLD` `--shuffle-sections` / `--randomize-section-padding` are **ELF-only** (use native order files on Mach-O/COFF); mainline `torvalds/linux` (`v6.17`–`v7.4-rc6`) merges deferred **FP** unwinding (`UNWIND_USER_TYPE_FP`) only (eBPF `.eh_frame` for FP-less ELF); **`WebAssembly 3.0`** is live standard (`2025-09-17`), **`Wasmtime v51.0.1`** selects `Winch` *or* `Cranelift` (not adaptive tier-up), and linear-memory growth adds logical bytes ≠ host physical RSS.
> - **Sections:** [1. Architectural Axes](#1-architectural-axes-of-native--portable-compilation-performance) · [2. Rust 1.99–1.100.1](#2-rust-19911001) · [3. C & C++20–26](#3-c--c-c23--c2026) · [4. Zig 0.15–0.17](#4-zig-015017) · [5. Swift 6.2–6.4](#5-swift-6264--objective-c) · [6. WebAssembly 3.0 & WASI 0.3](#6-webassembly-2030--wasi-0203--component-model) · [7. Selection, Support Matrix & Quarantine](#7-cross-language-tool-selection-parity-checklist--support-matrix)

---

> **Canonical Scope (`W4`):** Ahead-of-Time (AOT) native languages (**Rust `1.99–1.100.1`**, **C23 / C++20–26**, **Zig `0.15–0.17`**, **Swift `6.2–6.4` / Objective-C**) and portable sandboxed compilation targets (**WebAssembly `2.0–3.0` & `WASI 0.2–0.3` / Component Model**). All versions, licenses, formulas, and support-matrix cells are cross-model verified (`2026-12-09`).

## 1. Architectural Axes of Native & Portable Compilation Performance

Unlike garbage-collected managed VMs ([`managed-jit-gc.md`](./managed-jit-gc.md)) or dynamic scripting runtimes ([`dynamic-scripting.md`](./dynamic-scripting.md)), systems languages compile directly to machine code (or sandboxed linear-memory/WasmGC bytecode compiled via single-pass or optimizing backends). Performance engineering shifts from GC pause budgets to six structural axes:

1. **Compiler Optimization & Code Layout:** LTO granularity (`lto = "off"` vs `lto = false` vs `"thin"`/`"fat"`), `codegen-units`, monomorphization/template/`comptime` code bloat (`W4-M02`), held-out Profile-Guided Optimization (`PGO`), post-link layout (`LLVM BOLT` / `Propeller`, `W1-A12`), and whole-module generic specialization (`WMO` in Swift).
2. **Explicit Memory Management Without Tracing GC:** Allocator contention and arena opacity (`mimalloc`, `jemalloc` unarchived `2026-03-02`, `musl mallocng`, Rust `GlobalAlloc`/`Allocator`, C++ `std::pmr`, Zig `std.mem.Allocator`/`SmpAllocator`/`DebugAllocator`), Swift Automatic Reference Counting (`ARC`) atomic traffic and Copy-on-Write (`CoW`) uniqueness checks (`W4-M08`, `W4-M09`), and Wasm linear-memory guard pages vs WasmGC managed heaps.
3. **Zero-Cost Abstraction Boundaries & Overhead Cliffs:** Rust `#[cold]`/`cold_path`/`large_futures`; C++20 coroutine `HALO` elision failure (`W4-P05`) and Itanium exception unwinding (`.eh_frame` bloat + global unwinder mutex `W4-P07`); Swift `any P` `> 24 B` existential boxing (`W4-F04`); WebAssembly JS↔Wasm and Canonical ABI copy/transcoding breakeven (`W4-F03`).
4. **Concurrency & I/O Models:** Work-stealing readiness async (`Tokio`), fixed core-width cooperative pools (`Swift Concurrency`), and shared-nothing thread-per-core completion async (`Seastar`, `compio`, `monoio`, `glommio`, WASI 0.3 native completion async) (`W4-A12`, `D22`).
5. **Deterministic vs Real-Silicon Metrology:** Separating zero-noise instruction/allocation counting (`gungraun` Callgrind/DHAT, `dhat-rs`, `Counting<A>`, Wasm `fuel`) from paired hardware microbenchmarking (`tango-bench`, `Google Benchmark v1.10.0`, `ankerl::nanobench v4.6.0`, `poop 0.5.0`, `zBench`, `ordo-one/benchmark 1.43.2`) while hard-banning sanitizers from timed gates (`W4-A07`).
6. **Binary Layout & Unwinding Discipline:** Marginalizing static binary layout bias (`Mytkowicz 2009`, `W1-P08`) with **ELF `ld.lld --shuffle-sections`** (or format-native order files on Mach-O/COFF — [02-silicon-binary-compiler-formal.md](../02-silicon-binary-compiler-formal.md)) across `K >= 5` layout seeds modeled as Kalibera–Jones Level 3 (`W3-F13`), and using Linux `6.17`/`6.19+` deferred FP unwinding (`UNWIND_USER_TYPE_FP`) or eBPF `.eh_frame` tables (noting in-kernel `.sframe` parsing is NOT merged in mainline `torvalds/linux` as of `v7.4-rc6` — [`04-memory-caches-os-io-network-energy.md`](../04-memory-caches-os-io-network-energy.md)).

```mermaid
flowchart LR
    subgraph DualGate["Dual-Gate Native Metrology"]
        S2a["Stage 2a: Deterministic PR Gate\ngungraun Ir / dhat-rs / CountingAllocator\nordo-one MallocInterposer / Wasm fuel"]
        S2b["Stage 2b: Quiet-Host Timed Gate\ntango-bench / Google Benchmark / poop\nELF LLD Layout Seeds -> W3 Holm + TOST/ROPE"]
    end
    subgraph Targets["Systems & Portable Targets"]
        RS["Rust 1.99–1.100.1\nCargo LTO · Tokio 1.54.1 · compio · BOLT 23"]
        CPP["C23 / C++20–26\nstd::pmr · HALO · P2544R0 · Tracy v0.15.0"]
        ZIG["Zig 0.15–0.17.1\nlang.Optimize (debug/safe/fast/small) · std.Io · poop"]
        SW["Swift 6.2–6.4\nARC/CoW · some P / WMO · ~Copyable · Xcode 27.2"]
        WASM["Wasm 3.0 / WASI 0.3\nWasmtime v51.0.1 (Winch OR Cranelift) · WAMR"]
    end
    Targets --> S2a
    Targets --> S2b
```

---

## 2. Rust (`1.99–1.100.1`)

### 2.1 Deterministic vs Real-Silicon Benchmarking & Profiling

| Tool / Primitive | Card ID | License & Verified Release | Mechanism & Best-Fit Use Case | Critical Pitfalls & Operational Guards |
| :--- | :---: | :--- | :--- | :--- |
| **`gungraun`** *(ex-`iai-callgrind`)* | `W4-T01` | `MIT OR Apache-2.0` (`0.20.1`, `2026-11-28`; Goodfetch pin `=0.20.0`) · external `Valgrind 3.28.0` (`GPL-3.0-or-later`, relicensed since `3.26.0`) | Deterministic pre-merge CI gate via Valgrind `Callgrind` `Ir` (default, `lib.rs:331`), `DHAT`, `Cachegrind`, `Massif`, `BBV`. | `Ir` (`W4-M01`) ignores memory stalls & IPC; `Cachegrind` defaults to `--cache-sim=no` since `3.21.0`; split `MiMalloc` (instructions) from `std::alloc::System` (DHAT) because Valgrind DHAT is blind behind user-space arena allocators (`W4-A05`). |
| **`tango-bench`** (`bazhenov/tango`) | `W4-T02` | `MIT` (`v0.9.0`, CI on `ubuntu-22.04`, `macos-14`, `windows-2022`) | Fast real-silicon A/B comparison spawning `2` child processes (`cli.rs:377`) synchronized across a **concurrent lock-step shared-memory commpage barrier** (`doc/commpage.md`, `worker.rs`), emitting paired-diff $\|z\| \ge 2.6$ and `0.5%` default noise floor (`lib.rs:333,339`). | **Disambiguation (`W4-A03`, `D21`):** NOT a same-process paired Welch $t$-test AND distinct from serial `AB`/`BA` blocks (concurrent execution shares L3/bandwidth/thermal envelopes). Cancels common-mode thermal/DVFS drift (`W4-F01`), **not** static layout bias across compilations (`W1-A11`). For $m > 1$ CI benchmarks, pipe raw paired diffs into `W3` `Holm` + fixed `SESOI` `TOST`/`ROPE`. |
| **`criterion.rs`** | `W4-T03` | `MIT OR Apache-2.0` (`v0.8.2`, `2026-02-04`) | Statistical microbenchmarking with OLS slope, bootstrap CIs, Tukey outliers, and HTML/SVG plots. | Sequential A-then-B execution is exposed to host thermal drift (`W4-F01`) and unadjusted $p < 0.05$ FWER inflation across suites. |
| **`divan`** | `W4-T04` | `MIT OR Apache-2.0` (`0.1.21`, `2025-04`, `Slow-Maintenance`) | Ergonomic type/const-generic sweeps, contention matrices, and `AllocProfiler::new(MiMalloc)`. | Zero crates.io releases since Apr `2025` (repo push `2026-07-19`); evaluate maintenance cadence before standardizing CI gates. |
| **`dhat-rs`** | `W4-T05` | `MIT OR Apache-2.0` (`0.3.3`, `2024-02-03`) | Cross-OS pure-Rust heap profiler (DHAT JSON) and deterministic unit-test heap assertions (`dhat::Profiler::builder().testing()`). | Global lock + optional backtraces incur high slowdown in profiling mode; use `.testing()` counter mode for CI assertions. Browser: `PARTIAL(GlobalAlloc wrapper compiles to Wasm; JSON trace export requires host/test harness)`. |
| **`Counting<A>`** | `W4-M04` | In-crate `GlobalAlloc` shim | `#[repr(align(128))]` + `thread_local! Cell` zero-contention allocation counter (single-digit `ns/alloc`, no fast-path `LOCK XADD`). | Track all four orthogonals (`total_bytes`, `total_blocks`, `max_bytes`, `curr_bytes`) — `curr_bytes` alone misses transient allocation storms. |
| **`samply`** | `W4-T06` | `MIT OR Apache-2.0` (`0.13.1`, `2025-02-01`) | Cross-OS `1 kHz` sampling profiler (`perf_event_open` Linux, Mach macOS, ETW Windows) for Rust, C/C++, Zig, Swift, and Wasmtime (`--profile=jitdump`). | **Privacy Note (`W4-A03`):** opens remote web UI `https://profiler.firefox.com` by default (data is served locally from `localhost` and stays local unless explicitly uploaded). **Always run `samply record --save-only -o profile.json.gz`** on air-gapped, private, or headless CI hosts. |
| **`cargo-llvm-lines` / `cargo-bloat`** | `W4-T08`, `W4-T09` | `MIT OR Apache-2.0` (`v0.4.48`, `2026-08`) / `MIT` (`v0.12.1`, `2024-05-10`, `Slow-Maintenance`) | Pinpoints generic monomorphization IR lines (`W4-M02`) and post-link `.text` footprint by crate/symbol to prevent L1 I-cache (`32–64 KiB`) and `DSB` µop-cache eviction. | Measuring `debug` IR lines overstates release bloat before LLVM inlining/DCE; pair with release builds and Google `Bloaty` for ELF/Mach-O/PE/Wasm. |

> **Formal & Security-Timing Companions:** Static worst-case resource inference is advancing via `RaRust` (`W1-P13`, OOPSLA 2025, `10.1145/3720492`), applying Automatic Amortized Resource Analysis (`AARA`) to safe Rust borrows; cryptographic constant-time verification uses `dudect` (`W1-T22`) and `binsec/binsec 0.11.3` (`checkct`/`relse`) alongside empirical `gungraun`/`dhat-rs` checks.

### 2.2 Cargo Profiles, PGO, `LLVM 23` `BOLT` & Allocators

- **Release Line & `lto = "off"` vs `lto = false` (`W4-A02`, `D20`):** **`Rust 1.100.1`** (`2026-11-27`; `1.100.0` `2026-11-12` stabilized custom allocators & never type). In `Cargo.toml`, `lto = false` does **not** disable LTO — it runs **intra-crate local ThinLTO** across a crate's codegen units. Only `lto = "off"` disables LTO completely. Per Cargo's profile specification (`doc.rust-lang.org/cargo/reference/profiles.html`), **`[profile.bench]` sets `inherits = "release"`**, where Cargo's default `codegen-units` is **`16`** (NOT `1`!) unless explicitly overridden in `[profile.release]` — and workspaces frequently diverge (e.g., Goodfetch's `Cargo.toml` overrides `[profile.bench]` from `release`'s `lto = "fat"` to `lto = "thin"`). Always inspect and log effective `opt-level`, `lto`, `codegen-units`, and `panic` parity with shipped production binaries.
- **PGO Held-Out Leakage & `LLVM 23` `BOLT` (`W1-A12`, `W1-P09`, `W1-T14`):**
  - Enforce automated disjointness **`HELD_OUT ∩ TRAINING = ∅`** when compiling with `cargo-pgo` (`-Cprofile-generate`) — train-on-test leakage overstates branch/layout gains.
  - **`LLVM BOLT 21` Failure Boundary:** On Rust static-PIE executables, `LLVM BOLT 21` crashed with `SIGSEGV` (`#90388`), regressed non-PIE wall time by `+19.3%` / `+14.9%`, and lacked static-PIE entry-point instrumentation prior to **LLVM `23.1.0`** (`2026-08-26`, latest `llvmorg-23.1.7` `2026-12-02`, **`PR #204475`** closing **`#201371`**). Require LLVM `23.1+` + held-out validation + PIE smoke tests before shipping `BOLT`.
  - Binary & linker details: ELF64 `DT_RELR` encodes at most `63` slots per bitmap word; `-fno-plt` emits an **indirect GOT call** (not a direct call).
- **Allocator Cliffs (`W4-A05`):** Static Linux binaries linked against **`musl` `mallocng`** hit a **`2×–10×` multithreaded throughput cliff** due to coarse lock contention — swap to **`mimalloc`** or **`jemalloc`** (`unarchived 2026-03-02`, `5.4.0`) in production, while keeping a `std::alloc::System` test binary for Valgrind DHAT visibility. Rust `1.100+`'s stabilized core `Allocator` trait and `bumpalo` enable explicit subsystem arenas (`W4-A08`).

### 2.3 Async Runtimes: `Tokio 1.54.1`, `compio` & Thread-Per-Core (`Seastar`) Skew Tradeoff

- **`Tokio 1.54.1` (`2026-10-21`) `RuntimeMetrics` — Stable vs `tokio_unstable` & `64`-Bit Atomics (`W4-M03`, `W6-F01`, `D10`):** `worker_total_busy_duration`, `worker_park_count`, `global_queue_depth`, and `num_alive_tasks` are **stable** APIs (zero `--cfg tokio_unstable` required), **gated on `target_has_atomic = "64"`** (unavailable on targets lacking 64-bit atomics). Compute aggregate worker capacity utilization over an interval $\Delta t > 0$ as $U_{\text{pool}} = \frac{\sum_{i=1}^{W} \Delta\text{busy}_i}{W \cdot \Delta t}$ (e.g., `4` workers busy `[90, 70, 80, 60] ms` over `200 ms` $\implies 300/800 = \mathbf{37.5\%}$; $\Delta t = 0 \implies \text{undefined}$). High $U_i \to 1$ paired with low `ParkRate` signals CPU saturation or blocking calls starving the cooperative reactor (`spawn_blocking` missing); evaluate `disable_lifo_slot()` when tail tasks starve. Reserve `--cfg tokio_unstable` strictly for dev-time **`tokio-console`** (`W4-T07`, `MIT`, `console-subscriber-v0.5.0`) or `turmoil` DST.
- **Completion-Based `io_uring` Runtimes (`compio`, `monoio`, `glommio`) & `Seastar` (`W4-T10`, `W4-T18`, `W4-A12`, `D22`):**
  - **`compio` (`W4-T10`, `v0.19.2`, `2026-08-18`, `MIT`):** Thread-per-core completion async using `io_uring` (Linux), `IOCP` (Windows), and `kqueue` (macOS).
  - **Platform Caveat:** On **macOS**, `compio` is **`PARTIAL(kqueue readiness fallback; no kernel completion I/O)`** — never extrapolate macOS readiness numbers to Linux `io_uring` completion throughput.
  - **Container Seccomp Wall:** Default Docker and Kubernetes seccomp profiles block **`io_uring_setup` with `EPERM`**, silently forcing `compio` back to polling (or failing `Seastar` startup) unless explicitly allowlisted in a custom seccomp profile.
  - **Thread-Per-Core vs Work-Stealing Skew Tradeoff (`W4-A12`):** Shared-nothing thread-per-core runtimes (`Seastar` `W4-T18` `Apache-2.0`, `compio`, `monoio-rs/monoio v0.2.4`, `DataDog/glommio`) eliminate cross-core cache-line bouncing (`W2-A03`) and `epoll` readiness syscalls under uniform traffic, **but exhibit hot-shard tail-latency collapse under Zipfian key skew ($\alpha \ge 1.0$, `W3-A09`)** because idle cores cannot steal work from a saturated shard. Benchmark **both** uniform load and Zipfian skew; pair thread-per-core shards with request coalescing (`singleflight`) or retain work-stealing (`Tokio`) when task durations are unpredictable.

### 2.4 Worked Formula `W4-F01` — `tango-bench` Dual-Process Paired $z$-Score vs Unpaired Under Thermal Drift

For $n$ lock-step paired observations $(a_i, b_i)$ across 2 isolated child processes, let $d_i = b_i - a_i$:

$$d_i = b_i - a_i, \qquad \bar{d} = \frac{1}{n}\sum_{i=1}^{n} d_i, \qquad s_d = \sqrt{\frac{1}{n-1}\sum_{i=1}^{n}(d_i - \bar{d})^2}, \qquad z_{\text{paired}} = \frac{\bar{d}}{s_d / \sqrt{n}}, \qquad \delta_{\text{rel}} = \frac{\bar{d}}{\bar{a}}$$

Decision rule (`tango-bench v0.9.0`, `lib.rs:333,339`): $|z_{\text{paired}}| \ge 2.6$ and $|\delta_{\text{rel}}| \ge 0.005$ (`0.5%`). Contrasted with unpaired $\text{SE}_{\text{unpaired}} = \sqrt{s_a^2/n + s_b^2/n}$ on $n = 10$ pairs with a true `+15.0 ns` (`+1.50%`) regression on a `1000.0 ns` baseline under shared thermal drift `[-60, -45, -30, -15, 0, 10, 25, 35, 40, 40] ns`:

| Estimator | Mean Delta | Standard Error | Test Statistic | Verdict (`\|z\| >= 2.6`) |
| :--- | ---: | ---: | ---: | :--- |
| **Paired Lock-Step (`tango-bench`)** | `+15.000 ns` (`+1.50%`) | `0.846562 ns` (`s_d = 2.677063 ns`) | **`z = 17.718733`** | Detected (`19.15×` lower SE) |
| **Unpaired Sequential** | `+15.000 ns` (`+1.50%`) | `16.213506 ns` | **`z = 0.925155`** | Missed completely |

```python
# W4-F01 + W6-F01 (Tokio pool utilization) executable verification (Python 3 stdlib)
import math, statistics

drift = [-60.0, -45.0, -30.0, -15.0, 0.0, 10.0, 25.0, 35.0, 40.0, 40.0]
eps_a = [-2.0, 1.5, -1.0, 2.5, -0.5, 1.0, -2.0, 0.5, 1.5, -1.5]
eps_b = [1.0, -1.5, 2.0, -0.5, 1.5, -1.0, 0.5, -2.0, -0.5, 0.5]
a = [1000.0 + d + e for d, e in zip(drift, eps_a)]
b = [1015.0 + d + e for d, e in zip(drift, eps_b)]

diffs = [bi - ai for ai, bi in zip(a, b)]
n = len(diffs)
d_bar = statistics.mean(diffs)
se_d = statistics.stdev(diffs) / math.sqrt(n)
z_paired = d_bar / se_d
rel_change = d_bar / statistics.mean(a)

se_unpaired = math.sqrt((statistics.stdev(a) ** 2 / n) + (statistics.stdev(b) ** 2 / n))
z_unpaired = (statistics.mean(b) - statistics.mean(a)) / se_unpaired

assert math.isclose(se_d, 0.8465616732800195, rel_tol=1e-6)
assert math.isclose(z_paired, 17.718732702967157, rel_tol=1e-6)
assert math.isclose(z_unpaired, 0.9251546190925077, rel_tol=1e-6)
assert abs(z_paired) >= 2.6 and abs(rel_change) >= 0.005 and abs(z_unpaired) < 2.6

# W6-F01: Tokio RuntimeMetrics worker-capacity utilization + zero-interval guard
pool_util = lambda busies, dt: (sum(busies) / (len(busies) * dt)) if dt > 0 else None
assert math.isclose(pool_util([90, 70, 80, 60], 200), 0.375) and pool_util([0, 0], 0) is None
```

---

## 3. C & C++ (`C23` / `C++20–26`)

### 3.1 Microbenchmarking, Profiling & License Disambiguations

- **`Google Benchmark` (`W4-T11`, `v1.10.0`, `2026-10-14`, `Apache-2.0`):** Standard C++ harness providing `DoNotOptimize()`, `ClobberMemory()`, `BigO` complexity fitting, `libpfm` hardware counters, and `compare.py` Mann–Whitney U comparison. **Never call `PauseTiming()`/`ResumeTiming()` inside loops `< 35 µs`** (`W4-A06`, `W4-F02` below) — pre-allocate input arrays outside the timed loop (`inputs[i % N]`), batch `K` ops per pause, or use `.UseManualTime()`.
- **`ankerl::nanobench` vs `andreas-abel/nanoBench` & `Catch2` (`W4-A01`, `D01`):**
  - **`martinus/nanobench` (`W4-T12`, `MIT`, `v4.6.0`, `2026-08-14`, Active, pushed `2026-09-07`):** Permissive single-header C++11–26 microbenchmark library with `doNotOptimizeAway()` and Linux `perf_event_open` IPC/branch columns.
  - **`andreas-abel/nanoBench` (`W1-T16`, `AGPL-3.0`):** Distinct x86 kernel instruction latency/throughput driver powering `uops.info` (Intel + AMD Zen 4). Always specify the full GitHub slug and SPDX tag.
  - **`catchorg/Catch2` (`W4-T13`, `v3.16.1`, `2026-10-08`, `BSL-1.0`):** *Boost Software License 1.0* (permissive OSI license, **NOT** the non-OSI Business Source License `BUSL-1.1`). Supports `BENCHMARK` / `BENCHMARK_ADVANCED`, but keep correctness tests and timed benchmarks strictly separated in CI (`W12-A01`).
- **`Tracy Profiler` (`W8-T10`, `BSD-3-Clause`, `v0.15.0`, `2026-11-05`):** Lock-free SPSC ring buffer delivering **`~2.25 ns` per `ZoneScoped`** (official Tracy manual), combining manual nanosecond zones, CPU sampling, lock contention, memory, and GPU zones. **Mobile constraint:** `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)`.
- **`KDE/heaptrack` (`W4-T15`, `v1.5.0`, KDE release `2023-09-23` / git tag `2023-09-29`):** Layered licensing: `LGPL-2.1-or-later` (`heaptrack_preload.cpp`) + `GPL-2.0-or-later` app (`org.kde.heaptrack.appdata.xml`) + `CC0-1.0` AppStream metadata + `7` files in `LICENSES/`. Uses `LD_PRELOAD` + `libunwind` for low-overhead Linux allocation flame graphs, temporary-allocation detection, and peak RSS. Containers: `PARTIAL(glibc dynamic binaries; blind on static-musl)`. **macOS = `HOST-ONLY`** (`README.md` L110–140 explicitly documents building `heaptrack_gui` & `heaptrack_print` on macOS via Homebrew to analyze Linux traces offline).
- **`Bytehound` (`W4-T16`, `MIT OR Apache-2.0`):** **`Inactive` since `2023-07-28`** (`archived=False`) — retain as historical reference only; choose `Heaptrack` (`W4-T15`), `dhat-rs` (`W4-T05`), or `jemalloc_pprof` (`W2-T01`) for new pipelines.

### 3.2 Language Semantics, Compile-Time Metrology & Sanitizer Ban

| C/C++ Mechanism | Canonical IDs | Physical Overhead / Failure Mode | Mandatory Engineering Remedy |
| :--- | :---: | :--- | :--- |
| **`std::pmr` Allocators** (`N3916`/`P0220R1`) | `W4-P08`, `W4-A08` | Decouples arena strategy (`monotonic_buffer_resource`, `unsynchronized_pool_resource`) from container types without template bloat; costs one indirect virtual call per allocation. | Pass `std::pmr::null_memory_resource()` in unit/CI tests as a zero-allocation assertion; guard container lifetimes strictly within the backing resource scope. |
| **C++20 Coroutines `HALO`** (`P0981R0`) | `W4-P05`, `W4-A07` | Heap Allocation eLision Optimization embeds coroutine frames on caller stack only when lifetime is statically provable; **silently fails across TU boundaries without LTO/inlining** or on type-erased/queued handles. | Verify elision in disassembly or `Heaptrack` (`W4-T15`); supply a custom promise `operator new` backed by a `std::pmr` arena on hot paths. |
| **Zero-Cost Exception Myth** (`P0709R4`, `P2544R0`) | `W4-M07`, `W4-P06`, `W4-P07`, `W4-A07` | Even without throwing, `.eh_frame`/`.gcc_except_table` inflates binaries by `5%–15%+` (Ben Craig `P1640`/`P1886`) and constrains code motion. Under multi-threaded throws, standard Itanium unwinders (`libgcc`/`libunwind`) acquire a **global unwinder mutex (`dl_iterate_phdr`/FDE lock, Neumann `P2544R0`)**, collapsing multi-core throw scaling. | Measure `.eh_frame` fraction (`W4-M07`) and multi-thread throw throughput $X_{\text{throw}}(T)$; adopt C++23 `std::expected<T, E>` or `-fno-exceptions` (keeping equal-work error-check parity when comparing!). |
| **`-ftime-trace` & `ClangBuildAnalyzer`** | `W4-M06`, `W4-T17` | Header fan-out and recursive template instantiation (`std::variant`, `ranges`, expression templates) dominate compile latency; default `500 µs` granularity hides sub-ms floods. | Aggregate multi-TU `-ftime-trace` JSON with `ClangBuildAnalyzer` (`W4-T17`, `Unlicense` core) and lower `-ftime-trace-granularity` when diagnosing header explosions. |
| **Sanitizer Distortion Ban** (`ASan`/`TSan`/`MSan`/`UBSan`) | `W4-P04`, `W4-A07` | Serebryany et al. (USENIX ATC '12): `ASan` adds `~73%` CPU and `~3.4×` RAM; `TSan` adds `5×–15×` CPU and `5×–10×` RAM; shadow memory, redzones, and quarantine allocators destroy cache/allocator locality (`2×–5×+` overall distortion). | **Hard-ban all `-fsanitize=*` flags from every timed performance benchmark or CI latency gate.** Run sanitizers strictly in segregated correctness pipelines (`W12-A01`). |

### 3.3 Worked Formula `W4-F02` — Google Benchmark `PauseTiming()` Overhead Contamination (`8.0×` `< 35 µs`)

$$t_{\text{obs}} = t_{\text{true}} + t_{\text{pause}}, \qquad I = \frac{t_{\text{obs}}}{t_{\text{true}}} = 1 + \frac{t_{\text{pause}}}{t_{\text{true}}}, \qquad S_{\text{app}} = \frac{t_{\text{true},A} + t_{\text{pause}}}{t_{\text{true},B} + t_{\text{pause}}}, \qquad t_{\text{min}}(\varepsilon) = \frac{t_{\text{pause}}}{\varepsilon}$$

With baseline $t_{\text{true},A} = 50.0\text{ ns}$, optimized candidate $t_{\text{true},B} = 25.0\text{ ns}$ (true **`2.00×` speedup** / `50.0%` latency drop), and a `PauseTiming()+ResumeTiming()` overhead of $t_{\text{pause}} = 350.0\text{ ns}$:
- Observed times inflate to **`400.00 ns`** (**`8.00×`**) and **`375.00 ns`** (**`15.00×`**).
- Apparent speedup collapses from **`2.00×` to `1.066667×`** (hiding a `50.0%` reduction as **`6.25%`**!).
- Keeping timer contamination $\le 1\%$ ($\varepsilon = 0.01$) requires inner timed spans of at least **$t_{\min}(0.01) = 35{,}000\text{ ns} = 35.00\ \mu\text{s}$**.

```python
# W4-F02 executable verification (Python 3 stdlib)
import math

t_true_a, t_true_b, t_pause, eps = 50.0, 25.0, 350.0, 0.01
t_obs_a, t_obs_b = t_true_a + t_pause, t_true_b + t_pause
assert math.isclose(t_obs_a / t_true_a, 8.0, rel_tol=1e-6)
assert math.isclose(t_obs_b / t_true_b, 15.0, rel_tol=1e-6)
assert math.isclose(t_obs_a / t_obs_b, 1.0666666666666667, rel_tol=1e-6)
assert math.isclose((t_obs_a - t_obs_b) / t_obs_a, 0.0625, rel_tol=1e-6)
assert math.isclose(t_pause / eps, 35000.0, rel_tol=1e-6)
```

---

## 4. Zig (`0.15–0.17`)

- **Verified Release Line & `0.17` Breaking Mode Rename:** **`Zig 0.15.1`** (`2025-08-19`; `0.15.0` retracted), **`Zig 0.16.0`** (`2026-04-13`, introducing explicit **`std.Io`**), **`Zig 0.17.0`** (`2026-10-01`), and **`Zig 0.17.1`** (`2026-11-02`). **`Zig 0.17.0` renamed `lang.OptimizeMode` → `lang.Optimize`** with lowercase mode identifiers **`debug`, `safe`, `fast`, `small`** (superseding legacy `<= 0.16` `Debug`, `ReleaseSafe`, `ReleaseFast`, `ReleaseSmall`). Always log the exact Zig release and `-Doptimize` identifier in benchmark metadata!
- **Explicit `std.mem.Allocator` Instrumentation (`W4-M04`, `W4-A08`):** Because Zig rejects ambient global allocators, any subsystem can receive a counting/tracking `std.mem.Allocator` wrapper (`FixedBufferAllocator`, `ArenaAllocator`, or a counting shim inside `zBench`) to enforce exact zero-allocation or bounded-churn CI checks without background-thread noise.
- **`DebugAllocator` vs `SmpAllocator` Mode Cliff (`W4-A05`):** Leaving `std.heap.DebugAllocator` active in release builds pays per-allocation leak/UAF metadata tax. Always branch on `builtin.mode`, pairing `DebugAllocator` (`debug`/`safe`) with **`std.heap.smp_allocator`** (`fast`/`small`).
- **Optimization Modes, Backend Switching & `comptime` Bloat (`W4-M02`, `W4-A08`):**
  - Zig's **`debug`** builds default to the **self-hosted `x86_64` backend** (`~5×` faster builds), whereas release builds (`fast`, `safe`, `small`) invoke the **LLVM backend** (`-fllvm`). Always log both `-Doptimize` and the exact codegen backend.
  - Comparing `fast` (bounds/overflow safety checks stripped) against safety-checked Rust or `safe` without documenting check parity violates equal-work benchmarking.
  - Aggressive `comptime` specialization replicates functions like C++ templates/Rust generics — audit `.text` growth via `Bloaty` and `small` diffs (`W4-M02`).
- **Active Benchmarking Tools:**
  - **`poop` (`W4-T19`, `andrewrk/poop`, `MIT`, `0.5.0`, `2024-09-06`):** Single static Linux CLI comparing binaries side-by-side on wall time, `ru_maxrss`, CPU cycles, retired instructions, cache misses, and branch misses via `perf_event_open`.
  - **`zBench` (`W4-T20`, `hendriknielaender/zBench`, `MIT`):** In-process Zig microbenchmark harness with `p75`/`p99`/`p995` latency percentiles and injected tracking `std.mem.Allocator`.
- **Archived Quarantine:** **`ziglang/gotta-go-fast`** was **ARCHIVED on `2025-11-22`** — historical Zig compiler tracker only; never recommend as an active tool.

---

## 5. Swift (`6.2–6.4`) & Objective-C

- **Verified Release Cadence (`W4-P14`):** `Swift 6.2` (`2025-09`: `Span`, `InlineArray`), `Swift 6.3` (`2026-03`: official Android SDK, `@c`), and **`Swift 6.4` (`Sep 2026`, `swift-6.4.3-RELEASE` `2026-11-20`**: async `defer`, generic iteration over `~Copyable`/`Span`).
- **ARC Atomic RMW Storms & CoW Surprise Copies (`W4-M08`, `W4-M09`, `W4-A09`):**
  - Value `struct`s containing reference fields (`String`, `Array`, `Dictionary`, classes) trigger $N$ atomic `swift_retain`/`swift_release` RMW instructions (`LOCK`/`LDADDAL`) on every copy; across cores this causes `64 B`/`128 B` cache-line ping-pong (`HITM`, `W2-A03`).
  - Holding any extra strong reference (closure capture, dictionary lookup without `_modify`, temporary local) breaks `isKnownUniquelyReferenced`, silently turning $O(1)$ CoW mutation into $O(n)$ full-buffer heap duplication (`R_CoW`, `W4-M09`).
- **Existential Boxing (`any P` `> 24 B`) vs Generics / `WMO` & Ownership Primitives (`W4-A09`, `W4-P14`):**
  - On 64-bit targets, an existential container (`any Protocol`) reserves a **`3`-word (`24 B`) inline buffer**. Any conforming value type `> 24 B` spills to a reference-counted heap box plus Protocol/Value Witness Table (`PWT`/`VWT`) indirection (`W4-F04`).
  - Prefer opaque/generic constraints (`some P` / `<T: P>`) with **`-whole-module-optimization` (`WMO`)** and `@inlinable` across resilient module boundaries (`-enable-library-evolution`), plus **`~Copyable`** (`SE-0390`), **`borrowing`/`consuming`** (`SE-0377`), and `Span`/`InlineArray` (`6.2+`) to eliminate implicit copies and ARC traffic.
- **Swift Concurrency Cooperative Thread Pool & `cgroup v2` (`W4-M10`, `W4-A09`):**
  - The cooperative executor intentionally maintains a **1:1 core-width pool** (WWDC21 #10254) without thread overcommitment. Blocking cooperative threads via `DispatchSemaphore.wait()`, synchronous file/socket I/O, or locks held across `await` deadlocks the entire executor.
  - **Linux Container Caveat:** In Kubernetes pods with `cgroup v2` `cpu.max` limits below host logical core count, runtime auto-sizing can oversubscribe the cooperative pool and trigger `cpu.max` throttling cliffs (`W2-F04`). Pin **`SWIFT_CONCURRENCY_COOPERATIVE_POOL_WIDTH`** explicitly to the pod's effective CPU quota.
- **Benchmarking & Profiling Toolchain:**
  - **`ordo-one/benchmark` (`W4-T21`, canonical redirect from `ordo-one/package-benchmark`, `Apache-2.0`, `1.43.2` `2026-12-08`):** Cross-platform (macOS/Linux) SPM CI runner (`swift package benchmark`) with built-in **`MallocInterposer`** (replaced external `jemalloc` dependency from `v1.35.0+`), `--allocation-stacks`, ARC counters (`retainCount`, `releaseCount`, `retainReleaseDelta == 0` leak check), instructions, and regression gates.
  - **`swift-collections-benchmark` (`W4-T22`, `0.0.4`, `Apache-2.0` with Swift exception):** Logarithmic input-size scaling curves (`1` to `10^6+` elements) with randomized task ordering.
  - **`XCTMetric` (`W4-M14`, `W8-T06`) & `Xcode 27.2` Instruments (`27B52`, `2026-10-29`):** Native Xcode/iOS composite metrics (`XCTCPUMetric`, `XCTMemoryMetric` tracking `phys_footprint` [NOT Linux `RSS`], `XCTClockMetric`, `XCTStorageMetric`, `XCTOSSignpostMetric`). **Mandatory `W3` Statistical Guard:** Xcode's default `5` iterations violates the exact two-sided Wilcoxon floor ($p_{\min} = 2/2^5 = 0.0625 > 0.05$, `W3-F08`) — **always set `XCTMeasureOptions.iterationCount >= 10`** (or `15` for noisy UI/launch tests), run strictly in `Release` + `WMO`, and pair with Apple Instruments (`Xcode 27.2`, `HOST-ONLY` for iOS) and thermal-calm locking ([`../07-frameworks/mobile-desktop-games.md`](../07-frameworks/mobile-desktop-games.md)).

### 5.1 Worked Formula `W4-F04` — Swift `any P` (`> 24 B`) Existential Boxing vs `some P` / `WMO` Breakeven

$$t_{\text{exist}} = t_{\text{alloc}} + n_{\text{arc}} t_{\text{arc}} + t_{\text{pwt}} + t_{\text{body,exist}}, \qquad t_{\text{gen}} = t_{\text{body,inlined}}, \qquad S = \frac{t_{\text{exist}}}{t_{\text{gen}}}, \qquad t_{\text{body}}^*(\beta) = \frac{t_{\text{alloc}} + n_{\text{arc}} t_{\text{arc}} + t_{\text{pwt}}}{\beta}$$

For a `> 24 B` struct (`t_alloc = 22.0 ns`, `n_arc = 4` atomic ops × `3.5 ns`, `t_pwt = 2.5 ns`, `t_body_exist = 6.0 ns`) vs WMO-specialized `borrowing`/`~Copyable` inlined `t_body_inlined = 4.0 ns` over $M = 1{,}000{,}000$ elements:
- `t_exist = 44.50 ns` vs `t_gen = 4.00 ns` → **`11.125×` slowdown** (`44.50 ms` vs `4.00 ms` + **`4,000,000` atomic ARC ops**).
- The `38.50 ns` fixed existential overhead amortizes to $\le 5\%$ ($\beta = 0.05$) only once per-element method work reaches **`t_body*(0.05) = 770.00 ns`**.

```python
# W4-F04 executable verification (Python 3 stdlib)
import math

t_alloc, n_arc, t_arc, t_pwt = 22.0, 4, 3.5, 2.5
t_body_exist, t_body_inlined, M, beta = 6.0, 4.0, 1_000_000, 0.05
t_exist = t_alloc + n_arc * t_arc + t_pwt + t_body_exist
fixed_overhead = t_alloc + n_arc * t_arc + t_pwt
assert math.isclose(t_exist, 44.5, rel_tol=1e-6) and math.isclose(t_exist / t_body_inlined, 11.125, rel_tol=1e-6)
assert M * n_arc == 4_000_000 and math.isclose(fixed_overhead, 38.5, rel_tol=1e-6)
assert math.isclose(fixed_overhead / beta, 770.0, rel_tol=1e-6)
```

---

## 6. WebAssembly (`2.0–3.0`) & `WASI 0.2–0.3` / Component Model

### 6.1 Standards & Runtime Architecture (`2025–2026`)

- **Standards Track (`WebAssembly 3.0` & `WASI 0.3`):** **WebAssembly 3.0** (`WasmGC`, `Memory64`, multi-memory, native exceptions) became the live standard on **`2025-09-17`** (`webassembly.org`), while the W3C Recommendation track maintains dated Candidate Recommendation Drafts (`CRD-wasm-core-2-20261208`). **`WASI 0.3`** (ratified **`2026-06-11`**, `W4-P13`) moves native **`async func`**, **`future<T>`**, and **`stream<T>`** directly into the Component Model Canonical ABI with host-driven completion I/O, deprecating `wasi:io` pollables (supported in `Wasmtime 46+`).
- **Runtimes, Compilation Policies & Mobile `W^X`:**
  - **`Wasmtime` (`W4-T23`, `Apache-2.0 WITH LLVM-exception`, stable major `v51.0.1` `2026-12-04`, LTS `36.0.22`):** *(Release-Channel Trap: GitHub's `releases/latest` returned maintenance backport `v48.0.11` despite `v51.0.1` being current stable!)* Reference server/CLI/embedded WASI 0.2/0.3 engine with **selectable `Winch` (single-pass baseline) *or* `Cranelift` (optimizing JIT/AOT)** strategy — NOT V8-style runtime adaptive tier-up. Includes pre-reserved **`pooling` allocator** (`W4-M11`) and `--profile=perfmap`/`jitdump` for `perf`/`samply`.
  - **`Wasmer` (`W4-T26`, `v7.6.0` `2026-12-04`):** `Singlepass`, `Cranelift`, and `LLVM` backends plus Swift SDK. **`OPEN-CORE-PAID-FEATURES` flag:** Modified MIT commercial-attribution clause applies at `> 1M MAU` or `> $1M/month` revenue on SDK/derivatives — prefer `Wasmtime` for strict `0-EUR-OSS` permissive governance.
  - **`WAMR` (`W4-T24`, `v2.4.5`, `Apache-2.0 WITH LLVM-exception`):** Ultra-light embedded/mobile C/C++ runtime with Interpreter, Fast-JIT, LLVM-JIT, and `wamrc` AOT. **iOS `W^X` Policy:** App Store iOS binaries forbid dynamic JIT code generation — enforce **AOT precompiled Wasm** (`wamrc` / `Wasmtime` AOT `.cwasm`) or in-place interpreter (`Pulley`, Titzer OOPSLA '22 `W4-P12`).
  - **Browser Engines & Cold Start (`W4-M11`):** V8 pairs `Liftoff` streaming baseline with `TurboFan` (`Turboshaft` IR). Always load via **`WebAssembly.instantiateStreaming()`** off the `LCP` critical path (or pre-initialize with **`Wizer`**, `Apache-2.0`), and offload compute kernels `> 5 ms` into a **Web Worker** (`W7-A12`) so tier-up and `WasmGC` pauses never breach `>= 50 ms` `LoAF` / `INP` budgets ([`../07-frameworks/frontend-web.md`](../07-frameworks/frontend-web.md)).

### 6.2 Sandboxing Costs, Linear-Memory Growth (`W6-F02`), `WasmGC` & Fuel vs Epoch

- **Linear-Memory Growth ≠ Host Physical RSS (`W6-F02`):** Growing a Wasm linear memory by `2` default `64 KiB` (`65,536 B`) pages adds **`131,072 B`** of *logical addressable guest memory* (failed `memory.grow` adds `0 B`; custom `1 B` page adds `2 B`). Unwritten pages stay unbacked by physical frames — always pair guest linear-memory size with OS `PSS`/`phys_footprint` evidence.
- **Guard-Page Bounds Checks vs `Memory64` & Spectre (`W4-A10`, `W4-P10`, `W4-P11`):** On 64-bit hosts, 32-bit Wasm linear memories (`<= 4 GiB`) reserve `4–8 GiB` of unmapped virtual guard pages so out-of-bounds loads trap via hardware `SIGSEGV` at near-zero steady-state cost. Switching to **`Memory64`**, 32-bit hosts, or multi-tenant Spectre v1 index-masking (`Swivel`, USENIX Security '21 `W4-P11`) reintroduces explicit bounds checks. Remember Jangda et al. (`W4-P10`, USENIX ATC '19): unmodified SPEC CPU workloads ran **`1.45×` (Firefox) / `1.55×` (Chrome)** slower than native — always benchmark under production security flags.
- **`WasmGC` Trade-Off:** Eliminates bundling a shadow GC inside linear memory (`-50%` to `-80%` binary reduction for Kotlin/Dart/Java-to-Wasm) by reusing the host V8/SpiderMonkey/Wasmtime collector, trading deterministic linear-memory control for host-GC pause coupling (`W6-M03`, `W7-M07`).
- **Deterministic `fuel` vs `epoch` Interruption (`W4-M12`, `W4-A11`):** `Wasmtime` **`fuel`** injects inline per-basic-block counter decrements — ideal for deterministic CI work counting and metering/billing, but adds steady-state CPU tax and does *not* equate 1:1 with CPU cycles or memory stalls. Use **`epoch` interruption** (periodic global atomic load check) for near-zero-overhead runaway-loop timeouts.
- **Optimization & Archived Quarantine:** Run **`Binaryen` `wasm-opt`** (`W4-T25`, `Apache-2.0`, `version_134` `2026-12-03`, `-O3` for speed or `-Os`/`-Oz --converge` for download size, plus `--metrics`), Google **`Bloaty`**, and **`wasm-tools`**. **`rustwasm/twiggy` (`AlexEne/twiggy`) was ARCHIVED on `2026-03-14`** — do NOT recommend `twiggy` for active pipelines.

### 6.3 Worked Formula `W4-F03` — JS↔Wasm & Canonical ABI Boundary Copy Breakeven

$$T_{\text{js}}(N) = \frac{N \cdot w}{R_{\text{js}}}, \qquad T_{\text{wasm}}(N) = t_{\text{call}} + \frac{c_{\text{copy}} \cdot N}{B_{\text{copy}}} + \frac{N \cdot w}{R_{\text{wasm}}}$$

$$w_{\text{crit}} = \frac{c_{\text{copy}} / B_{\text{copy}}}{1/R_{\text{js}} - 1/R_{\text{wasm}}}, \qquad N^*(w) = \frac{t_{\text{call}}}{w(1/R_{\text{js}} - 1/R_{\text{wasm}}) - c_{\text{copy}} / B_{\text{copy}}} \quad (w > w_{\text{crit}})$$

With $t_{\text{call}} = 120.0\text{ ns}$, round-trip copy/UTF-8↔16 transcode multiplier $c_{\text{copy}} = 2.0$, $B_{\text{copy}} = 4.0\text{ B/ns}$ (`4.0 GB/s`), $R_{\text{js}} = 0.8\text{ ops/ns}$, and Wasm `SIMD128` $R_{\text{wasm}} = 2.4\text{ ops/ns}$ (`3.0×` raw compute speedup):
- **Critical arithmetic intensity:** **`w_crit = 0.600000 ops/B`**. Below `0.60 ops/B` (e.g., `w = 0.5 ops/B` at `4096 B` → **`1.180208×` slower**), Wasm **never breaks even at any buffer size**.
- **At `w = 2.0 ops/B`:** breakeven payload **`N* = 102.86 B`** (`102.857143 B`). At `N = 64 B`, Wasm loses (`0.779221×`); at `N = 4096 B`, Wasm achieves **`1.834687×`** net speedup.

```python
# W4-F03 + W6-F02 (Wasm linear-memory logical growth) executable verification (Python 3 stdlib)
import math

t_call, c_copy, B_copy, R_js, R_wasm = 120.0, 2.0, 4.0, 0.8, 2.4
inv_diff = (1.0 / R_js) - (1.0 / R_wasm)
w_crit = (c_copy / B_copy) / inv_diff
N_star = t_call / (2.0 * inv_diff - (c_copy / B_copy))

speedup_64 = ((64.0 * 2.0) / R_js) / (t_call + (c_copy * 64.0) / B_copy + (64.0 * 2.0) / R_wasm)
speedup_4k = ((4096.0 * 2.0) / R_js) / (t_call + (c_copy * 4096.0) / B_copy + (4096.0 * 2.0) / R_wasm)
slowdown_low = (t_call + (c_copy * 4096.0) / B_copy + (4096.0 * 0.5) / R_wasm) / ((4096.0 * 0.5) / R_js)

assert math.isclose(w_crit, 0.6, rel_tol=1e-6)
assert math.isclose(N_star, 102.85714285714286, rel_tol=1e-6)
assert math.isclose(speedup_64, 0.7792207792207793, rel_tol=1e-6)
assert math.isclose(speedup_4k, 1.8346870520783564, rel_tol=1e-6)
assert math.isclose(slowdown_low, 1.1802083333333333, rel_tol=1e-6)
assert ((6 - 4) * (2 ** 16), (6 - 6) * 65536, (6 - 4) * 1) == (131072, 0, 2)  # W6-F02
```

---

## 7. Cross-Language Tool Selection, Parity Checklist & Support Matrix

### 7.1 Metrology & Compilation Parity Matrix (`W4`)

| Target | Deterministic CI Gate | Real-Silicon Microbench | CPU / Timeline Profiler | Heap / Allocator Audit | Bloat & Compile Audit | Mandatory Pre-Benchmark Parity Flags |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Rust (`1.99–1.100.1`)** | `gungraun 0.20.1` (`W4-T01`), `dhat-rs` (`W4-T05`), `Counting<A>` | `tango-bench v0.9.0` (`W4-T02`), `criterion.rs 0.8.2` (`W4-T03`) | `samply --save-only` (`W4-T06`), `Tracy v0.15.0` (`W8-T10`), `perf` | `dhat-rs` (`W4-T05`), `Heaptrack v1.5.0` (`W4-T15`), DHAT (`System`) | `cargo-llvm-lines` (`W4-T08`), `cargo-bloat` (`W4-T09`) | Match `bench` & `release` `lto`/`codegen-units` (default `16`!); `mimalloc` on `musl`; held-out PGO (`HELD_OUT ∩ TRAINING = ∅`); LLVM `23.1+` for static-PIE `BOLT`. |
| **C / C++ (`C23 / C++20–26`)** | Callgrind/DHAT, `std::pmr::null_memory_resource()` | `Google Benchmark v1.10.0` (`W4-T11`), `ankerl::nanobench v4.6.0` (`W4-T12`), `Catch2 v3.16.1` (`W4-T13`) | `Tracy v0.15.0` (`W8-T10`), `samply` (`W4-T06`), `perf` | `Heaptrack v1.5.0` (`W4-T15`), `std::pmr` wrappers | `-ftime-trace` + `ClangBuildAnalyzer` (`W4-T17`), `Bloaty` | `-O3`, `-flto=thin`, `-mbranches-within-32B-boundaries`; **zero `-fsanitize=*`**; verify `HALO` elision & `.eh_frame` / `std::expected` parity. |
| **Zig (`0.15–0.17.1`)** | Counting `std.mem.Allocator` + `FixedBufferAllocator` | `zBench` (`W4-T20`), `poop 0.5.0` (`W4-T19`) | `samply` (`W4-T06`), `Tracy` (`W8-T10`), `poop` (`W4-T19`) | Injected `std.mem.Allocator`, `DebugAllocator` leak check | `Bloaty`, `small` diff, `comptime` audit | `-Doptimize=fast` (or `safe` matched; legacy `ReleaseFast` `<= 0.16`) + `smp_allocator`; explicitly record `-fllvm` vs self-hosted backend. |
| **Swift (`6.2–6.4`)** | `ordo-one/benchmark 1.43.2` (`W4-T21`) `retainReleaseDelta==0` & `MallocInterposer` | `ordo-one/benchmark 1.43.2` (`W4-T21`), `swift-collections-benchmark` (`W4-T22`), `XCTMetric` (`iter>=10`) | Apple Instruments (`Xcode 27.2`, `W1-T12`), `samply` | `MallocInterposer` + `--allocation-stacks`, Instruments `Allocations` | `-driver-time-compilation`, `WMO` audit | `-O` + `WMO`, `@inlinable`, `borrowing`/`consuming`/`~Copyable`; `SWIFT_CONCURRENCY_COOPERATIVE_POOL_WIDTH` on cgroup v2 pods. |
| **Wasm (`3.0`) / WASI (`0.3`)** | `Wasmtime` `fuel` (`W4-M12`), `wasm-opt --metrics` (`W4-T25`) | `Wasmtime v51.0.1` CLI / `poop` (`W4-T19`), batched browser `performance.now()` | `Wasmtime --profile=jitdump`/`perfmap` + `perf`/`samply` | `cabi_realloc` copy counters (`W4-M13`) | `wasm-opt -Os/-Oz` (`W4-T25`), `Bloaty`, `wasm-tools` | Pin `wasm32` vs `memory64`, Spectre flags & `Winch` vs `Cranelift`; AOT `.cwasm` + `pooling` + `Wizer`; `epoch` (not `fuel`) for timeouts; batch above `N* = 102.86 B`. |

### 7.2 Reconciled 7-Column OS / VM / HW Support Matrix

| Canonical Tool (`ID`) | Linux Bare-Metal | Linux Cloud/KVM VM | Containers/K8s | macOS (Apple Silicon) | Windows | Mobile (iOS/Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`gungraun 0.20.1`** (`W4-T01`) | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(Valgrind unsupported on Apple Silicon)` | `UNSUPPORTED(no native Valgrind; requires WSL2 Linux)` | `UNSUPPORTED(Linux Valgrind host target)` | `UNSUPPORTED(cannot execute Valgrind in browser)` |
| **`tango-bench v0.9.0`** (`W4-T02`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(desktop/server dual-process harness)` | `UNSUPPORTED(no native dual-process spawn)` |
| **`dhat-rs 0.3.3`** (`W4-T05`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(Rust app/test binaries; ad-hoc export)` | `PARTIAL(GlobalAlloc wrapper compiles to Wasm; JSON trace export requires host/test harness)` |
| **`samply 0.13.1`** (`W4-T06`) | `FULL` | `PARTIAL(needs perf_event_paranoid<=1; limited vPMU)` | `PARTIAL(needs CAP_PERFMON or host perf)` | `FULL` | `FULL` | `PARTIAL(imports Android simpleperf on host)` | `HOST-ONLY(profiles native browser/Wasmtime host)` |
| **`compio v0.19.2`** (`W4-T10`) | `FULL` | `FULL` | `PARTIAL(io_uring blocked by default seccomp EPERM; falls back to polling)` | `PARTIAL(kqueue readiness fallback; no kernel completion I/O)` | `FULL` | `PARTIAL(polling fallback; io_uring restricted on Android)` | `UNSUPPORTED(requires OS completion/polling kernel APIs)` |
| **`Google Benchmark v1.10.0`** (`W4-T11`) | `FULL` | `PARTIAL(timing native; libpfm needs vPMU/paranoid<=1)` | `PARTIAL(timing native; PMU needs CAP_PERFMON)` | `FULL` | `FULL` | `PARTIAL(cross-compiled binary; no libpfm)` | `PARTIAL(Emscripten Wasm; coarse JS timers)` |
| **`Tracy Profiler v0.15.0`** (`W8-T10`) | `FULL` | `PARTIAL(zones native; kernel context-switch needs privileges)` | `PARTIAL(zones native; requires capture port forwarding)` | `FULL` | `FULL` | `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)` | `UNSUPPORTED(native client socket unavailable in sandbox)` |
| **`KDE/heaptrack v1.5.0`** (`W4-T15`) | `FULL` | `FULL` | `PARTIAL(glibc dynamic binaries; blind on static-musl)` | `HOST-ONLY(builds heaptrack_gui/heaptrack_print on macOS via Homebrew to analyze Linux traces; Linux collector only)` | `UNSUPPORTED(Linux only)` | `UNSUPPORTED(Linux glibc/ELF target)` | `UNSUPPORTED(Linux only)` |
| **`poop 0.5.0`** (`W4-T19`) | `FULL` | `PARTIAL(wall/RSS native; PMU needs vPMU & paranoid<=1)` | `PARTIAL(needs CAP_PERFMON for PMU columns)` | `UNSUPPORTED(Linux perf_event_open only)` | `UNSUPPORTED(Linux only)` | `UNSUPPORTED(Linux host CLI)` | `UNSUPPORTED(Linux CLI)` |
| **`ordo-one/benchmark 1.43.2`** (`W4-T21`) | `FULL` | `PARTIAL(wall/malloc/ARC native; PMU needs vPMU)` | `PARTIAL(PMU counters need CAP_PERFMON)` | `FULL` | `PARTIAL(MallocInterposer cross-platform; Linux/macOS primary)` | `UNSUPPORTED(SPM host CLI; use XCTMetric on iOS)` | `UNSUPPORTED(SPM native runner)` |
| **`Wasmtime v51.0.1`** (`W4-T23`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(AOT/Pulley interpreter on iOS W^X; Android JIT/AOT)` | `UNSUPPORTED(native host Wasm runtime)` |
| **`WAMR v2.4.5`** (`W4-T24`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(AOT/interpreter on iOS W^X; Android JIT/AOT)` | `UNSUPPORTED(native C/C++ Wasm embedder)` |

### 7.3 Archived & Inactive Non-Recommendation Quarantine

| Quarantined Tool | Canonical Repo | License & Verified Status (`2026-12-09`) | Approved Active Replacement |
| :--- | :--- | :--- | :--- |
| **`rustwasm/twiggy`** | `github.com/rustwasm/twiggy` (`AlexEne/twiggy`) | `MIT OR Apache-2.0` · **`Archived (2026-03-14)`** | `Binaryen` `wasm-opt --metrics` (`W4-T25`), Google `Bloaty`, `bytecodealliance/wasm-tools`. |
| **`ziglang/gotta-go-fast`** | `github.com/ziglang/gotta-go-fast` | **`Archived (2025-11-22)`** | `poop 0.5.0` (`W4-T19`), `zBench` (`W4-T20`), `hyperfine v2.0.0`. |
| **`alexcrichton/coz-rs`** | `github.com/alexcrichton/coz-rs` | `MIT OR Apache-2.0` · **`Archived (2019-10-07)`** | Upstream `plasma-umass/coz v0.2.5` / `BCOZ` (`W2-T23`). |
| **`koute/bytehound`** (`W4-T16`) | `github.com/koute/bytehound` | `MIT OR Apache-2.0` · **`Inactive (2023-07-28)`** | `KDE/heaptrack v1.5.0` (`W4-T15`), `dhat-rs` (`W4-T05`), `jemalloc_pprof` (`W2-T01`). |

---

## 8. Cross-Links

- **Up & Foundations:** [Index](../index.md) · [Measurable Dimensions Matrix](../01-measurable-dimensions-matrix.md) · [Silicon, Binary & Compiler](../02-silicon-binary-compiler-formal.md) · [Memory, OS, I/O & Network](../04-memory-caches-os-io-network-energy.md) · [Scientific Methodology & Statistics](../05-scientific-methodology-and-statistics.md)
- **Sibling Language Pages:** [Managed, JIT & GC Languages](./managed-jit-gc.md) · [Dynamic & Scripting Languages](./dynamic-scripting.md)
- **Downstream Frameworks & Blueprints:** [Frontend Web (Wasm/Workers)](../07-frameworks/frontend-web.md) · [Mobile, Desktop & Games (Swift/Tracy/W^X)](../07-frameworks/mobile-desktop-games.md) · [Backend, Distributed & Edge (Seastar/WASI 0.3)](../07-frameworks/backend-distributed-edge.md) · [Rust & Native Systems Blueprint](../08-e2e-app-blueprints/rust-apps.md) · [Desktop & Mobile Blueprint](../08-e2e-app-blueprints/desktop-mobile.md)
- **Reference Registers:** [Master OSS Tools Catalog](../09-oss-tools-catalog.md) · [Industrial Case Studies](../10-industrial-case-studies-and-agentic-perf.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md) · [Verification Ledger](../12-verification-ledger-and-cross-model-protocol.md)
