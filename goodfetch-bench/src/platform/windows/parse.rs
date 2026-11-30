//! Pure, cross-platform parsers, affinity bitmask builders, and capability
//! policies for the Windows [`crate::HostBackend`] (#4155).
//!
//! Compiled and unit-tested on every OS so Windows capability gating, affinity
//! masks, Job accounting conversions, and probe parsing are always verified.

use crate::types::{
    CoreIsolationMode, CpuUsage, HostCapabilities, HostError, OptionalCapabilities,
    OptionalCapabilityState, PageCacheMode,
};

/// Snapshot of Win32 `GetSystemTimes` 100-nanosecond tick counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemTimesTicks {
    /// System idle time (100 ns ticks).
    pub idle: u64,
    /// System kernel time, which in Win32 includes `idle` (100 ns ticks).
    pub kernel: u64,
    /// System user time (100 ns ticks).
    pub user: u64,
}

/// Converts Win32 `LARGE_INTEGER` 100-nanosecond ticks into seconds.
#[expect(
    clippy::cast_precision_loss,
    reason = "CPU ticks in 100ns units stay well below 2^52 precision threshold"
)]
pub fn ticks_100ns_to_seconds(ticks: i64) -> f64 {
    if ticks <= 0 {
        return 0.0;
    }
    ticks as f64 / 10_000_000.0
}

/// Converts whole-job Win32 `TotalUserTime` and `TotalKernelTime` into [`CpuUsage`].
pub fn job_cpu_usage(user_ticks_100ns: i64, kernel_ticks_100ns: i64) -> CpuUsage {
    CpuUsage {
        user_seconds: ticks_100ns_to_seconds(user_ticks_100ns),
        system_seconds: ticks_100ns_to_seconds(kernel_ticks_100ns),
    }
}

/// Computes host CPU idle percentage between two `GetSystemTimes` readings.
///
/// Win32 `kernel` time includes `idle` time, so total elapsed CPU time is
/// `(kernel_delta + user_delta)`.
#[expect(
    clippy::cast_precision_loss,
    reason = "50ms CPU tick deltas fit cleanly in f64"
)]
pub fn compute_system_cpu_idle_percent(
    before: SystemTimesTicks,
    after: SystemTimesTicks,
) -> Option<f64> {
    let idle_delta = after.idle.saturating_sub(before.idle);
    let kernel_delta = after.kernel.saturating_sub(before.kernel);
    let user_delta = after.user.saturating_sub(before.user);
    let total = kernel_delta.saturating_add(user_delta);
    if total == 0 {
        return None;
    }
    Some(((idle_delta as f64 / total as f64) * 100.0).clamp(0.0, 100.0))
}

/// Evaluates Windows memory commit pressure from `MEMORYSTATUSEX` fields.
///
/// Returns `(available_commit_percent, memory_pressure_critical)`.
#[expect(
    clippy::cast_precision_loss,
    reason = "commit bytes ratios stay well within f64 precision"
)]
pub fn evaluate_windows_memory_commit(
    memory_load_pct: u32,
    total_page_file: u64,
    avail_page_file: u64,
) -> (Option<f64>, bool) {
    let avail_pct = if total_page_file > 0 {
        Some(((avail_page_file as f64 / total_page_file as f64) * 100.0).clamp(0.0, 100.0))
    } else {
        None
    };
    let critical = memory_load_pct >= 92 || avail_pct.is_some_and(|pct| pct < 10.0);
    (avail_pct, critical)
}

/// Builds a Win32 hard core affinity bitmask from logical core indices.
///
/// Returns `None` if `cores` is empty or contains no bit representable in
/// `usize`.
pub fn build_affinity_mask(cores: &[u32]) -> Option<usize> {
    let mut mask = 0usize;
    for &core in cores {
        if core < usize::BITS {
            mask |= 1usize << core;
        }
    }
    (mask != 0).then_some(mask)
}

/// Parses `typeperf "\LogicalDisk(_Total)\% Idle Time" -sc 1` output and
/// returns disk busy percentage (`100.0 - idle_percent`).
pub fn parse_typeperf_disk_busy(raw: &str) -> Option<f64> {
    // Data row looks like: `"11/30/2026 02:35:01.123","98.451200"`
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('"') {
            continue;
        }
        let mut parts = trimmed.split(',');
        let Some(first) = parts.next() else {
            continue;
        };
        let Some(second) = parts.next() else {
            continue;
        };
        // Skip header row (`"(PDH-CSV 4.0)","\\HOST\LogicalDisk(_Total)\% Idle Time"`).
        if first.contains("PDH-CSV") {
            continue;
        }
        if let Ok(idle_pct) = second.trim().trim_matches('"').parse::<f64>()
            && idle_pct.is_finite()
        {
            return Some((100.0 - idle_pct).clamp(0.0, 100.0));
        }
    }
    None
}

/// Declares Windows [`HostCapabilities`], recording hard core affinity masks
/// (`windows_hard_affinity`) and fail-closed page-cache / netem flags.
pub fn windows_capabilities(
    elevated_standby_purge: bool,
    samply: OptionalCapabilityState,
) -> HostCapabilities {
    HostCapabilities {
        os: "windows".to_owned(),
        core_isolation: CoreIsolationMode::WindowsHardAffinity,
        can_evict_executable_page_cache: elevated_standby_purge,
        can_use_tc_netem: false,
        supports_uncached_data_reads: true,
        optional: OptionalCapabilities {
            perf_event_paranoid: OptionalCapabilityState::Unavailable {
                reason: "Linux perf_event_paranoid is not present on Windows".to_owned(),
            },
            cgroup_v2: OptionalCapabilityState::Unavailable {
                reason: "Linux cgroup v2 is not present on Windows; using Win32 Job Objects"
                    .to_owned(),
            },
            tc_netem: OptionalCapabilityState::Unavailable {
                reason:
                    "Linux tc netem is not present on Windows; use Proving ground user-space shaper"
                        .to_owned(),
            },
            valgrind: OptionalCapabilityState::Unavailable {
                reason: "Valgrind does not support Windows".to_owned(),
            },
            samply,
        },
    }
}

/// Enforces fail-closed page-cache capability gating on Windows.
///
/// # Errors
///
/// Returns [`HostError::UnsupportedOnOs`] when [`PageCacheMode::Cold`] is
/// demanded without elevation to purge standby executable pages.
pub fn validate_windows_page_cache(
    mode: PageCacheMode,
    elevated_standby_purge: bool,
) -> Result<(), HostError> {
    if mode == PageCacheMode::Cold && !elevated_standby_purge {
        return Err(HostError::UnsupportedOnOs {
            capability: "--page-cache cold".to_owned(),
            os: "windows".to_owned(),
            detail: "purging standby executable pages on Windows requires elevation (`SeProfileSingleProcessPrivilege`); pass `--page-cache warm` explicitly".to_owned(),
        });
    }
    Ok(())
}

/// Quotes a single Windows command-line argument following MSVC `CommandLineToArgvW` rules.
pub fn quote_windows_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty() || arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"'));
    if !needs_quotes {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..=(backslashes * 2) {
                    out.push('\\');
                }
                backslashes = 0;
                out.push('"');
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Formats a Windows `CreateProcessW` command line from `program` and `args`.
pub fn build_windows_command_line(program: &str, args: &[String]) -> String {
    let mut line = quote_windows_arg(program);
    for arg in args {
        line.push(' ');
        line.push_str(&quote_windows_arg(arg));
    }
    line
}

/// Parses the 3-line combined `powershell` host metadata output
/// (`cpu_model`, `os_version`, `hardware`), applying sensible fallbacks.
pub fn parse_windows_host_metadata(raw: Option<&str>) -> (String, String, String) {
    let mut lines = raw
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let cpu_model = lines
        .next()
        .map_or_else(|| "Windows CPU".to_owned(), str::to_owned);
    let os_version = lines
        .next()
        .map_or_else(|| "Windows".to_owned(), str::to_owned);
    let hardware = lines
        .next()
        .map_or_else(|| cpu_model.clone(), str::to_owned);
    (cpu_model, os_version, hardware)
}

#[cfg(test)]
mod tests {
    use crate::gate::validate_capabilities;
    use crate::platform::windows::parse::{
        SystemTimesTicks, build_affinity_mask, build_windows_command_line,
        compute_system_cpu_idle_percent, evaluate_windows_memory_commit, job_cpu_usage,
        parse_typeperf_disk_busy, parse_windows_host_metadata, quote_windows_arg,
        validate_windows_page_cache, windows_capabilities,
    };
    use crate::types::{
        CoreIsolationMode, HostFailureStatus, NetworkShaperMode, OptionalCapabilityState,
        PageCacheMode,
    };

    #[test]
    fn windows_capabilities_record_hard_affinity_and_fail_closed_without_elevation() {
        let caps = windows_capabilities(
            false,
            OptionalCapabilityState::Unavailable {
                reason: "not installed".to_owned(),
            },
        );
        assert_eq!(caps.os, "windows");
        assert_eq!(caps.core_isolation, CoreIsolationMode::WindowsHardAffinity);
        assert!(!caps.can_evict_executable_page_cache);
        assert!(!caps.can_use_tc_netem);

        let cold = validate_windows_page_cache(PageCacheMode::Cold, false)
            .expect_err("cold page cache must fail closed without elevation");
        assert_eq!(
            cold.failure_status(),
            Some(HostFailureStatus::UnsupportedOnOs)
        );
        validate_windows_page_cache(PageCacheMode::Warm, false).expect("warm mode succeeds");

        let netem =
            validate_capabilities(&caps, PageCacheMode::Warm, NetworkShaperMode::KernelTcNetem)
                .expect_err("tc netem must fail closed on Windows");
        assert_eq!(
            netem.failure_status(),
            Some(HostFailureStatus::UnsupportedOnOs)
        );
        validate_capabilities(
            &caps,
            PageCacheMode::Warm,
            NetworkShaperMode::ProvingGroundUserSpace,
        )
        .expect("warm + user-space shaper proceeds cleanly on Windows");
    }

    #[test]
    fn builds_affinity_masks_and_parses_windows_accounting_and_probes() {
        assert_eq!(build_affinity_mask(&[]), None);
        assert_eq!(build_affinity_mask(&[0, 2, 3]), Some(0b1101));

        let cpu = job_cpu_usage(12_500_000, 2_500_000);
        assert!((cpu.user_seconds - 1.25).abs() < 1e-9);
        assert!((cpu.system_seconds - 0.25).abs() < 1e-9);

        let before = SystemTimesTicks {
            idle: 1_000,
            kernel: 1_200,
            user: 300,
        };
        let after = SystemTimesTicks {
            idle: 1_900,
            kernel: 2_150,
            user: 350,
        };
        // total delta = (950 + 50) = 1000; idle delta = 900 => 90% idle.
        let idle = compute_system_cpu_idle_percent(before, after).expect("idle pct");
        assert!((idle - 90.0).abs() < 1e-9);

        let (avail, crit) = evaluate_windows_memory_commit(40, 1000, 600);
        assert!((avail.expect("avail") - 60.0).abs() < 1e-9);
        assert!(!crit);
        let (_, crit_high) = evaluate_windows_memory_commit(95, 1000, 50);
        assert!(crit_high);

        let csv = "\"(PDH-CSV 4.0)\",\"\\\\HOST\\LogicalDisk(_Total)\\% Idle Time\"\n\"11/30/2026 02:35:01.123\",\"94.250000\"\n";
        let busy = parse_typeperf_disk_busy(csv).expect("disk busy");
        assert!((busy - 5.75).abs() < 1e-9);

        assert_eq!(quote_windows_arg("simple"), "simple");
        assert_eq!(quote_windows_arg(r#"a "b" c\"#), r#""a \"b\" c\\""#);
        assert_eq!(
            build_windows_command_line(r"C:\My Bench\tool.exe", &["--flag".to_owned()]),
            r#""C:\My Bench\tool.exe" --flag"#
        );

        let (cpu_m, os_v, hw) = parse_windows_host_metadata(Some(
            "AMD Ryzen 9 7950X\nMicrosoft Windows 11 Pro 10.0.26100\nWorkstation X1\n",
        ));
        assert_eq!(cpu_m, "AMD Ryzen 9 7950X");
        assert_eq!(os_v, "Microsoft Windows 11 Pro 10.0.26100");
        assert_eq!(hw, "Workstation X1");
    }
}
