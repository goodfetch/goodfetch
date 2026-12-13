# 04 — Memory, Caches, OS Kernels, I/O, Networking, Energy, Carbon, FinOps & Production Observability

[← Wiki Index](./index.md) | [Previous: 03 GPU, NPU, Graphics & AI](./03-gpu-npu-graphics-ai.md) | [Next: 05 Scientific Methodology & Statistics](./05-scientific-methodology-and-statistics.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

> **Quick Navigation & Key Takeaways**
> - **4-Layer Cross-OS Memory & `THP` Discipline:** Separate live heap (OLS slope for leaks), allocator overhead (`jemalloc stats.retained` = virtual), process `PSS`/`phys_footprint`/`PeakJobMemoryUsed` (ban `VmHWM` & summed `RSS`), and cgroup OOM ceilings; ban `defrag = defer+madvise` (synchronous stalls) and set `THP = never` on `Valkey`/`Redis` fork hosts.
> - **Concurrency, Causal Profiling & Mainline Unwinding:** `Coz v0.2.5` includes a macOS ARM64 Mach/`kperf` port; `BCOZ` requires modified Linux `5.3.7`/Ubuntu `20.04`; Linaro **`WindowsPerf` (`wperf`)** ≠ Zhou et al. **`wPerf`** (OSDI '18 Linux wait graph); mainline `torvalds/linux` (`v6.17`–`v7.4-rc6`) merges deferred **FP** unwinding (`UNWIND_USER_TYPE_FP`) only (zero in-kernel `SFrame`; `OTel eBPF Profiler` unwinds FP-less ELF via `.eh_frame`).
> - **Storage, Network & Post-Quantum TLS:** `SNIA PTS` requires range `<= 20%` AND slope `<= 10%` (blind on cloud block volumes); `O_DIRECT` ≠ `fsync` and macOS requires `F_FULLFSYNC`; `RFC 10024` `X25519MLKEM768` reverses wire order (`1,216 B` client `ML-KEM-768 || X25519`) and interacts subtly with `RFC 9000 §8.1` QUIC `3×` budgets.
> - **Energy, FinOps & `OTEP 4719` Ground Truth:** Distinguish `perf` `energy-pkg` (J) vs `powercap` `energy_uj` (µJ), keep QEMU optional `qemu-vmsr-helper` separate from bare-metal `RAPL`, report both gross & above-idle incremental energy (`METRION` `W3-F03`), respect `powermetrics(1)` within-device limits and **iOS `26+` Power Profiler charging-zero** (profile wirelessly on battery), and remember **`OTEP 4719`** shares **process-level resource attributes** via `mmap` (not per-request `trace_id`/`span_id`).
> - **Sections:** [1. Memory, THP & Allocators](#1-cross-os-memory-decomposition-virtualization-thp-numacxl--allocators) · [2. Caches & False Sharing](#2-cache-hierarchy-false-sharing--modern-cache-eviction-w2-m05-w2-t12-w2-p05p07-w2-a03-w2-f02) · [3. OS Kernels & K8s Throttling](#3-cross-os-kernels-containers-kubernetes-throttling--cloud-noise) · [4. Causal, Locks & Unwinding](#4-concurrency-profiling-lock-contention--hybrid-stack-unwinding) · [5. Storage & Durability](#5-storage-durability--filesystem-metrology-w2-m11m13-w2-t16t18-w2-a09a10-w2-f03) · [6. Networking & PQC TLS 1.3](#6-networking-transport--post-quantum-tls-13-rfc-10024) · [7. Energy, Carbon & FinOps](#7-energy-power-thermal-carbon-sci--cloud-finops-goodput) · [8. Production Observability & SLOs](#8-production-observability-continuous-profiling--sre-slos) · [9. Support Matrix](#9-reconciled-system-energy--observability-support-matrix)

---

> **Scope & Architectural Layers:** `L3-Memory/OS/Kernel` (cross-OS memory accounting, virtualized page walks, `THP`/`mTHP`, NUMA/`CXL`, allocators, caches/false sharing, OS kernels & containers, causal/lock profiling, unwinding, storage, networking, PQC TLS 1.3) and `L8-CI/Observability/Sustainability` (energy/power/thermal physics, `EDP`/`ED²P`, `METRION` above-idle energy, `SCI` carbon, Cloud FinOps `$/goodput`, OpenTelemetry 4-signal observability, `<1%` continuous profiling, SRE burn-rate SLOs, and post-`Kayenta` canary analysis). Primary canonical cards: `W2-M01`–`W2-M17`, `W2-T01`–`W2-T24`, `W2-P01`–`W2-P18`, `W2-A01`–`W2-A14`, `W2-F01`–`W2-F05`, `W3-F01`–`W3-F03`, `W11-M01`–`W11-M16`, `W11-T01`–`W11-T23`, `W11-P01`–`W11-P17`, `W11-A01`–`W11-A12`, `W11-F01`–`W11-F05`.

---

## 1. Cross-OS Memory Decomposition, Virtualization, `THP`, NUMA/CXL & Allocators

### 1.1 The 4-Layer Cross-OS Memory Model (`W2-M01`, `W2-M02`, `W2-A01`, `W2-A14`)

Never treat Linux `RSS`, `VmHWM`, `PSS`, `USS`, `cgroup v2 memory.peak`, macOS `phys_footprint`, Windows `WorkingSetSize`/`PrivateUsage`, and `jemalloc stats.retained` as interchangeable "RAM" scalars (`D16`). Always decompose memory into **four orthogonal layers**:

| Layer | What It Measures | Authoritative Per-OS / Runtime Signals | Mandatory Traps & Leak Rule |
| :--- | :--- | :--- | :--- |
| **Layer A: Logical Live Heap** | Application-reachable allocated objects | `jemalloc stats.active`, Go `HeapAlloc`, JVM post-Full-GC live set, V8 `heapUsed` *(note: Node `external` already includes `arrayBuffers`)* | **Leak Proof (`W2-A14`):** Run $K$ post-warmup identical cycles and fit OLS regression $\text{live\_heap}_k = \hat{\beta}_0 + \hat{\beta}_1 k + \varepsilon_k$; flag a leak **only** if $\hat{\beta}_1 > 0$ with a strictly positive `99%` CI — NEVER use raw `RSS`. |
| **Layer B: Allocator / Runtime Physical Overhead** | Freed dirty/muzzy/idle pages held by allocator or GC | `jemalloc stats.resident - stats.active` (`dirty` + `muzzy`), Go `HeapIdle - HeapReleased`, JVM uncommitted vs committed RSS | **`jemalloc stats.retained` is virtual address space (`0` RSS)**, excluded from `stats.mapped` (`W2-A01`). Set Go `GOMEMLIMIT` to `80%–85%` of `memory.max` (never `> 95%`, avoiding Go's GC thrash cliff). |
| **Layer C: Process Private Physical Footprint** | True per-process (or process-tree) physical RAM charge | Linux `/proc/[pid]/smaps_rollup` **`PSS`** & **`USS`**; macOS/iOS `proc_pid_rusage(RUSAGE_INFO_V4)` **`ri_phys_footprint`**; Windows **`PrivateWorkingSetSize`** + Win32 Job Object **`PeakJobMemoryUsed`** | **NEVER use `VmHWM`** (officially inaccurate due to `SPLIT_RSS_COUNTING`). `RSS` double-counts shared pages (`3` mappers sharing a `12 KiB` page report `36 KiB` summed `RSS` vs `12 KiB` summed `PSS` — `2×–4×` distortion in multi-process Electron/Tauri apps). Clean private file pages in Linux `USS` can persist in page cache after `SIGKILL`. |
| **Layer D: Container / OS OOM Boundary** | Kernel cgroup or mobile OOM enforcement threshold | Linux **`cgroup v2 memory.peak`** + `memory.stat` (`anon + active_file + slab` vs `memory.high`/`memory.max`) + `PSI memory`; iOS `os_proc_available_memory()` (`Jetsam`); Android `LMKD` `PSI` | **`cgroup v2 memory.peak`** includes reclaimable **page cache**, is distinct from `memory.stat`, and **resets per file descriptor** on any non-empty write (`W2-M01`). |

### 1.2 Virtualized 2D Page Walks (`EPT`/`NPT`), `THP`/`mTHP`, NUMA/`CXL` & Page Cache

- **2D Nested Page-Table Walks (`W2-M04`, `W2-P01`, `W2-F01`):** Bhargava et al. (ACM ASPLOS 2008, `10.1145/1346281.1346286`) prove worst-case nested page-table accesses for an $n$-level guest and $m$-level host equal **$W_{\text{PT}}(n, m) = (n + 1)(m + 1) - 1$** (`24` at `4×4`, `29` at `4×5`/`5×4`, `35` at `5×5` `LA57`), plus `1` access for the target data (`25`/`30`/`36` total — `6×`–`7×` native 1D walk depth).

```python
# W2-F01 executable verification (Python 3 stdlib)
ept_npt = lambda n, m: ((n + 1) * (m + 1) - 1, (n + 1) * (m + 1))
assert ept_npt(4, 4) == (24, 25) and ept_npt(4, 5) == (29, 30) and ept_npt(5, 5) == (35, 36)
```

- **Unified `THP` & `mTHP` Policy (`W2-A02`):**
  - **NEVER set `/sys/kernel/mm/transparent_hugepage/defrag = defer+madvise`** when eliminating latency stalls: per Linux kernel documentation (`Documentation/admin-guide/mm/transhuge.rst`), `defer+madvise` still executes **synchronous direct compaction and reclaim** on every fault inside any VMA marked `MADV_HUGEPAGE` (which Go, `jemalloc`, `mimalloc`, and JVM explicitly issue).
  - **Prescribe `THP = madvise` + `defrag = defer` (or `never`)** for JVM (`Gen ZGC`/`G1`), `.NET Server GC`, and analytics databases.
  - **Go `1.26`–`1.27` Green Tea GC (`8 KiB` spans):** Use Linux `6.8+` **`mTHP` (`16 KiB` / `64 KiB` orders)** to gain TLB coverage without `2 MiB` sparse-heap RSS bloat.
  - **`Valkey` / `Redis` `fork()` Snapshot Exception (`W9-A07`):** Set **`THP = never`** on cache hosts performing `RDB`/`AOF` `fork()` snapshots (`2 MiB` CoW page faults amplify write copy volume `512×` vs `4 KiB` pages).
- **NUMA, `CXL` Tiering, Page Cache & `DAMON` (`W2-M03`, `W2-T19`, `W2-P04`):**
  - Observe NUMA first-touch placement and hardware `CXL 3.0` tiered memory (`TPP` ASPLOS 2023 `10.1145/3582016.3582063`, `Melody` ASPLOS 2025 `10.1145/3676641.3715987`, `CAMP` ASPLOS 2026 `10.1145/3779212.3790201`) — real hardware `CXL` exhibits distinct latency/bandwidth cliffs from NUMA-emulated `CXL`.
  - Use **`vmtouch`** (`W2-T19`, `BSD-3-Clause`, `vmtouch -e` via `POSIX_FADV_DONTNEED`) and Linux `6.5+` **`cachestat(2)`** for surgical cold/warm page-cache verification without global `drop_caches`. Measure Working Set Size (`WSS`) via Linux **`DAMON`** (constant bounded overhead via adaptive region grouping; avoid `/proc/[pid]/clear_refs`, which destroys kernel LRU bits).

### 1.3 Userspace Allocators & Heap Profilers (`W2-T01`–`W2-T08`, `W2-P02`–`P03`)

| Tool (Canonical ID) | Exact SPDX & Late-2026 Status | Core Mechanism & Best-Fit Use Case |
| :--- | :--- | :--- |
| **`jemalloc`** (`W2-T01`) | `BSD-2-Clause` · **Active (unarchived by Meta `2026-03-02`)**, `5.4.0` (`2026-09`) | Multi-threaded server allocator with `< 2%` built-in geometric heap profiling (`prof:true`) & `dirty`/`muzzy` decay tuning; remember `stats.retained` is virtual (`0` RSS). |
| **`mimalloc`** (`W2-T02`, `W2-P03`) | `MIT` · Active `v3.7.2` (`2026-11-30`) | Triple free-list sharding per `64 KiB` page (**Leijen, Zorn & de Moura**, APLAS 2019 `10.1007/978-3-030-34175-6_13`); strong Linux/macOS/Windows parity. |
| **`TCMalloc`** (`W2-T03`) | `Apache-2.0` · Active rolling `master` | Linux `rseq` per-CPU caches + sampled `GWP-ASan` for high-core-count Linux server fleets (Linux-only). |
| **`snmalloc`** (`W2-T04`) | `MIT` · Active `0.7.6` | Batched message-passing remote deallocation (Liétar et al., ISMM 2019) for heavy cross-thread producer-consumer frees. |
| **`KDE/heaptrack`** (`W4-T15`) | `LGPL-2.1-or-later` (`heaptrack_preload.cpp`) + `GPL-2.0-or-later` app (`appdata.xml`) + `CC0-1.0` metadata + `7` files in `LICENSES/` · **`v1.5.0`** (KDE release `2023-09-23` / git tag `2023-09-29`) | `LD_PRELOAD`/attach Linux allocation collector for dynamic glibc binaries (blind on static-musl; supersedes `Inactive` `Bytehound`). **macOS = `HOST-ONLY`**: builds `heaptrack_gui`/`heaptrack_print` on macOS via Homebrew to analyze Linux traces offline. |
| **`dhat-rs`** (`W4-T05`) | `MIT OR Apache-2.0` · Active `0.3.3` | Deterministic Rust allocation-count/byte CI gate (`at-t-gmax`, `short-lived`); companion C/binary Valgrind `DHAT` is `GPL-3.0-or-later`. |

---

## 2. Cache Hierarchy, False Sharing & Modern Cache Eviction (`W2-M05`, `W2-T12`, `W2-P05`–`P07`, `W2-A03`, `W2-F02`)

- **3C/4C Misses & False Sharing (`W2-A03`, `D05`):** Classify misses into **Compulsory, Capacity, Conflict, and Coherence** (Hill & Smith 1989; Intel `RDT` `CAT`/`MBA` for LLC partitioning). **Two Non-Regression Disambiguations:**
  1. **`1 Reader + 1 Writer` Suffice:** Under `MESI`/`MOESI`/`MESIF`, a single writing core and a single reading core touching distinct fields on the same cache line continuously trigger `HITM` invalidations.
  2. **Intel `64 B` vs Apple Silicon `128 B` (`W2-F02`):** Intel x86 hardware coherence lines remain **`64 B`**, but the L2 spatial adjacent-line prefetcher couples `2×64 B` pairs (detected via `perf c2c --double-cl`), whereas **Apple Silicon has native `128 B` cache lines**. Align hot cross-thread atomics to **`128 B`** (`crossbeam_utils::CachePadded<T>` / `alignas(128)`), audited statically with **`pahole v1.32`** (`W2-T12`, `GPL-2.0-only`) and dynamically via `LASER` (HPCA 2016, DOI **`10.1109/HPCA.2016.7446070`**) / **`PREDATOR`** (Liu et al., PPoPP 2014, DOI **`10.1145/2555243.2555244`**).
- **Miss Ratio Curves (`MRC`) & Eviction Policies (`W2-P06`, `W2-P07`, `W2-A14`):**
  - **`SHARDS`** (Waldspurger et al., USENIX FAST 2015): **Only `SHARDS fixed-size` guarantees $O(1)$ space** (`fixed-rate` grows $O(\text{WSS})$ and risks OOM).
  - **`S3-FIFO`** (Yang et al., ACM SOSP 2023 `10.1145/3600006.3613147`): Three static FIFO queues ($S$ `10%`, $M$ `90%`, $G$ ghost) across `6,594` traces cut miss ratio and deliver up to **`6×` higher 16-thread throughput** than LRU via lock-free hit paths.
  - **`SIEVE`** (Zhang et al., USENIX NSDI 2024): `< 20` LoC single-hand lazy eviction cutting miss ratios up to `63.2%` vs `ARC` at `2×` 16-thread LRU throughput (complementing `W-TinyLFU` `10.1145/3149371`). Note that eviction policy gains remain trace-specific — replay production key popularity and object sizes before switching.

```python
# W2-F02 executable verification: 8 threads x 8B AtomicU64 across 64B vs 128B cache lines
distinct_lines = lambda n, stride, cl: len({(i * stride) // cl for i in range(n)})
assert distinct_lines(8, 8, 64) == 1      # unpadded: 8-way collision on 1 line
assert distinct_lines(8, 64, 64) == 8     # 64B pad: clean on Intel coherence
assert distinct_lines(8, 64, 128) == 4    # 64B pad: 2-way collision on Apple 128B & Intel L2 pair
assert distinct_lines(8, 128, 128) == 8   # 128B pad: clean everywhere (1,024 B total)
```

---

## 3. Cross-OS Kernels, Containers, Kubernetes Throttling & Cloud Noise

### 3.1 Linux `EEVDF`, `eBPF`, `PSI`, `cpu.max` Throttling & Cloud Steal (`W2-M06`–`M09`, `W2-A04`–`A08`, `W2-F04`)

- **`EEVDF` Scheduler (`W2-P08`):** Mainline Linux `6.6+` default proportional-share scheduler (Stoica & Abdel-Wahab 1995) scheduling eligible tasks (non-negative service lag) by earliest virtual deadline; NOT a hard real-time `SCHED_DEADLINE` scheduler. Qualify isolated hosts pre-campaign using `cgroup v2` isolated `cpuset` partitions + **`rtla osnoise`/`timerlat`/`rt-tests 2.11`** (`W2-T13`, `GPL-2.0-only`) and **`schbench`** (`W2-T14`, `GPL-2.0-only`), and contain process trees via **`BenchExec 3.38`** (`W12-T09`, `Apache-2.0`) or `systemd-run --user --scope` under `strict-exclusive` vs `dev-isolated` locks (`W2-A08`).
- **`eBPF` & `PSI` Non-Regression Rules (`W2-A04`, `W2-T09`, `W2-T10`):**
  - **`bpftrace v0.27.1`** (`Apache-2.0`) and **`libbpf`** (`LGPL-2.1-only OR BSD-2-Clause`, CO-RE) replace `strace` (`10×–100×` `ptrace` slowdown); both require `CAP_BPF`/`CAP_PERFMON` or `root` on bare-metal and KVM hosts. **Kernel `tracepoints` are NOT a stable ABI** (`bpf_design_QA.rst`): `BTF` CO-RE relocates struct offsets, not semantic guarantees.
  - **System `/proc/pressure/cpu` `full` is forced to `0` since Linux `5.13`** (only per-cgroup `cpu.pressure` reports non-zero `full`). Gate *pre-block* host calm (`cpu some <= 2%`, `mem <= 1%`, `io <= 2%`), NEVER auto-discard SUT trials whenever `some > 0` during execution (which self-censors real regressions).
- **Kubernetes `cgroup v2` `cpu.max` `100 ms` Throttling (`W2-M07`, `W2-A05`, `W2-F04`):**
  - $T$ active threads (JVM GC/JIT, Go `GOMAXPROCS`, Tokio workers, Node `libuv`, Swift cooperative pool) exhaust a `100 ms` `cpu.max` quota $Q$ in $t_{\text{active}} = \min(P, (Q+B)/T)$ and freeze for the remainder $t_{\text{stall}} = P - t_{\text{active}}$. With $P = 100\text{ ms}, T = 4, Q = 100\text{ ms}$ (`1` vCPU limit, $B=0$), all threads stall **`75.0 ms` (`75%` of every period)**; at `0.5` vCPU, **`87.5 ms` (`87.5%`)**.
  - **Remedies:** Unset `limits.cpu` (Burstable QoS with right-sized `requests.cpu`) OR use **`Guaranteed` QoS + Kubelet `cpuManagerPolicy: static` + `topologyManagerPolicy: single-numa-node`**, enable `cpu.max.burst`, align thread pools to effective cgroup quota (Go `1.25+` native cgroup-aware `GOMAXPROCS`), and alert on `nr_throttled / nr_periods > 1%`.

```python
# W2-F04 executable verification (Python 3 stdlib)
def k8s_cpu_max_throttle(quota_ms, period_ms, threads, burst_ms=0.0):
    assert 0.0 <= burst_ms <= quota_ms
    active = min(period_ms, (quota_ms + burst_ms) / threads)
    stall = max(0.0, period_ms - active)
    return active, stall, stall / period_ms

assert k8s_cpu_max_throttle(100.0, 100.0, 4, 0.0) == (25.0, 75.0, 0.75)
assert k8s_cpu_max_throttle(100.0, 100.0, 4, 100.0) == (50.0, 50.0, 0.50)
assert k8s_cpu_max_throttle(50.0, 100.0, 4, 0.0) == (12.5, 87.5, 0.875)
```

- **Cloud Noisy Neighbors & Burst Cliffs (`W2-M08`, `W2-P09`, `W2-A06`):** Monitor KVM `MSR_KVM_STEAL_TIME` (`/proc/stat` `%steal` — remembering `%steal = 0` misses shared LLC/DRAM contention, Schad PVLDB 2010 `10.14778/1920841.1920902` / Uta NSDI 2020), AWS ENA `ethtool -S` (`bw_*`/`pps_allowance_exceeded`), and ban burstable tiers (`AWS T3/T4g`, `Azure B-series`, `EBS gp2` `3 IOPS/GiB` cliff) from timed benchmarks.

### 3.2 Windows, macOS XNU & Mobile OS Kernels (`W2-M09`, `W2-M10`, `W2-T24`)

- **Windows:** Capture kernel CPU, context-switch, and rogue driver `DPC`/`ISR` stalls via **`ETW` / `WPR` / `WPA`** wrapped by **`randomascii/UIforETW`** (`W2-T24`, `Apache-2.0`; **Quarantine:** `google/UIforETW` was **archived `2025-05-29`**). Prefer `ReFS` **Dev Drive** (`WdFilter.sys` async Defender scanning) over `NTFS` for build/I-O benchmarks, and distinguish `IOCP` vs Win32 `IORING` (`ioringapi.h`).
- **macOS XNU:** `GCD` QoS (`QOS_CLASS_USER_INTERACTIVE` P-core routing, no hard thread-pinning API), `Instruments`/`fs_usage`/`kdebug` (`dtrace` requires SIP disabled), `APFS` `clonefile` CoW fragmentation, and mandatory `F_FULLFSYNC` (`§5`).
- **Mobile OS Kernels (`W2-M10`):**
  - **iOS:** Hard **`Jetsam`** kills driven by `phys_footprint` (no general-purpose app swap); monitor headroom via **`os_proc_available_memory()`** (`< 20%` remaining = critical risk).
  - **Android:** Userspace **`LMKD`** triggered by Linux `/proc/pressure/memory` (`PSI`), **`Binder`** IPC sharing a **`1 MiB` (`1,048,576 B`) process-wide** mmap buffer across all concurrent transactions (`TransactionTooLargeException`), and Linux **`EAS`** + `uclamp.min` for latency-critical UI big-core promotion.

---

## 4. Concurrency Profiling, Lock Contention & Hybrid Stack Unwinding

- **Causal Profiling (`Coz v0.2.5` & `BCOZ`, `W2-M16`, `W2-T23`, `W2-P15`–`P16`):**
  - **`Coz v0.2.5`** (`2026-02-16`, `plasma-umass/coz`, Curtsinger & Berger, ACM SOSP 2015 `10.1145/2815400.2815409`, `BSD-2-Clause`, `17.6%` mean overhead) slows sibling threads to compute true causal virtual-speedup slopes. Upstream `libcoz/perf_macos.cpp` adds a **macOS ARM64 port** using Mach threads + private `kperf` APIs (`macOS = PARTIAL` due to undocumented private API caveats).
  - **`BCOZ`** (`s3yonsei/blocked_samples`, Ahn et al., USENIX OSDI 2024) extends virtual speedups to Off-CPU blocked samples, **strictly pinned to modified Linux `5.3.7` / Ubuntu `20.04 LTS` + `-fno-omit-frame-pointer` `glibc-2.30`** (research-only kernel artifact, not upstream mainline).
  - **Quarantine & VM Wall:** `alexcrichton/coz-rs` was **archived `2019-10-07`** — use `plasma-umass/coz`. On Cloud/KVM VMs, `Coz`/`BCOZ` are **`PARTIAL`** (`BCOZ` needs custom kernel `5.3.7`; KVM `%steal` confounds virtual-speedup timing).
- **Lock Contention, `BRAVO` & `WindowsPerf` vs `wPerf` Disambiguation (`W2-M17`, `W2-P18`):**
  - Trace `futex`/`futex_waitv` waits with `perf lock contention -b` (eBPF aggregation) and wait-for-graph **`wPerf`** (`osusyslab/wperf`, Zhou et al., OSDI 2018 — **unresolved root license**: `0` root `LICENSE` file, only `MODULE_LICENSE("GPL")` in `module/ioctl_perf.c`; `PARTIAL` on Cloud/KVM VMs due to custom kernel module & Lock Holder Preemption).
  - **Name-Collision Disambiguation:** Do NOT confuse **Zhou et al.'s `wPerf`** (Linux off-CPU lock wait-for-graph profiler) with **Linaro `WindowsPerf` (`wperf` / `wperf-driver`)**, which is a Windows-on-Arm hardware PMU profiler!
  - **`BRAVO`** (Dice & Kogan, USENIX ATC 2019) demonstrates that compact `rwlock`s collapse via `HITM` cache-line bouncing on the shared reader counter even at **`100%` reads**, solved via hashed visible-reader tables.
- **Flame Graphs (`W2-P17`) & The `5` Stack Unwinders (`W2-A12`):** Brendan Gregg (*CACM* 2016 `10.1145/2909476`, `brendangregg/FlameGraph` **mixed license:** `flamegraph.pl` / `stackcollapse-perf.pl` = `CDDL-1.0`, `difffolded.pl` = `GPL-2.0-or-later` — inspect each converter header) defines On-CPU, Off-CPU, Hot/Cold, Differential, and Sandwich flame graphs. Choose unwinders by layer:
  1. **Deferred User FP Unwinding (`torvalds/linux` `6.17`/`6.19` `unwind_user`) & eBPF `.eh_frame` (vs Out-of-Tree `SFrame`):** Mainline `torvalds/linux` (`v6.17`–`v7.4-rc6`) merges ONLY **`UNWIND_USER_TYPE_FP`** (`kernel/unwind/deferred.c`, wired to `perf` in `6.19` commit `c69993ecdd`) — **in-kernel `.sframe` parsing is NOT merged upstream as of `v7.4-rc6`**. For FP-less native ELF binaries, **`OTel eBPF Profiler` and `Parca` unwind via `.eh_frame` tables parsed into eBPF maps**; out-of-tree `.sframe` (`-Wa,--gsframe`) applies only to AOT ELF binaries if patched.
  2. **Frame Pointers (`-fno-omit-frame-pointer`, `~0.5%–2%` CPU on 64-bit):** Portable baseline across the full shared-library closure and **mandatory for JIT runtimes** (HotSpot `-XX:+PreserveFramePointer`, V8 `--interpreted-frames-native-stack`, YJIT, RyuJIT) unless paired with eBPF runtime-specific walkers (`OTel eBPF Profiler` / `Parca` / `Perforator`).
  3. **`LBR` / `BRBE` / `CTR`:** Near-zero overhead bare-metal call stacks (bounded to `16–32` frames).
  4. **`ORC`:** Linux x86-64 kernel-space stacks only.
  5. **`DWARF`:** Offline / low-rate fallback (`8 KiB` raw stack copy per sample saturates I/O at high frequency).

---

## 5. Storage, Durability & Filesystem Metrology (`W2-M11`–`M13`, `W2-T16`–`T18`, `W2-A09`–`A10`, `W2-F03`)

- **`io_uring` & `RUM` Conjecture (`W2-M13`, `W2-T17`, `W9-P01`):** `liburing 2.15` (`LGPL-2.0-or-later OR MIT`) amortizes syscalls via shared `SQ`/`CQ` rings (`SQPOLL` burns a dedicated kernel polling thread — charge its `CPU·s`!). **Container Seccomp Wall:** Default Docker/Kubernetes seccomp profiles **block `io_uring_setup` with `EPERM`** (plus `sysctl kernel.io_uring_disabled`) unless explicitly allowlisted. The **`RUM` Conjecture** (Athanassoulis et al., EDBT 2016 `10.5441/002/edbt.2016.42`, DataCite-verified) bounds Read, Update (`WAF`), and Memory/Space overheads simultaneously.
- **Equal-Durability Rules (`W2-A09`, `D34`):**
  - **`O_DIRECT` ≠ `fsync`:** `O_DIRECT` bypasses the OS page cache only; data stays in volatile drive write cache until `fsync`/`fdatasync`.
  - **macOS `fsync(2)` ≠ `F_FULLFSYNC`:** On macOS/APFS, POSIX `fsync(2)` flushes only to drive cache, NOT non-volatile media; durable DB tests MUST issue `fcntl(fd, F_FULLFSYNC)` (e.g., SQLite `PRAGMA fullfsync = ON`).
  - **Crash Verification:** Verify durability parity offline via **`LazyFS`** (`dsrhaslab/lazyfs`, `W2-T18`, `LICENSE` is `MIT` + `6` bundled libraries — note conflicting `BSD-3-Clause` badge href in `README.md`; FUSE page-cache fault injector, never run during timed throughput runs) and characterize raw I/O with **`fio`** (`W2-T16`, `GPL-2.0-only`).
- **`SNIA PTS 2.0.2` Steady-State Criterion (`W2-M12`, `W2-P11`, `W2-F03`, `D09`):** Precondition bare-metal NVMe with `2×` user-capacity writes to clear the Fresh-Out-of-Box (`FOB`) SLC-cache cliff (`3×–10×`). Over `5` consecutive rounds $\{y_1,\dots,y_5\}$ with mean $\bar{y}$, steady state requires **both** total excursion **`(max - min) / mean <= 20%`** (**NOT `±20%`!**) **AND** OLS linear-fit excursion `|y_hat_5 - y_hat_1| / mean <= 10%`. **Cloud Blindness:** `SNIA PTS` is blind on virtualized cloud block volumes (EBS/PD/Managed Disks); fail closed on `SNIA PTS` claims when `storage_class == "cloud_block"`.
- **Container `overlayfs` Copy-Up (`W2-M11`, `W2-A10`):** Mutating (or `chmod`/`chown` without `metacopy=on`) any image lower-layer file triggers full file copy-up to `upperdir`; mount database data and WAL directories on dedicated local NVMe/XFS/ext4 volumes (disable Btrfs CoW via `chattr +C`; align OpenZFS `recordsize` and `ashift`; enable Linux `6.9+` `FUSE` `FOPEN_PASSTHROUGH` where supported).

```python
# W2-F03 executable verification (Python 3 stdlib)
import statistics

def snia_pts_check(r):
    m = statistics.fmean(r)
    ex = (max(r) - min(r)) / m
    slope = sum((i - 3.0) * (y - m) for i, y in enumerate(r, 1)) / 10.0
    sl = abs(slope * 4.0) / m
    return ex, sl, (ex <= 0.20 and sl <= 0.10)

assert snia_pts_check([48200, 50500, 49800, 51200, 50300])[2] is True
assert snia_pts_check([44000, 56000, 50000, 49000, 51000])[2] is False  # 24% range fails despite +/-12%
assert snia_pts_check([54000, 52000, 50000, 48000, 46000])[2] is False  # 16% slope fails despite <=20% range
```

---

## 6. Networking, Transport & Post-Quantum TLS 1.3 (`RFC 10024`)

### 6.1 Loopback `MTU`, `BDP`, `tc netem`, `BBR`, `XDP`/`DPDK`/`Cilium` & `HTTP/3` (`W2-M14`–`M15`, `W2-A10`–`A11`, `W2-F05`)

- **Loopback `MTU = 65,536` Trap & `BDP` Sizing (`W2-F05`):** Benchmarking over `lo` (`MSS = 65,496 B`) transmits `100 MiB` in `1,601` packets vs `71,821` packets on Ethernet `veth` (`MTU = 1,500 B`, `MSS = 1,460 B`) — a **`44.86×` packet-rate distortion** hiding SoftIRQ/NIC/ENA PPS costs. Size Linux `tcp_rmem`/`tcp_wmem` to **$2 \times \text{BDP} = 2 \cdot (BW \cdot \text{RTT}/8)$** (`100 MB` for `10 Gbps × 40 ms` where $\text{BDP} = 50\text{ MB}$ / `47.68 MiB`).
- **`tc netem` & `IFB` Ingress Placement (`W2-A10`):** Attaching `tc netem` on sender egress collides with Linux **TCP Small Queues (`TSQ`)**; place `tc netem` on **receiver ingress (`IFB`)** or an intermediate bridge, using Gilbert–Elliott (`gemodel`) bursty loss.
- **Congestion Control & Fast Datapaths:** Measure bufferbloat (`RRUL`) via **`Flent v2.3.0`** (`W2-T22`, `GPL-3.0-only`, output data/graphs excluded) and raw link scaling via **`iperf-3.22.1`** (`W2-T21`, `BSD-3-Clause`). Compare **`BBR`/`BBRv3`** (`W2-P13`, Cardwell *CACM* 2017 `10.1145/3009824`) vs `CUBIC` under `FQ-CoDel`. For high-PPS dataplanes, use kernel-integrated **`XDP`/`AF_XDP`** (`W2-P12`, CoNEXT 2018 `10.1145/3281411.3281443`), **`Cilium v1.20.x`** (`W2-T15`, `Apache-2.0` + `GPL-2.0-only OR BSD-2-Clause` eBPF $O(1)$ kube-proxy replacement), or dedicated-core **`DPDK 26.11 LTS`** (`W2-T20`, `BSD-3-Clause`; always charge busy-poll core utilization!).
- **`HTTP/3` (`QUIC`) Fast-Link Inversion (`W2-P14`, `W2-A11`, `D17`):** Zhang et al. (ACM WWW 2024 `10.1145/3589334.3645323`) proved `HTTP/3` suffers up to **`-45.2%` throughput degradation** vs `HTTP/2` over clean fast links (`500 Mbps–1 Gbps`) due to receiver-side userspace UDP/crypto CPU overhead (partially mitigated by server **`UDP_SEGMENT`** GSO & **`UDP_GRO`** vs **`kTLS`**), whereas `HTTP/3` wins on lossy high-RTT WAN/mobile paths by removing TCP HOL blocking. Always evaluate on a 2D `LAN × lossy WAN` matrix.

### 6.2 Post-Quantum TLS 1.3 (`X25519MLKEM768`, `RFC 10024`) & QUIC `3×` Anti-Amplification

- **Authoritative `RFC 10024` (August 2026) & `NIST FIPS 203` Parameters (`D42`):**
  - Classical `X25519` = `32 B`; `NIST FIPS 203` `ML-KEM-768` encapsulation key = `1,184 B`, ciphertext = `1,088 B`.
  - Hybrid **`X25519MLKEM768`**: **Client `key_share` = `1,216 B` (`1,184 || 32`)**, **Server `key_share` = `1,120 B` (`1,088 || 32`)**.
  - **Wire-Order Footgun (`RFC 10024 §3.1`):** `X25519MLKEM768` **reverses its name order on the wire** (`ML-KEM-768 || X25519`), whereas `SecP256r1MLKEM768` (`1,249 B` client) puts `secp256r1` first.
- **Exact `RFC 9000 §8.1` QUIC `3×` Anti-Amplification Mechanics:**
  - Adding `1,216 B` pushes TLS 1.3 `ClientHello` to `~1.5–2.3 KiB`, exceeding `1,400–1,500 B` IP MTU and splitting `ClientHello` across **2 TCP segments or 2 QUIC Initial datagrams**.
  - Under `RFC 9000 §8.1`, an unvalidated QUIC server may send up to **`3 × bytes_received_from_client`**. When a client cleanly delivers a **2-packet Initial (`~2,400 B`)**, the server's budget actually **expands to `~7,200 B`** (versus `3,600 B` for a single `1,200 B` padded Initial).
  - The **`+1 RTT` handshake stall** fires specifically when: **(a) one packet of a 2-packet client Initial is lost or reordered** (leaving the server capped at `3,600 B`), **OR (b) the server's first flight (`ServerHello` carrying `1,120 B` share + uncompressed X.509 certificate chain or PQ ML-DSA signatures) exceeds `3,600 B` against a single `1,200 B` Initial**, OR legacy DPI middleboxes drop multi-packet `ClientHello`s triggering `HelloRetryRequest` / TCP fallback. *(Do not cite unsourced universal percentages for middlebox drops or handshake latency bumps; measure on target paths.)*
- **Testing Contract:** Benchmark `TTFB` and handshake `p95`/`p99` over `tc netem` + `IFB` comparing `X25519` vs `X25519MLKEM768` across both TLS 1.3/TCP and HTTP/3/QUIC at **`1,280 B` and `1,500 B` path MTUs**, verifying **`RFC 8879`** Brotli/Zstd certificate compression, session resumption, and zero unexpected `HelloRetryRequest` round trips.

---

## 7. Energy, Power, Thermal, Carbon (`SCI`) & Cloud FinOps (`$/goodput`)

### 7.1 Cross-OS Power, `RAPL` Virtualization, Gross vs Above-Idle Energy & `EDP`/`ED²P` (`W11-M01`–`M05`, `W3-F01`, `W3-F03`, `W11-F01`)

| Platform / Sensor | Primary Ground Truth & `0 €` OSS Tools | Critical Limits, Units & Privilege Rules |
| :--- | :--- | :--- |
| **Linux Bare-Metal CPU (`RAPL` / Wall)** | External PDU / BMC **`ipmitool`** (Codeberg `IPMITool/ipmitool`, `BSD-3-Clause`; GitHub mirror archived `2023-02-09`) + **`perf power`/`turbostat`** (`W11-T10`), **`EnergiBridge`** (`W11-T01`, `MIT`), **`Scaphandre v1.0.3`** (`W11-T02`, `Apache-2.0`) | **`perf` vs `powercap` Units & Domains:** Linux `perf` `power/energy-pkg/` reports **Joules (`J`)**, whereas sysfs `powercap` `energy_uj` reports **microjoules (`µJ`)**. Linux `v6.18` `drivers/powercap/intel_rapl_msr.c` exposes Intel (`pkg`, `pp0`, `pp1`, `dram`, `psys`) vs AMD (`pkg`, `core`) domains. `PLATYPUS` (`CVE-2020-8694`, `W11-P04`) restricts `energy_uj` to `0400 root:root`; poll below counter wrap intervals (`energy_uj` / `max_energy_range_uj`, `<= 10 s` safe floor). `RAPL` omits PSU (`8%–15%`), fans, NICs, SSDs, and client DRAM (`W11-P05`, `10.1109/TPDS.2024.3492336`). |
| **Linux KVM VMs (`qemu-vmsr-helper`)** | Public cloud VMs: **`CCF`** / **`BoaviztAPI`** LCA models only; Self-hosted Intel KVM: optional QEMU **`qemu-vmsr-helper`** (`-accel kvm,rapl=true,rapl-helper-socket=...`) | Standard public cloud KVM VMs (e.g., Hetzner CCX53) mask `RAPL` MSRs completely. Where self-hosted Intel KVM enables **`qemu-vmsr-helper`**, keep virtualized guest `RAPL` in a **strictly separate series** from bare-metal `RAPL`, modeled process attribution, and wall PDU meters. |
| **NVIDIA & AMD GPUs (`NVML` / `AMD SMI`)** | **`Zeus v0.17.0`** (`W11-T09`, `Apache-2.0`) reading `nvmlDeviceGetTotalEnergyConsumption` / `amd-smi` `GPU_ENERGY_CONSUMED` | **Short-Kernel Trap (`W11-P07`, `W11-A02`):** Yang et al. (SC '24, `10.1109/SC41406.2024.00028`) proved A100/H100 sensors sample only `~25%` of runtime on `~100 ms` windows — loop short kernels **`>= 10 s`** and read cumulative energy registers bracketed by `cudaDeviceSynchronize()`. On partitioned AMD MI300X, read package power from `partition_id = 0` only. |
| **macOS Apple Silicon (`M1`–`M4`)** | **`macmon v0.12.2`** (`W11-T08`, `MIT`) & **`zeus[apple]`** (`W11-T09`) via private **`IOReport`** (no sudo, model-based SoC energy) vs **`sudo powermetrics`** | **`powermetrics(1)` Limits:** `/usr/bin/powermetrics` **strictly requires `sudo` (root)**, and its man page warns values are **estimated within-device averages only** — **NEVER compare `powermetrics` watts across distinct hardware devices** (process energy-impact is a proxy). Private `IOReport` (`macmon`, `zeus[apple]`) runs unprivileged (omitting display/PSU and discrete GPUs; `asitop` is inactive). No x86 P/C-states or published $T_{j,\max}$. |
| **Kubernetes / Containers** | **`Kepler v0.14.3`** (`W11-T03`, `Apache-2.0`) & **`PowerAPI/SmartWatts`** (`W11-T04`, `BSD-3-Clause`) on bare-metal K8s | Both require **privileged host DaemonSets** (`CAP_BPF`/`CAP_PERFMON`/`CAP_SYS_ADMIN`) + bare-metal host `RAPL`; ban uncalibrated cloud-VM `Kepler` ML guesses as exact Joules (use `CCF`/`Boavizta` LCA instead). |
| **Windows & Mobile** | Windows `EMI` / `E3` (`powercfg /srumutil`), `EnergiBridge`; Mobile: **`Monsoon Power Monitor`** (lab ground truth), iOS `MetricKit` & **iOS `26+` Instruments Power Profiler**, Android `ODPM`/`Batterystats` | **iOS/iPadOS `26+` Power Profiler Charging-Zero Wall:** Instruments Power Profiler reports **`0` while plugged in/charging** — profile **wirelessly on battery** and log charging state. Always pre-soak **`> 2τ`** (`PL2` EWMA turbo decay into `PL1`, `28–56 s`, `W11-A03`) and randomize paired A/B blocks. |

- **Gross vs Above-Idle Incremental Energy (`W3-F03`, `METRION` `10.1145/3786148.3788635`):**
  - Subtracting matched idle power yields above-idle incremental energy: $E_{\text{inc}} = E_{\text{gross}} - P_{\text{idle}} \cdot t$. Always report **BOTH gross energy** (captures host readiness/idle-capacity cost) **and above-idle incremental energy** with matched-idle baseline uncertainty.
  - **Worked Verification (`W3-F03`):** Given $E_{\text{gross}} = 130\text{ J}$, matched idle $P_{\text{idle}} = 10\text{ W}$ over $t = 10\text{ s}$ (`100 J` idle baseline), and `3` verified results: $E_{\text{inc}} = 30\text{ J}$ (**`10 J/result`**). If a noisy run measures `98 J` against a `100 J` idle baseline, the signed residual is **`-2 J`** — treat negative or sub-noise residuals as **unresolved process attribution**, never clamping silently to `0`.
- **`EDP` vs `ED²P` vs `J/op` (`W11-M03`, `W11-A04`, `W11-F01`):**
  - **`EDP = E × D` priority citation:** **Horowitz, Indermaur & Gonzalez, IEEE LPE 1994 (`10.1109/LPE.1994.573184`)** (NOT Gonzalez & Horowitz 1996 `10.1109/4.535411`).
  - **`ED²P = E × D²`:** **Martin, IPL 2001 (`10.1016/S0020-0190(00)00214-3`)** — first-order supply-voltage invariant ($E \propto V^2, D \propto 1/V$).
  - **DVFS vs Race-to-Sleep (`W11-F01`):** At $P_{\text{static}} = 12\text{ W}, P_{\text{idle}} = 1.5\text{ W}$, DVFS (`2 GHz, 0.80 V`, `5.0 s`) wins raw Joules over a `6.0 s` window (`125.5 J` vs `167.5 J`), yet **Race-to-Sleep (`4 GHz, 1.15 V`, `2.5 s`) wins `EDP` by `1.5285×` (`405.63` vs `620.0 J·s`) and `ED²P` by `3.0570×` (`1014.06` vs `3100.0 J·s²`)**. Above crossover $P_{\text{static}}^* = 28.8\text{ W}$, Race-to-Sleep wins even raw Joules!

```python
# W3-F01 (wraparound), W3-F03 (above-idle METRION) & W11-F01 (EDP/ED^2P) verification
import math

# W3-F01: Single counter wrap vs double-wrap alias
assert (10 - 90) % 100 == 20 and ((10 - 90) % 100) / 2 == 10 and (10 - 90 + 2 * 100) == 120

# W3-F03: Gross vs above-idle incremental energy (METRION)
e_inc, j_per_res, noise_resid = 130 - 10 * 10, (130 - 10 * 10) / 3, 98 - 10 * 10
assert (e_inc, j_per_res, noise_resid) == (30, 10.0, -2)

# W11-F01: DVFS vs Race-to-Sleep EDP / ED^2P & crossover P_static*
p_s, p_idle, T_win, c_eff = 12.0, 1.5, 6.0, 10.0
d_dvfs, d_rts = 5.0, 2.5
e_act_dvfs = (c_eff * 2.0 * 0.80 ** 2 + p_s) * d_dvfs
e_act_rts = (c_eff * 4.0 * 1.15 ** 2 + p_s) * d_rts
e_tot_dvfs = e_act_dvfs + (T_win - d_dvfs) * p_idle
e_tot_rts = e_act_rts + (T_win - d_rts) * p_idle
p_star = ((c_eff * 4.0 * 1.15 ** 2) * d_rts + (T_win - d_rts) * p_idle
          - ((c_eff * 2.0 * 0.80 ** 2) * d_dvfs + (T_win - d_dvfs) * p_idle)) / (d_dvfs - d_rts)
assert math.isclose(e_tot_dvfs, 125.5) and math.isclose(e_tot_rts, 167.5)
assert math.isclose((e_act_dvfs * d_dvfs) / (e_act_rts * d_rts), 1.528505, rel_tol=1e-5)
assert math.isclose((e_act_dvfs * d_dvfs ** 2) / (e_act_rts * d_rts ** 2), 3.057011, rel_tol=1e-5)
assert math.isclose(p_star, 28.8)
```

### 7.2 Software Carbon Intensity (`SCI` — `ISO/IEC 21031:2024`, `W11-M06`–`M07`, `W11-F02`)

$$\text{SCI} = \frac{(E \cdot I) + M}{R}, \qquad M_{\text{single}} = TE \cdot \left(\frac{TiR}{EL}\right) \cdot \left(\frac{RR}{ToR}\right), \qquad M_{\text{multi-comp}} = \sum_{i \in \{\text{CPU,GPU,RAM,NVMe}\}} TE_i \cdot \left(\frac{TiR_i}{EL_i}\right) \cdot \left(\frac{RR_i}{ToR_i}\right)$$

- **Binding `SCI` Rules:** (1) Always distinguish **`TiR`** (time reserved) from **`ToR`** (total resources) in **`TiR/EL`** and **`RR/ToR`** so time/resource terms never collapse erroneously; (2) on heterogeneous multi-GPU servers (`8× H100`), use the **component-decomposed sum** $M_{\text{multi-comp}}$ so single-resource vCPU ratios do not misallocate GPU embodied carbon; (3) explicitly declare **software-boundary `PUE` scoping**; (4) `ISO/IEC 21031:2024` **prohibits subtracting offsets or market-based RECs**; (5) use **real-time marginal intensity ($I_{\text{marg}}$)** for carbon-aware load-shifting and **location-based average ($I_{\text{avg}}$)** for inventories (`W11-A05`).
- **Embodied Dominance (`W11-F02`, `W11-P09` Gupta HPCA 2021 `10.1109/HPCA51647.2021.00076`):** On a `45 W` IT slice (`PUE = 1.20`, `TE = 1,200 kgCO2eq`, `EL = 4 yr`, `RR/ToR = 8/64`, `R = 360 × 1k reqs`), `M = 4.2808 gCO2eq/h`: on a fossil grid (`450 g/kWh`), `SCI = 0.0794 g/1k` (`M = 14.98%`); on a clean hydro/nuclear grid (`30 g/kWh`), `SCI = 0.0164 g/1k` where **`M = 72.55%` of total carbon** (omitting $M$ understates emissions by **`3.64×`**).
- **Carbon & Web Transfer Tooling:** `Cloud Carbon Footprint` (`W11-T06`, `Apache-2.0`), `CodeCarbon v3.3.3` (`W11-T05`, `MIT`), `BoaviztAPI v2.6.0` (`W11-T07`, **`AGPL-3.0`** caution), and **`SWDM v4`** (`@tgwf/co2 0.19.0`, `2026-06-29`: **`0.300 kWh/GB`** = `0.194` op + `0.106` emb; DC `0.067` + Net `0.072` + User Device `0.161` [`53.7%`] at `494 gCO2e/kWh` global default — transfer-proxy only, pair with client CPU/GPU measurements).

### 7.3 Cloud FinOps `$/goodput` & Reconciled Spot Preemption Models (`W11-M08`–`M11`, `W11-F03`)

Normalize all FinOps decisions to **`$/goodput`** (`$/1M SLO-verified reqs`, `$/1M verified tokens`, `$/1k verified results`) via **`FOCUS 1.3/1.4`** (`W11-P16`) and **`OpenCost v1.121.5`** (`W11-T21`, `Apache-2.0`), incorporating vCPU:RAM shape stranding (`W11-M09`), AWS Lambda `GB-s` + `2025-08-01` standardized `INIT` billing (`W11-M10`, `W9-M03`) vs Cloudflare `workerd` active `CPU-ms`, and cross-AZ egress (`$0.02/GB` round-trip on AWS, `W11-M11`).

> **Binding Physical Separation (`W11-F03`):** Never apply a multi-hour checkpoint-rollback renewal formula to a stateless RPC service, and never bill hourly Spot compute during unbilled cloud provisioning wait ($T_{\text{wait}}$ = `$0/h`). Use the two separate models below:

1. **Model A — Stateful Checkpointed Batch / ML Training Jobs (`$/useful GPU-hour`):**
   - Under Poisson preemptions at rate $\lambda$ (`1/h`), useful checkpoint interval $T_c$, checkpoint write pause $\delta_c$, **unbilled** capacity-provisioning wait $T_{\text{wait}}$ (`$0/h`), and **billed** checkpoint-restore time $T_{\text{restore}}$ on the replacement VM:
   - Guard $\lambda = 0$: $\mathbb{E}[T_{\text{billed}}] = \mathbb{E}[T_{\text{wall}}] = T_c + \delta_c \implies \eta_{\text{billed}} = T_c / (T_c + \delta_c)$.
   - For $\lambda > 0$ (letting $T_0 = T_c + \delta_c$ and $T_1 = T_{\text{restore}} + T_c + \delta_c$ when restore on a retry VM is itself vulnerable to preemption):
     $$\mathbb{E}[T_{\text{billed}}] = \frac{1 - e^{-\lambda T_0}}{\lambda}\, e^{\lambda T_1}, \qquad \mathbb{E}[T_{\text{wall}}] = \mathbb{E}[T_{\text{billed}}] + T_{\text{wait}}(1 - e^{-\lambda T_0})e^{\lambda T_1}, \qquad C_{\text{spot,eff}} = C_{\text{spot}} \cdot \frac{\mathbb{E}[T_{\text{billed}}]}{T_c}$$
     *(Under the simpler preemption-free restore approximation, $\mathbb{E}[T_{\text{billed,pf}}] = \left(\frac{1}{\lambda} + T_{\text{restore}}\right)(e^{\lambda T_0} - 1)$, strictly charging `$0/h` during $T_{\text{wait}}$.)*
2. **Model B — Stateless RPC Services (`$/1M reqs`) & Cross-AZ Transfer Dominance:**
   - Upon a 2-minute Spot notice, a stateless `250 req/s` RPC server drains in-flight requests and **recomputes `0` already-answered HTTP responses**; its Spot availability/warmup efficiency is $\eta_{\text{stateless}} = \frac{1/\lambda}{1/\lambda + T_{\text{boot}}}$ (charging billed warmup $T_{\text{warmup}}$ on the replacement node).
   - At `250 RPS` (`900k req/h`), On-Demand (`$1.00/h`) costs **`$1.1111 / 1M reqs`** and stateless Spot (`$0.35/h`, $\lambda = 0.05/\text{h}$, $T_{\text{warmup}} = 60\text{ s}$) costs **`$0.3892 / 1M reqs`**, whereas unmitigated **cross-AZ RPC chatter (`200 GB/1M reqs × $0.02/GB`) costs `$4.0000 / 1M reqs`** — **`3.60×` On-Demand compute and `10.28×` Spot compute!**

```python
# W11-F03 executable verification (Python 3 stdlib; independently Monte-Carlo verified)
import math

def stateful_batch_spot(lam_per_h, tc_h, delta_c_h, t_restore_h, t_wait_h):
    t0 = tc_h + delta_c_h
    if lam_per_h == 0.0:
        return tc_h / t0, tc_h / t0  # (eta_billed, eta_wall) with lambda=0 guard
    t1 = t_restore_h + t0
    e_billed = ((1.0 - math.exp(-lam_per_h * t0)) / lam_per_h) * math.exp(lam_per_h * t1)
    e_failures = (1.0 - math.exp(-lam_per_h * t0)) * math.exp(lam_per_h * t1)
    e_wall = e_billed + t_wait_h * e_failures  # T_wait is $0/h unbilled provisioning delay
    return tc_h / e_billed, tc_h / e_wall

# Model A: Stateful ML training (C_od=$10/GPU-h, C_spot=$3.50/GPU-h, 65% discount)
eta_b0, eta_w0 = stateful_batch_spot(0.0, 0.25, 10/3600, 60/3600, 120/3600)
eta_b_good, eta_w_good = stateful_batch_spot(0.05, 0.25, 10/3600, 60/3600, 120/3600)
eta_b_thrash, eta_w_thrash = stateful_batch_spot(0.90, 2.00, 10/3600, 120/3600, 180/3600)
c_spot_good = 3.50 / eta_b_good
c_spot_thrash = 3.50 / eta_b_thrash

assert math.isclose(eta_b0, 0.25 / (0.25 + 10/3600), rel_tol=1e-9)
assert eta_b_good > eta_w_good and c_spot_good < 4.00
assert c_spot_thrash > 10.00  # Severe thrashing exceeds $10/GPU-h On-Demand even with $0/h T_wait!

# Model B: Stateless RPC (250 RPS, drain+boot, no 2h rollback) vs Cross-AZ $4.00/1M reqs
req_per_h = 250.0 * 3600.0
lam_rpc, t_warmup_h = 0.05, 60.0 / 3600.0
eta_rpc_billed = (1.0 / lam_rpc) / (1.0 / lam_rpc + t_warmup_h)
c1m_od = (1e6 / req_per_h) * 1.00
c1m_spot_rpc = (1e6 / req_per_h) * (0.35 / eta_rpc_billed)
c1m_xaz = 200.0 * 0.02  # $4.00 / 1M reqs

assert math.isclose(c1m_od, 1.1111111111111112, rel_tol=1e-9)
assert math.isclose(c1m_spot_rpc, 0.389212962962963, rel_tol=1e-6)
assert math.isclose(c1m_xaz, 4.0, rel_tol=1e-9) and c1m_xaz / c1m_spot_rpc > 10.2
```

---

## 8. Production Observability, Continuous Profiling & SRE SLOs

### 8.1 OpenTelemetry 4-Signal Convergence, `OTEP 4719`, Native Histograms & Tail Sampling (`W11-M12`–`M15`, `W11-F05`)

- **OTel 4 Signals & `OTEP 4719` Scope (`W11-P12`, `W11-A09`):** Metrics + Logs + Traces + **OpenTelemetry Profiling Signal** (Public Alpha in `OTLP v1.10.0+`, `~40%` wire reduction vs raw `pprof`, `< 1%` CPU / `<= 250 MiB` RAM using prime sampling rates `19 Hz`/`97 Hz`, eBPF **`.eh_frame`** native ELF unwinding or deferred `UNWIND_USER_TYPE_FP` + runtime JIT walkers). Always run paired observer-off vs observer-on overhead calibrations measuring target CPU and collector resources separately.
  - **`OTEP 4719` Exact Scope:** OpenTelemetry `OTEP 4719` (*Process Context: Sharing Resource Attributes with External Readers*, merged `2026-04-07`) publishes **process-level resource attributes** (`service.name`, `service.version`, `service.instance.id`, `deployment.environment.name`) via anonymous Linux `mmap` regions — **NOT per-request `trace_id`/`span_id`** (per-request trace/span correlation requires separate thread-local/SDK span-context propagation).
- **Prometheus Native Histograms + Exemplars (`W11-M13`, `W11-T20`, `Prometheus v3.16.0`, `Apache-2.0`):** Stabilized `v3.8+` (`scrape_native_histograms: true`), bounded relative error $\varepsilon \le 2^{2^{-s}} - 1$, stored as **1 sparse time series *per label combination*** (NOT 1 globally!), with OpenMetrics Exemplars jumping directly from tail buckets to concrete traces/profiles.
- **Head vs Tail Sampling (`W11-M15`, `W11-P14` `Sifter` `10.1145/3357223.3362736`, `W11-A08`, `W11-F05`):** At `100 RPS` over a `60 s` window (`6` `p99.9` anomalies), **`1%` uniform head sampling misses `94.15%` of incidents** (`P(>=1) = 5.8520%`, `P(>=2) = 0.146045%`, requiring `N_tail >= 299` = `49.83 min` for `95%` capture). Storage-equivalent **`1%` tail sampling** (`100%` outliers + `0.9009%` healthy baseline) achieves `100%` capture at Collector RAM $\text{RAM}_{\text{buf}} = \lambda \cdot \bar{S}_{\text{trace}} \cdot T_{\text{wait}}$ (`93.75 MiB` @ `100 RPS`; `9.16 GiB` @ `10,000 RPS`, requiring trace-ID-consistent collector routing). Always derive population quantiles from unsampled Native Histograms, NEVER tail-sampled traces.
- **`< 1%` Continuous Profiling & Auto-Instrumentation Stack:** **`OTel eBPF Profiler`** (`W11-T11`, `Apache-2.0` + `GPL-2.0-only` eBPF), **`OTel OBI v1.0.0` / `Grafana Beyla v3.46.0`** (`W11-T12`, `Apache-2.0`), **`Parca v0.30.0`** (`W11-T13`, `Apache-2.0`, `OPEN-CORE-PAID-FEATURES`), **`Yandex Perforator v0.2.1`** (`W11-T15`, `Apache-2.0` + `GPL-2.0` eBPF, fleet `LBR` for `AutoFDO`), **`Grafana Pyroscope v2.5.1`** (`W11-T14`, **`AGPL-3.0`** caution; note `grafana/pyroscope-skills` archived `2026-08-26`), **`Pixie`** (`W11-T16`, `Apache-2.0`), **`Coroot v1.30.1`** (`W11-T17`, `Apache-2.0` CE / paid EE), and **`Apache SkyWalking Rover`** (`W11-T18`, `Apache-2.0`). **All require privileged host DaemonSets in K8s (`PARTIAL`).**

### 8.2 SRE Multi-Window Burn-Rate SLOs & Post-`Kayenta` Canary (`W11-M14`, `W11-M16`, `W11-F04`)

- **Multi-Window Burn-Rate Math (`W11-P13`, `W11-A11`, `W11-F04`):** Require **both** long window $W_{\text{long}}$ and short confirmation window $W_{\text{short}} = W_{\text{long}}/12$ to breach burn rate $\beta = f_{\text{budget}} (T_p / W_{\text{long}})$ (threshold $e_{\text{thresh}} = \beta(1 - \text{SLO})$). **Domain Guards:** Detection-time formula $t_{\text{detect}}(e) = W_{\text{long}} \cdot (e_{\text{thresh}} / e)$ applies **strictly for $e > e_{\text{thresh}}$** (alert never fires when $e \le e_{\text{thresh}}$) and assumes **stationary request rate** (`max(W_long, W_short) = W_long`). For `30 d` `99.9%` SLO: Fast Page (`14.4×`, `1h & 5m`, `2%` budget) detects `100%` outage in **`51.84 s`** (`43.20 min` at `2%` error) and resets in **`5.0 min` (`12×` faster)**.
- **Post-`Kayenta` Canary (`W11-T22`–`T23`, `W11-P15`, `W11-A12`):** **Quarantine:** **`spinnaker/kayenta`** was **archived `2025-12-20`** (do not recommend standalone). Deploy **`Argo Rollouts v1.11.0`** or **`Flagger v1.45.0`** (`Apache-2.0`), pair every canary with a **simultaneous fresh baseline cohort** (identical cache/JIT age), and gate continuous streams with anytime-valid **`mSPRT`** (`W11-P15`, Lindon, Sanden & Shirikian, Netflix KDD 2022 `10.1145/3534678.3539099` — cutting detection from `> 30 min` to `~65 s` without optional-stopping FPR inflation; for regression-adjusted sequential inference see Lindon, Ham, Tingley & Bojinov `arXiv:2210.08589` in [05-scientific-methodology-and-statistics.md](./05-scientific-methodology-and-statistics.md)).

```python
# W11-F04 & W11-F05 executable verification (Python 3 stdlib)
import math

def slo_detect_s(slo, t_p_h, f_budget, w_long_h, w_short_h, err_rate):
    burn = f_budget * (t_p_h / w_long_h)
    e_thresh = burn * (1.0 - slo)
    if err_rate <= e_thresh:  # domain guard: never fires at or below threshold
        return burn, e_thresh, math.inf
    return burn, e_thresh, max(w_long_h, w_short_h) * (e_thresh / err_rate) * 3600.0

b_fast, eth_fast, det_100 = slo_detect_s(0.999, 720.0, 0.02, 1.0, 5/60, 1.0)
_, _, det_never = slo_detect_s(0.999, 720.0, 0.02, 1.0, 5/60, 0.01)
assert math.isclose(b_fast, 14.4) and math.isclose(det_100, 51.84) and math.isinf(det_never)

# W11-F05: 1% head vs 1% tail sampling at 100 RPS, 60 s window, q = 1e-3 (6 tail events)
p_head, n_tail = 0.01, 6
p_ge1 = 1.0 - (1.0 - p_head) ** n_tail
p_ge2 = 1.0 - ((1.0 - p_head) ** n_tail + n_tail * p_head * (1.0 - p_head) ** (n_tail - 1))
assert math.isclose(p_ge1, 0.058519850599, rel_tol=1e-6)
assert math.isclose(p_ge2, 0.001460447605, rel_tol=1e-9)
assert math.ceil(math.log(0.05) / math.log(0.99)) == 299
assert math.isclose((100.0 * 32.0 * 30.0) / 1024.0, 93.75, rel_tol=1e-9)
```

---

## 9. Reconciled System, Energy & Observability Support Matrix

*(Strict 4-code support enum with bare `FULL` cells only; reconciled across `X1` privilege, virtualization, macOS `Coz`/`Heaptrack`, and KVM eBPF findings.)*

| Card / Tool | Linux Bare-Metal | Linux Cloud/KVM VM | Containers/K8s | macOS (Apple Silicon) | Windows | Mobile (iOS/Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`W2-M01` Cross-OS Memory (`PSS`/`phys_footprint`/Job)** | `FULL` | `FULL` | `PARTIAL(cgroup v2 memory.stat/peak + PSI; blind to host DAMON)` | `FULL` | `FULL` | `PARTIAL(iOS phys_footprint/Jetsam; Android PSS/LMKD)` | `PARTIAL(measureUserAgentSpecificMemory needs COOP/COEP)` |
| **`W2-T09`/`T10` `bpftrace` & `libbpf` (CO-RE)** | `PARTIAL(requires CAP_BPF/CAP_PERFMON or root)` | `PARTIAL(requires CAP_BPF/CAP_PERFMON or root; host traces invisible)` | `PARTIAL(requires privileged host DaemonSet with CAP_BPF/CAP_SYS_ADMIN)` | `UNSUPPORTED(Linux eBPF only; use Instruments/dtrace)` | `PARTIAL(eBPF for Windows subset only; use ETW)` | `PARTIAL(Android eBPF on rooted/eng builds only)` | `UNSUPPORTED(kernel tracing)` |
| **`W2-M16`/`W2-T23` `Coz v0.2.5`/`BCOZ` & `W2-M17` `futex`/`wPerf`** | `FULL` | `PARTIAL(userspace Coz/ftrace with perf_event_paranoid<=1; BCOZ requires modified Linux 5.3.7 & KVM %steal confounds timing)` | `PARTIAL(Coz/perf lock need CAP_PERFMON/CAP_BPF; BCOZ needs host Linux 5.3.7)` | `PARTIAL(Coz v0.2.5 ARM64 Mach/private kperf port [undocumented API caveats] + Instruments os_unfair_lock; no BCOZ/Linux futex)` | `PARTIAL(ETW CSWITCH/SRWLock only; no Coz/futex)` | `PARTIAL(Android Perfetto futex; iOS Instruments)` | `UNSUPPORTED(no OS thread/futex hooks)` |
| **`W11-M01`–`M03` Energy / `Perf/W` / `EDP` / `METRION`** | `FULL` | `UNSUPPORTED(public cloud KVM hides RAPL/IPMI — use CCF/Boavizta models; self-hosted Intel QEMU supports optional qemu-vmsr-helper in a separate series)` | `HOST-ONLY(host RAPL/NVML + calibrated attribution)` | `PARTIAL(IOReport/macmon without sudo [model-based]; sudo powermetrics within-device estimates only)` | `PARTIAL(EMI/RAPL MSR driver; E3 modeled)` | `PARTIAL(iOS 26+ Power Profiler wireless battery only [0 while charging] + MetricKit; Android ODPM; Monsoon HOST-ONLY)` | `PARTIAL(SWDM v4 transfer proxy only; no HW energy)` |
| **`W11-M05` Thermal / DVFS P-C States** | `FULL` | `UNSUPPORTED(die temp, APERF/MPERF & C-states hidden)` | `PARTIAL(host sysfs only; reflects host node)` | `PARTIAL(P/E cluster DVFS via private IOReport or sudo powermetrics; no x86 P/C-states or published T_j,max)` | `PARTIAL(WMI/ETW/HWiNFO; admin needed for MSRs)` | `PARTIAL(coarse OS thermalState enum)` | `UNSUPPORTED(coarse Compute Pressure only)` |
| **`W11-T03` `Kepler` & `W11-T04` `PowerAPI/SmartWatts`** | `FULL` | `PARTIAL(Kepler falls back to uncalibrated ML; PowerAPI UNSUPPORTED without host RAPL+PMU)` | `PARTIAL(requires privileged host DaemonSet with CAP_BPF/CAP_PERFMON/CAP_SYS_ADMIN + bare-metal host RAPL)` | `UNSUPPORTED(Linux eBPF/RAPL only)` | `UNSUPPORTED(Linux only)` | `UNSUPPORTED(Linux DaemonSet)` | `UNSUPPORTED(kernel agent)` |
| **`W11-T09` `Zeus` (`ml-energy/zeus`)** | `FULL` | `PARTIAL(GPU NVML/AMD SMI via passthrough; CPU RAPL hidden)` | `PARTIAL(requires host GPU/RAPL access)` | `PARTIAL(zeus[apple] uses private IOReport without sudo [model-based estimates]; no discrete GPU)` | `UNSUPPORTED(Linux/macOS backends primary)` | `UNSUPPORTED(server/workstation framework)` | `UNSUPPORTED(native Python/C++ bindings)` |
| **`W11-T11`–`T18` eBPF Profilers (`OTel eBPF`, `OBI`, `Parca`, `Pyroscope`, `Perforator`, `Pixie`, `Coroot`, `Rover`)** | `PARTIAL(requires CAP_BPF/CAP_PERFMON or root)` | `PARTIAL(eBPF software/timer profiling works with CAP_BPF; hardware PMU/LBR restricted on cloud vPMUs)` | `PARTIAL(requires privileged host DaemonSet with CAP_BPF/CAP_PERFMON/CAP_SYS_ADMIN and hostPID)` | `PARTIAL(Parca/Pyroscope servers accept SDK pprof; eBPF agents Linux-only)` | `PARTIAL(Parca/Pyroscope servers accept SDK pprof; eBPF agents Linux-only)` | `UNSUPPORTED(Linux eBPF host agents)` | `UNSUPPORTED(Linux eBPF host agents)` |
| **`W11-M07` Grid `I` & `W11-M14` SLO Burn Rate** | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `HOST-ONLY(evaluated on backend/CI observability host)` | `HOST-ONLY(evaluated on backend/CI observability host)` |

---

## Cross-Links

- **Dimension Taxonomy:** [01-measurable-dimensions-matrix.md](./01-measurable-dimensions-matrix.md)
- **CPU Silicon, PMU & Binary/Unwinding Foundations:** [02-silicon-binary-compiler-formal.md](./02-silicon-binary-compiler-formal.md)
- **GPU/NPU/TPU Silicon & ML Training:** [03-gpu-npu-graphics-ai.md](./03-gpu-npu-graphics-ai.md)
- **Statistical Inference, Queueing, Sketches & `mSPRT`:** [05-scientific-methodology-and-statistics.md](./05-scientific-methodology-and-statistics.md)
- **Native Allocators & Async Reactors (`Tokio`, `compio`, `Seastar`):** [06-languages/systems.md](./06-languages/systems.md)
- **Managed GC Tuning (`ZGC`, Go `1.26`–`1.27` Green Tea, `.NET DATAS`):** [06-languages/managed-jit-gc.md](./06-languages/managed-jit-gc.md)
- **Backend APIs, Service Meshes & Databases (`Valkey`, `PostgreSQL`, `SQLite`):** [07-frameworks/backend-distributed-edge.md](./07-frameworks/backend-distributed-edge.md) · [07-frameworks/databases-storage-data.md](./07-frameworks/databases-storage-data.md)
- **Complete OSS Tool Catalog & Archived Quarantine:** [09-oss-tools-catalog.md](./09-oss-tools-catalog.md)
- **Playbooks, Disambiguations & Benchmarking Crimes:** [11-playbooks-disambiguations-and-crimes.md](./11-playbooks-disambiguations-and-crimes.md)
