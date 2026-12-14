//! Pure, cross-platform parsers, rusage tree aggregation, and capability
//! policies for the macOS [`crate::HostBackend`] (#4154).
//!
//! Compiled and unit-tested on every OS so macOS capability gating and probe
//! parsing are always verified even on Linux and Windows CI hosts.

use std::collections::{BTreeMap, BTreeSet};

use crate::platform::accumulate_ram_gb_seconds;
use crate::types::{
    CoreIsolationMode, CpuUsage, HostCapabilities, HostError, MemorySample, Metric, MissingReason,
    OptionalCapabilities, OptionalCapabilityState, PageCacheMode, ProcessTreeUsage, ThermalState,
};

/// One process's `proc_pid_rusage` (`rusage_info_v4`) counters converted to
/// nanoseconds and simultaneous physical footprint bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MacOsRusageSample {
    /// Cumulative user CPU time in nanoseconds.
    pub user_ns: u64,
    /// Cumulative system CPU time in nanoseconds.
    pub system_ns: u64,
    /// Current simultaneous physical memory footprint (`ri_phys_footprint`) in bytes.
    pub phys_footprint_bytes: u64,
}

/// Converts Mach absolute time ticks to nanoseconds using `(numerator, denominator)`
/// from `mach_timebase_info`.
pub fn mach_ticks_to_ns(ticks: u64, numerator: u32, denominator: u32) -> u64 {
    if denominator == 0 {
        return ticks;
    }
    let scaled = u128::from(ticks)
        .saturating_mul(u128::from(numerator))
        .checked_div(u128::from(denominator))
        .unwrap_or(0);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

/// Walks recursive descendants starting at `root` using a caller-supplied
/// direct-child resolver (such as `proc_listchildpids`), preventing cycles.
pub fn collect_tree_descendants<F>(root: u32, mut direct_children: F) -> Vec<u32>
where
    F: FnMut(u32) -> Vec<u32>,
{
    let mut visited = BTreeSet::new();
    let mut stack = vec![root];
    let mut out = Vec::new();
    while let Some(pid) = stack.pop() {
        if visited.insert(pid) {
            out.push(pid);
            stack.extend(direct_children(pid));
        }
    }
    out
}

/// Aggregates monotonic per-PID `rusage_info_v4` CPU counters across the
/// process tree and sums simultaneous `ri_phys_footprint` across `live_pids`
/// (never summing per-child lifetime maxima).
///
/// Returns `(total_cpu, simultaneous_live_phys_footprint_bytes)`.
#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond CPU totals stay well below 2^52 precision threshold"
)]
pub fn aggregate_tree_rusage(
    per_pid: &BTreeMap<u32, MacOsRusageSample>,
    live_pids: &[u32],
) -> (CpuUsage, u64) {
    let mut total_user_ns = 0u64;
    let mut total_system_ns = 0u64;
    for sample in per_pid.values() {
        total_user_ns = total_user_ns.saturating_add(sample.user_ns);
        total_system_ns = total_system_ns.saturating_add(sample.system_ns);
    }
    let simultaneous_live_footprint: u64 = live_pids
        .iter()
        .filter_map(|pid| per_pid.get(pid))
        .map(|s| s.phys_footprint_bytes)
        .fold(0u64, u64::saturating_add);

    let cpu = CpuUsage {
        user_seconds: total_user_ns as f64 / 1_000_000_000.0,
        system_seconds: total_system_ns as f64 / 1_000_000_000.0,
    };
    (cpu, simultaneous_live_footprint)
}

/// Cross-platform accumulator for macOS whole-tree CPU and simultaneous
/// `ri_phys_footprint` memory sampling.
#[derive(Clone, Debug, Default)]
pub struct MacOsTreeAccumulator {
    per_pid: BTreeMap<u32, MacOsRusageSample>,
    peak_footprint_bytes: u64,
    ram_gb_seconds: f64,
    memory_samples: u64,
    max_processes: u32,
}

impl MacOsTreeAccumulator {
    /// Records one simultaneous sample across `live_pids`.
    pub fn record_sample(
        &mut self,
        live_pids: &[u32],
        samples: &[(u32, MacOsRusageSample)],
        dt: f64,
    ) {
        for &(pid, sample) in samples {
            self.per_pid
                .entry(pid)
                .and_modify(|prev| {
                    prev.user_ns = prev.user_ns.max(sample.user_ns);
                    prev.system_ns = prev.system_ns.max(sample.system_ns);
                    prev.phys_footprint_bytes = sample.phys_footprint_bytes;
                })
                .or_insert(sample);
        }
        self.max_processes = self
            .max_processes
            .max(u32::try_from(live_pids.len()).unwrap_or(u32::MAX));

        let (_, simultaneous_fp) = aggregate_tree_rusage(&self.per_pid, live_pids);
        if simultaneous_fp > 0 {
            self.peak_footprint_bytes = self.peak_footprint_bytes.max(simultaneous_fp);
            self.ram_gb_seconds += accumulate_ram_gb_seconds(simultaneous_fp, dt);
            self.memory_samples = self.memory_samples.saturating_add(1);
        }
    }

    /// Finalizes tagged [`ProcessTreeUsage`] using peak simultaneous
    /// `ri_phys_footprint` (never summed lifetime maxima).
    #[must_use]
    pub fn into_usage(self, wall_seconds: f64) -> ProcessTreeUsage {
        let (cpu_raw, _) = aggregate_tree_rusage(&self.per_pid, &[]);
        let cpu = if self.per_pid.is_empty() {
            Metric::Missing(MissingReason::ProcessExitedBeforeSample {})
        } else {
            Metric::Measured(cpu_raw)
        };
        let phys_footprint_bytes = if self.memory_samples > 0 {
            Metric::Measured(self.peak_footprint_bytes)
        } else {
            Metric::Missing(MissingReason::NoSamplesCollected {})
        };
        let peak_memory_bytes = phys_footprint_bytes.clone();
        let ram_gb_seconds = if self.memory_samples > 0 {
            Metric::Measured(self.ram_gb_seconds)
        } else {
            Metric::Missing(MissingReason::NoSamplesCollected {})
        };
        ProcessTreeUsage {
            cpu,
            peak_memory_bytes,
            ram_gb_seconds,
            memory_samples: self.memory_samples,
            memory_sample: MemorySample {
                sum_pss_bytes: Metric::Unsupported,
                sum_uss_bytes: Metric::Unsupported,
                rss_anon_bytes: Metric::Unsupported,
                cgroup_working_set_bytes: Metric::Unsupported,
                cgroup_peak_bytes: Metric::Unsupported,
                phys_footprint_bytes,
                private_working_set_bytes: Metric::Unsupported,
                max_rss_bytes: Metric::NotApplicable,
                idle_memory_bytes: Metric::NotApplicable,
            },
            processes_observed: self.max_processes.max(1),
            wall_seconds,
        }
    }
}

/// Maps XNU `kern.memorystatus_vm_pressure_level` (`1` = normal, `2` = warn,
/// `4` = critical) into `(estimated_available_percent, memory_pressure_critical)`.
pub const fn parse_vm_pressure_level(level: Option<i32>) -> (Option<f64>, bool) {
    match level {
        Some(1) => (Some(60.0), false),
        Some(2) => (Some(20.0), false),
        Some(4) => (Some(5.0), true),
        _ => (None, false),
    }
}

/// Maps `machdep.xcpm.cpu_thermal_level` (0..=100) to [`ThermalState`].
pub const fn classify_xcpm_thermal_level(level: Option<i32>) -> ThermalState {
    match level {
        None => ThermalState::Unknown,
        Some(v) if v >= 80 => ThermalState::Critical,
        Some(v) if v >= 50 => ThermalState::Serious,
        Some(v) if v >= 20 => ThermalState::Fair,
        Some(_) => ThermalState::Nominal,
    }
}

/// Parses `pmset -g therm` output (`CPU_Speed_Limit = <pct>`) into [`ThermalState`].
pub fn parse_pmset_therm(raw: &str) -> ThermalState {
    let limit = raw.lines().find_map(|line| {
        let rest = line.split("CPU_Speed_Limit").nth(1)?;
        rest.split('=')
            .nth(1)?
            .split_whitespace()
            .next()?
            .parse::<u32>()
            .ok()
    });
    match limit {
        None => ThermalState::Unknown,
        Some(pct) if pct >= 100 => ThermalState::Nominal,
        Some(pct) if pct >= 85 => ThermalState::Fair,
        Some(pct) if pct >= 60 => ThermalState::Serious,
        Some(_) => ThermalState::Critical,
    }
}

/// Parses the final sample line of `iostat -c 2 -w 1` (`... us sy id`) for CPU
/// idle percentage and disk transfer activity.
pub fn parse_iostat_sample(raw: &str) -> (Option<f64>, Option<f64>) {
    let Some(last) = raw.lines().rev().find(|line| {
        line.split_whitespace()
            .all(|tok| tok.parse::<f64>().is_ok())
            && !line.trim().is_empty()
    }) else {
        return (None, None);
    };
    let nums: Vec<f64> = last
        .split_whitespace()
        .filter_map(|tok| tok.parse::<f64>().ok())
        .collect();
    // Standard macOS `iostat -c 2` ends with: `us sy id 1m 5m 15m` (last 6 numbers),
    // with `id` at `len - 4`, and disk MB/s at column 2 when at least 9 columns exist.
    let cpu_idle = if nums.len() >= 6 {
        Some(nums[nums.len() - 4].clamp(0.0, 100.0))
    } else {
        None
    };
    // Approximate disk busy from disk MB/s throughput (conservative linear map: 500 MB/s => 100%).
    let disk_busy = if nums.len() >= 9 {
        let mb_per_sec = nums[2].max(0.0);
        Some(((mb_per_sec / 500.0) * 100.0).clamp(0.0, 100.0))
    } else {
        None
    };
    (cpu_idle, disk_busy)
}

/// Declares macOS [`HostCapabilities`], honestly disclosing `best_effort_qos`
/// (XNU does not expose hard core pinning on Apple Silicon) and marking
/// executable page-cache eviction and kernel `tc netem` unsupported without elevation.
pub fn macos_capabilities(
    valgrind: OptionalCapabilityState,
    samply: OptionalCapabilityState,
) -> HostCapabilities {
    HostCapabilities {
        os: "macos".to_owned(),
        core_isolation: CoreIsolationMode::BestEffortQos,
        can_evict_executable_page_cache: false,
        can_use_tc_netem: false,
        supports_uncached_data_reads: true,
        optional: OptionalCapabilities {
            perf_event_paranoid: OptionalCapabilityState::Unavailable {
                reason: "Linux perf_event_paranoid is not present on macOS".to_owned(),
            },
            cgroup_v2: OptionalCapabilityState::Unavailable {
                reason: "Linux cgroup v2 is not present on macOS".to_owned(),
            },
            tc_netem: OptionalCapabilityState::Unavailable {
                reason:
                    "Linux tc netem is not present on macOS; use Proving ground user-space shaper"
                        .to_owned(),
            },
            valgrind,
            samply,
        },
    }
}

/// Enforces fail-closed page-cache capability gating on macOS.
///
/// # Errors
///
/// Returns [`HostError::UnsupportedOnOs`] when [`PageCacheMode::Cold`] is
/// demanded because macOS cannot evict executable pages without elevation.
pub fn validate_macos_page_cache(mode: PageCacheMode) -> Result<(), HostError> {
    if mode == PageCacheMode::Cold {
        return Err(HostError::UnsupportedOnOs {
            capability: "--page-cache cold".to_owned(),
            os: "macos".to_owned(),
            detail: "macOS cannot evict executable pages without elevation (`purge`); pass `--page-cache warm` explicitly (uncached data reads remain available via `F_NOCACHE`)".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::gate::validate_capabilities;
    use crate::platform::macos::parse::{
        MacOsRusageSample, MacOsTreeAccumulator, aggregate_tree_rusage,
        classify_xcpm_thermal_level, collect_tree_descendants, mach_ticks_to_ns,
        macos_capabilities, parse_iostat_sample, parse_pmset_therm, parse_vm_pressure_level,
        validate_macos_page_cache,
    };
    use crate::types::{
        CoreIsolationMode, HostFailureStatus, Metric, NetworkShaperMode, OptionalCapabilityState,
        PageCacheMode, ThermalState,
    };

    #[test]
    fn macos_capabilities_disclose_best_effort_qos_and_fail_closed_on_strict_flags() {
        let caps = macos_capabilities(
            OptionalCapabilityState::Unavailable {
                reason: "not supported on Apple Silicon".to_owned(),
            },
            OptionalCapabilityState::Available {
                detail: "samply 0.13.1".to_owned(),
            },
        );
        assert_eq!(caps.os, "macos");
        assert_eq!(caps.core_isolation, CoreIsolationMode::BestEffortQos);
        assert!(!caps.can_evict_executable_page_cache);
        assert!(!caps.can_use_tc_netem);
        assert!(caps.supports_uncached_data_reads);

        let cold = validate_macos_page_cache(PageCacheMode::Cold)
            .expect_err("cold page cache must fail closed on macOS");
        assert_eq!(
            cold.failure_status(),
            Some(HostFailureStatus::UnsupportedOnOs)
        );
        validate_macos_page_cache(PageCacheMode::Warm).expect("warm mode succeeds");

        let netem =
            validate_capabilities(&caps, PageCacheMode::Warm, NetworkShaperMode::KernelTcNetem)
                .expect_err("tc netem must fail closed on macOS");
        assert_eq!(
            netem.failure_status(),
            Some(HostFailureStatus::UnsupportedOnOs)
        );
        validate_capabilities(
            &caps,
            PageCacheMode::Warm,
            NetworkShaperMode::ProvingGroundUserSpace,
        )
        .expect("warm + user-space shaper proceeds cleanly on macOS");
    }

    #[test]
    fn aggregates_whole_tree_rusage_and_parses_macos_probes() {
        // Apple Silicon mach_timebase_info is typically 125/3 ns/tick.
        assert_eq!(mach_ticks_to_ns(24_000_000, 125, 3), 1_000_000_000);

        let per_pid = BTreeMap::from([
            (
                100u32,
                MacOsRusageSample {
                    user_ns: 400_000_000,
                    system_ns: 100_000_000,
                    phys_footprint_bytes: 8 * 1024 * 1024,
                },
            ),
            (
                101u32,
                MacOsRusageSample {
                    user_ns: 600_000_000,
                    system_ns: 200_000_000,
                    phys_footprint_bytes: 16 * 1024 * 1024,
                },
            ),
        ]);
        let (cpu, current_fp) = aggregate_tree_rusage(&per_pid, &[100, 101]);
        assert!((cpu.user_seconds - 1.0).abs() < 1e-9);
        assert!((cpu.system_seconds - 0.3).abs() < 1e-9);
        assert_eq!(current_fp, 24 * 1024 * 1024);

        assert_eq!(parse_vm_pressure_level(Some(1)), (Some(60.0), false));
        assert_eq!(parse_vm_pressure_level(Some(4)), (Some(5.0), true));
        assert_eq!(classify_xcpm_thermal_level(Some(0)), ThermalState::Nominal);
        assert_eq!(classify_xcpm_thermal_level(Some(65)), ThermalState::Serious);
        assert_eq!(
            classify_xcpm_thermal_level(Some(90)),
            ThermalState::Critical
        );

        let pmset = "Note: No thermal warning level has been recorded\nCPU_Scheduler_Limit = 100\nCPU_Available_CPUs = 16\nCPU_Speed_Limit = 100\n";
        assert_eq!(parse_pmset_therm(pmset), ThermalState::Nominal);
        assert_eq!(
            parse_pmset_therm("CPU_Speed_Limit = 55\n"),
            ThermalState::Critical
        );

        let iostat = "              disk0               cpu    load average\n    KB/t  tps  MB/s  us sy id   1m   5m   15m\n   16.00   10  0.16   5  2 93  1.50 1.40 1.30\n   16.00    2  5.00   2  1 97  1.45 1.40 1.30\n";
        let (idle, disk_busy) = parse_iostat_sample(iostat);
        assert_eq!(idle, Some(97.0));
        assert!((disk_busy.expect("disk busy") - 1.0).abs() < 1e-9);
    }

    #[test]
    fn macos_tree_accumulator_sums_simultaneous_descendants_not_sequential_lifetime_maxima() {
        const MIB: u64 = 1024 * 1024;
        // Recursive parent (100) -> child (101) -> grandchild (102) live simultaneously.
        let t1_pids = collect_tree_descendants(100, |pid| match pid {
            100 => vec![101],
            101 => vec![102],
            _ => Vec::new(),
        });
        assert_eq!(t1_pids, vec![100, 101, 102]);

        let mut acc = MacOsTreeAccumulator::default();
        acc.record_sample(
            &t1_pids,
            &[
                (
                    100,
                    MacOsRusageSample {
                        user_ns: 100_000_000,
                        system_ns: 10_000_000,
                        phys_footprint_bytes: 10 * MIB,
                    },
                ),
                (
                    101,
                    MacOsRusageSample {
                        user_ns: 200_000_000,
                        system_ns: 20_000_000,
                        phys_footprint_bytes: 20 * MIB,
                    },
                ),
                (
                    102,
                    MacOsRusageSample {
                        user_ns: 300_000_000,
                        system_ns: 30_000_000,
                        phys_footprint_bytes: 30 * MIB,
                    },
                ),
            ],
            0.025,
        );

        // Next sample: 101 & 102 exited; new child 103 runs with 25 MiB alongside parent 100 (10 MiB).
        let t2_pids = collect_tree_descendants(100, |pid| match pid {
            100 => vec![103],
            _ => Vec::new(),
        });
        assert_eq!(t2_pids, vec![100, 103]);
        acc.record_sample(
            &t2_pids,
            &[
                (
                    100,
                    MacOsRusageSample {
                        user_ns: 150_000_000,
                        system_ns: 15_000_000,
                        phys_footprint_bytes: 10 * MIB,
                    },
                ),
                (
                    103,
                    MacOsRusageSample {
                        user_ns: 250_000_000,
                        system_ns: 25_000_000,
                        phys_footprint_bytes: 25 * MIB,
                    },
                ),
            ],
            0.025,
        );

        let usage = acc.into_usage(0.05);
        // Peak simultaneous footprint is 10 + 20 + 30 = 60 MiB (never 10 + 20 + 30 + 25 = 85 MiB).
        assert_eq!(usage.peak_memory_bytes, Metric::Measured(60 * MIB));
        assert_eq!(
            usage.memory_sample.phys_footprint_bytes,
            Metric::Measured(60 * MIB)
        );
        assert_eq!(usage.memory_sample.max_rss_bytes, Metric::NotApplicable);
        assert_eq!(usage.memory_sample.sum_pss_bytes, Metric::Unsupported);
        assert_eq!(usage.processes_observed, 3);
        let cpu = usage.cpu.copied_value().expect("measured cpu");
        assert!((cpu.user_seconds - 0.90).abs() < 1e-9);
        assert!((cpu.system_seconds - 0.09).abs() < 1e-9);
    }
}
