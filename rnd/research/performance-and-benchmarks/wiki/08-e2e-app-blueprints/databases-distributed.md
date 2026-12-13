[← Wiki Index](../index.md) | [Previous: BP-07: Python, AI & GPU](./python-ai-gpu.md) | [Next: OSS Tools Catalog](../09-oss-tools-catalog.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# E2E Blueprint: Database, Storage Engine & Distributed Data / Streaming Service (`BP-08`)

> **Quick Navigation & Key Takeaways**
> - **Proposed-Experiment Disclaimer:** This blueprint is a **proposed experimental design and budget template** grounded in primary-verified storage, consensus, and queueing laws—concrete IOPS, quorum tail, compaction soak, and cost targets MUST be measured live on the actual schema, dataset snapshot, and storage hardware.
> - **Completion-Endpoint Hierarchy & Correctness Contracts (`X3 §6.2`):** Specify explicitly whether completion is **local commit**, **quorum acknowledgment**, **replica visibility**, or **durable sink visibility**, recording each intermediate acknowledgment separately. Replay a **conflicting transaction pair** locally (Stage 1), keep **`pgbench -R -L` skipped transactions** in the demand ledger (Stage 3), and execute a **post-spike backlog-drain check** after restoring normal demand.
> - **Arbitrated 2026 Versions, Licenses & Unwinding Ground Truth (`X1-D01`, `X3-11`, `X3-17`, `X3-31`):** **`Apache Kafka 4.0–4.4`** (`4.4.0`, KRaft-only); **`HammerDB v6.1.1`** (`2026-10-26`, **NOT an audited TPC publication**); **`jepsen-io/jepsen`** **`EPL-1.0`** core (`antithesis/` only is `EPL-2.0 OR GPL-2.0-or-later`); **`dsrhaslab/lazyfs`** `LICENSE` is `MIT` + `6` bundled libs (conflicting with its `README` `BSD-3-Clause` badge); Stage 4 eBPF profiling unwinds C/C++/Rust storage engines via **FP / eBPF `.eh_frame` tables** (Linux `6.17`/`6.19` deferred FP `unwind_user`; no upstream in-kernel `SFrame`).
> - **Storage & Hosted-DB Observability Walls:** Fail closed on `SNIA PTS` for `cloud_block` volumes; ban container `overlayfs` for data/WAL; set `THP = never` on `Valkey`/`Redis` `fork()` hosts; on restricted managed/hosted DBs, record hidden block-device counters and physical energy explicitly as unavailable rather than `0`.
> - **Sections:** [Target SLOs, HostIdentity.storage & Formulas](#target-archetype-slos-key-metrics--budget-formulas) · [Stage 1 Local Dev](#stage-1--local-developer-profiling--microbenchmarking) · [Stage 2a PR Gates](#stage-2a--pr-blocking-deterministic-gates-shared-ci-runners) · [Stage 2b Bare-Metal Lab & CPD](#stage-2b--bare-metal-nvme-lab-interleaved-ab--post-merge-cpd) · [Stage 3 Pre-Release Macro/Chaos](#stage-3--pre-release-macro-streaming-hybrid-search-soak-chaos--unit-economics) · [Stage 4 Production](#stage-4--production-observability-bloatcompaction-telemetry--burn-rate-slos) · [Anti-Patterns](#anti-patterns--traps-specific-to-bp-08)

This page defines **`BP-08`**, the end-to-end 4-stage (with Stage 2a/2b split) performance engineering lifecycle for **Relational Databases (`PostgreSQL 19.0`, `SQLite` WAL), LSM & Columnar Storage Engines (`RocksDB`, `Pebble`, `ScyllaDB`, `ClickHouse`, `DuckDB`), In-Memory Caches (`Valkey 9.2.2`), Event Streaming Brokers (`Kafka 4.4.0`, `Redpanda`, `NATS`), Distributed Consensus Stores (`Raft`/`CockroachDB`), and Full-Text / Hybrid Search Engines (`OpenSearch`, `Elasticsearch`)**.

**Canonical Crosswalk:** `BP-08` (`W12 §8.1` Blueprint 8 + `V2 §6.7` Hybrid Search · Primary annexes: `W2`, `W3`, `W4`, `W9`, `W11`, `W12`).

```mermaid
flowchart LR
    S1["Stage 1: Local Dev\nEXPLAIN BUFFERS, conflicting-tx replay, db_bench, fio, vmtouch -e"]
    S2A["Stage 2a: PR Blocking (Shared CI)\nPostgres TEMPLATE DB, EXPLAIN CountedWork, LazyFS, turmoil DST"]
    S2B["Stage 2b: Bare-Metal NVMe Lab\nHostIdentity.storage, SNIA PTS, interleaved A/B, Otava CPD"]
    S3["Stage 3: Pre-Release Macro/Soak/Chaos\nBenchBase/pgbench -R -L/OMB/Valkey/OSB, drain, Chaos/Jepsen, IOPS/W"]
    S4["Stage 4: Production\npg_stat_statements/io, MVCC/LSM bloat, eBPF (.eh_frame/FP), Exemplars"]

    S1 --> S2A --> S2B --> S3 --> S4
    S4 -. "Plan regressions, bloat & compaction stalls -> Stage 2 fixtures" .-> S1
```

---

## Target Archetype, SLOs, Key Metrics & Budget Formulas

**Operational Decision Contract (`X3 §6.2`):** Verify whether a candidate release sustains required transaction or event rates at declared isolation, durability, freshness, and latency deadlines using a seeded snapshot with high- and low-frequency keys, a fixed read/write or event mix, unique operation IDs, and an independent final-state checker. **Explicitly declare and time every completion endpoint separately:**
1. **`local commit`** (single-node durable WAL/disk commit),
2. **`quorum ack`** (Raft/consensus majority persistence),
3. **`replica visibility`** (read-after-write or bounded-staleness follower visibility),
4. **`durable sink visibility`** (end-to-end streaming consumer/sink commit).

| Metric Domain | Canonical ID(s) | Typical Production / CI Budget Template | Primary Measurement Mechanism |
| :--- | :--- | :--- | :--- |
| **Storage Steady-State (`SNIA PTS 2.0.2`)** | `W2-M12`, `W2-F03`, `W2-A09` | Excursion **`max - min <= 20%`** of mean (NEVER `±20%`) & OLS slope `<= 10%` over 5 rounds | Bare-metal NVMe `fio` (`W2-T16`); fail-closed on cloud block volumes (`W12-Q6`) |
| **Query Plans, Buffer Reads & Amplification** | `W9-M04`, `W9-M05`, `W9-M06`, `W9-M07` | `0` unintended seq-scans; `Query Amp <= 1`; bounded compound `WAF_total` (`RUM` `W9-P01`) | `EXPLAIN (ANALYZE, BUFFERS)`, `pg_stat_statements`, `pg_stat_io` |
| **Distributed Quorum & Commit Latency** | `W9-M13`, `W9-F03`, `V3-CD04` | Bounded leader-mandatory Raft `p99` & degraded-node resilience; `0` data loss under failover | `Chaos Mesh` (`W9-T23`), `Jepsen` (`EPL-1.0`, `W9-T24`), `turmoil` DST (correctness ONLY!) |
| **Streaming / WAL Durable Throughput** | `W9-M10`, `W9-F04`, `W9-T21` | E2E publish-to-sink `p99` under durable `fsync` batching; bounded consumer lag & clean post-spike drain | `OpenMessaging Benchmark` (`OMB`), `valkey-benchmark` (`W9-T20`) |
| **Storage Unit Economics & Energy** | `W11-M06`, `W11-M08`, `W11-Q7` | `IOPS/W`, `$/TB-IOPS`, `SCI` (`ISO/IEC 21031:2024`) non-regression across releases | Bare-metal `RAPL`/`ipmitool` (`W11-T10`), `OpenCost` (`W11-T21`) |

**Mandatory `HostIdentity.storage` Attestation Contract (`W12-Q6`, `W12-P07` CockroachDB `#168520`):**
Every `BP-08` benchmark series MUST hard-key the full storage stack into `HostIdentity`:
```json
{
  "storage_class": "local_nvme | cloud_block | ramfs",
  "block_device_model": "SAMSUNG MZQL21T9HCJR",
  "nvme_firmware_rev": "GDC5602Q",
  "pcie_gen_lanes": "Gen4x4",
  "scheduler_queue_depth": 1024,
  "filesystem_type": "xfs | ext4",
  "mount_options": "noatime,nodiratime",
  "write_cache_volatile": true,
  "snia_pts_preconditioned": true,
  "snia_pts_excursion_pct": 6.0,
  "snia_pts_slope_pct": 3.92
}
```
- **Fail-Closed Rule (`W12-Q6`):** If `storage_class == "cloud_block"`, **fail closed** on any `SNIA PTS` steady-state certification (`W2-A09`) and downgrade storage throughput gates strictly to relative interleaved-same-volume A/B comparisons.
- **Container Storage Rule (`W2-Q7`, `W2-M11`):** **Ban container `overlayfs`** for database data and WAL directories (eliminating copy-up latency cliffs and double write amplification); mount raw local NVMe or dedicated host-path XFS/ext4 volumes exclusively.
- **Managed / Hosted Database Observability Wall (`X3 §6.2`):** Against restricted managed/hosted DB services, clients can observe acknowledgments, summaries, and permitted query plans while host block-device counters and physical energy remain hidden—record unresolved host visibility explicitly rather than substituting `0`.

**Core Budget Formulas (incorporating `V3-CD04`):**
- **`SNIA PTS 2.0.2` Steady-State Criterion (`W2-F03`, `D09`):**
  $$E_{\text{range}} = \frac{\max_i y_i - \min_i y_i}{\bar{y}} \le 0.20, \qquad E_{\text{slope}} = \frac{\lvert \hat{b}\cdot 4 \rvert}{\bar{y}} \le 0.10 \quad (5\text{ consecutive rounds})$$
  Both bounds bind independently: `[44k, 56k, 50k, 49k, 51k]` sits inside `±12%` of mean yet fails (`E_range = 24.0% > 20%`), and `[54k, 52k, 50k, 48k, 46k]` clears range (`16%`) yet fails slope (`16% > 10%`, still sliding down its SLC-cache cliff). Run `SNIA PTS` as the **within-run admission gate** before emitting any scalar into cross-commit `Otava` CPD (`W2-Q2`).
- **Compound Multi-Layer Write Amplification (`V2 §1.4`, `W2-M12`, `W9-M07`):**
  $$\text{WAF}_{\text{total}} = \text{WAF}_{\text{engine}} \times \text{WAF}_{\text{FS}} \times \text{WAF}_{\text{FTL}}$$
- **Leader-Mandatory Raft vs Symmetric Quorum Tail Latency (`W9-F03`, applying `V3-CD04`):**
  Under identical bimodal single-node CDF $F(t)$ (`p_s = 0.05`, $\mu_{\text{fast}} = 2\text{ ms}$, $\mu_{\text{slow}} = 50\text{ ms}$, single-node `p99 = 80.47 ms`), **NEVER conflate symmetric/leaderless quorums with leader-mandatory Raft**:
  - **Symmetric / Leaderless Quorum** (`Dynamo` / `Cassandra` / `EPaxos`, $F_{Q:N}(t)$):
    - `3`-node (`2`-of-`3` → degraded `2`-of-`2`): **`p99 = 8.12 ms → 115.00 ms`**.
    - `5`-node (`3`-of-`5` → degraded `3`-of-`4`): **`p99 = 5.50 ms → 11.84 ms`**.
  - **Leader-Mandatory Raft** ($F_{\text{Raft}}(t) = F(t) \cdot F_{(Q-1):(N-1)}(t)$ under identical $F$, where the leader's own durable write is mandatory):
    - `3`-node (`leader + 1-of-2` → degraded `leader + 1-of-1`): **`p99 = 80.96 ms → 115.00 ms`**.
    - `5`-node (`leader + 2-of-4` → degraded `leader + 2-of-3`): **`p99 = 80.49 ms → 83.24 ms`**.
  - **General Multi-AZ / Coupled Leader-Stall Form (`V3-CD04`):** In real multi-AZ clusters where followers incur network `RTT` ($F_{\text{follower}}(t) = F_{\text{fsync}}(t - \text{RTT})$) and a leader GC/CPU pause delays *both* local WAL and `AppendEntries` dispatch:
    $$T_{\text{Raft}} = X_{L,\text{pause}} + \max\!\Bigl(X_{L,\text{wal}},\; \bigl(\text{RTT}_i + X_{i,\text{wal}}\bigr)_{(Q-1):(N-1)}\Bigr)$$
- **WAL / Kafka `fsync` Batching Tradeoff (`W9-F04`):** $T_{\text{batch}}(B) = T_{\text{fsync}} + B(T_{\text{msg}} + S_{\text{msg}}/BW_{\text{disk}})$ and durable latency $W_{\text{durable}}(B,\lambda) = \frac{B-1}{2\lambda} + T_{\text{batch}}(B)$ — amortizing `2.0 ms` `fsync` across $B = 100$ messages unlocks `36,971 msg/s` per partition while capping batch-accumulation wait at `4.95 ms`.

```python
import math

def snia_pts_check(rounds: list[float]) -> tuple[bool, float, float]:
    """W2-F03 SNIA PTS 2.0.2: (max-min)/mean <= 20% AND |4*OLS_slope|/mean <= 10%."""
    mean_y = sum(rounds) / len(rounds)
    e_range = (max(rounds) - min(rounds)) / mean_y
    xs = list(range(len(rounds)))
    mean_x = sum(xs) / len(xs)
    slope = sum((x - mean_x) * (y - mean_y) for x, y in zip(xs, rounds)) / sum((x - mean_x) ** 2 for x in xs)
    e_slope = abs(slope * (len(rounds) - 1)) / mean_y
    return (e_range <= 0.20 and e_slope <= 0.10), e_range, e_slope

ok_r, er, _ = snia_pts_check([44_000, 56_000, 50_000, 49_000, 51_000])
ok_s, _, es = snia_pts_check([54_000, 52_000, 50_000, 48_000, 46_000])
assert not ok_r and abs(er - 0.24) < 1e-9
assert not ok_s and abs(es - 0.16) < 1e-9

# W9-F03 + V3-CD04: Leader-mandatory Raft vs symmetric 2-of-3 quorum p99
def cdf_node(t: float) -> float:
    return 0.95 * (1.0 - math.exp(-t / 2.0)) + 0.05 * (1.0 - math.exp(-t / 50.0))

def p99_bisect(cdf_fn) -> float:
    lo, hi = 0.0, 500.0
    for _ in range(80):
        mid = 0.5 * (lo + hi)
        if cdf_fn(mid) < 0.99:
            lo = mid
        else:
            hi = mid
    return hi

sym_3 = lambda t: 3 * cdf_node(t) ** 2 - 2 * cdf_node(t) ** 3
raft_3 = lambda t: cdf_node(t) * (1.0 - (1.0 - cdf_node(t)) ** 2)
assert abs(p99_bisect(sym_3) - 8.12) < 0.02
assert abs(p99_bisect(raft_3) - 80.96) < 0.02
```

---

## Stage 1 — Local Developer Profiling & Microbenchmarking

- **Database, Conflicting-Transaction & Storage Engine Diagnostics (`0 €` OSS, `X3 §6.2`):**
  - **Conflicting-Transaction & Stream Replay:** Replay a single known transaction **plus a conflicting transaction pair** (or an ordered event stream into a disposable sink), inspecting result correctness, isolation/serialization error semantics, lock waits, query plans, buffer/log flush activity, and partition offsets/checkpoints. If server time falls while client time rises, trace connection/pool waits, retries, or replica/sink visibility; verify zero missing, duplicated, or stale keys before reporting speed.
  - **PostgreSQL `19.0` (`2026-11-19`, `W9-T14`):** Run `EXPLAIN (ANALYZE, BUFFERS)` (`BUFFERS` ON by default in Postgres `18+`/`19.0`; note `EXPLAIN ANALYZE` adds observation overhead and `shared_blks_read` can still hit OS cache) + `pg_stat_statements` + `pg_stat_io` to audit `shared_blks_hit/read`, plan regressions, and dead-tuple bloat (`VACUUM` / Postgres `19.0` `REPACK (CONCURRENTLY)`).
  - **SQLite (`W9-A05`):** Separate 4-stage WAL `FULL` vs `NORMAL` write costs (and WAL vs rollback journal concurrency); profile engine changes via `speedtest1.c` + **`speedtest.tcl` (`2025+`, replacing `speed-check.sh`)** under Valgrind Cachegrind `Ir` (`-Os`, `W12-A06`); verify `PRAGMA fullfsync = ON` (`F_FULLFSYNC`) on macOS/iOS (`W2-A09`).
  - **LSM & Columnar Engines:** Run `RocksDB` `db_bench` (`benchmark_compare.sh`) or `ScyllaDB` `perf-simple-query --smp 1` strictly from a **deterministic prefilled LSM state** so L0/compaction geometry is identical across trials. Never compare a warm materialized OLAP result against a cold full scan as the same experiment.
  - **Kernel Storage & Page Cache (`W2-T16..T19`):** Benchmark raw NVMe with `fio` (`--ioengine=io_uring --direct=1` vs `psync`, remembering **`O_DIRECT` ≠ `fsync`**, `W2-A09`), inspect I/O histograms with eBPF `biolatency`/`blktrace`, and always evict OS page cache with **`vmtouch -e`** (`W2-T19`) before cold-read benchmarks.
- **Unified Memory & `THP` Split Policy (`W2-A02`, `W9-Q3`, `§3.1`):**
  - **Valkey `9.2.2` (`BSD-3-Clause`, `W9-T20`) / Redis:** Set **`THP = never`** on any host running `RDB`/`AOF` `fork()` snapshots (`2 MiB` CoW page faults amplify write copy volume `512×` vs `4 KiB` pages, `W9-A07`).
  - **PostgreSQL / OLAP / JVM Search Engines:** Set host **`THP = madvise` + `defrag = defer`** (**NEVER `defrag=defer+madvise`**, which triggers synchronous compaction stalls on `MADV_HUGEPAGE`, `W2-A02`).

---

## Stage 2a — PR-Blocking Deterministic Gates (Shared CI Runners)

Zero wall-clock I/O benchmarks block PRs on shared runners (`W12-A02`). Enforce fast deterministic correctness, durability, and plan gates (`< 5 min`):
1. **Invariant & Recovery Semantics (`X3 §6.2`):** Assert row/result hashes, invariant balances, zero missing/duplicate side effects, and required read-after-write/replay semantics; fail immediately on any acknowledged write lost under the declared recovery fixture or hidden extra requests.
2. **Fast Test-DB Provisioning (`W12-A08`):** Clone per-worktree isolated databases via PostgreSQL **`CREATE DATABASE gate_<id> TEMPLATE base_template`** (`847 → 180 ms/db`, `-54%` CI wall time; `fsync=off` on disposable test DBs only — NEVER in timed durability runs).
3. **Deterministic `EXPLAIN` & `Ir` `CountedWork` (`W3-M02`, `W9-M05`):** Assert deterministic query plans (where supported as a contract on pinned data/engine), `shared_blks_read` / `shared_blks_hit` ceilings, `Query Amplification Ratio <= 1` (`W9-F01`), committed writes per logical item, and `gungraun`/Cachegrind `Ir` (`W4-T01`) on storage/parser kernels.
4. **Crash Durability (`dsrhaslab/lazyfs`, `W2-T18`, `X3-17`):** Run un-fsynced page-cache drop faults via `LazyFS` FUSE wrapper in PR CI to prove WAL/checkpoint crash recovery separately from timed throughput runs (`W2-Q7`, `W9-A05`; note `LICENSE` declares `MIT` + `6` bundled libs conflicting with `README.md` `BSD-3-Clause` badge href).
5. **Deterministic Simulation Testing (`tokio-rs/turmoil` `W9-T25`, `W9-A11`, `D36`):** Run `turmoil` / FoundationDB `VOPR`-style DST to prove consensus, partition, and failover **correctness ONLY** — **NEVER treat simulated DST timings as hardware performance proxies**.

---

## Stage 2b — Bare-Metal NVMe Lab, Interleaved A/B & Post-Merge CPD

- **Attested Bare-Metal Execution (`W12-Q6`, `W12-P07`):** Lock dedicated bare-metal NVMe nodes (`strict-exclusive` `flock`), restore independent clusters/replicas from the identical snapshot with matched stats/layout/compaction/consistency/durability, emit full `HostIdentity.storage`, precondition drives through `SNIA PTS 2.0.2` (`W2-F03`), and confirm zero `overlayfs` mounts.
- **Interleaved A/B + Attached Profiles (`W12-A05`, `W12-P07`):** Follow the ClickHouse (`OLD` & `NEW` co-located on hardlinked data, exact enumeration `<= 8` then `10,000` permutation splits where **`q99`** is the 99th quantile of randomization median diffs — NOT client `p99`) and CockroachDB 3-tier patterns (interleaved A/B + `MWU` + attached CPU/storage profiles). Retain all retries, errors, incomplete work, and start lag—success-only timings cannot explain offered failures. Pipe raw observations into the unified `W3` engine (`Holm` + fixed-`SESOI` `TOST` + studentized permutation `Brunner–Munzel`, using scale-invariant $t$-e-processes / empirical-Bernstein CS rather than known-$\sigma$ `mSPRT` for small-$n$ early stopping per `V3-MR03`).
- **Post-Merge Longitudinal CPD & Auto-Bisect:** Ingest `SNIA PTS`-admitted steady-state points into **`Apache Otava 0.8.1-incubating`** (`W12-T01`) or full $(\tau, \kappa)$ `E-Divisive` (`B >= 1,999`, `W12-F04`), bisecting culprits via `FACF` (`W12-P09`) or `lkp-tests` (`W12-T11`).

---

## Stage 3 — Pre-Release Macro, Streaming, Hybrid Search, Soak, Chaos & Unit Economics

- **Canonical Macro & Streaming Benchmark Stack (`0 €` OSS, `X3-24`, `X3-31`):**
  ```bash
  # Open-loop PostgreSQL rate-paced run reporting schedule lag from scheduled time & skipped-tx ledger (-L)
  pgbench -c 32 -j 8 -R 4000 -L 50 -T 600 --progress=10 bench_db

  # Valkey 9.2.2 (BSD-3-Clause; preferred over AGPL/SSPL redis-benchmark)
  valkey-benchmark -h 10.0.0.10 -p 6379 -c 64 -P 16 -r 1000000 -n 5000000 --csv
  ```
  - **OLTP / OLAP:** **`BenchBase`** (`W9-T15`, `OLTP-Bench` DOI `10.14778/2732240.2732246`), **`pgbench -R -L`** (`W9-T14` — **must retain `-L` skipped/late transactions in the demand ledger** alongside Generator Health Tuple schedule lag, `W10-A05`), **`HammerDB v6.1.1 (2026-10-26)`** (`W9-T16`, **explicitly NOT an audited TPC publication**), **`sysbench`** (`W9-T17`), and **`ClickBench`** (`W9-T19` — note **`CC-BY-NC-SA-4.0` non-commercial license**!).
  - **In-Memory Caches & Brokers:** **`valkey-benchmark`** (`W9-T20`, `BSD-3-Clause`; note `Dragonfly` moved to non-OSI `DSAL` with a `100 vCPU` production cap at `v2.1+`) and **`OpenMessaging Benchmark` (`OMB`, `W9-T21`)** measuring **`Apache Kafka 4.0–4.4` (`4.4.0`, KRaft-only)** / `Redpanda` / `NATS` end-to-end publish-to-sink `p99` under durable `fsync` batching (`W9-F04`).
  - **Full-Text & Hybrid (`BM25` + `ANN`) Search (`V2 §6.7`, `V3-MR09`):** Run **`OpenSearch Benchmark 2.5.0 (2026-10-27)`** (`Apache-2.0`) or **`Elasticsearch Rally 2.13.0 (2026-06-03)`** (`Apache-2.0`) on reproducible tracks auditing `BM25` lexical search, Neural Hybrid `BM25`+`HNSW` RRF fusion `p99` (with matched held-out recall and index build cost), Lucene segment-merge I/O spikes (`W9-A06`), and JVM GC `LBO` (`W5-M03`).
- **`12–72 h` Compaction / Bloat Soak, Post-Spike Backlog Drain & Distributed Chaos (`X3 §6.2`):** Sweep concurrency and key skew across sustained write soaks exposing PostgreSQL MVCC dead-tuple bloat (`XID` wraparound / `autovacuum` lag), checkpoint I/O storms, and LSM L0 write stalls (`W9-A06`). **Spike offered demand, then restore normal arrival rate and measure backlog drain time, consumer/replica lag recovery, and queue clearing.** On disposable infrastructure, inject AZ partitions, disk stalls, and leader kills via **`Chaos Mesh`** (`W9-T23`) and **`Jepsen v0.3.16`** (`W9-T24`, **`EPL-1.0`** core; `antithesis/` only `EPL-2.0 OR GPL-2.0-or-later`), comparing all acknowledged operations against final state history and verifying Raft vs symmetric quorum degraded-node `p99` (`W9-F03`, `V3-CD04`).
- **Mandatory Efficiency Gate (`W11-Q7`, `W11-F02`):** Gate release candidates on **`IOPS/W`**, **`$/TB-IOPS`**, and storage-inclusive **`SCI`** (accounting for NVMe + server embodied carbon `TE` amortized over drive endurance `EL`).

---

## Stage 4 — Production Observability, Bloat/Compaction Telemetry & Burn-Rate SLOs

- **Engine-Native Telemetry:** Segment concurrent cohorts/shards by query/tenant class, hot keys, data size, engine version, region, and durability; continuously scrape `pg_stat_statements`, `pg_stat_io`, MVCC dead-tuple ratio & `age(datfrozenxid)`, WAL archive/checkpoint duration, LSM compaction pending bytes & L0 stall counters, and broker replication/consumer-group lag.
- **Kernel I/O & Continuous Profiling (`V3-CD05`, `X1-D01`, `X1-D02`):** Collect eBPF storage `biolatency` / TCP latency heatmaps (`FlameScope` / `Perfetto`) and `< 1%` CPU profiles via **`OTel eBPF Profiler`** (`W11-T11`) / **`Parca`** (`W11-T13`) as privileged host DaemonSets (`PARTIAL` on K8s & Cloud VMs per `V3-CD05`), unwinding C/C++/Rust storage engines via **frame pointers (`-fno-omit-frame-pointer` / `-C force-frame-pointers=yes` with Linux `6.17`/`6.19` deferred FP `unwind_user`) or eBPF `.eh_frame` tables** (in-kernel `.sframe` parsing is NOT merged in mainline `torvalds/linux` as of `v7.4-rc6`). Correlate query latency **Prometheus Native Histograms + OpenMetrics Exemplars** (`W11-M13`) to slow SQL plans (`OTEP 4719` supplies process-level resource attributes via `mmap`) and feed escaped plan regressions directly back into Stage 2a fixtures (`W12-P02` virtuous cycle). Alert via multi-window burn-rate SLOs (`W11-F04`) and stop rollouts on lost/inconsistent acknowledged work or breached freshness/durability contracts.

---

## Anti-Patterns & Traps Specific to `BP-08`

| Crime ID | Failure Mode | Binding Remedy |
| :--- | :--- | :--- |
| `W2-A09` / `W12-Q6` | Claiming `SNIA PTS` steady state on cloud EBS/PD volumes or reading `20%` as `±20%` | Fail closed on `cloud_block`; enforce `max - min <= 20%` & slope `<= 10%` on bare-metal NVMe with full `HostIdentity.storage` |
| `W2-M11` / `W2-Q7` | Placing containerized database data or WAL directories on `overlayfs` | Mount raw local NVMe or dedicated host-path XFS/ext4 PVCs exclusively |
| `V3-CD04` / `W9-F03` | Citing symmetric `2`-of-`3` `8.12 ms` as Raft `p99` or ignoring leader-pause / multi-AZ RTT coupling | Separate leader-mandatory Raft (`80.96 → 115.00 ms` `N=3`; `80.49 → 83.24 ms` `N=5`) from symmetric (`8.12`/`5.50 ms`) |
| `W9-A07` / `W2-A02` | Leaving `THP` enabled on `Valkey`/`Redis` `fork()` hosts (`512×` CoW) or using `defrag=defer+madvise` | Set `THP = never` on Valkey `fork()` nodes; use `THP = madvise` + `defrag = defer` on Postgres/OLAP |
| `W9-A11` / `D36` | Treating `turmoil` / DST simulated durations as real cluster latency benchmarks | Confine DST strictly to Stage 2a correctness/fault injection; measure performance on real NVMe clusters |
| `W9-A05` / `W2-A09` | Assuming `O_DIRECT` flushes drive caches or macOS `fsync()` equals `F_FULLFSYNC` | Validate crash durability with `LazyFS` (`MIT` + badge caveat) and enforce `F_FULLFSYNC` on Apple APFS |
| `W12-A05` / `W10-A05` / `W10-A09` | Misreading ClickHouse `q99` as client `p99`, dropping `pgbench -R -L` skipped txs, or calling `HammerDB` an audited TPC result | Treat ClickHouse `q99` as `10,000`-split randomization critical value; keep `-L` skips in demand ledger; never label `HammerDB` an audited TPC publication |

---

### Cross-Links

- **Layer Deep-Dives:** [Databases, Storage & Data](../07-frameworks/databases-storage-data.md) · [Memory, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md) · [Backend, Distributed & Edge](../07-frameworks/backend-distributed-edge.md)
- **Supporting Topics:** [Methodology & Statistics](../05-scientific-methodology-and-statistics.md) · [OSS Tools Catalog](../09-oss-tools-catalog.md) · [Industrial Case Studies & Agentic Perf](../10-industrial-case-studies-and-agentic-perf.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md) · [Verification Ledger](../12-verification-ledger-and-cross-model-protocol.md)
- **Sibling Blueprints:** [Systems & Async APIs (`BP-01`/`02`)](./rust-apps.md) · [Node/TS & Scripting (`BP-03`)](./node-ts-apps.md) · [Full-Stack Web (`BP-04`)](./fullstack-web.md) · [Desktop, Mobile & Games (`BP-05`/`06`/`09`)](./desktop-mobile.md) · [Python, AI & GPU (`BP-07`)](./python-ai-gpu.md)
