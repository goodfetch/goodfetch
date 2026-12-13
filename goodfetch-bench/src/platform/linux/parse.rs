//! Pure, cross-platform parsers for Linux `/proc`, `/sys`, and `cgroup v2`
//! files (#4153). Compiled and unit-tested on every OS.

use crate::types::{CpuUsage, MemorySample, Metric, MissingReason, ThermalState};

/// Parsed Linux `cgroup v2` `cpu.stat` accounting values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CgroupCpuStat {
    /// Total CPU usage in microseconds (`usage_usec`).
    pub usage_usec: u64,
    /// User-space CPU time in microseconds (`user_usec`).
    pub user_usec: u64,
    /// Kernel/system CPU time in microseconds (`system_usec`).
    pub system_usec: u64,
}

impl CgroupCpuStat {
    /// Converts microsecond counters into [`CpuUsage`] seconds.
    #[expect(
        clippy::cast_precision_loss,
        reason = "CPU microseconds stay well below 2^52 precision threshold"
    )]
    pub fn to_cpu_usage(self) -> CpuUsage {
        CpuUsage {
            user_seconds: self.user_usec as f64 / 1_000_000.0,
            system_seconds: self.system_usec as f64 / 1_000_000.0,
        }
    }
}

/// Parses Linux `cgroup v2` `cpu.stat` content.
pub fn parse_cpu_stat(raw: &str) -> CgroupCpuStat {
    let mut stat = CgroupCpuStat::default();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(val)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(parsed) = val.parse::<u64>() else {
            continue;
        };
        match key {
            "usage_usec" => stat.usage_usec = parsed,
            "user_usec" => stat.user_usec = parsed,
            "system_usec" => stat.system_usec = parsed,
            _ => {}
        }
    }
    stat
}

/// Parses the `some avg10=<pct>` value from `/proc/pressure/{cpu,memory,io}`.
pub fn parse_psi_some_avg10(raw: &str) -> Option<f64> {
    raw.lines().find_map(|line| {
        let rest = line.strip_prefix("some ")?;
        rest.split_whitespace().find_map(|token| {
            token
                .strip_prefix("avg10=")
                .and_then(|value| value.parse::<f64>().ok())
        })
    })
}

/// Parses `/proc/<pid>/smaps_rollup` into `sum_pss_bytes`, `sum_uss_bytes`
/// (`Private_Clean + Private_Dirty`), and `rss_anon_bytes` (`Anonymous`) in bytes.
pub fn parse_smaps_rollup(raw: &str) -> MemorySample {
    let mut pss_kib = None;
    let mut private_clean_kib = 0u64;
    let mut private_dirty_kib = 0u64;
    let mut saw_private = false;
    let mut anon_kib = None;

    for line in raw.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(kib) = rest
            .split_whitespace()
            .next()
            .and_then(|val| val.parse::<u64>().ok())
        else {
            continue;
        };
        match key.trim() {
            "Pss" => pss_kib = Some(kib),
            "Private_Clean" => {
                private_clean_kib = kib;
                saw_private = true;
            }
            "Private_Dirty" => {
                private_dirty_kib = kib;
                saw_private = true;
            }
            "Anonymous" => anon_kib = Some(kib),
            _ => {}
        }
    }

    let missing_field = |field: &str| {
        Metric::Missing(MissingReason::SourceUnavailable {
            detail: format!("`{field}` absent from smaps_rollup"),
        })
    };

    MemorySample {
        sum_pss_bytes: pss_kib.map_or_else(
            || missing_field("Pss"),
            |k| Metric::Measured(k.saturating_mul(1024)),
        ),
        sum_uss_bytes: if saw_private {
            Metric::Measured(
                private_clean_kib
                    .saturating_add(private_dirty_kib)
                    .saturating_mul(1024),
            )
        } else {
            missing_field("Private_Clean/Private_Dirty")
        },
        rss_anon_bytes: anon_kib.map_or_else(
            || missing_field("Anonymous"),
            |k| Metric::Measured(k.saturating_mul(1024)),
        ),
        cgroup_working_set_bytes: Metric::NotApplicable,
        cgroup_peak_bytes: Metric::NotApplicable,
        phys_footprint_bytes: Metric::Unsupported,
        private_working_set_bytes: Metric::Unsupported,
        max_rss_bytes: Metric::NotApplicable,
        idle_memory_bytes: Metric::NotApplicable,
    }
}

/// Parses `/proc/meminfo` and returns `(MemTotal bytes, available percent)`.
#[expect(
    clippy::cast_precision_loss,
    reason = "memory KiB values stay well below 2^52 precision threshold"
)]
pub fn parse_meminfo(raw: &str) -> (Option<u64>, Option<f64>) {
    let mut total_kib = None;
    let mut avail_kib = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest
                .split_whitespace()
                .next()
                .and_then(|val| val.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kib = rest
                .split_whitespace()
                .next()
                .and_then(|val| val.parse::<u64>().ok());
        }
    }
    let total_bytes = total_kib.map(|k| k.saturating_mul(1024));
    let avail_pct = match (total_kib, avail_kib) {
        (Some(total), Some(avail)) if total > 0 => Some((avail as f64 / total as f64) * 100.0),
        _ => None,
    };
    (total_bytes, avail_pct)
}

/// Parsed aggregate CPU tick counters from `/proc/stat`'s first `cpu ` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcStatCpuTicks {
    /// Idle + iowait ticks.
    pub idle_ticks: u64,
    /// Total ticks across all states.
    pub total_ticks: u64,
}

/// Parses the aggregate `cpu ` line from `/proc/stat`.
pub fn parse_proc_stat_cpu(raw: &str) -> Option<ProcStatCpuTicks> {
    let line = raw.lines().find(|line| line.starts_with("cpu "))?;
    parse_cpu_tick_line(line)
}

/// Parses per-core `cpu<N>` lines from `/proc/stat` into a map keyed by logical core ID.
pub fn parse_proc_stat_per_cpu(raw: &str) -> std::collections::BTreeMap<u32, ProcStatCpuTicks> {
    let mut cores = std::collections::BTreeMap::new();
    for line in raw.lines() {
        let Some(token) = line.split_whitespace().next() else {
            continue;
        };
        let Some(suffix) = token.strip_prefix("cpu") else {
            continue;
        };
        if suffix.is_empty() {
            continue;
        }
        if let Ok(core_id) = suffix.parse::<u32>()
            && let Some(ticks) = parse_cpu_tick_line(line)
        {
            cores.insert(core_id, ticks);
        }
    }
    cores
}

fn parse_cpu_tick_line(line: &str) -> Option<ProcStatCpuTicks> {
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse::<u64>().ok())
        .collect();
    if values.len() < 4 {
        return None;
    }
    let idle = values[3].saturating_add(values.get(4).copied().unwrap_or(0));
    let total: u64 = values.iter().copied().sum();
    Some(ProcStatCpuTicks {
        idle_ticks: idle,
        total_ticks: total,
    })
}

/// Computes CPU idle percentage between two `/proc/stat` snapshots.
#[expect(
    clippy::cast_precision_loss,
    reason = "CPU tick deltas over a short sample window fit comfortably inside f64"
)]
pub fn compute_cpu_idle_percent(before: ProcStatCpuTicks, after: ProcStatCpuTicks) -> Option<f64> {
    let total_delta = after.total_ticks.saturating_sub(before.total_ticks);
    if total_delta == 0 {
        return None;
    }
    let idle_delta = after.idle_ticks.saturating_sub(before.idle_ticks);
    Some((idle_delta as f64 / total_delta as f64) * 100.0)
}

/// Computes aggregate CPU idle percentage strictly across `reserved_cores` from
/// two per-CPU `/proc/stat` snapshots.
#[expect(
    clippy::cast_precision_loss,
    reason = "CPU tick deltas over a short sample window fit comfortably inside f64"
)]
pub fn compute_reserved_cores_idle_percent(
    before: &std::collections::BTreeMap<u32, ProcStatCpuTicks>,
    after: &std::collections::BTreeMap<u32, ProcStatCpuTicks>,
    reserved_cores: &[u32],
) -> Option<f64> {
    let mut idle_delta = 0u64;
    let mut total_delta = 0u64;
    for &core in reserved_cores {
        if let (Some(b), Some(a)) = (before.get(&core), after.get(&core)) {
            idle_delta = idle_delta.saturating_add(a.idle_ticks.saturating_sub(b.idle_ticks));
            total_delta = total_delta.saturating_add(a.total_ticks.saturating_sub(b.total_ticks));
        }
    }
    if total_delta == 0 {
        return None;
    }
    Some((idle_delta as f64 / total_delta as f64) * 100.0)
}

/// Parses per-device cumulative I/O milliseconds from `/proc/diskstats`,
/// skipping virtual `loop*` and `ram*` devices.
pub fn parse_diskstats_io_ms(raw: &str) -> std::collections::BTreeMap<String, u64> {
    let mut devices = std::collections::BTreeMap::new();
    for line in raw.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 13 {
            let dev = fields[2];
            if dev.starts_with("loop") || dev.starts_with("ram") {
                continue;
            }
            if let Ok(io_ms) = fields[12].parse::<u64>() {
                devices.insert(dev.to_owned(), io_ms);
            }
        }
    }
    devices
}

/// Computes peak disk busy percentage across all block devices present in both
/// `/proc/diskstats` snapshots over `elapsed_ms`.
#[expect(
    clippy::cast_precision_loss,
    reason = "short-window per-device disk I/O millisecond deltas fit cleanly in f64"
)]
pub fn compute_disk_busy_percent(
    before: &std::collections::BTreeMap<String, u64>,
    after: &std::collections::BTreeMap<String, u64>,
    elapsed_ms: f64,
) -> Option<f64> {
    if !elapsed_ms.is_finite() || elapsed_ms <= 0.0 {
        return None;
    }
    let mut max_delta: Option<u64> = None;
    for (dev, &after_ms) in after {
        if let Some(&before_ms) = before.get(dev) {
            let delta = after_ms.saturating_sub(before_ms);
            max_delta = Some(max_delta.map_or(delta, |prev| prev.max(delta)));
        }
    }
    max_delta.map(|delta| ((delta as f64 / elapsed_ms) * 100.0).clamp(0.0, 100.0))
}

/// Parsed `(utime, stime, cutime, cstime)` clock ticks from `/proc/<pid>/stat`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcPidCpuTicks {
    /// User-mode ticks for this process.
    pub utime: u64,
    /// Kernel-mode ticks for this process.
    pub stime: u64,
    /// User-mode ticks of waited-for children.
    pub cutime: u64,
    /// Kernel-mode ticks of waited-for children.
    pub cstime: u64,
}

/// Parses `(utime, stime, cutime, cstime)` ticks from `/proc/<pid>/stat`,
/// handling process names containing spaces or parentheses.
pub fn parse_proc_pid_stat_cpu_ticks(raw: &str) -> Option<ProcPidCpuTicks> {
    let (_, rest) = raw.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.len() < 15 {
        return None;
    }
    Some(ProcPidCpuTicks {
        utime: fields[11].parse().ok()?,
        stime: fields[12].parse().ok()?,
        cutime: fields[13].parse().ok()?,
        cstime: fields[14].parse().ok()?,
    })
}

/// Maps Linux thermal zone temperature in millidegrees Celsius to [`ThermalState`].
pub fn classify_thermal_millicelsius(max_millic: Option<i64>) -> ThermalState {
    match max_millic {
        None => ThermalState::Unknown,
        Some(t) if t >= 95_000 => ThermalState::Critical,
        Some(t) if t >= 85_000 => ThermalState::Serious,
        Some(t) if t >= 75_000 => ThermalState::Fair,
        Some(_) => ThermalState::Nominal,
    }
}

/// Formats core IDs into systemd `AllowedCPUs=` syntax (comma-separated list).
pub fn format_allowed_cpus(cores: &[u32]) -> String {
    cores
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Parses a Linux `cgroup v2` relative path (`0::<relpath>`) from `/proc/<pid>/cgroup`.
pub fn parse_cgroup_v2_path(raw: &str) -> Option<String> {
    raw.lines()
        .find_map(|line| line.strip_prefix("0::").map(str::trim))
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use crate::platform::accumulate_ram_gb_seconds;
    use crate::platform::linux::parse::{
        CgroupCpuStat, ProcPidCpuTicks, ProcStatCpuTicks, classify_thermal_millicelsius,
        compute_cpu_idle_percent, compute_disk_busy_percent, compute_reserved_cores_idle_percent,
        format_allowed_cpus, parse_cgroup_v2_path, parse_cpu_stat, parse_diskstats_io_ms,
        parse_meminfo, parse_proc_pid_stat_cpu_ticks, parse_proc_stat_cpu, parse_proc_stat_per_cpu,
        parse_psi_some_avg10, parse_smaps_rollup,
    };
    use crate::types::Metric;
    use crate::types::ThermalState;

    #[test]
    fn parses_linux_cgroup_cpu_stat_and_converts_to_seconds() {
        let raw = "usage_usec 1500000\nuser_usec 1200000\nsystem_usec 300000\n";
        let stat = parse_cpu_stat(raw);
        assert_eq!(
            stat,
            CgroupCpuStat {
                usage_usec: 1_500_000,
                user_usec: 1_200_000,
                system_usec: 300_000,
            }
        );
        let usage = stat.to_cpu_usage();
        assert!((usage.user_seconds - 1.2).abs() < 1e-9);
        assert!((usage.system_seconds - 0.3).abs() < 1e-9);
        assert!((usage.total_seconds() - 1.5).abs() < 1e-9);
    }

    #[test]
    fn parses_psi_smaps_meminfo_and_proc_stat() {
        let psi = "some avg10=1.25 avg60=0.50 avg300=0.10 total=999\nfull avg10=0.00\n";
        assert_eq!(parse_psi_some_avg10(psi), Some(1.25));

        let smaps = "Rss: 20480 kB\nPss: 16384 kB\nPrivate_Clean: 1024 kB\nPrivate_Dirty: 12288 kB\nAnonymous: 12288 kB\n";
        let mem = parse_smaps_rollup(smaps);
        assert_eq!(mem.sum_pss_bytes, Metric::Measured(16_384 * 1024));
        assert_eq!(mem.sum_uss_bytes, Metric::Measured(13_312 * 1024));
        assert_eq!(mem.rss_anon_bytes, Metric::Measured(12_288 * 1024));
        assert_eq!(mem.phys_footprint_bytes, Metric::Unsupported);
        assert_eq!(mem.max_rss_bytes, Metric::NotApplicable);

        let meminfo =
            "MemTotal:       1000000 kB\nMemFree:         200000 kB\nMemAvailable:    750000 kB\n";
        let (total, avail) = parse_meminfo(meminfo);
        assert_eq!(total, Some(1_000_000 * 1024));
        assert!((avail.expect("avail pct") - 75.0).abs() < 1e-9);

        let before = parse_proc_stat_cpu("cpu  100 0 50 850 0 0 0 0\n").expect("before");
        let after = parse_proc_stat_cpu("cpu  110 0 50 940 0 0 0 0\n").expect("after");
        assert_eq!(
            before,
            ProcStatCpuTicks {
                idle_ticks: 850,
                total_ticks: 1000
            }
        );
        let idle = compute_cpu_idle_percent(before, after).expect("idle pct");
        assert!((idle - 90.0).abs() < 1e-9);
    }

    #[test]
    fn classifies_thermal_and_formats_cgroup_helpers() {
        assert_eq!(classify_thermal_millicelsius(None), ThermalState::Unknown);
        assert_eq!(
            classify_thermal_millicelsius(Some(55_000)),
            ThermalState::Nominal
        );
        assert_eq!(
            classify_thermal_millicelsius(Some(88_000)),
            ThermalState::Serious
        );
        assert_eq!(
            classify_thermal_millicelsius(Some(97_000)),
            ThermalState::Critical
        );
        assert_eq!(format_allowed_cpus(&[4, 5, 6, 7]), "4,5,6,7");
        assert_eq!(
            parse_cgroup_v2_path("0::/user.slice/app.slice/test.scope\n"),
            Some("/user.slice/app.slice/test.scope".to_owned())
        );
        assert!((accumulate_ram_gb_seconds(500_000_000, 2.0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn computes_per_core_reserved_idle_independently_of_other_cores() {
        let before = parse_proc_stat_per_cpu(
            "cpu  200 0 0 800 0 0 0 0\ncpu0 100 0 0 100 0 0 0 0\ncpu1 100 0 0 100 0 0 0 0\ncpu2 0 0 0 300 0 0 0 0\ncpu3 0 0 0 300 0 0 0 0\n",
        );
        // Cores 0-1 are 100% saturated; reserved cores 2-3 are 100% idle.
        let after = parse_proc_stat_per_cpu(
            "cpu  400 0 0 1000 0 0 0 0\ncpu0 200 0 0 100 0 0 0 0\ncpu1 200 0 0 100 0 0 0 0\ncpu2 0 0 0 400 0 0 0 0\ncpu3 0 0 0 400 0 0 0 0\n",
        );
        let reserved_idle = compute_reserved_cores_idle_percent(&before, &after, &[2, 3])
            .expect("reserved cores idle");
        assert!((reserved_idle - 100.0).abs() < 1e-9);

        let busy_idle =
            compute_reserved_cores_idle_percent(&before, &after, &[0, 1]).expect("busy cores idle");
        assert!(busy_idle.abs() < 1e-9);
    }

    #[test]
    fn computes_per_device_disk_busy_delta_for_secondary_volume() {
        // Primary disk sda has huge lifetime io_ms (500_000) and is idle.
        // Secondary volume sdb has lower lifetime io_ms (1_000) and is 100% saturated over 50ms.
        let before = parse_diskstats_io_ms(
            "   8       0 sda 1 0 2 3 4 5 6 7 0 500000 500000\n   8      16 sdb 1 0 2 3 4 5 6 7 0 1000 1000\n   7       0 loop0 0 0 0 0 0 0 0 0 0 999999 999999\n",
        );
        let after = parse_diskstats_io_ms(
            "   8       0 sda 1 0 2 3 4 5 6 7 0 500000 500000\n   8      16 sdb 1 0 2 3 4 5 6 7 0 1050 1050\n   7       0 loop0 0 0 0 0 0 0 0 0 0 999999 999999\n",
        );
        let busy = compute_disk_busy_percent(&before, &after, 50.0).expect("disk busy");
        assert!(
            (busy - 100.0).abs() < 1e-9,
            "secondary disk saturation must not be masked by idle high-lifetime primary disk, got {busy}"
        );
    }

    #[test]
    fn parses_proc_pid_stat_cpu_ticks_with_parentheses_in_comm() {
        let stat = "12345 (worker (1) helper) R 100 100 100 0 -1 4194304 10 0 0 0 42 17 5 3 20 0 1 0 999 1024 10\n";
        assert_eq!(
            parse_proc_pid_stat_cpu_ticks(stat),
            Some(ProcPidCpuTicks {
                utime: 42,
                stime: 17,
                cutime: 5,
                cstime: 3,
            })
        );
    }
}
