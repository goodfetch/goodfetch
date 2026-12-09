[← Wiki Index](../index.md) | [Previous: Backend, Distributed & Edge](./backend-distributed-edge.md) | [Next: AI & LLM Serving](./ai-llm-serving.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# Databases, Storage Engines, ORMs, Caches, Queues & Search

> **Quick Navigation & Key Takeaways**
> - **Explicit Completion-Endpoint Hierarchy:** A local commit, quorum acknowledgment, replica visibility, materialized analytical result, approximate-neighbor search, and durable streaming sink are **six distinct completion boundaries**—never compare an enqueue timer or un-flushed write against durable visibility.
> - **Late-2026 Verified Versions & Licensing:** `PostgreSQL 19.0` (`2026-11-19`, native `REPACK (CONCURRENTLY)`), `Apache Kafka 4.0–4.4` (`4.4.0` latest stable tag, ZooKeeper removed / KRaft-only since `4.0`), `Valkey 9.2.2` (`BSD-3-Clause` vs `Redis 8+` `RSALv2 OR SSPLv1 OR AGPL-3.0`), `Prisma 7.10.1` (`2026-10-19`, TS/WASM compiler), `HammerDB v6.1.1` (`2026-10-26`, **not an audited TPC publication**), `ClickBench` (`CC-BY-NC-SA-4.0`), `OpenSearch Benchmark 2.5.0`, and `Elasticsearch Rally 2.13.0`.
> - **High-Impact Operational Traps:** Retain `pgbench -R -L` skipped transactions in the demand ledger (`W10-A05`); note `EXPLAIN (ANALYZE, BUFFERS)` introduces observation overhead and `shared_blks_read` can still hit OS page cache; never run DB data/WAL on container `overlayfs`; set `THP = never` on `Valkey`/`Redis` `fork()` hosts (`512×` CoW); note `dsrhaslab/lazyfs` `LICENSE` (`MIT` + `6` bundled libs) conflicts with its `README.md` `BSD-3-Clause` badge href.
> - **Sections:** [§1 Postgres, SQLite & MySQL](#1-postgresql-18--190-sqlite-wal--mysqlinnodb) · [§2 LSM vs B-Trees & WAF](#2-lsm-trees-vs-b-trees--compound-storage-amplification-w9-m07-w9-p01-w9-p06-w9-a06) · [§3 OLAP & ORMs](#3-olap-lakehouse-engines--orms) · [§4 Distributed Caches](#4-distributed-caches-w9-m09-w9-t20-w9-p11-w9-p12-w9-a07) · [§5 Queues & Streaming](#5-queues-message-brokers--stream-processing-w9-m10-w9-t21-w9-p09-w9-a08-w9-f04) · [§6 Full-Text & Hybrid Search](#6-full-text--hybrid-search-bm25--neural-rrf-v2-67-v3-mr09) · [§7 Suites & Support Matrix](#7-standard-database-benchmark-suites--support-matrix)

Stateful data-tier performance governs tail latency (`LCP` `TTFB`, API `p99.9`), hardware write endurance, and cloud FinOps across OLTP relational databases, embedded WAL stores, LSM-tree engines, columnar OLAP/lakehouse systems, ORMs, distributed caches, streaming brokers, and hybrid search engines. Define the user-visible completion contract first—**local commit**, **quorum acknowledgment**, **replica visibility**, **materialized analytical output**, and **durable streaming sink** are separate endpoints—and preserve dataset snapshot, schema/indexes/statistics, durability, isolation, cache state, request mix, concurrency, and arrival law across every comparison.

---

## 1. PostgreSQL `18` / `19.0`, SQLite WAL & MySQL/InnoDB

### PostgreSQL `18` & `19.0 (2026-11-19)` (`W9-M05`, `W9-M06`, `W9-M08`, `W9-T14`, `W9-A04`)

- **Query Plan, Buffer & Observation Metrology (`W9-M05`, `W10-A05`):** Always inspect queries with `EXPLAIN (ANALYZE, BUFFERS, SETTINGS, WAL)` — **`BUFFERS` is ON by default with `ANALYZE` starting in PostgreSQL `18+`** — alongside `pg_stat_statements`. Remember two boundaries: (1) `EXPLAIN (ANALYZE, BUFFERS)` executes the statement and introduces per-node timing overhead (verify host timer cost with `pg_test_timing` before trusting sub-millisecond plans on cloud VMs); (2) `shared_blks_hit` vs `shared_blks_read` operates at the PostgreSQL shared-buffers boundary—a `shared_blks_read` can still hit the Linux OS page cache unless evicted. Never trust buffer hit ratio $H_{\text{buf}} = \text{hit}/(\text{hit}+\text{read}) > 99\%$ alone: a pathological nested loop touching millions of cached blocks scores `99.9%` hit rate while burning CPU. Inspect absolute `shared_blks_hit + shared_blks_read`, `wal_bytes`, and `wal_fpi` (`8 KiB` full-page images emitted on first page touch after every checkpoint).
- **`pgbench -R -L` Demand-Ledger Accounting (`W10-A05`):** In rate-paced mode (`-R`), `pgbench` measures transaction latency starting from the **scheduled time** (capturing schedule lag) and reports schedule lag explicitly. When `-L` (latency limit) is configured, transactions exceeding the limit are skipped or flagged late—**always keep skipped/late transactions in the demand ledger** rather than reporting latency over completed fast transactions alone.
- **MVCC Dead-Tuple Bloat, Autovacuum & Checkpoints (`W9-M06`, `W9-A04`):** Track $B_{\text{dead}} = n_{\text{dead\_tup}} / (n_{\text{live\_tup}} + n_{\text{dead\_tup}})$, `age(relfrozenxid)`, and `pg_stat_checkpointer` (`T_write + T_sync`). Short `< 5 min` benchmarks miss `checkpoint_timeout` fsync storms and autovacuum I/O — run OLTP soak tests across **`>= 3` checkpoint cycles** with realistic `UPDATE` churn and `checkpoint_completion_target = 0.9`, alerting on `idle in transaction` sessions that pin the `xmin` horizon. **PostgreSQL `19.0 (2026-11-19)`** adds native non-blocking **`REPACK (CONCURRENTLY)`** (replacing `ACCESS EXCLUSIVE` `VACUUM FULL`), core `pg_plan_advice`, removal of the 32-bit MultiXact member-offset ceiling, and parallel observable autovacuum.
- **Connection Pooling (`PgBouncer 1.21+/1.22+`, `W9-M08`):** Direct unpooled microservice connections trigger `LWLock`/`ProcArray` contention and per-backend process RAM exhaustion above `2–4×` DB CPU cores. Deploy **`PgBouncer`** in `transaction` pooling mode with **`max_prepared_statements > 0`** (native protocol-level named prepared statements shipped in `1.21+` and `DISCARD ALL`/`DEALLOCATE ALL` in `1.22+`, overturning legacy guidance that transaction pooling broke prepared statements), and monitor pool queue wait $W_{\text{acquire}}$ (`SHOW POOLS` `cl_waiting`/`maxwait`) separately from inside-DB execution time.
- **Fast CI Integration Tests (`TEMPLATE` DB Trick, `W9-A04`):** Pre-build a migration-hashed template database and clone per test via `CREATE DATABASE ... TEMPLATE` on a disposable `fsync=off` test server: cuts per-database setup from **`847 -> 180 ms/db` (`-54%` CI time)** (`10–20 ms` via `pgtestdb`).
- **`pgvector` Coordination (`V2 W9-Q6`):** On PostgreSQL + `pgvector v1.0.0`, verify `EXPLAIN (ANALYZE, BUFFERS)` chooses an HNSW scan (not sequential fallback), enable `hnsw.iterative_scan = 'relaxed_order'` on `< 5%` selectivity filters, and vacuum dead HNSW tuples via `VACUUM` / PG 19 `REPACK (CONCURRENTLY)` to prevent recall and `shared_blks_read` degradation ([AI & LLM Serving](./ai-llm-serving.md)). Always lock `Postgres MCP Pro` (`W10-T29`) to `restricted` mode + read-only SQL role.

### SQLite WAL & MySQL/InnoDB (`W9-A05`, `W9-M07`)

- **SQLite WAL Durability & Single-Writer Discipline (`W9-A05`):**
  - **Durability & Journal-Mode Parity:** SQLite WAL and rollback-journal modes have fundamentally different reader/writer concurrency and sync profiles. Never compare `WAL NORMAL` (no per-commit WAL sync; power-loss vulnerable) against `WAL FULL` or PostgreSQL `synchronous_commit=on` — doing so fabricates multi-fold illusory speedups by skipping per-commit `fsync` (`W9-F04`). On **macOS/APFS**, `fsync(2)` does **not** flush volatile drive caches — require **`F_FULLFSYNC` (`PRAGMA fullfsync = ON`)** (`W2-A09`), and remember `SIGKILL` tests process crash only, **not** power loss.
  - **4-Stage Write Cost & Single-Writer Contention:** Separate (1) generation, (2) serialization, (3) sink commit/sync, and (4) publication/ack. SQLite permits **at most one active writer per database**: set `journal_mode=WAL`, `busy_timeout`, and **`BEGIN IMMEDIATE`** (preventing `DEFERRED` read->write deadlock upgrades that bypass `busy_timeout`), funneling concurrent producers through a bounded queue to a single batched writer. Measure `.db + -wal + -shm` growth and final checkpoint drain (`PRAGMA wal_checkpoint`) separately, validating via fresh-process reopen + `integrity_check` + `foreign_key_check`. SQLite's own **`speedtest.tcl`** tracks longitudinal CPU work (`29%` of 2008 CPU cycles).
- **MySQL / InnoDB:** Watch clustered primary-key secondary-index lookup amplification, unordered `UUIDv4` page splits (prefer monotonic `UUIDv7`/`BIGINT`), and InnoDB redo log checkpoints; benchmark with **`HammerDB v6.1.1`** (`W9-T16`), `BenchBase` (`W9-T15`), or `sysbench` (`W9-T17`).

---

## 2. LSM-Trees vs B-Trees & Compound Storage Amplification (`W9-M07`, `W9-P01`, `W9-P06`, `W9-A06`)

The **`RUM` Conjecture** (`Athanassoulis et al.`, EDBT 2016, `10.5441/002/edbt.2016.42`, `W9-P01`) proves no storage access method can simultaneously minimize Read (`R`), Update (`U`), and Memory/Space (`M`) overhead:

$$\text{WAF} = \frac{\text{Bytes}_{\text{storage write}}}{\text{Bytes}_{\text{logical write}}}, \qquad \text{RAF} = \frac{\text{Bytes}_{\text{storage read}}}{\text{Bytes}_{\text{logical read}}}, \qquad \text{SAF} = \frac{\text{Bytes}_{\text{on disk}}}{\text{Bytes}_{\text{logical live}}}$$

$$\text{WAF}_{\text{total}} = \text{WAF}_{\text{engine}} \times \text{WAF}_{\text{FS}} \times \text{WAF}_{\text{FTL}}$$

- **LSM-Tree Compaction Storms (`RocksDB`, `Pebble`, `ScyllaDB` `latte`, `W9-P06`, `W9-A06`):** LSM engines buffer random writes into MemTables and sequential L0 SSTables, posting inflated initial ingest rates (`WAF ≈ 1`) until L0 accumulation outruns background compaction and triggers severe write-stall cliffs (`level0_slowdown_writes_trigger` / `level0_stop_writes_trigger`). **Mandatory Rule:** Deterministically pre-fill multi-level LSM trees (`RocksDB` `db_bench` practice) and overwrite `2×–3×` dataset size until `WAF`/`SAF` reach steady state before recording latency.
- **Storage, Container & Crash-Test Hygiene (`V2 W2-Q7`, `X3-17`):** NEVER place database data/WAL directories on container **`overlayfs`** (eliminates copy-up stalls and double filesystem WAF) — mount raw local NVMe or host-path XFS/ext4 volumes. Retain sector/block size, queue depth, direct/buffered access, sync/barrier policy, steady-state conditioning, and physical device identity (`O_DIRECT` ≠ `fsync`). On bare-metal NVMe, precondition via **`SNIA PTS 2.0.2`** ($\max - \min \le 20\%$ of mean, **not** $\pm 20\%$, slope $\le 10\%$ over 5 rounds; blind on virtualized cloud block volumes) and prove un-fsynced crash durability separately with **`dsrhaslab/lazyfs`** (note license hygiene: `LICENSE` declares **`MIT`** + `6` bundled libraries, conflicting with its `README.md` `BSD-3-Clause` badge href; [Memory, OS & Storage](../04-memory-caches-os-io-network-energy.md)).

---

## 3. OLAP, Lakehouse Engines & ORMs

### Columnar OLAP & Lakehouse (`ClickHouse`, `DuckDB`, `DataFusion`, `Parquet`/`Iceberg`, `W9-M14`, `W9-T19`)

- **Cold vs Hot, Materialization & Storage Parity:** Always separate **cold Run 1** (evicting OS page cache via `vmtouch -e` / `drop_caches`) from **hot Runs 2–3**, and enforce matched input order, Parquet row-group sizes, compression codecs, filter selectivity, projection, memory/thread limits, spill policy, and identical client output materialization + result digests across engines (`ClickHouse`, `DuckDB`, `Apache DataFusion`). Lower SQL execution time can silently omit client materialization or consume extra RAM to avoid spilling. Note Disambiguation **`D41`**: ClickHouse CI's **`q99`** is the `99th` quantile of `10,000` permutation median-diff splits — **not** client `p99` query latency.
- **`ClickBench` NonCommercial License Flag (`W9-T19`):** `ClickHouse/ClickBench` (`43` queries over `100M`-row `~100 GB` `hits` corpus including `*-parquet`/`*-iceberg` tracks) is licensed **`CC-BY-NC-SA-4.0`** (`NON-OSI-COMMERCIAL`, distinct from ClickHouse engine `Apache-2.0`). Audit legal terms before embedding the dataset in commercial CI; use synthetic `TPC-H` / `TPC-DS` generators (`W9-P04`) for unrestricted commercial pipelines.

### ORMs & Deterministic N+1 Gating (`W9-M04`, `W9-A03`, `W9-F01`)

| ORM | Late-2026 Verified Architecture & Performance Note | Primary Anti-Pattern & Mandatory Fix |
| :--- | :--- | :--- |
| **`Prisma 7`** (**`7.10.1`**, `2026-10-19`, `Apache-2.0`) | **Complete removal of the Rust query engine (`libquery_engine`)** in favor of a TypeScript + WASM Query Compiler (`~85–90%` smaller bundle, up to `~3.4×` faster warm queries by eliminating FFI serialization; requires explicit driver adapters) | Unprojected `include` cascades & N+1 loops -> enforce deterministic query-count gates (`W9-M04`) and lean `select` projections. |
| **`Drizzle`** (`Apache-2.0`) | Thin SQL-first TS builder with zero native binary FFI overhead | Unbatched relational queries in loops -> use relational joins/CTEs and prepared statements. |
| **`SQLAlchemy`** (`MIT`) | Sync + `asyncio` Python ORM (`2.x`) | Lazy relation loading -> enforce `selectinload`/`joinedload` and `raiseload('*')` in tests. |
| **`Hibernate`** (`LGPL-2.1`) | Mature JVM ORM with bytecode enhancement | Implicit lazy proxies & N+1 -> enforce `JOIN FETCH`, `@EntityGraph`, and `hibernate.generate_statistics` query-count assertions. |
| **`EF Core`** (`MIT`) | .NET ORM with compiled queries & AOT support | Change-tracking RAM/CPU on read-only endpoints -> enforce `AsNoTracking()` + `Include`/`AsSplitQuery`. |

Recall `W9-F01`: `1 + 50` sequential N+1 point queries (`0.4 ms` each) inflate latency **`9.0×`** intra-AZ (`54.0 ms` vs `6.0 ms`) and **`14.25×`** cross-AZ (`125.4 ms` vs `8.8 ms`). Gate `Query Amplification Ratio <= 1` deterministically (`CountedWork`) on fixtures with $N \ge 50$ rows in PR CI.

---

## 4. Distributed Caches (`W9-M09`, `W9-T20`, `W9-P11`, `W9-P12`, `W9-A07`)

- **Engine Selection & Licensing (Late 2026):**
  - **`Valkey 9.2.2 (2026-12-09)`** (`BSD-3-Clause`, Linux Foundation): strictly prefer **`valkey-benchmark`** (`W9-T20`, `BSD-3-Clause`) over `redis-benchmark` (versioned Redis split: `Redis 8+` = `RSALv2 OR SSPLv1 OR AGPL-3.0`; `7.4` = `RSALv2 OR SSPLv1`; `<= 7.2` = `BSD-3-Clause`). Pair with `memtier_benchmark` (`GPL-2.0-or-later`) for Zipfian key distributions and variable read/write mixes; remember pipelining cuts client RTTs without reducing server CPU work per command—match pipeline depth, value sizes, eviction policy, persistence, and replication acknowledgments across arms.
  - **`Dragonfly`** (`v2.2.0` `2026-12-09`): multi-threaded shared-nothing RESP engine; moved from `BSL-1.1` to **`DSAL` at `v2.1`** with a **`100 vCPU` production cap** (`NON-OSI-COMMERCIAL` above cap).
  - **`Memcached` (`BSD-3-Clause`):** Multi-threaded look-aside cache without on-disk snapshots.
- **Cache Stampede & Big-Key Defense (`W9-P11`, `W9-P12`, `W9-A07`):** Combine per-process **`singleflight`** request coalescing ($F_{\text{stampede}} = 1 / N_{\text{concurrent\_misses}}$), **`XFetch`** probabilistic early recomputation ($\text{now} - \beta \cdot \delta \cdot \ln(\text{rand}(0,1)) \ge \text{expiry}$, `10.14778/2757807.2757813`, zero cross-node locks), Facebook **leases** (NSDI '13), TTL jitter, and non-blocking `UNLINK` (avoiding `O(N)` `DEL`/`HGETALL`/`KEYS *` stalls on single-threaded event loops).
- **Mandatory `THP = never` on `fork()` Snapshot Cache Hosts (`V2 §3.1`, `W9-Q3`):** Valkey/Redis `BGSAVE` and `AOF` rewrites call `fork()`. With `2 MiB` Transparent Huge Pages enabled, every dirty key write triggers a `2 MiB` Copy-on-Write (`CoW`) page copy — **`512×`** the write copy volume of `4 KiB` pages, stalling the single-threaded event loop. Set **`THP = never`** on cache hosts performing `fork()` snapshots (an explicit carve-out from the general JVM/DB `madvise + defrag=defer` policy; NEVER use `defrag=defer+madvise`).

---

## 5. Queues, Message Brokers & Stream Processing (`W9-M10`, `W9-T21`, `W9-P09`, `W9-A08`, `W9-F04`)

- **Brokers & Stream Engines:** **`Apache Kafka 4.0–4.4`** (**`4.4.0`** latest stable tag, `Apache-2.0`, **ZooKeeper permanently removed — `KRaft`-only since `4.0`**), **`Redpanda`** (`BSL-1.1`, C++/Seastar thread-per-core Raft sync `fsync`), **`Apache Pulsar`** (`Apache-2.0`, disaggregated BookKeeper), **`NATS JetStream`** (`Apache-2.0`), **`RabbitMQ`** (`MPL-2.0`), **`Apache Flink`** (`Apache-2.0`, Chandy–Lamport aligned vs unaligned checkpoints under backpressure), and **`Apache Spark`** (`Apache-2.0`).
- **`OpenMessaging Benchmark (OMB)` (`W9-T21`, `Apache-2.0`) & Durability/Drain Parity (`W9-A08`, `W10-A10`):** Always lock durability parity (`RF=3`, `acks=all`, `min.insync.replicas`, page-cache replication vs synchronous `fsync`) before comparing Kafka, Redpanda, Pulsar, and NATS. Co-locate E2E producer/consumer timestamps on one monotonic clock (avoiding millisecond NTP cross-host skew that yields negative latencies), track partition/sequence, event-time watermark lag, consumer offset/time lag $\text{Lag}_{\text{time}}$, checkpoint alignment duration, and sink visibility—an acknowledged publish can coexist with a growing downstream queue. Always stop input after spikes to verify drain/replay time, duplicates, and missing events; verify `CooperativeStickyAssignor` / KIP-848 to prevent stop-the-world consumer rebalance storms.
- **WAL `fsync` Batching Throughput-Latency Tradeoff (`W9-F04`):**
  $$T_{\text{batch}}(B) = T_{\text{fsync}} + B\left(T_{\text{msg}} + \frac{S_{\text{msg}}}{BW_{\text{disk}}}\right), \qquad X_{\max}(B) = \frac{B}{T_{\text{batch}}(B)}, \qquad W_{\text{durable}}(B, \lambda) = \frac{B - 1}{2\lambda} + T_{\text{batch}}(B)$$
  At `T_fsync = 2.0 ms`, `T_msg = 5 µs`, `S_msg = 1,024 B`, `BW_disk = 500 MB/s`, and target $\lambda = 10{,}000\text{ msg/s}$:
  - `B = 1`: $X_{\max} = \mathbf{498.24\text{ msg/s}}$ ($\rho = 20.07$ — **unstable**; `fsync`-per-message collapses a `500 MB/s` NVMe).
  - `B = 10`: $X_{\max} = \mathbf{4{,}829.80\text{ msg/s}}$ ($\rho = 2.07$ — **unstable**).
  - **`B = 100`:** $X_{\max} = \mathbf{36{,}971.31\text{ msg/s}}$ (**`74.20×`** over `B=1`, stable $\rho = 0.2705$, **`W_durable = 7.65 ms`** = `4.95 ms` accum + `2.70 ms` commit).
  - `B = 1000`: $X_{\max} = \mathbf{110{,}521.66\text{ msg/s}}$ (`221.82×`), but **`W_durable = 59.00 ms`** (`49.95 ms` idle accumulation wait — `7.71×` slower than `B=100`).

```python
def wal_batch_metrics(batch_size: int, lam: float = 10_000.0) -> tuple[float, float, float]:
    """W9-F04 WAL fsync batching throughput (msg/s), utilization rho, and durable latency (ms)."""
    t_fsync, t_msg, s_msg, bw_disk = 2e-3, 5e-6, 1024.0, 500e6
    t_batch = t_fsync + batch_size * (t_msg + s_msg / bw_disk)
    x_max = batch_size / t_batch
    rho = lam / x_max
    w_durable_ms = ((batch_size - 1) / (2.0 * lam) + t_batch) * 1e3
    return x_max, rho, w_durable_ms

x1, r1, _ = wal_batch_metrics(1)
x100, r100, w100 = wal_batch_metrics(100)
x1000, _, w1000 = wal_batch_metrics(1000)
assert abs(x1 - 498.244) < 0.01 and r1 > 20.0
assert abs(x100 - 36_971.31) < 0.1 and abs(w100 - 7.6548) < 0.01 and r100 < 0.3
assert abs(x1000 - 110_521.66) < 0.1 and abs(w1000 - 59.00) < 0.01
```

---

## 6. Full-Text & Hybrid Search (`BM25` + Neural `RRF`, `V2 §6.7`, `V3-MR09`)

Complement pure-vector ANN benchmarks ([AI & LLM Serving](./ai-llm-serving.md)) with track-driven lexical and hybrid search harnesses:
- **`OpenSearch Benchmark 2.5.0 (2026-10-27)`** (`github.com/opensearch-project/opensearch-benchmark`, **`Apache-2.0`**): reproducible macrobenchmarks for inverted-index **`BM25`**, aggregations, bulk indexing, and **Neural Hybrid Search (`BM25` + k-NN/HNSW Reciprocal Rank Fusion `RRF`)**.
- **`Elasticsearch Rally 2.13.0 (2026-06-03)`** (`github.com/elastic/rally`, **`Apache-2.0`**): track-driven Elasticsearch benchmarking across indexing, lexical `BM25`, aggregations, and hybrid vector/lexical pipelines.
- **Mandatory Search Metrics:** Measure hybrid query-fusion `p99`, Lucene segment-merge I/O write spikes (`W9-A06`), and JVM GC pause / `LBO` CPU overhead ([Managed, JIT & GC](../06-languages/managed-jit-gc.md)).

---

## 7. Standard Database Benchmark Suites & Support Matrix

- **Canonical Suites & TPC Compliance Caveat (`W10-A09`):** **`TPC-C v5.11.0`** (`tpmC` under `p90 <= 5 s`/`20 s` + ACID) / **`TPC-H v3.0.1`** (`QphH@Size`) / **`TPC-DS v4.0.0`** (`W9-P04`); **`YCSB 0.17.0`** (`W9-T18`, `Apache-2.0`, Workloads `A–F` with `-target` + `hdrhistogram` intended latency; `W9-P02`, `10.1145/1807128.1807152`); **`BenchBase`** (`W9-T15`, `Apache-2.0`, CMU modernization of **`OLTP-Bench`** PVLDB 2013 DOI **`10.14778/2732240.2732246`**, `15+` workloads); **`HammerDB v6.1.1 (2026-10-26)`** (`W9-T16`, `GPL-3.0-only`, native C drivers for `TPROC-C`/`TPROC-H`); **`sysbench 1.0.20`** (`W9-T17`, `GPL-2.0-or-later`); **`ClickBench`** (`W9-T19`, **`CC-BY-NC-SA-4.0`**); plus CockroachDB DBTest '26 3-tier interleaved CI (`W12-P07` canonical, aliasing `W9-P10`, `10.1145/3810991.3811636`). **Mandatory TPC Governance Rule:** Always preserve suite version, scale factor, isolation, durability, think time, and deviations—**a `HammerDB` (`TPROC-C`/`TPROC-H`) or `BenchBase` run is NOT an audited TPC publication**, and only results audited under official TPC compliance rules may carry TPC publication claims.

| Tool (Canonical ID) | Verified Release & Date | Exact SPDX / Cost Flag | Linux Bare-Metal | Linux Cloud / KVM VM | Containers / K8s | macOS (Apple Silicon) | Windows | Mobile (iOS / Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`pgbench` & `pg_stat_statements`** (`W9-T14`) | `PostgreSQL 19.0` (`2026-11-19`) | `PostgreSQL` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(server DBMS client/ext)` | `UNSUPPORTED(server DBMS client/ext)` |
| **`BenchBase`** (`W9-T15`) | Rolling `main` (`Java 17–23`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `HOST-ONLY` | `HOST-ONLY` |
| **`HammerDB`** (`W9-T16`) | **`v6.1.1` (`2026-10-26`)** | `GPL-3.0-only` (`0-EUR-OSS`; not audited TPC) | `FULL` | `FULL` | `FULL` | `PARTIAL(via Linux ARM64 Docker image)` | `FULL` | `HOST-ONLY` | `HOST-ONLY` |
| **`sysbench`** (`W9-T17`) | `1.0.20` (`2020-04-24`, `Slow-Maintenance`) | `GPL-2.0-or-later` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(WSL2 only)` | `HOST-ONLY` | `HOST-ONLY` |
| **`YCSB`** (`W9-T18`) | `0.17.0` (`2019-10-06`, `Slow-Maintenance`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(JVM runs; POSIX shell wrappers)` | `HOST-ONLY` | `HOST-ONLY` |
| **`ClickBench`** (`W9-T19`) | Rolling `main` (`43` queries) | **`CC-BY-NC-SA-4.0`** (`NON-OSI-COMMERCIAL`) | `FULL` | `FULL` | `FULL` | `PARTIAL(requires >=100 GB NVMe & RAM)` | `PARTIAL(bash harness via WSL2)` | `UNSUPPORTED(100 GB OLAP corpus)` | `UNSUPPORTED(100 GB OLAP corpus)` |
| **`valkey-benchmark`** (`W9-T20`) | `Valkey 9.2.2` (`2026-12-09`) | `BSD-3-Clause` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(WSL2/Cygwin only)` | `HOST-ONLY` | `HOST-ONLY` |
| **`OpenMessaging Benchmark`** (`W9-T21`) | Rolling `main` | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `PARTIAL(local driver dev; Terraform Linux)` | `PARTIAL(JVM build; Terraform Linux)` | `UNSUPPORTED(server broker suite)` | `UNSUPPORTED(server broker suite)` |
| **`OpenSearch Benchmark`** (`V2 §6.7`) | `2.5.0` (`2026-10-27`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(WSL2/Docker primary)` | `HOST-ONLY` | `HOST-ONLY` |
| **`Elasticsearch Rally`** (`V2 §6.7`) | `2.13.0` (`2026-06-03`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(WSL2/Docker primary)` | `HOST-ONLY` | `HOST-ONLY` |

---

## Cross-Links

- [← Wiki Index](../index.md) · [Measurable Dimensions Matrix](../01-measurable-dimensions-matrix.md) · [OSS Tools Catalog](../09-oss-tools-catalog.md)
- **OS, Storage & Memory Layer:** [Memory, Caches, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md)
- **Sibling Frameworks:** [Backend, Distributed & Edge](./backend-distributed-edge.md) · [AI & LLM Serving (`pgvector`, RAG & Vector DBs)](./ai-llm-serving.md)
- **Blueprints & Case Studies:** [Databases & Distributed Blueprint (`BP-08`)](../08-e2e-app-blueprints/databases-distributed.md) · [Industrial Case Studies](../10-industrial-case-studies-and-agentic-perf.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md)
