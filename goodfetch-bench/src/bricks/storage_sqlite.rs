//! Layer 1 `storage-sqlite` atomic microbenchmark brick family (#4165):
//! real `goodfetch-engine::run_state::RunState` SQLite WAL durability levels
//! (`off`, `fast`, `batch`, `periodic`, `full`), batch sizing, real SQLite
//! `fsync` count (`goodfetch-test-support::CountingVfs`) and latency, and
//! concurrent read-only SQLite WAL snapshot readers (ADRs 0138, 0140, 0142).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench storage-sqlite bricks time real SQLite WAL commits and run concurrent SQLite read-only snapshot connections (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench concurrent SQLite reader benchmark tracks reader completion with atomics outside engine loom scope (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::run_state::{
    BatchSync, Durability, RunState, RunStateOptions, RunStateTables,
};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::run::durability::BatchThreshold;
use goodfetch_test_support::CountingVfs;
use rusqlite::{Connection, OpenFlags};
use tempfile::TempDir;
use tokio::task::JoinSet;

use crate::bricks::{BrickRunOptions, BrickSpec, build_runtime};
use crate::schema::{CountingVfsMetrics, MicroError, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, merge_counted_work, snapshot_counted_work};
use crate::types::Metric;

const COUNTS_TARGET: &str = "goodfetch-foxhound/examples/counts-foxhound";
const DATASET_TARGET: &str = "goodfetch-dataset/benches/instructions";

const BENCH_TABLES: RunStateTables = RunStateTables {
    name: "bench_storage_sqlite",
    statements: &["CREATE TABLE IF NOT EXISTS bench_rows (
            seq INTEGER NOT NULL PRIMARY KEY,
            payload TEXT NOT NULL
        ) STRICT"],
};

/// Registered `storage-sqlite` atomic brick cases covering all 5 Durability
/// presets plus batch sizing, `fsync` latency, and concurrent read-only WAL
/// snapshot readers over real `goodfetch-engine::run_state::RunState` and
/// `goodfetch-test-support::CountingVfs`.
pub const BRICKS: [BrickSpec; 8] = [
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-off",
        description: "Real RunState SQLite WAL writes at Durability::OFF with CountingVfs",
        unit_label: "commits",
        default_scale: 128,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_off,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-fast",
        description: "Real RunState SQLite WAL writes at Durability::FAST with CountingVfs",
        unit_label: "commits",
        default_scale: 128,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_fast,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-batch",
        description: "Real RunState SQLite WAL group-commit batching at Durability::BATCH with CountingVfs",
        unit_label: "commits",
        default_scale: 128,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_batch,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-periodic",
        description: "Real RunState SQLite WAL timed BatchSync::Interval at Durability::periodic with CountingVfs",
        unit_label: "commits",
        default_scale: 128,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_periodic,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-full",
        description: "Real RunState SQLite WAL per-commit durable sync at Durability::FULL with CountingVfs",
        unit_label: "commits",
        default_scale: 24,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_full,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "batch-sizing",
        description: "Real RunState SQLite WAL batch-size sweep (1, 16, 64, 256) measuring CountingVfs fsync reduction",
        unit_label: "commits",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(DATASET_TARGET),
        run: run_batch_sizing,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "fsync-latency",
        description: "Real RunState Durability::FULL SQLite WAL fsync latency distribution (min/median/p95/max us)",
        unit_label: "fsyncs",
        default_scale: 24,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_fsync_latency,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "concurrent-readers",
        description: "Real RunState SQLite WAL writer alongside 4 concurrent read-only SQLite WAL snapshot readers",
        unit_label: "operations",
        default_scale: 96,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(DATASET_TARGET),
        run: run_concurrent_readers,
    },
];

/// Drop guard that unconditionally signals reader threads to exit on normal
/// return, early `?` error propagation, or unwinding.
struct DoneGuard(Arc<AtomicBool>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn open_run_state_options(
    vfs: &CountingVfs,
    durability: Durability,
    work: CountedWork,
) -> RunStateOptions {
    RunStateOptions {
        vfs: Some(vfs.name().to_owned()),
        durability,
        work,
        clock: Clock::system(),
        ..RunStateOptions::default()
    }
}

fn run_real_durability(
    case: &str,
    label: &str,
    durability: Durability,
    commits: u64,
    group_size: usize,
) -> Result<WorkerOutput, MicroError> {
    let brick = format!("storage-sqlite/{case}");
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp dir for {brick}"),
        source,
    })?;
    let vfs = CountingVfs::register();
    let work = CountedWork::default();
    let db_path = tmp.path().join("run_state.sqlite");
    let runtime = build_runtime(&brick, 2, 2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (written, commit_gen, open_syncs) = runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let opts = open_run_state_options(&vfs, durability, work.clone());
        let state = RunState::open(db_path.clone(), &opts, vec![BENCH_TABLES], 1, &owner)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: brick.clone(),
                detail: format!("RunState::open failed: {err}"),
            })?;
        let open_syncs = vfs.syncs();

        let mut total_written = 0u64;
        let step = u64::try_from(group_size.max(1)).unwrap_or(1);
        let mut seq = 0u64;
        while seq < commits {
            let end = commits.min(seq.saturating_add(step));
            let mut set = JoinSet::new();
            for row_id in seq..end {
                let state = state.clone();
                set.spawn(async move {
                    state
                        .write(move |conn| {
                            conn.execute(
                                "INSERT INTO bench_rows (seq, payload) VALUES (?1, ?2)",
                                (
                                    i64::try_from(row_id).unwrap_or(i64::MAX),
                                    "layer1-run-state-wal-benchmark-record-payload",
                                ),
                            )
                        })
                        .await
                        .map_err(|err| err.to_string())
                });
            }
            while let Some(joined) = set.join_next().await {
                let _ = joined
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: brick.clone(),
                        detail: format!("RunState write task panicked: {err}"),
                    })?
                    .map_err(|detail| MicroError::WorkerFailed {
                        brick: brick.clone(),
                        detail,
                    })?;
                total_written = total_written.saturating_add(1);
            }
            seq = end;
        }

        let commit_gen = *state.commits().borrow();
        drop(state);
        owner.wait().await;
        Ok::<(u64, u64, u64), MicroError>((total_written, commit_gen, open_syncs))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let write_syncs = vfs.syncs().saturating_sub(open_syncs);
    let mut extra = BTreeMap::new();
    extra.insert("durability".to_owned(), serde_json::json!(label));
    extra.insert("group_size".to_owned(), serde_json::json!(group_size));
    extra.insert(
        "commit_generation".to_owned(),
        serde_json::json!(commit_gen),
    );
    extra.insert("open_vfs_syncs".to_owned(), serde_json::json!(open_syncs));
    extra.insert("vfs_syncs".to_owned(), serde_json::json!(write_syncs));
    extra.insert("vfs_opens".to_owned(), serde_json::json!(vfs.opens()));

    Ok(WorkerOutput {
        family: "storage-sqlite".to_owned(),
        case: case.to_owned(),
        units_completed: written,
        unit_label: "commits".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: Metric::Measured(CountingVfsMetrics {
            syncs: write_syncs,
            opens: vfs.opens(),
        }),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_durability_off(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let commits = options.scale(32, 128);
    run_real_durability("durability-off", "off", Durability::OFF, commits, 16)
}

fn run_durability_fast(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let commits = options.scale(32, 128);
    run_real_durability("durability-fast", "fast", Durability::FAST, commits, 16)
}

fn run_durability_batch(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let commits = options.scale(32, 128);
    let batch_durability = Durability {
        per_attempt: false,
        pages: BatchThreshold::At(NonZeroU64::new(32).expect("invariant: 32 > 0")),
        interval: BatchThreshold::At(NonZeroU64::new(1_000).expect("invariant: 1000 > 0")),
        bytes: BatchThreshold::At(NonZeroU64::new(8 * 1024 * 1024).expect("invariant: > 0")),
        sync: BatchSync::Each,
    };
    run_real_durability("durability-batch", "batch", batch_durability, commits, 16)
}

fn run_durability_periodic(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let commits = options.scale(32, 128);
    let periodic = Durability::periodic(Duration::from_millis(10));
    run_real_durability("durability-periodic", "periodic", periodic, commits, 8)
}

fn run_durability_full(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let commits = options.scale(8, 24);
    run_real_durability("durability-full", "full", Durability::FULL, commits, 1)
}

fn run_batch_sizing(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let commits_per_size = options.scale(16, 64);
    let batch_sizes: [u64; 4] = [1, 16, 64, 256];
    let mut syncs_by_batch = BTreeMap::new();
    let mut total_syncs = 0u64;
    let mut total_opens = 0u64;
    let mut total_commits = 0u64;
    let mut aggregate_work_samples = Vec::with_capacity(batch_sizes.len());

    for batch_size in batch_sizes {
        let durability = if batch_size == 1 {
            Durability::FULL
        } else {
            Durability {
                per_attempt: false,
                pages: BatchThreshold::At(
                    NonZeroU64::new(batch_size).expect("invariant: batch_size >= 1"),
                ),
                interval: BatchThreshold::At(NonZeroU64::new(5_000).expect("invariant: > 0")),
                bytes: BatchThreshold::At(
                    NonZeroU64::new(8 * 1024 * 1024).expect("invariant: > 0"),
                ),
                sync: BatchSync::Each,
            }
        };
        let group = usize::try_from(batch_size.min(commits_per_size)).unwrap_or(1);
        let out = run_real_durability(
            "batch-sizing",
            &format!("batch-{batch_size}"),
            durability,
            commits_per_size,
            group,
        )?;
        let vfs_metrics = out.counting_vfs.copied_value().unwrap_or_default();
        syncs_by_batch.insert(batch_size.to_string(), vfs_metrics.syncs);
        total_syncs = total_syncs.saturating_add(vfs_metrics.syncs);
        total_opens = total_opens.saturating_add(vfs_metrics.opens);
        total_commits = total_commits.saturating_add(out.units_completed);
        aggregate_work_samples.push(out.counted_work);
    }

    let mut extra = BTreeMap::new();
    extra.insert("batch_sizes".to_owned(), serde_json::json!(batch_sizes));
    extra.insert(
        "syncs_by_batch_size".to_owned(),
        serde_json::json!(syncs_by_batch),
    );

    Ok(WorkerOutput {
        family: "storage-sqlite".to_owned(),
        case: "batch-sizing".to_owned(),
        units_completed: total_commits,
        unit_label: "commits".to_owned(),
        counted_work: merge_counted_work(aggregate_work_samples),
        counting_vfs: Metric::Measured(CountingVfsMetrics {
            syncs: total_syncs,
            opens: total_opens,
        }),
        tokio_runtime: None,
        extra,
    })
}

fn run_fsync_latency(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let samples_count = options.scale(8, 24);
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp dir for storage-sqlite/fsync-latency".to_owned(),
        source,
    })?;
    let vfs = CountingVfs::register();
    let work = CountedWork::default();
    let db_path = tmp.path().join("fsync-latency.sqlite");
    let runtime = build_runtime("storage-sqlite/fsync-latency", 1, 2)?;

    let mut latencies_us: Vec<u64> = runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let opts = open_run_state_options(&vfs, Durability::FULL, work.clone());
        let state = RunState::open(db_path.clone(), &opts, vec![BENCH_TABLES], 1, &owner)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "storage-sqlite/fsync-latency".to_owned(),
                detail: format!("RunState::open failed: {err}"),
            })?;

        let mut samples = Vec::with_capacity(usize::try_from(samples_count).unwrap_or(16));
        for seq in 0..samples_count {
            let started = Instant::now();
            state
                .write(move |conn| {
                    conn.execute(
                        "INSERT INTO bench_rows (seq, payload) VALUES (?1, ?2)",
                        (
                            i64::try_from(seq).unwrap_or(i64::MAX),
                            "fsync-latency-probe-row",
                        ),
                    )
                })
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "storage-sqlite/fsync-latency".to_owned(),
                    detail: format!("RunState write {seq} failed: {err}"),
                })?;
            let us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            samples.push(us);
        }

        drop(state);
        owner.wait().await;
        Ok::<Vec<u64>, MicroError>(samples)
    })?;

    latencies_us.sort_unstable();
    let min_us = latencies_us.first().copied().unwrap_or(0);
    let median_us = latencies_us
        .get(latencies_us.len() / 2)
        .copied()
        .unwrap_or(0);
    let p95_idx = (latencies_us.len().saturating_mul(95)) / 100;
    let p95_us = latencies_us
        .get(p95_idx.min(latencies_us.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0);
    let max_us = latencies_us.last().copied().unwrap_or(0);

    let mut extra = BTreeMap::new();
    extra.insert("min_us".to_owned(), serde_json::json!(min_us));
    extra.insert("median_us".to_owned(), serde_json::json!(median_us));
    extra.insert("p95_us".to_owned(), serde_json::json!(p95_us));
    extra.insert("max_us".to_owned(), serde_json::json!(max_us));

    Ok(WorkerOutput {
        family: "storage-sqlite".to_owned(),
        case: "fsync-latency".to_owned(),
        units_completed: samples_count,
        unit_label: "fsyncs".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: Metric::Measured(CountingVfsMetrics {
            syncs: vfs.syncs(),
            opens: vfs.opens(),
        }),
        tokio_runtime: None,
        extra,
    })
}

fn read_sqlite_snapshots_until_done(
    db_path: &std::path::Path,
    vfs_name: &str,
    done: &AtomicBool,
    reads_counter: &AtomicU64,
) -> Result<(), String> {
    let conn = Connection::open_with_flags_and_vfs(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        vfs_name,
    )
    .map_err(|err| format!("opening read-only SQLite WAL reader failed: {err}"))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let mut stmt = conn
        .prepare("SELECT COUNT(*) FROM bench_rows")
        .map_err(|err| format!("preparing reader statement failed: {err}"))?;
    while !done.load(Ordering::Acquire) {
        let _rows: i64 = stmt
            .query_row([], |row| row.get(0))
            .map_err(|err| format!("reading WAL snapshot failed: {err}"))?;
        reads_counter.fetch_add(1, Ordering::Relaxed);
        std::thread::yield_now();
    }
    Ok(())
}

async fn write_concurrent_wal_rows(
    state: &RunState,
    writer_commits: u64,
    done: Arc<AtomicBool>,
) -> Result<u64, MicroError> {
    // Guard guarantees reader threads terminate even if a write returns Err or unwinds.
    let _guard = DoneGuard(done);
    let mut completed = 0u64;
    for seq in 1..=writer_commits {
        state
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO bench_rows (seq, payload) VALUES (?1, ?2)",
                    (
                        i64::try_from(seq).unwrap_or(i64::MAX),
                        "concurrent-wal-snapshot-row",
                    ),
                )
            })
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "storage-sqlite/concurrent-readers".to_owned(),
                detail: format!("concurrent writer commit {seq} failed: {err}"),
            })?;
        completed = completed.saturating_add(1);
    }
    Ok(completed)
}

fn run_concurrent_readers(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let writer_commits = options.scale(32, 96);
    let reader_threads: usize = 4;
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp dir for storage-sqlite/concurrent-readers".to_owned(),
        source,
    })?;
    let vfs = CountingVfs::register();
    let work = CountedWork::default();
    let db_path = tmp.path().join("concurrent-wal.sqlite");
    let runtime = build_runtime("storage-sqlite/concurrent-readers", 2, reader_threads + 2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (writes_done, snapshot_reads) = runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let opts = open_run_state_options(&vfs, Durability::FAST, work.clone());
        let state = RunState::open(db_path.clone(), &opts, vec![BENCH_TABLES], 1, &owner)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "storage-sqlite/concurrent-readers".to_owned(),
                detail: format!("RunState::open failed: {err}"),
            })?;

        state
            .write(|conn| {
                conn.execute(
                    "INSERT INTO bench_rows (seq, payload) VALUES (0, 'seed')",
                    [],
                )
            })
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "storage-sqlite/concurrent-readers".to_owned(),
                detail: format!("seeding WAL row failed: {err}"),
            })?;

        let done = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicU64::new(0));
        let mut readers = JoinSet::new();
        for _ in 0..reader_threads {
            let path = db_path.clone();
            let vfs_name = vfs.name().to_owned();
            let done_flag = Arc::clone(&done);
            let reads_counter = Arc::clone(&reads);
            readers.spawn_blocking(move || {
                read_sqlite_snapshots_until_done(&path, &vfs_name, &done_flag, &reads_counter)
            });
        }

        let writer_result =
            write_concurrent_wal_rows(&state, writer_commits, Arc::clone(&done)).await;

        while let Some(joined) = readers.join_next().await {
            let reader_outcome = joined.map_err(|err| MicroError::WorkerFailed {
                brick: "storage-sqlite/concurrent-readers".to_owned(),
                detail: format!("SQLite reader task panicked: {err}"),
            })?;
            if let Err(detail) = reader_outcome {
                return Err(MicroError::WorkerFailed {
                    brick: "storage-sqlite/concurrent-readers".to_owned(),
                    detail,
                });
            }
        }

        drop(state);
        owner.wait().await;
        let writes = writer_result?;
        Ok::<(u64, u64), MicroError>((writes, reads.load(Ordering::Relaxed)))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert(
        "reader_threads".to_owned(),
        serde_json::json!(reader_threads),
    );
    extra.insert("writer_commits".to_owned(), serde_json::json!(writes_done));
    extra.insert(
        "snapshot_reads".to_owned(),
        serde_json::json!(snapshot_reads),
    );

    Ok(WorkerOutput {
        family: "storage-sqlite".to_owned(),
        case: "concurrent-readers".to_owned(),
        units_completed: writes_done.saturating_add(snapshot_reads),
        unit_label: "operations".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: Metric::Measured(CountingVfsMetrics {
            syncs: vfs.syncs(),
            opens: vfs.opens(),
        }),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}
