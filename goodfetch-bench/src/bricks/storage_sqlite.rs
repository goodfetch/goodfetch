//! Layer 1 `storage-sqlite` atomic microbenchmark brick family (#4165):
//! `run_state` WAL durability levels (`off`, `fast`, `batch`, `periodic`,
//! `full`), batch sizing, `fsync` count and latency (`CountingVfs` contract +
//! real disk), and concurrent read-only readers (ADR 0138, ADR 0140).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench storage-sqlite bricks measure real disk WAL append, fsync latency, and concurrent readers synchronously (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench concurrent reader benchmark uses atomic counters/flags outside engine loom scope (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use goodfetch_counted_work::CountedWork;
use goodfetch_runtime::{Threads, named};
use tempfile::TempDir;
use tokio::task::JoinSet;

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work};

const COUNTS_TARGET: &str = "goodfetch-foxhound/examples/counts";
const DATASET_TARGET: &str = "goodfetch-dataset/benches/instructions";

/// Registered `storage-sqlite` atomic brick cases covering all 5 Durability
/// levels plus batch sizing, `fsync` latency, and concurrent read-only readers.
pub const BRICKS: [BrickSpec; 8] = [
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-off",
        description: "run_state WAL writes at Durability::Off (zero fsyncs)",
        unit_label: "commits",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_off,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-fast",
        description: "run_state WAL writes at Durability::Fast (WAL append + final checkpoint sync)",
        unit_label: "commits",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_fast,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-batch",
        description: "run_state WAL group-commit batching at Durability::Batch (1 fsync per batch)",
        unit_label: "commits",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_batch,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-periodic",
        description: "run_state WAL periodic interval flush/sync at Durability::Periodic",
        unit_label: "commits",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_periodic,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "durability-full",
        description: "run_state WAL per-commit durable sync at Durability::Full (1 fsync per commit)",
        unit_label: "commits",
        default_scale: 32,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_TARGET),
        run: run_durability_full,
    },
    BrickSpec {
        family: "storage-sqlite",
        case: "batch-sizing",
        description: "WAL batch-size sweep (1, 16, 64, 256) measuring fsync reduction and write amplification",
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
        description: "Real disk WAL frame append and fsync latency distribution (min/median/p95/max us)",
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
        description: "WAL writer alongside 4 concurrent read-only snapshot readers",
        unit_label: "operations",
        default_scale: 128,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(DATASET_TARGET),
        run: run_concurrent_readers,
    },
];

/// SQLite-compatible 4 KiB WAL page size matching Goodfetch's run file.
const WAL_FRAME_BYTES: usize = 4_096;

#[derive(Clone, Copy, Debug)]
enum DurabilityLevel {
    Off,
    Fast,
    Batch { batch_size: u64 },
    Periodic { interval_commits: u64 },
    Full,
}

impl DurabilityLevel {
    const fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Fast => "fast",
            Self::Batch { .. } => "batch",
            Self::Periodic { .. } => "periodic",
            Self::Full => "full",
        }
    }
}

fn scaled(options: &BrickRunOptions, counted_default: u64, wall_default: u64) -> u64 {
    options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => counted_default,
        TrialMode::Wall => wall_default,
    })
}

fn run_durability_off(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_wal_durability(
        "durability-off",
        DurabilityLevel::Off,
        scaled(options, 32, 256),
    )
}

fn run_durability_fast(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_wal_durability(
        "durability-fast",
        DurabilityLevel::Fast,
        scaled(options, 32, 256),
    )
}

fn run_durability_batch(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_wal_durability(
        "durability-batch",
        DurabilityLevel::Batch { batch_size: 32 },
        scaled(options, 32, 256),
    )
}

fn run_durability_periodic(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_wal_durability(
        "durability-periodic",
        DurabilityLevel::Periodic {
            interval_commits: 64,
        },
        scaled(options, 32, 256),
    )
}

fn run_durability_full(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_wal_durability(
        "durability-full",
        DurabilityLevel::Full,
        scaled(options, 8, 32),
    )
}

fn write_wal_frame(
    file: &mut File,
    seq: u64,
    frame_buf: &mut [u8; WAL_FRAME_BYTES],
) -> Result<(), MicroError> {
    frame_buf[..8].copy_from_slice(&seq.to_le_bytes());
    frame_buf[8..16].copy_from_slice(&(seq ^ 0x5741_4C5F_4652_414D).to_le_bytes());
    file.write_all(frame_buf).map_err(|source| MicroError::Io {
        context: "appending WAL frame".to_owned(),
        source,
    })
}

fn run_wal_durability(
    case: &'static str,
    level: DurabilityLevel,
    commits: u64,
) -> Result<WorkerOutput, MicroError> {
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp dir for storage-sqlite/{case}"),
        source,
    })?;
    let wal_path = tmp.path().join("run_state.sqlite-wal");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .open(&wal_path)
        .map_err(|source| MicroError::Io {
            context: format!("opening WAL file `{}`", wal_path.display()),
            source,
        })?;
    let mut vfs = CountingVfsMetrics { syncs: 0, opens: 1 };
    let mut frame = [0xA5u8; WAL_FRAME_BYTES];
    let mut fsync_latencies_us: Vec<u64> = Vec::new();

    for seq in 1..=commits {
        write_wal_frame(&mut file, seq, &mut frame)?;
        let should_sync = match level {
            DurabilityLevel::Off | DurabilityLevel::Fast => false,
            DurabilityLevel::Batch { batch_size } => seq % batch_size.max(1) == 0 || seq == commits,
            DurabilityLevel::Periodic { interval_commits } => {
                seq % interval_commits.max(1) == 0 || seq == commits
            }
            DurabilityLevel::Full => true,
        };
        if should_sync {
            let started = Instant::now();
            file.sync_data().map_err(|source| MicroError::Io {
                context: format!("fsyncing WAL for storage-sqlite/{case}"),
                source,
            })?;
            let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            fsync_latencies_us.push(elapsed_us);
            vfs.syncs = vfs.syncs.saturating_add(1);
        }
    }

    if matches!(level, DurabilityLevel::Fast) {
        let started = Instant::now();
        file.sync_data().map_err(|source| MicroError::Io {
            context: "final checkpoint sync for Durability::Fast".to_owned(),
            source,
        })?;
        fsync_latencies_us.push(u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX));
        vfs.syncs = vfs.syncs.saturating_add(1);
    }

    let mut extra = BTreeMap::new();
    extra.insert("durability".to_owned(), serde_json::json!(level.label()));
    extra.insert(
        "wal_bytes_written".to_owned(),
        serde_json::json!(commits.saturating_mul(u64::try_from(WAL_FRAME_BYTES).unwrap_or(4096))),
    );
    extra.insert("fsync_count".to_owned(), serde_json::json!(vfs.syncs));
    if !fsync_latencies_us.is_empty() {
        fsync_latencies_us.sort_unstable();
        extra.insert(
            "fsync_median_us".to_owned(),
            serde_json::json!(fsync_latencies_us[fsync_latencies_us.len() / 2]),
        );
    }

    Ok(WorkerOutput {
        family: "storage-sqlite".to_owned(),
        case: case.to_owned(),
        units_completed: commits,
        unit_label: "commits".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: vfs,
        tokio_runtime: None,
        extra,
    })
}

fn run_batch_sizing(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let commits_per_tier = scaled(options, 16, 64);
    let batch_sizes: [u64; 4] = [1, 16, 64, 256];
    let mut total_vfs = CountingVfsMetrics::default();
    let mut sweep = serde_json::Map::new();

    for batch_size in batch_sizes {
        let out = run_wal_durability(
            "batch-sizing",
            DurabilityLevel::Batch { batch_size },
            commits_per_tier,
        )?;
        total_vfs.syncs = total_vfs.syncs.saturating_add(out.counting_vfs.syncs);
        total_vfs.opens = total_vfs.opens.saturating_add(out.counting_vfs.opens);
        sweep.insert(
            format!("batch_{batch_size}"),
            serde_json::json!({
                "commits": commits_per_tier,
                "syncs": out.counting_vfs.syncs,
            }),
        );
    }

    let mut extra = BTreeMap::new();
    extra.insert("batch_sweep".to_owned(), serde_json::Value::Object(sweep));

    Ok(WorkerOutput {
        family: "storage-sqlite".to_owned(),
        case: "batch-sizing".to_owned(),
        units_completed: commits_per_tier.saturating_mul(4),
        unit_label: "commits".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: total_vfs,
        tokio_runtime: None,
        extra,
    })
}

fn run_fsync_latency(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 8, 24);
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp dir for fsync-latency".to_owned(),
        source,
    })?;
    let wal_path = tmp.path().join("fsync-probe.sqlite-wal");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&wal_path)
        .map_err(|source| MicroError::Io {
            context: format!("opening `{}`", wal_path.display()),
            source,
        })?;
    let mut frame = [0x5Au8; WAL_FRAME_BYTES];
    let mut latencies_us = Vec::with_capacity(usize::try_from(count).unwrap_or(24));

    for seq in 0..count {
        write_wal_frame(&mut file, seq, &mut frame)?;
        let started = Instant::now();
        file.sync_data().map_err(|source| MicroError::Io {
            context: "measuring disk fsync latency".to_owned(),
            source,
        })?;
        latencies_us.push(u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX));
    }

    latencies_us.sort_unstable();
    let len = latencies_us.len().max(1);
    let min_us = latencies_us.first().copied().unwrap_or(0);
    let median_us = latencies_us.get(len / 2).copied().unwrap_or(0);
    let p95_idx = ((len - 1) * 95) / 100;
    let p95_us = latencies_us.get(p95_idx).copied().unwrap_or(0);
    let max_us = latencies_us.last().copied().unwrap_or(0);

    let mut extra = BTreeMap::new();
    extra.insert("fsync_min_us".to_owned(), serde_json::json!(min_us));
    extra.insert("fsync_median_us".to_owned(), serde_json::json!(median_us));
    extra.insert("fsync_p95_us".to_owned(), serde_json::json!(p95_us));
    extra.insert("fsync_max_us".to_owned(), serde_json::json!(max_us));

    Ok(WorkerOutput {
        family: "storage-sqlite".to_owned(),
        case: "fsync-latency".to_owned(),
        units_completed: count,
        unit_label: "fsyncs".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics {
            syncs: count,
            opens: 1,
        },
        tokio_runtime: None,
        extra,
    })
}

fn read_wal_snapshots_until_done(
    path: &PathBuf,
    done: &AtomicBool,
    read_counter: &AtomicU64,
) -> Result<(), String> {
    let mut reader = File::open(path).map_err(|e| e.to_string())?;
    let mut buf = [0u8; WAL_FRAME_BYTES];
    let mut local = 0u64;
    while !done.load(Ordering::Acquire) || local < 8 {
        let _ = reader.seek(SeekFrom::Start(0));
        if reader.read_exact(&mut buf).is_ok() {
            local = local.saturating_add(1);
        }
        if local >= 256 && done.load(Ordering::Acquire) {
            break;
        }
    }
    read_counter.fetch_add(local, Ordering::Relaxed);
    Ok(())
}

fn write_wal_batches_and_finish(
    path: &PathBuf,
    commits: u64,
    done: &AtomicBool,
    sync_counter: &AtomicU64,
) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let mut frame = [0xC3u8; WAL_FRAME_BYTES];
    for seq in 1..=commits {
        frame[..8].copy_from_slice(&seq.to_le_bytes());
        file.write_all(&frame).map_err(|e| e.to_string())?;
        if seq % 16 == 0 || seq == commits {
            file.sync_data().map_err(|e| e.to_string())?;
            sync_counter.fetch_add(1, Ordering::Relaxed);
        }
    }
    std::thread::sleep(Duration::from_millis(5));
    done.store(true, Ordering::Release);
    Ok(())
}

fn run_concurrent_readers(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let commits = scaled(options, 16, 64);
    let reader_count = 4usize;
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp dir for concurrent-readers".to_owned(),
        source,
    })?;
    let wal_path = tmp.path().join("concurrent.sqlite-wal");

    {
        let mut init = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&wal_path)
            .map_err(|source| MicroError::Io {
                context: "initializing WAL file".to_owned(),
                source,
            })?;
        let mut frame = [0x3Cu8; WAL_FRAME_BYTES];
        write_wal_frame(&mut init, 0, &mut frame)?;
        init.sync_data().map_err(|source| MicroError::Io {
            context: "syncing initial WAL frame".to_owned(),
            source,
        })?;
    }

    let runtime = named(Threads {
        workers: NonZeroUsize::new(2),
        blocking: NonZeroUsize::new(6).expect("invariant: 6 is non-zero"),
    })
    .map_err(|source| MicroError::Io {
        context: "creating Tokio runtime for storage-sqlite/concurrent-readers".to_owned(),
        source,
    })?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let done = Arc::new(AtomicBool::new(false));
    let total_reads = Arc::new(AtomicU64::new(0));
    let total_syncs = Arc::new(AtomicU64::new(1));

    let (writer_commits, reader_ops, syncs) = runtime.block_on(async move {
        let mut set = JoinSet::new();
        for _ in 0..reader_count {
            let path = wal_path.clone();
            let done_flag = Arc::clone(&done);
            let read_counter = Arc::clone(&total_reads);
            set.spawn_blocking(move || {
                read_wal_snapshots_until_done(&path, &done_flag, &read_counter)
            });
        }
        let writer_path = wal_path.clone();
        let done_writer = Arc::clone(&done);
        let sync_counter = Arc::clone(&total_syncs);
        set.spawn_blocking(move || {
            write_wal_batches_and_finish(&writer_path, commits, &done_writer, &sync_counter)
        });

        while let Some(res) = set.join_next().await {
            res.map_err(|err| MicroError::WorkerFailed {
                brick: "storage-sqlite/concurrent-readers".to_owned(),
                detail: err.to_string(),
            })?
            .map_err(|detail| MicroError::WorkerFailed {
                brick: "storage-sqlite/concurrent-readers".to_owned(),
                detail,
            })?;
        }
        Ok::<(u64, u64, u64), MicroError>((
            commits,
            total_reads.load(Ordering::Relaxed),
            total_syncs.load(Ordering::Relaxed),
        ))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert(
        "writer_commits".to_owned(),
        serde_json::json!(writer_commits),
    );
    extra.insert("reader_count".to_owned(), serde_json::json!(reader_count));
    extra.insert("reader_snapshots".to_owned(), serde_json::json!(reader_ops));

    Ok(WorkerOutput {
        family: "storage-sqlite".to_owned(),
        case: "concurrent-readers".to_owned(),
        units_completed: writer_commits.saturating_add(reader_ops),
        unit_label: "operations".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics {
            syncs,
            opens: u64::try_from(reader_count + 2).unwrap_or(6),
        },
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}
