//! Both adapter lifecycles use the same whole-tree snapshots. A gap in
//! smaps affects the PSS peak independently of cgroup working-set coverage.

use std::path::Path;

use super::parse::parse_smaps_rollup;
use super::{
    LinuxSmapsAggregate, compute_cgroup_working_set_bytes, parse_cgroup_memory_stat_inactive_file,
};
use crate::competitor::LifecycleKind;
use crate::platform::memory::SampledMemory;
use crate::types::{CpuUsage, MemorySample, Metric, MissingReason, ProcessTreeUsage};

#[derive(Default)]
pub(crate) struct LinuxTrialMemory {
    has_cgroup: bool,
    working_set: SampledMemory,
    cgroup_peak: Option<u64>,
    pss: SampledMemory,
    peak_uss: u64,
    peak_anon: u64,
    fallback_reason: Option<String>,
}

impl LinuxTrialMemory {
    pub(crate) fn proc_fallback(reason: String) -> Self {
        Self {
            fallback_reason: Some(reason),
            ..Self::default()
        }
    }

    pub(crate) fn sample_cgroup_peak(&mut self, group: &Path) {
        self.has_cgroup = true;
        if let Some(peak) = read_cgroup_memory_peak_bytes(group) {
            self.cgroup_peak = Some(self.cgroup_peak.map_or(peak, |prev| prev.max(peak)));
        }
    }

    pub(crate) fn sample(&mut self, group: Option<&Path>, pids: &[u32], dt: f64) {
        self.has_cgroup |= group.is_some();
        let working_set = group.map_or(
            Metric::Missing(MissingReason::NoSamplesCollected {}),
            read_cgroup_working_set_bytes,
        );
        self.working_set.record(working_set, dt);
        self.record_smaps(sample_pids_smaps(pids), dt);
    }

    fn record_smaps(&mut self, tree: LinuxSmapsAggregate, dt: f64) {
        let pss = if tree.saw_any {
            if tree.total_pss_bytes >= self.pss.peak().copied_value().unwrap_or_default() {
                self.peak_uss = tree.total_uss_bytes;
                self.peak_anon = tree.total_anon_bytes;
            }
            if let Some(reason) = &self.fallback_reason {
                Metric::partial(tree.total_pss_bytes, reason)
            } else if tree.denied_count > 0 || tree.missed_count > 0 {
                Metric::partial(
                    tree.total_pss_bytes,
                    format!(
                        "smaps_rollup incomplete ({} denied, {} unavailable)",
                        tree.denied_count, tree.missed_count
                    ),
                )
            } else {
                Metric::Measured(tree.total_pss_bytes)
            }
        } else if tree.denied_count > 0 {
            Metric::Denied
        } else {
            Metric::Missing(MissingReason::ProcessExitedBeforeSample {})
        };
        self.pss.record(pss, dt);
    }

    /// Charge the fractional final interval up to the kernel exit timestamp,
    /// never post-exit cleanup or a failed warm reply.
    pub(super) fn include_until_exit(&mut self, wall_seconds: f64) {
        self.working_set.include_until_exit(wall_seconds);
        self.pss.include_until_exit(wall_seconds);
    }

    pub(crate) fn into_usage(
        self,
        lifecycle: LifecycleKind,
        cpu: Metric<CpuUsage>,
        max_processes: u32,
        wall_seconds: f64,
    ) -> ProcessTreeUsage {
        let pss = self.pss.peak();
        let memory = if self.has_cgroup {
            &self.working_set
        } else {
            &self.pss
        };
        let cgroup_peak = if self.has_cgroup {
            self.cgroup_peak.map_or(
                Metric::Missing(MissingReason::NoSamplesCollected {}),
                Metric::Measured,
            )
        } else {
            Metric::Unsupported
        };
        // A warm cgroup can include earlier jobs. Its lifetime peak is not
        // a per-job fallback. Cold jobs own a dedicated scope.
        let peak_memory_bytes = if lifecycle == LifecycleKind::Cold && cgroup_peak.is_measured() {
            cgroup_peak.clone()
        } else {
            memory.peak()
        };
        ProcessTreeUsage {
            cpu,
            peak_memory_bytes,
            ram_gb_seconds: memory.ram_gb_seconds(wall_seconds),
            memory_samples: memory.samples,
            memory_sample: MemorySample {
                sum_uss_bytes: pss.clone().map(|_| self.peak_uss),
                rss_anon_bytes: pss.clone().map(|_| self.peak_anon),
                sum_pss_bytes: pss,
                cgroup_working_set_bytes: if self.has_cgroup {
                    self.working_set.peak()
                } else {
                    Metric::Unsupported
                },
                cgroup_peak_bytes: cgroup_peak,
                phys_footprint_bytes: Metric::Unsupported,
                private_working_set_bytes: Metric::Unsupported,
                max_rss_bytes: Metric::NotApplicable,
                idle_memory_bytes: Metric::NotApplicable,
            },
            processes_observed: max_processes.max(1),
            wall_seconds,
        }
    }
}

fn read_cgroup_working_set_bytes(cg: &Path) -> Metric<u64> {
    let Some(current) = std::fs::read_to_string(cg.join("memory.current"))
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
    else {
        return Metric::Missing(MissingReason::NoSamplesCollected {});
    };
    let inactive = std::fs::read_to_string(cg.join("memory.stat"))
        .ok()
        .and_then(|raw| parse_cgroup_memory_stat_inactive_file(&raw));
    let bytes = compute_cgroup_working_set_bytes(current, inactive);
    if inactive.is_some() {
        Metric::Measured(bytes)
    } else {
        Metric::partial(bytes, "memory.stat missing inactive_file")
    }
}

fn read_cgroup_memory_peak_bytes(cg: &Path) -> Option<u64> {
    std::fs::read_to_string(cg.join("memory.peak"))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn sample_pids_smaps(pids: &[u32]) -> LinuxSmapsAggregate {
    let mut agg = LinuxSmapsAggregate::default();
    for &pid in pids {
        match std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
            Ok(raw) => {
                let sample = parse_smaps_rollup(&raw);
                if !sample.sum_pss_bytes.is_measured()
                    || !sample.sum_uss_bytes.is_measured()
                    || !sample.rss_anon_bytes.is_measured()
                {
                    agg.missed_count += 1;
                }
                if let Some(pss) = sample.sum_pss_bytes.copied_value() {
                    agg.total_pss_bytes = agg.total_pss_bytes.saturating_add(pss);
                    agg.saw_any = true;
                }
                if let Some(uss) = sample.sum_uss_bytes.copied_value() {
                    agg.total_uss_bytes = agg.total_uss_bytes.saturating_add(uss);
                }
                if let Some(anon) = sample.rss_anon_bytes.copied_value() {
                    agg.total_anon_bytes = agg.total_anon_bytes.saturating_add(anon);
                }
            }
            Err(err) => {
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    agg.denied_count += 1;
                } else {
                    agg.missed_count += 1;
                }
            }
        }
    }
    agg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finish(
        memory: LinuxTrialMemory,
        lifecycle: LifecycleKind,
        seconds: f64,
    ) -> ProcessTreeUsage {
        memory.into_usage(lifecycle, Metric::Unsupported, 2, seconds)
    }

    #[test]
    fn denied_children_before_or_after_the_highest_pss_keep_the_whole_peak_partial() {
        let complete = LinuxSmapsAggregate {
            total_pss_bytes: 2_000_000_000,
            saw_any: true,
            ..LinuxSmapsAggregate::default()
        };
        let denied_child = LinuxSmapsAggregate {
            total_pss_bytes: 1_000_000_000,
            saw_any: true,
            denied_count: 1,
            ..LinuxSmapsAggregate::default()
        };
        for lifecycle in [LifecycleKind::Warm, LifecycleKind::Cold] {
            for samples in [[denied_child, complete], [complete, denied_child]] {
                let mut memory = LinuxTrialMemory::default();
                for sample in samples {
                    memory.record_smaps(sample, 1.0);
                }
                let usage = finish(memory, lifecycle, 2.0);
                assert!(matches!(
                    usage.memory_sample.sum_pss_bytes,
                    Metric::Partial { value: 2_000_000_000, reason } if reason.contains("denied")
                ));
                assert!(matches!(
                    usage.ram_gb_seconds,
                    Metric::Partial { value: 3.0, .. }
                ));
            }
        }
    }

    #[test]
    fn cold_and_warm_cgroup_cost_use_the_same_working_set_and_gap_policy() {
        let scope = tempfile::tempdir().expect("scope");
        let dir = scope.path();
        let current = dir.join("memory.current");
        let pids = &[std::process::id()];
        std::fs::write(dir.join("memory.stat"), "inactive_file 500000000\n").unwrap();
        for lifecycle in [LifecycleKind::Warm, LifecycleKind::Cold] {
            for gap in [false, true] {
                let mut memory = LinuxTrialMemory::default();
                for value in [
                    "1500000000",
                    if gap { "" } else { "1500000000" },
                    "1500000000",
                ] {
                    std::fs::write(&current, value).unwrap();
                    memory.sample(Some(dir), pids, 0.5);
                }
                let usage = finish(memory, lifecycle, 1.5);
                if gap {
                    assert!(matches!(
                        usage.ram_gb_seconds,
                        Metric::Partial { value: 1.0, .. }
                    ));
                } else {
                    assert_eq!(usage.ram_gb_seconds, Metric::Measured(1.5));
                }
            }
        }
    }
}
