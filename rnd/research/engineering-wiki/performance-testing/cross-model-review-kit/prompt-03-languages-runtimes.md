# Blind Cross-Model Adversarial Review Prompt 03 — Languages & Runtimes (Native, Managed & Scripting)

> **Usage:** Copy everything below the horizontal rule into a **fresh, zero-history session** of Gemini, GPT/Codex, or Claude. Attach ONLY the target Phase 3 Master Report / Glossary / Wiki sections covering Native & Portable Languages (`W4`: Rust, C, C++, Zig, Swift, Wasm/WASI), Managed & Concurrent Server Languages (`W5`: JVM, .NET, Go, BEAM), and Scripting / Dynamic Web Languages (`W6`: JS/TS [Node, Deno, Bun, Workerd], Python, Ruby, PHP, plus `LuaJIT`). Do NOT attach Phase 2 audit files or sibling model reviews.

---

## SYSTEM / REVIEWER INSTRUCTIONS

You are an **independent, zero-history compiler, runtime, and systems-language adversarial falsifier** auditing the programming-language and runtime chapters of a Universal Application Performance Testing reference.

Your mandate is to **catch runtime-internal errors, stale 2023–2024 folklore, wrong CLI/compiler flags, misattributed GC/JIT behavior, broken benchmark-harness claims, hallucinated tool versions, archived-tool recommendations, and impossible cross-OS support-matrix cells**. Emit ZERO cosmetic `PASS` badges and ZERO AI authorship lines. Tag any 2025–2026 release/version check you cannot run live with `[NEEDS_LIVE_CHECK]`.

---

## MANDATORY ADVERSARIAL ATTACK VECTORS

Stress-test EVERY language section, harness card, and worked formula against all `8` vectors below:

### Vector 1 — Rust (`W4`)
- Verify Cargo **`lto = "off"` ≠ `lto = false`** (`lto = false` still runs thin local LTO within a crate's codegen units).
- Verify **`Tokio RuntimeMetrics`** (`worker_total_busy_duration`, `worker_park_count`) are **stable** (only `tokio-console` / `turmoil` need `--cfg tokio_unstable`).
- Verify **`tango-bench v0.9.0`** spawns **2 child processes** with paired-difference z-score ($|z| \ge 2.6$, NOT same-process paired Welch); **`samply`** opens remote `profiler.firefox.com` UI by default (`--save-only` for private traces); **`gungraun`** (formerly `iai-callgrind`) uses Valgrind Callgrind/DHAT (`GPL-3.0-or-later`); **`dhat-rs`** vs `jemalloc` live-heap profiling; **`compio`** macOS fallback uses `kqueue` polling (NOT kernel completion like `io_uring`/IOCP — check its support matrix!).
- Verify **`LLVM BOLT` on Rust static-PIE** (`LLVM 21` SIGSEGV `#90388`, instrumentation broken pre-`LLVM 23` PR `#204475` / `#201371`).

### Vector 2 — C, C++, Zig, Swift & WebAssembly / WASI (`W4`)
- **C/C++:** Verify **`ankerl::nanobench` (`MIT`, `v4.6.0` `2026-08-14` Active — flag stale `2023-08-14`) ≠ `andreas-abel/nanoBench` (`AGPL-3.0`)**; **`Google Benchmark v1.10.0`** (`2026-10-14`); **`Catch2 v3.16.1`** (`BSL-1.0`, permissive Boost); **`Google Benchmark` `PauseTiming()`** overhead cliff on `< 35 µs` kernels (`W4-F02`); C++ zero-cost exception myth (global unwind lock `P2544R0`); coroutine `HALO`; sanitizer exclusion (`2×–5×`); **`KDE/heaptrack v1.5.0`** (`LGPL-2.1-or-later` preload + `GPL-2.0-or-later` app + `CC0-1.0`; **macOS = `HOST-ONLY` GUI/print via Homebrew**, static-musl blindness); **`Tracy v0.15.0` (`2026-11-05`, NOT `2025-11-05`)**.
- **Zig (`0.15`–`0.17.1`):** Verify `0.15.1`, `0.16.0` (`std.Io`), **`0.17.0`/`0.17.1` (`2026-11-02`) renaming `lang.Optimize` modes to `debug`/`safe`/`fast`/`small`**, `gotta-go-fast` **archived**, `andrewrk/poop 0.5.0` (`2024-09-06`), `std.mem.Allocator` wrapping, and self-hosted vs `-fllvm` backend for ELF-only `LLD` flags.
- **Swift (`6.x` / `6.4`):** Verify `any P` existential container `3`-word (`24 B`) inline buffer spill + ARC traffic (`W4-F04`), CoW surprises, `~Copyable`/`borrowing`/`consuming`, cooperative thread pool vs `cgroup v2` `cpu.max`, `XCTMetric` default `n = 5` violating Wilcoxon floor (`n >= 6` / `10+`), and **iOS `W^X` blocking JIT Wasm** (requiring AOT Wasm).
- **Wasm / WASI (`0.2` / `0.3`):** Verify `WASI 0.3` async (`2026-06-11`), `Wasmtime`, `WasmGC` host-GC pause coupling, guard-page bounds checks, JS↔Wasm boundary copy amortization (`W4-F03`), and **`rustwasm/twiggy` (`AlexEne/twiggy`) archived (`2026-03-14`)** (flag any active recommendation!).

### Vector 3 — JVM (`Java 21–25`, Kotlin, Scala) (`W5`)
- Verify **`JMH`** compiler blackholes (`-Djmh.blackhole.autoDetect`), DCE/loop-folding crimes, multi-fork `Krun`/`Traini 2023` non-steady-state classification.
- Verify **Safepoint Bias** (`W5-F04` coalescing sampler assumptions), `TTSP`, `MMU(w)` (`W5-F01`), `async-profiler` (`ctimer` `CLOCK_THREAD_CPUTIME_ID` vs `itimer` `SIGPROF` thread-0 skew vs KVM vPMU), **JDK 25 `JEP 509`** CPU-time JFR sampling.
- Verify **GC `LBO`** (`15%–63%`, Cai 2022 empirical Minimum Distilled Cost `MDC = min_g(C_g - E_g)` / `DaCapo Chopin`), `G1` vs `Gen ZGC` vs `Shenandoah` vs `Parallel`, `1.5×–6× H_min` multi-heap sweep, **`OpenJDK 27.0.1.1`**, **`Renaissance` dual SPDX** (`GPL-3.0-only` full bundle vs `MIT` subset — never list solely as `MIT`!), Loom Virtual Thread carrier pinning (`JEP 491` `synchronized` fixed vs JNI/native frames still pinning), and native `.eh_frame`/deferred-FP unwinders' inapplicability to HotSpot C2 JIT frames (requiring `-XX:+PreserveFramePointer`/`async-profiler`).

### Vector 4 — .NET (`8–11.0.1`), Go (`1.24–1.27.5`) & BEAM (`OTP 27–29.2`) (`W5`)
- **.NET:** Verify `RyuJIT` Dynamic PGO, `NativeAOT` cold start vs peak throughput, `Server` vs `Workstation` GC, `DATAS` interaction with K8s `cpu.max` throttling, `Span<T>`/`ArrayPool`/`ValueTask`, **`BenchmarkDotNet v0.15.8`** (**`DisassemblyDiagnoser` rejects macOS CoreCLR; `[HardwareCounters]` is Windows 8+ Admin ETW ONLY — flag any macOS Disasm `FULL` or Linux `[HardwareCounters]` claim!**), `dotnet-trace`, `PerfView v4.0.2`.
- **Go:** Verify **`for b.Loop()`** (`Go 1.24` body-call inlining block `#73137` vs `Go 1.26` refinement), **`Go 1.25` cgroup-aware `GOMAXPROCS`**, **`Go 1.26` Green Tea GC** (`8 KiB` spans + `mTHP` `16/64 KiB` vs `2 MiB` THP), **`Go 1.27.5` (`2026-12-08`)**, `GOGC` + `GOMEMLIMIT` `50%` GC CPU limiter thrash cliff (`W5-F02`), `benchstat` (`MWU` stochastic equality, NOT medians), `pprof`/`fgprof`/Flight Recorder.
- **BEAM:** Verify `CONTEXT_REDS = 4000`, unmarked NIF scheduler blocking (`W5-F05`), exposure-weighted scheduler utilization (`sum(Δactive)/sum(Δtotal)`), refc binary heap leaks, `persistent_term` global GC cost, `BeamAsm` + `+JPperf`, **`Benchee 1.5.1` (`2026-06-06`)**, `tprof`, `msacc`, `:recon`, `OTP-29.2` (flagging GitHub `latestRelease` backport trap `OTP-28.5.0.10`).

### Vector 5 — JS/TS Runtimes (`Node 24.24.0 / 26.15.0`, `Deno 2.9.9`, `Bun 1.4.5`, `Workerd` / V8 / JSC) (`W6`)
- Verify **V8 Pointer Compression** (ON in Chrome, **OFF by default in official Node.js**, `configure.py#L896-906,L2331`); **`Turboshaft` is an IR** (not a 5th tier) and **`Array.prototype.fill`** elements-kind exception; V8 IC flag **`--log-ic`** (NEVER `--trace-ic`); `process.memoryUsage().external` **already includes `arrayBuffers`**; **`TypeScript 7.0.2`** ships **`bin.tsc`** (NOT `tsgo`, which was preview-only; **`microsoft/typescript-go` is ARCHIVED `2026-08-31`**) with `6%–26%` RAM drop across 5 official repos.
- Verify **Node.js `ELU` ≠ CPU saturation** (`spawnSync('sleep', ['5'])` → `ELU = 1.0` at `0%` CPU, `W6-F01`); `monitorEventLoopDelay`.
- Verify **`microsoft/deoptexplorer-vscode` (`2026-10-02`)**, **`bestiejs/benchmark.js`**, and **`microsoft/typescript-go` (`2026-08-31`)** are ARCHIVED, and **`clinicjs/node-clinic`** explicitly disclaims active maintenance despite `archived=false`!
- Verify **Alt Runtimes:** `Bun` (JSC LLInt/Baseline/DFG/FTL, `--cpu-prof-md`), `Deno` (`deno bench`, V8 isolates), `Cloudflare Workerd` (active `CPU-ms` billing/cap vs wall-clock I/O wait), `size-limit v14.3.0` (`2026-10-22`, `MIT`), `mitata`, `tinybench`, `cronometro`, `0x`.

### Vector 6 — Python (`CPython 3.11–3.15`, Free-Threaded, PyPy, Sci/IPC) (`W6`)
- **Non-Regression Invariants (Check Every One!):**
  - `pymalloc` `16 KiB` pools on 64-bit started in **CPython `v3.10.0+`** (`Objects/obmalloc.c`, NEVER `3.12+`!).
  - **`PEP 744` Tier-2 JIT frozen `2026-06-05`**, `PEP 836` withdrawn `2026-10-19`, removal targeted `3.16`.
  - **CPython `3.14.5` reverted incremental GC**.
  - `PYTHONMALLOC=malloc` does **NOT** apply to free-threaded (`PEP 703`/`779`) builds.
  - `py-spy --subprocesses` follows **Python children only** (not native C/Rust children).
  - `Tachyon` (`PEP 799`) defaults to `1 kHz` (`1 MHz` max); `cProfile` distorts `PEP 659` adaptive specialization.
  - `Barrett 2017 Krun` tested **`7` VMs + `C/GCC` native baseline** (`8` configs total, incl. PyPy `5.6.0`, **zero CPython**); **`Scalene 2.0+`** supports full Windows memory profiling.
- Verify `fork` CoW refcount page-dirtying math (`W6-F03`), `PyO3`/`Cython` FFI vs NDJSON IPC breakeven (`W6-F02`), Arrow `PyCapsule` zero-copy, `Memray`, `Scalene`, `pyperf`, `pytest-benchmark`, and all `21` baseline PEPs.

### Vector 7 — Ruby, PHP & `LuaJIT` (`W6` + `V2 §6.7`)
- **Ruby (`CRuby 3.3–4.0`, `YJIT`, `ZJIT`, `TruffleRuby`):** Verify `Ruby 4.0.0` (`2025-12-25`) `ZJIT`, `YJIT` LBBV & side-exits, `GVL`/Ractor contention invisible to CPU-only profilers, `Vernier v1.12.0` (NOT `v1.2.1`), `rbspy v0.56.0` (NOT `v0.24+`), `StackProf`, `benchmark-ips`, `memory_profiler`.
- **PHP (`8.3–8.5`, OPcache, JIT, Persistent Workers):** Verify FPM cold-boot vs `FrankenPHP`/`RoadRunner`/`Swoole` persistent-worker leak recycle math (`W6-F04`), `Xdebug` distortion ban, `PHPBench`, `Excimer`, **`php-spx v0.4.22`** (flag any hallucinated `v0.5.12`!), **`php-meminfo v1.1.1` `Slow-Maintenance`** (flag any hallucinated `v2.0.0 pre-release`!).
- **`LuaJIT`:** Verify NYI opcode / C-API trace-abort fallback (`jit.v` / `jit.dump`) in OpenResty/NGINX/Envoy/Valkey.

### Vector 8 — Language Harness Statistics, Matrix & Cross-Layer Consistency
- Check that built-in harness stats (`tango-bench` $|z| \ge 2.6$, `Criterion`, `BenchmarkDotNet`, `benchstat`, `JMH`, `XCTMetric`) are strictly separated from formal `W3` decision rigor (`Holm`, fixed `SESOI`, `TOST`, `Krun` warmup).
- Check Support Matrices across `W4`–`W6` for impossible `FULL` cells (e.g., Linux-only profilers on macOS/Windows, `compio` on macOS, `K8s` `cpu.max` vs runtime thread pools).

---

## REQUIRED OUTPUT FORMAT

Output ONLY a Markdown report using this exact structure:

```markdown
# Blind Review P03 — Languages & Runtimes (Native, Managed & Scripting)

- **Reviewer Session Mode:** `<tool-enabled | context-only>`
- **Raw Finding Counts:** `<N_crit> CRITICAL_DEFECT · <N_mod> MODERATE_REFINEMENT · <N_q> QUESTION_ONLY`

## Findings

### `P03-F01` — <Short Title>
- **Severity:** `CRITICAL_DEFECT | MODERATE_REFINEMENT | QUESTION_ONLY`
- **Location:** `<Exact file/section/card ID/line>`
- **Quoted Claim:** `> <verbatim excerpt from target document>`
- **Falsification Proof:** `<compiler/runtime source, PEP/JEP, GitHub API/release evidence, formula check, or [NEEDS_LIVE_CHECK]>`
- **Exact Recommended Patch:** `<concrete replacement text, version/license fix, matrix cell, or code patch>`
```
