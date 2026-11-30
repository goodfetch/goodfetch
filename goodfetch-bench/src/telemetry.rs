//! Sync-vs-async telemetry collection: external process-tree CPU/off-CPU
//! attribution, stable Tokio `RuntimeMetrics` snapshots (ADR 0134, without
//! `tokio-console`), and `CountedWork` snapshot serialization (spec #4142).

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};

use crate::schema::{TokioRuntimeMetrics, WallMetrics};
use crate::types::ProcessTreeUsage;

/// Point-in-time snapshot of stable Tokio [`tokio::runtime::RuntimeMetrics`]
/// taken before and after executing an async microbenchmark brick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokioMetricsSnapshot {
    num_workers: usize,
    worker_busy_duration_ns: u64,
    worker_park_count: u64,
    global_queue_depth: usize,
    blocking_queue_depth: usize,
    num_alive_tasks: usize,
}

impl TokioMetricsSnapshot {
    /// Captures stable Tokio runtime metrics from `handle` without requiring
    /// `tokio_unstable` or `tokio-console`.
    #[must_use]
    pub fn capture(handle: &tokio::runtime::Handle) -> Self {
        let metrics = handle.metrics();
        let num_workers = metrics.num_workers();
        let mut worker_busy_duration_ns = 0u64;
        let mut worker_park_count = 0u64;
        for worker in 0..num_workers {
            let busy = u64::try_from(metrics.worker_total_busy_duration(worker).as_nanos())
                .unwrap_or(u64::MAX);
            worker_busy_duration_ns = worker_busy_duration_ns.saturating_add(busy);
            worker_park_count = worker_park_count.saturating_add(metrics.worker_park_count(worker));
        }
        Self {
            num_workers,
            worker_busy_duration_ns,
            worker_park_count,
            global_queue_depth: metrics.global_queue_depth(),
            // `RuntimeMetrics::blocking_queue_depth` requires `tokio_unstable`; bricks that
            // exercise blocking-pool hand-offs record observed peak queue depth explicitly via
            // `with_blocking_queue_depth`.
            blocking_queue_depth: 0,
            num_alive_tasks: metrics.num_alive_tasks(),
        }
    }

    /// Computes the elapsed [`TokioRuntimeMetrics`] delta between `self` (before)
    /// and `after`.
    #[must_use]
    pub fn delta_to(self, after: Self) -> TokioRuntimeMetrics {
        TokioRuntimeMetrics {
            num_workers: after.num_workers,
            worker_busy_duration_ns: after
                .worker_busy_duration_ns
                .saturating_sub(self.worker_busy_duration_ns),
            worker_park_count: after
                .worker_park_count
                .saturating_sub(self.worker_park_count),
            global_queue_depth: after.global_queue_depth,
            blocking_queue_depth: after.blocking_queue_depth,
            num_alive_tasks: after.num_alive_tasks,
        }
    }
}

/// Converts a non-negative seconds measurement into nanoseconds safely.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "seconds are clamped to non-negative finite values before converting to integer nanoseconds"
)]
pub fn seconds_to_ns(seconds: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    let nanos = (seconds * 1_000_000_000.0).round();
    if nanos >= u64::MAX as f64 {
        u64::MAX
    } else {
        nanos as u64
    }
}

/// Builds [`WallMetrics`] from external [`ProcessTreeUsage`] and optional
/// worker-reported [`TokioRuntimeMetrics`].
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "wall and CPU nanosecond durations stay well below 2^52 for microbenchmark ratios"
)]
pub fn build_wall_metrics(
    usage: ProcessTreeUsage,
    tokio_runtime: Option<TokioRuntimeMetrics>,
) -> WallMetrics {
    let wall_ns = seconds_to_ns(usage.wall_seconds).max(1);
    let cpu_user_ns = seconds_to_ns(usage.cpu.user_seconds);
    let cpu_sys_ns = seconds_to_ns(usage.cpu.system_seconds);
    let cpu_total_ns = cpu_user_ns.saturating_add(cpu_sys_ns);
    let off_cpu_ns = wall_ns.saturating_sub(cpu_total_ns);
    let on_cpu_share = (cpu_total_ns as f64 / wall_ns as f64).clamp(0.0, 1.0);

    WallMetrics {
        wall_ns,
        cpu_user_ns,
        cpu_sys_ns,
        cpu_total_ns,
        off_cpu_ns,
        on_cpu_share,
        memory_peak_bytes: usage.peak_memory_bytes,
        ram_gb_seconds: usage.ram_gb_seconds,
        memory_samples: usage.memory_samples,
        memory_breakdown: usage.memory_breakdown,
        processes_observed: usage.processes_observed,
        tokio_runtime,
        profile_artifact: None,
    }
}

/// Extracts all non-zero rows from a [`CountedWork`] handle as a deterministic
/// sorted map keyed by each row's Quality register name.
#[must_use]
pub fn snapshot_counted_work(work: &CountedWork) -> BTreeMap<String, u64> {
    let mut map = BTreeMap::new();
    for row in Row::ALL {
        let count = work.read(row);
        if count > 0 {
            map.insert(row.name().to_owned(), count);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use crate::types::{CpuUsage, MemoryBreakdown};

    use super::*;

    #[test]
    fn wall_metrics_distinguish_cpu_bound_from_off_cpu_waiting() {
        let cpu_bound = build_wall_metrics(
            ProcessTreeUsage {
                cpu: CpuUsage {
                    user_seconds: 0.19,
                    system_seconds: 0.005,
                },
                peak_memory_bytes: 16 * 1024 * 1024,
                ram_gb_seconds: 0.003,
                memory_samples: 4,
                memory_breakdown: MemoryBreakdown::default(),
                processes_observed: 1,
                wall_seconds: 0.20,
            },
            None,
        );
        assert!(cpu_bound.on_cpu_share > 0.95);
        assert!(cpu_bound.off_cpu_ns < 10_000_000);

        let async_wait = build_wall_metrics(
            ProcessTreeUsage {
                cpu: CpuUsage {
                    user_seconds: 0.004,
                    system_seconds: 0.002,
                },
                peak_memory_bytes: 16 * 1024 * 1024,
                ram_gb_seconds: 0.004,
                memory_samples: 5,
                memory_breakdown: MemoryBreakdown::default(),
                processes_observed: 1,
                wall_seconds: 0.25,
            },
            None,
        );
        assert!(async_wait.on_cpu_share < 0.05);
        assert!(async_wait.off_cpu_ns > (async_wait.wall_ns * 8) / 10);
    }
}
