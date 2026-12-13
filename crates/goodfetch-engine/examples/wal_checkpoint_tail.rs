//! On-demand SQLite WAL checkpoint-tail latency benchmark (Spec #4662 / ticket
//! #4700).
//!
//! Drives a real [`RunState`] file past `wal_checkpoint_after` (defaulting to
//! [`WAL_CHECKPOINT_AFTER_BYTES`] = 16 MiB, or a smaller bounded threshold
//! under `--smoke`) so both background `PASSIVE` checkpoints and writer-side
//! `RESTART` checkpoint tails are exercised directly on disk. Reports commit
//! latency percentiles (`p50`, `p95`, `p99`, `p999`, `max` in microseconds),
//! peak WAL size, and observed WAL truncation drops as one JSON line.
//!
//! Kept as an `[[example]]` rather than a `[[bench]]` so `xtask perf` never
//! runs disk-backed WAL stress loops under Valgrind and fast PR merge gates
//! remain unaffected.
#![expect(
    clippy::cast_precision_loss,
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "on-demand WAL checkpoint-tail benchmark uses wall-clock timing, filesystem metadata reads, local Tokio runtime, and prints its JSON summary to stdout (ADR 0071)"
)]

use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_engine::run_state::{
    BatchSync, RunState, RunStateOptions, RunStateTables, WAL_CHECKPOINT_AFTER_BYTES,
};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use serde_json::json;

const BENCH_TABLES: RunStateTables = RunStateTables {
    name: "wal_tail_bench",
    statements: &[
        "CREATE TABLE IF NOT EXISTS records (id INTEGER PRIMARY KEY, payload BLOB NOT NULL) STRICT",
    ],
};

struct Config {
    threshold_bytes: u64,
    payload_bytes: usize,
    commits: usize,
    full_sync: bool,
}

fn parse_args() -> Config {
    let mut threshold_bytes = WAL_CHECKPOINT_AFTER_BYTES;
    let mut payload_bytes = 32 * 1024;
    let mut commits = 1_400;
    let mut full_sync = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => {
                // Cross a 256 KiB checkpoint threshold several times in < 1 s.
                threshold_bytes = 256 * 1024;
                payload_bytes = 8 * 1024;
                commits = 120;
            }
            "--threshold-bytes" => {
                let raw = args
                    .next()
                    .expect("--threshold-bytes requires an integer byte count");
                threshold_bytes = raw
                    .parse()
                    .expect("--threshold-bytes must be a positive integer");
            }
            "--payload-bytes" => {
                let raw = args
                    .next()
                    .expect("--payload-bytes requires an integer byte count");
                payload_bytes = raw
                    .parse()
                    .expect("--payload-bytes must be a positive integer");
            }
            "--commits" => {
                let raw = args
                    .next()
                    .expect("--commits requires an integer commit count");
                commits = raw.parse().expect("--commits must be a positive integer");
            }
            "--full-durability" => {
                full_sync = true;
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    assert!(threshold_bytes >= 4096, "--threshold-bytes must be >= 4096");
    assert!(payload_bytes > 0, "--payload-bytes must be > 0");
    assert!(commits > 0, "--commits must be > 0");
    Config {
        threshold_bytes,
        payload_bytes,
        commits,
        full_sync,
    }
}

fn wal_file_bytes(db_path: &Path) -> u64 {
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    std::fs::metadata(wal).map_or(0, |meta| meta.len())
}

fn quantile_us(sorted_us: &[u64], numerator: usize, denominator: usize) -> u64 {
    let last = sorted_us.len().saturating_sub(1);
    let idx = (last * numerator) / denominator;
    sorted_us[idx]
}

fn main() {
    let config = parse_args();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: multi-thread tokio runtime builds");

    let summary = runtime.block_on(async move {
        let dir = tempfile::tempdir().expect("invariant: OS provides temporary folder");
        let db_path = dir.path().join("wal-tail.sqlite");
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let mut options = RunStateOptions {
            wal_checkpoint_after: config.threshold_bytes,
            wal_restart_wait: Duration::from_millis(50),
            ..RunStateOptions::default()
        };
        options.durability.sync = if config.full_sync {
            BatchSync::Each
        } else {
            BatchSync::Never
        };
        let state = RunState::open(db_path.clone(), &options, vec![BENCH_TABLES], 1, &owner)
            .await
            .expect("invariant: run state opens in temporary folder");

        let payload = vec![b'w'; config.payload_bytes];
        let mut latencies_us = Vec::with_capacity(config.commits);
        let mut peak_wal_bytes = 0_u64;
        let mut threshold_crossings = 0_usize;
        let mut prev_wal_bytes = 0_u64;
        let mut checkpoint_drops = 0_usize;
        let total_started = Instant::now();

        for seq in 0..config.commits {
            let row_payload = payload.clone();
            let id = i64::try_from(seq + 1).expect("invariant: commit index fits in i64");
            let started = Instant::now();
            state
                .write(move |connection| {
                    let mut stmt = connection
                        .prepare_cached("INSERT INTO records (id, payload) VALUES (?1, ?2)")?;
                    stmt.execute((id, row_payload))
                })
                .await
                .expect("invariant: run state write succeeds");
            let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            latencies_us.push(elapsed_us);

            let wal_bytes = wal_file_bytes(&db_path);
            if wal_bytes > peak_wal_bytes {
                peak_wal_bytes = wal_bytes;
            }
            if wal_bytes >= config.threshold_bytes && prev_wal_bytes < config.threshold_bytes {
                threshold_crossings += 1;
            }
            if prev_wal_bytes >= config.threshold_bytes && wal_bytes < prev_wal_bytes {
                checkpoint_drops += 1;
            }
            prev_wal_bytes = wal_bytes;
        }

        let total_elapsed = total_started.elapsed();
        let final_wal_bytes = wal_file_bytes(&db_path);
        drop(state);
        owner.wait().await;

        latencies_us.sort_unstable();
        let p50 = quantile_us(&latencies_us, 50, 100);
        let p95 = quantile_us(&latencies_us, 95, 100);
        let p99 = quantile_us(&latencies_us, 99, 100);
        let p999 = quantile_us(&latencies_us, 999, 1000);
        let max_us = *latencies_us.last().unwrap_or(&0);
        let commits_per_sec = config.commits as f64 / total_elapsed.as_secs_f64().max(1e-9);

        assert!(
            peak_wal_bytes >= config.threshold_bytes,
            "benchmark must cross wal_checkpoint_after ({} bytes), peaked at {} bytes",
            config.threshold_bytes,
            peak_wal_bytes
        );

        json!({
            "benchmark": "wal-checkpoint-tail",
            "commits": config.commits,
            "payload_bytes": config.payload_bytes,
            "threshold_bytes": config.threshold_bytes,
            "peak_wal_bytes": peak_wal_bytes,
            "final_wal_bytes": final_wal_bytes,
            "threshold_crossings": threshold_crossings,
            "checkpoint_drops": checkpoint_drops,
            "total_ms": total_elapsed.as_secs_f64() * 1_000.0,
            "commits_per_sec": commits_per_sec,
            "latency_us": {
                "p50": p50,
                "p95": p95,
                "p99": p99,
                "p999": p999,
                "max": max_us,
            }
        })
    });

    println!("{summary}");
}
