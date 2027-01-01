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
        let readings = pids.iter().map(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
                .map(|raw| parse_smaps_rollup(&raw))
        });
        sampling::observe(self, group, readings, dt);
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

mod sampling {
    use std::io;
    use std::path::Path;

    use super::{LinuxSmapsAggregate, LinuxTrialMemory, read_cgroup_working_set_bytes};
    use crate::types::{MemorySample, Metric, MissingReason};

    /// Read the working set first, then account for every live PID in the same interval.
    pub(super) fn observe(
        memory: &mut LinuxTrialMemory,
        group: Option<&Path>,
        readings: impl IntoIterator<Item = io::Result<MemorySample>>,
        dt: f64,
    ) {
        memory.has_cgroup |= group.is_some();
        let working_set = group.map_or(
            Metric::Missing(MissingReason::NoSamplesCollected {}),
            read_cgroup_working_set_bytes,
        );
        memory.working_set.record(working_set, dt);
        let mut agg = LinuxSmapsAggregate::default();
        for reading in readings {
            match reading {
                Ok(sample) => {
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
                    if err.kind() == io::ErrorKind::PermissionDenied {
                        agg.denied_count += 1;
                    } else {
                        agg.missed_count += 1;
                    }
                }
            }
        }
        memory.record_smaps(agg, dt);
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use rstest::rstest;

    use super::*;
    use crate::competitor::LifecycleKind::{Cold, Warm};

    fn finish(
        memory: LinuxTrialMemory,
        lifecycle: LifecycleKind,
        seconds: f64,
    ) -> ProcessTreeUsage {
        memory.into_usage(lifecycle, Metric::Unsupported, 2, seconds)
    }

    fn denied() -> io::Result<MemorySample> {
        Err(io::ErrorKind::PermissionDenied.into())
    }

    fn readable() -> MemorySample {
        MemorySample {
            sum_pss_bytes: Metric::Measured(1_000_000_000),
            sum_uss_bytes: Metric::Measured(800_000_000),
            rss_anon_bytes: Metric::Measured(600_000_000),
            ..MemorySample::default()
        }
    }

    #[test]
    fn a_tree_of_denied_pids_reports_denied_memory() {
        let mut memory = LinuxTrialMemory::default();
        sampling::observe(&mut memory, None, [denied(), denied()], 1.0);
        let usage = finish(memory, Cold, 1.0);
        assert_eq!(usage.memory_sample.sum_pss_bytes, Metric::Denied);
        assert_eq!(usage.ram_gb_seconds, Metric::Denied);
        assert_eq!(usage.memory_samples, 0);
    }

    #[rstest]
    #[case::warm_before_peak(Warm, [denied(), Ok(readable())])]
    #[case::warm_after_peak(Warm, [Ok(readable()), denied()])]
    #[case::cold_before_peak(Cold, [denied(), Ok(readable())])]
    #[case::cold_after_peak(Cold, [Ok(readable()), denied()])]
    fn denied_children_before_or_after_the_highest_pss_keep_the_whole_peak_partial(
        #[case] lifecycle: LifecycleKind,
        #[case] child_readings: [io::Result<MemorySample>; 2],
    ) {
        let mut memory = LinuxTrialMemory::default();
        for child in child_readings {
            sampling::observe(&mut memory, None, [Ok(readable()), child], 1.0);
        }
        let usage = finish(memory, lifecycle, 2.0);
        assert_eq!(usage.memory_samples, 2);
        assert!(matches!(
            usage.memory_sample.sum_pss_bytes,
            Metric::Partial {
                value: 2_000_000_000,
                ..
            }
        ));
        assert!(matches!(
            usage.ram_gb_seconds,
            Metric::Partial { value: 3.0, .. }
        ));
    }

    fn cgroup_usage(lifecycle: LifecycleKind, middle: &str) -> ProcessTreeUsage {
        let scope = tempfile::tempdir().expect("scope");
        let dir = scope.path();
        let current = dir.join("memory.current");
        std::fs::write(dir.join("memory.stat"), "inactive_file 500000000\n").unwrap();
        let mut memory = LinuxTrialMemory::default();
        for value in ["1500000000", middle, "1500000000"] {
            std::fs::write(&current, value).unwrap();
            sampling::observe(
                &mut memory,
                Some(dir),
                [Ok(readable()), Ok(readable())],
                0.5,
            );
        }
        finish(memory, lifecycle, 1.5)
    }

    #[rstest]
    #[case::warm(Warm)]
    #[case::cold(Cold)]
    fn cgroup_cost_uses_the_working_set(#[case] lifecycle: LifecycleKind) {
        let usage = cgroup_usage(lifecycle, "1500000000");
        assert_eq!(usage.memory_samples, 3);
        assert_eq!(usage.ram_gb_seconds, Metric::Measured(1.5));
    }

    #[rstest]
    #[case::warm(Warm)]
    #[case::cold(Cold)]
    fn missing_cgroup_interval_keeps_cost_partial(#[case] lifecycle: LifecycleKind) {
        let usage = cgroup_usage(lifecycle, "");
        assert_eq!(usage.memory_samples, 2);
        assert!(matches!(
            usage.ram_gb_seconds,
            Metric::Partial { value: 1.0, .. }
        ));
    }
}
