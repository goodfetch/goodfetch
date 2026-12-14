//! Sync-vs-async telemetry collection: external process-tree CPU/off-CPU
//! attribution, stable Tokio `RuntimeMetrics` snapshots (ADR 0134, without
//! `tokio-console`), and `CountedWork` snapshot serialization (spec #4142).

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};

use crate::schema::{TokioRuntimeMetrics, WallMetrics};
use crate::types::{Metric, MissingReason, ProcessTreeUsage};

/// Point-in-time snapshot of stable Tokio [`tokio::runtime::RuntimeMetrics`]
/// taken before and after executing an async microbenchmark brick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokioMetricsSnapshot {
    num_workers: usize,
    worker_busy_duration_ns: u64,
    worker_park_count: u64,
    global_queue_depth: usize,
    blocking_queue_depth: Option<usize>,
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
            // Stable Tokio 1.53 gates `blocking_queue_depth` behind `tokio_unstable`;
            // bricks that instrument blocking-pool queuing set this field directly.
            blocking_queue_depth: None,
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
    let cpu_user_ns = usage.cpu.clone().map(|cpu| seconds_to_ns(cpu.user_seconds));
    let cpu_sys_ns = usage
        .cpu
        .clone()
        .map(|cpu| seconds_to_ns(cpu.system_seconds));
    let cpu_total_ns = usage.cpu.clone().map(|cpu| {
        seconds_to_ns(cpu.user_seconds).saturating_add(seconds_to_ns(cpu.system_seconds))
    });
    // Aggregate process-tree CPU time across multiple threads cannot be
    // subtracted from wall time to derive off-CPU blocking time without
    // per-thread kernel scheduler instrumentation (#4697).
    let off_cpu_ns = Metric::Missing(MissingReason::NotInstrumented {});
    let on_cpu_share = cpu_total_ns
        .clone()
        .map(|total| (total as f64 / wall_ns as f64).max(0.0));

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
        memory_sample: usage.memory_sample,
        processes_observed: usage.processes_observed,
        tokio_runtime,
        profile_artifact: None,
        vpmu: None,
    }
}

/// Extracts all non-zero rows from an instrumented [`CountedWork`] handle as a
/// deterministic sorted map wrapped in [`Metric::Measured`].
///
/// An instrumented brick whose counters are all zero returns
/// `Metric::Measured(BTreeMap::new())`, distinct from [`unmeasured_counted_work`].
#[must_use]
pub fn snapshot_counted_work(work: &CountedWork) -> Metric<BTreeMap<String, u64>> {
    let mut map = BTreeMap::new();
    for row in Row::ALL {
        let count = work.read(row);
        if count > 0 {
            map.insert(row.name().to_owned(), count);
        }
    }
    Metric::Measured(map)
}

/// Returns the explicit unmeasured [`Metric`] status for bricks that are not
/// instrumented with [`CountedWork`].
#[must_use]
pub const fn unmeasured_counted_work() -> Metric<BTreeMap<String, u64>> {
    Metric::Missing(MissingReason::NotInstrumented {})
}

/// Merges multiple [`CountedWork`] metric maps while preserving coverage status.
#[must_use]
pub fn merge_counted_work(
    samples: impl IntoIterator<Item = Metric<BTreeMap<String, u64>>>,
) -> Metric<BTreeMap<String, u64>> {
    let mut merged: BTreeMap<String, u64> = BTreeMap::new();
    let mut saw_present = false;
    let mut partial_reasons: Vec<String> = Vec::new();
    let mut first_absent: Option<Metric<BTreeMap<String, u64>>> = None;

    for sample in samples {
        match sample {
            Metric::Measured(map) => {
                saw_present = true;
                for (k, v) in map {
                    *merged.entry(k).or_insert(0) += v;
                }
            }
            Metric::Partial { value, reason } => {
                saw_present = true;
                partial_reasons.push(reason);
                for (k, v) in value {
                    *merged.entry(k).or_insert(0) += v;
                }
            }
            absent => {
                partial_reasons.push(format!("sub-run counted_work {}", absent.status_label()));
                if first_absent.is_none() {
                    first_absent = Some(absent);
                }
            }
        }
    }

    if !saw_present {
        return first_absent.unwrap_or_else(unmeasured_counted_work);
    }
    if partial_reasons.is_empty() {
        Metric::Measured(merged)
    } else {
        Metric::Partial {
            value: merged,
            reason: partial_reasons.join("; "),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::types::{CpuUsage, MemorySample};

    use super::*;

    #[test]
    fn wall_metrics_distinguish_cpu_bound_from_off_cpu_waiting() {
        let cpu_bound = build_wall_metrics(
            ProcessTreeUsage {
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: 0.19,
                    system_seconds: 0.005,
                }),
                peak_memory_bytes: Metric::Measured(16 * 1024 * 1024),
                ram_gb_seconds: Metric::Measured(0.003),
                memory_samples: 4,
                memory_sample: MemorySample::not_applicable(),
                processes_observed: 1,
                wall_seconds: 0.20,
            },
            None,
        );
        assert!(cpu_bound.on_cpu_share.copied_value().expect("measured") > 0.95);
        assert_eq!(
            cpu_bound.off_cpu_ns,
            Metric::Missing(MissingReason::NotInstrumented {})
        );

        let async_wait = build_wall_metrics(
            ProcessTreeUsage {
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: 0.004,
                    system_seconds: 0.002,
                }),
                peak_memory_bytes: Metric::Measured(16 * 1024 * 1024),
                ram_gb_seconds: Metric::Measured(0.004),
                memory_samples: 5,
                memory_sample: MemorySample::not_applicable(),
                processes_observed: 1,
                wall_seconds: 0.25,
            },
            None,
        );
        assert!(async_wait.on_cpu_share.copied_value().expect("measured") < 0.05);
        assert_eq!(
            async_wait.off_cpu_ns,
            Metric::Missing(MissingReason::NotInstrumented {})
        );
    }

    #[test]
    fn multicore_cpu_accounting_preserves_unclamped_share_and_never_fabricates_off_cpu() {
        let multicore = build_wall_metrics(
            ProcessTreeUsage {
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: 0.72,
                    system_seconds: 0.08,
                }),
                peak_memory_bytes: Metric::Measured(32 * 1024 * 1024),
                ram_gb_seconds: Metric::Measured(0.006),
                memory_samples: 8,
                memory_sample: MemorySample::not_applicable(),
                processes_observed: 1,
                wall_seconds: 0.20,
            },
            None,
        );
        let share = multicore.on_cpu_share.copied_value().expect("measured");
        assert!(
            (share - 4.0).abs() < 1e-6,
            "4 cores of CPU over 0.20s wall must report on_cpu_share == 4.0, got {share}"
        );
        assert_eq!(
            multicore.off_cpu_ns,
            Metric::Missing(MissingReason::NotInstrumented {}),
            "off_cpu_ns must never be fabricated by saturating wall - cpu subtraction"
        );
    }

    #[test]
    fn metric_tagged_states_never_serialize_or_round_trip_as_zero() {
        use crate::types::{MemorySample, Metric, MissingReason};

        let non_value_states: [Metric<u64>; 5] = [
            Metric::Missing(MissingReason::NotInstrumented {}),
            Metric::Missing(MissingReason::NoSamplesCollected {}),
            Metric::Denied,
            Metric::Unsupported,
            Metric::NotApplicable,
        ];
        for state in &non_value_states {
            let json = serde_json::to_string(state).expect("serialize Metric");
            assert!(
                !json.contains(":0") && !json.contains(": 0"),
                "non-value metric {state:?} must never serialize numeric zero: {json}"
            );
            let round_tripped: Metric<u64> =
                serde_json::from_str(&json).expect("deserialize Metric");
            assert_eq!(&round_tripped, state);
            assert_eq!(round_tripped.value(), None);
            assert_ne!(round_tripped, Metric::Measured(0));
        }

        let measured_zero: Metric<u64> = Metric::Measured(0);
        let measured_json = serde_json::to_string(&measured_zero).expect("serialize measured 0");
        assert_eq!(
            serde_json::from_str::<Metric<u64>>(&measured_json).expect("deserialize measured 0"),
            Metric::Measured(0)
        );

        let partial: Metric<u64> = Metric::Partial {
            value: 4096,
            reason: "1 child pid denied".to_owned(),
        };
        let partial_json = serde_json::to_string(&partial).expect("serialize partial");
        assert_eq!(
            serde_json::from_str::<Metric<u64>>(&partial_json).expect("deserialize partial"),
            partial
        );

        let sample = MemorySample {
            sum_pss_bytes: Metric::Measured(10_000),
            sum_uss_bytes: Metric::Measured(8_000),
            rss_anon_bytes: Metric::Measured(6_000),
            cgroup_working_set_bytes: Metric::Measured(12_000),
            cgroup_peak_bytes: Metric::Measured(16_000),
            phys_footprint_bytes: Metric::Unsupported,
            private_working_set_bytes: Metric::Unsupported,
            max_rss_bytes: Metric::NotApplicable,
            idle_memory_bytes: Metric::NotApplicable,
        };
        let sample_json = serde_json::to_string(&sample).expect("serialize MemorySample");
        let parsed_sample: MemorySample =
            serde_json::from_str(&sample_json).expect("deserialize MemorySample");
        assert_eq!(parsed_sample, sample);
        assert_eq!(parsed_sample.sum_pss_bytes.copied_value(), Some(10_000));
        assert_eq!(parsed_sample.max_rss_bytes.copied_value(), None);
    }

    #[test]
    fn unmeasured_counted_work_is_distinct_from_measured_empty_map() {
        use crate::types::{Metric, MissingReason};

        let measured_empty = snapshot_counted_work(&CountedWork::default());
        let unmeasured = unmeasured_counted_work();

        assert_eq!(measured_empty, Metric::Measured(BTreeMap::new()));
        assert_eq!(
            unmeasured,
            Metric::Missing(MissingReason::NotInstrumented {})
        );
        assert_ne!(measured_empty, unmeasured);

        let measured_json = serde_json::to_string(&measured_empty).expect("serialize measured");
        let unmeasured_json = serde_json::to_string(&unmeasured).expect("serialize unmeasured");
        assert_ne!(measured_json, unmeasured_json);
        assert_eq!(
            serde_json::from_str::<Metric<BTreeMap<String, u64>>>(&measured_json)
                .expect("round-trip measured"),
            measured_empty
        );
        assert_eq!(
            serde_json::from_str::<Metric<BTreeMap<String, u64>>>(&unmeasured_json)
                .expect("round-trip unmeasured"),
            unmeasured
        );
    }
}
