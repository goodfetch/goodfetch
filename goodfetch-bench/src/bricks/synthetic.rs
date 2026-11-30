//! Synthetic sync-vs-async calibration fixtures (`synthetic/cpu-bound` and
//! `synthetic/async-wait`) verifying external on-CPU/off-CPU attribution and
//! stable Tokio `RuntimeMetrics` (spec #4142, #4163).

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::time::Duration;

use goodfetch_counted_work::CountedWork;
use goodfetch_runtime::{Threads, named};
use tokio::sync::mpsc;

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work};

/// Registered synthetic calibration bricks.
pub const BRICKS: [BrickSpec; 2] = [
    BrickSpec {
        family: "synthetic",
        case: "cpu-bound",
        description: "Pure synchronous on-CPU calibration loop (expected on_cpu_share > 0.85)",
        unit_label: "iterations",
        default_scale: 40_000_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: None,
        run: run_cpu_bound,
    },
    BrickSpec {
        family: "synthetic",
        case: "async-wait",
        description: "Pure asynchronous Tokio timer/channel wait (expected off_cpu_ns > 0.8 * wall_ns and worker_park_count > 0)",
        unit_label: "waits",
        default_scale: 12,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: None,
        run: run_async_wait,
    },
];

fn run_cpu_bound(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    // Keep counted mode fast under Valgrind while wall mode runs ~200 ms of real CPU work.
    let iterations = options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => 200_000,
        TrialMode::Wall => 45_000_000,
    });

    let runtime = named(Threads {
        workers: NonZeroUsize::new(1),
        blocking: NonZeroUsize::new(1).expect("invariant: 1 is non-zero"),
    })
    .map_err(|source| MicroError::Io {
        context: "creating Tokio runtime for synthetic/cpu-bound".to_owned(),
        source,
    })?;

    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);
    let checksum = runtime.block_on(async move {
        let mut acc: u64 = 0x9E37_79B9_7F4A_7C15;
        for step in 0..iterations {
            acc = acc
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(step ^ 0x1405_7B7E_F767_814F);
            acc = acc.rotate_left(13);
        }
        std::hint::black_box(acc)
    });
    let after = TokioMetricsSnapshot::capture(handle);

    let work = CountedWork::default();
    let mut extra = BTreeMap::new();
    extra.insert("checksum".to_owned(), serde_json::json!(checksum));
    extra.insert("kind".to_owned(), serde_json::json!("cpu_bound"));

    Ok(WorkerOutput {
        family: "synthetic".to_owned(),
        case: "cpu-bound".to_owned(),
        units_completed: iterations,
        unit_label: "iterations".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_async_wait(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let waits = options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => 4,
        TrialMode::Wall => 12,
    });
    let per_wait_ms: u64 = match options.mode {
        TrialMode::Counted => 1,
        TrialMode::Wall => 25,
    };

    let runtime = named(Threads {
        workers: NonZeroUsize::new(2),
        blocking: NonZeroUsize::new(1).expect("invariant: 1 is non-zero"),
    })
    .map_err(|source| MicroError::Io {
        context: "creating Tokio runtime for synthetic/async-wait".to_owned(),
        source,
    })?;

    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);
    let completed = runtime.block_on(async move {
        let (tx, mut rx) = mpsc::channel::<u64>(4);
        let mut set = tokio::task::JoinSet::new();
        set.spawn(async move {
            for seq in 0..waits {
                tokio::time::sleep(Duration::from_millis(per_wait_ms)).await;
                if tx.send(seq).await.is_err() {
                    break;
                }
            }
            0u64
        });
        set.spawn(async move {
            let mut count = 0u64;
            while rx.recv().await.is_some() {
                count = count.saturating_add(1);
            }
            count
        });
        let mut total = 0u64;
        while let Some(joined) = set.join_next().await {
            if let Ok(n) = joined {
                total = total.saturating_add(n);
            }
        }
        total
    });
    let after = TokioMetricsSnapshot::capture(handle);

    let work = CountedWork::default();
    let mut extra = BTreeMap::new();
    extra.insert("per_wait_ms".to_owned(), serde_json::json!(per_wait_ms));
    extra.insert("kind".to_owned(), serde_json::json!("async_wait"));

    Ok(WorkerOutput {
        family: "synthetic".to_owned(),
        case: "async-wait".to_owned(),
        units_completed: completed,
        unit_label: "waits".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}
