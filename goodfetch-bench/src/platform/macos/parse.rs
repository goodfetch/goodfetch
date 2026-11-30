//! Pure, cross-platform parsers, rusage tree aggregation, and capability
//! policies for the macOS [`crate::HostBackend`] (#4154).
//!
//! Compiled and unit-tested on every OS so macOS capability gating and probe
//! parsing are always verified even on Linux and Windows CI hosts.

use std::collections::BTreeMap;

use crate::types::{
    CoreIsolationMode, CpuUsage, HostCapabilities, HostError, OptionalCapabilities,
    OptionalCapabilityState, PageCacheMode, ThermalState,
};

/// One process's `proc_pid_rusage` (`rusage_info_v2`) counters converted to
/// nanoseconds and bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MacOsRusageSample {
    /// Cumulative user CPU time in nanoseconds.
    pub user_ns: u64,
    /// Cumulative system CPU time in nanoseconds.
    pub system_ns: u64,
    /// Current physical memory footprint (`ri_phys_footprint`) in bytes.
    pub phys_footprint_bytes: u64,
    /// Lifetime maximum physical footprint (`ri_lifetime_max_phys_footprint`) in bytes.
    pub lifetime_max_phys_footprint_bytes: u64,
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

/// Aggregates monotonic per-PID `rusage_info_v4` records across an entire
/// process tree (including descendants that exited mid-run).
///
/// Returns `(total_cpu, current_tree_phys_footprint_bytes, summed_lifetime_max_bytes)`.
#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond CPU totals stay well below 2^52 precision threshold"
)]
pub fn aggregate_tree_rusage(
    per_pid: &BTreeMap<u32, MacOsRusageSample>,
    live_pids: &[u32],
) -> (CpuUsage, u64, u64) {
    let mut total_user_ns = 0u64;
    let mut total_system_ns = 0u64;
    let mut lifetime_peak_sum = 0u64;
    for sample in per_pid.values() {
        total_user_ns = total_user_ns.saturating_add(sample.user_ns);
        total_system_ns = total_system_ns.saturating_add(sample.system_ns);
        lifetime_peak_sum =
            lifetime_peak_sum.saturating_add(sample.lifetime_max_phys_footprint_bytes);
    }
    let current_live_footprint: u64 = live_pids
        .iter()
        .filter_map(|pid| per_pid.get(pid))
        .map(|s| s.phys_footprint_bytes)
        .fold(0u64, u64::saturating_add);

    let cpu = CpuUsage {
        user_seconds: total_user_ns as f64 / 1_000_000_000.0,
        system_seconds: total_system_ns as f64 / 1_000_000_000.0,
    };
    (cpu, current_live_footprint, lifetime_peak_sum)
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
        MacOsRusageSample, aggregate_tree_rusage, classify_xcpm_thermal_level, mach_ticks_to_ns,
        macos_capabilities, parse_iostat_sample, parse_pmset_therm, parse_vm_pressure_level,
        validate_macos_page_cache,
    };
    use crate::types::{
        CoreIsolationMode, HostFailureStatus, NetworkShaperMode, OptionalCapabilityState,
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
                    lifetime_max_phys_footprint_bytes: 10 * 1024 * 1024,
                },
            ),
            (
                101u32,
                MacOsRusageSample {
                    user_ns: 600_000_000,
                    system_ns: 200_000_000,
                    phys_footprint_bytes: 16 * 1024 * 1024,
                    lifetime_max_phys_footprint_bytes: 20 * 1024 * 1024,
                },
            ),
        ]);
        let (cpu, current_fp, lifetime_peak) = aggregate_tree_rusage(&per_pid, &[100, 101]);
        assert!((cpu.user_seconds - 1.0).abs() < 1e-9);
        assert!((cpu.system_seconds - 0.3).abs() < 1e-9);
        assert_eq!(current_fp, 24 * 1024 * 1024);
        assert_eq!(lifetime_peak, 30 * 1024 * 1024);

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
}
