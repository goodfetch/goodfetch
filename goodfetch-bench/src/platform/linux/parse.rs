//! Pure, cross-platform parsers for Linux `/proc`, `/sys`, and `cgroup v2`
//! files (#4153). Compiled and unit-tested on every OS.
//!
//! Size: one concern, the pure cross-platform Linux `/proc`, `/sys`, PSI,
//! cgroup v2, and process-conflict parsers plus their co-located unit tests.

pub use super::proc_metrics::{
    ProcPidCpuTicks, ProcStatSummary, parse_proc_pid_stat_cpu_ticks, parse_proc_stat_summary,
};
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
                .filter(|v| v.is_finite())
        })
    })
}

/// Parsed `some` pressure line from `/proc/pressure/{cpu,io}` or a `cgroup v2`
/// `{cpu,io}.pressure` file (#4743).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PsiSomeMetrics {
    /// 10-second exponential moving average percentage (`avg10=`).
    pub avg10: f64,
    /// Cumulative stall duration in microseconds (`total=`).
    pub total_usec: u64,
}

/// Parses `some avg10=<pct> ... total=<usec>` from a Linux PSI file.
#[must_use]
pub fn parse_psi_some_metrics(raw: &str) -> Option<PsiSomeMetrics> {
    raw.lines().find_map(|line| {
        let rest = line.strip_prefix("some ")?;
        let mut avg10 = None;
        let mut total_usec = None;
        for token in rest.split_whitespace() {
            if let Some(val) = token.strip_prefix("avg10=") {
                avg10 = val.parse::<f64>().ok().filter(|v| v.is_finite());
            } else if let Some(val) = token.strip_prefix("total=") {
                total_usec = val.parse::<u64>().ok();
            }
        }
        Some(PsiSomeMetrics {
            avg10: avg10?,
            total_usec: total_usec?,
        })
    })
}

/// Converts a cumulative PSI `some total=<usec>` delta observed over
/// `elapsed_secs` into a 10-second-window percentage (`delta_usec /
/// (elapsed_secs.max(10.0) * 10_000.0)`), clamped to `[0.0, 100.0]`.
///
/// Sliding baselines refresh every `2.5s` during cold and warm trials so
/// `elapsed_secs` stays `<= 10.0`, converting any unticked `<2s` burst or
/// exited transient external cgroup into an exact 10s-window rate without
/// over-inflating decaying sub-threshold noise (#4743).
#[expect(
    clippy::cast_precision_loss,
    reason = "cgroup PSI stall microsecond deltas fit cleanly inside f64"
)]
#[must_use]
pub fn psi_delta_usec_to_pct(delta_usec: u64, elapsed_secs: f64) -> f64 {
    if delta_usec == 0 || !elapsed_secs.is_finite() || elapsed_secs < 0.0 {
        return 0.0;
    }
    let window_secs = elapsed_secs.max(10.0);
    ((delta_usec as f64) / (window_secs * 10_000.0)).clamp(0.0, 100.0)
}

/// Computes the effective 10-second PSI `avg10` pressure of an external Linux
/// cgroup by combining its kernel-maintained `avg10` EMA with a rate bound from
/// its cumulative `total=<usec>` delta since a previous probe snapshot (#4743).
///
/// Linux updates each cgroup's `avg10` on an independent 2-second timer, so a
/// newly started or freshly spiking external cgroup can still read `avg10=0.00`
/// for up to 2 seconds while `total=<usec>` has already jumped. Computing
/// `psi_delta_usec_to_pct(delta_usec, elapsed_secs)` converts a cumulative
/// stall delta into an exact 10-second-window percentage for short intervals
/// (`elapsed_secs <= 10s`) and an average stall rate over longer intervals
/// without ever inflating steady or decaying sub-threshold activity.
#[must_use]
pub fn effective_external_cgroup_psi_avg10(
    current: PsiSomeMetrics,
    prev_total_usec: Option<u64>,
    elapsed_secs: f64,
) -> f64 {
    let avg10 = if current.avg10.is_finite() {
        current.avg10.clamp(0.0, 100.0)
    } else {
        0.0
    };
    if let Some(prev) = prev_total_usec
        && elapsed_secs.is_finite()
        && elapsed_secs >= 0.0
    {
        let delta_usec = current.total_usec.saturating_sub(prev);
        return avg10.max(psi_delta_usec_to_pct(delta_usec, elapsed_secs));
    }
    avg10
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
    /// Hypervisor CPU steal ticks (column 8 of `/proc/stat`, 0 when absent).
    pub steal_ticks: u64,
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
    let steal = values.get(7).copied().unwrap_or(0);
    let total: u64 = values.iter().copied().sum();
    Some(ProcStatCpuTicks {
        idle_ticks: idle,
        steal_ticks: steal,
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

/// Computes hypervisor CPU steal percentage between two `/proc/stat` snapshots.
#[expect(
    clippy::cast_precision_loss,
    reason = "CPU tick deltas over a trial window fit comfortably inside f64"
)]
pub fn compute_cpu_steal_percent(before: ProcStatCpuTicks, after: ProcStatCpuTicks) -> Option<f64> {
    let total_delta = after.total_ticks.saturating_sub(before.total_ticks);
    if total_delta == 0 {
        return None;
    }
    let steal_delta = after.steal_ticks.saturating_sub(before.steal_ticks);
    Some((steal_delta as f64 / total_delta as f64) * 100.0)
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

/// Computes aggregate hypervisor CPU steal percentage strictly across
/// `reserved_cores` from two per-CPU `/proc/stat` snapshots.
#[expect(
    clippy::cast_precision_loss,
    reason = "CPU tick deltas over a trial window fit comfortably inside f64"
)]
pub fn compute_reserved_cores_steal_percent(
    before: &std::collections::BTreeMap<u32, ProcStatCpuTicks>,
    after: &std::collections::BTreeMap<u32, ProcStatCpuTicks>,
    reserved_cores: &[u32],
) -> Option<f64> {
    let mut steal_delta = 0u64;
    let mut total_delta = 0u64;
    for &core in reserved_cores {
        if let (Some(b), Some(a)) = (before.get(&core), after.get(&core)) {
            steal_delta = steal_delta.saturating_add(a.steal_ticks.saturating_sub(b.steal_ticks));
            total_delta = total_delta.saturating_add(a.total_ticks.saturating_sub(b.total_ticks));
        }
    }
    if total_delta == 0 {
        return None;
    }
    Some((steal_delta as f64 / total_delta as f64) * 100.0)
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

/// Parses NUL-separated `/proc/<pid>/cmdline` bytes into argument strings.
///
/// Empty slices (typical of kernel threads) return an empty vector.
#[must_use]
pub fn parse_proc_cmdline(raw: &[u8]) -> Vec<String> {
    let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut args: Vec<String> = trimmed
        .split(|&b| b == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    while args.last().is_some_and(String::is_empty) {
        args.pop();
    }
    args
}

/// Returns `true` if `segment` is a `goodfetch-bench` or `goodfetch-warm`
/// scope/cgroup name owned by `self_pid`.
#[must_use]
pub fn is_own_goodfetch_scope_segment(segment: &str, self_pid: u32) -> bool {
    let bench_prefix = format!("goodfetch-bench-{self_pid}-");
    let warm_prefix = format!("goodfetch-warm-{self_pid}-");
    segment.starts_with(&bench_prefix) || segment.starts_with(&warm_prefix)
}

/// Returns `true` if `cgroup_path` is equal to or a strict descendant of
/// `parent_cgroup` (ignoring the root cgroup `"/"`).
#[must_use]
pub fn is_same_or_descendant_cgroup(cgroup_path: &str, parent_cgroup: &str) -> bool {
    let parent = parent_cgroup.trim_end_matches('/');
    if parent.is_empty() {
        return false;
    }
    let child = cgroup_path.trim_end_matches('/');
    child == parent
        || child
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Returns `true` when `proc_cgroup` lies inside one of `self_pid`'s own
/// `goodfetch-{bench,warm}-<self_pid>-*` SUT scopes.
///
/// Unlike unconditional `self_cgroup` matching, this never excludes unrelated
/// peer processes sharing a session or service cgroup with the harness (#4743).
#[must_use]
pub fn is_own_goodfetch_scope_path(proc_cgroup: &str, self_pid: u32) -> bool {
    proc_cgroup
        .split('/')
        .any(|segment| is_own_goodfetch_scope_segment(segment, self_pid))
}

/// Exact executable basenames recognized as conflicting host builds, test runs,
/// merge gates, linters, or competing benchmark/profiling tools.
const CONFLICTING_EXACT_BINARIES: &[&str] = &[
    "cargo",
    "cargo-nextest",
    "cargo-clippy",
    "cargo-llvm-cov",
    "cargo-miri",
    "cargo-fuzz",
    "rustc",
    "rustdoc",
    "clippy-driver",
    "miri",
    "cc",
    "c++",
    "cc1",
    "cc1plus",
    "ld",
    "ld.bfd",
    "ld.gold",
    "ld.lld",
    "ld.mold",
    "ld64.lld",
    "lld",
    "mold",
    "gold",
    "gcc",
    "g++",
    "clang",
    "clang++",
    "cmake",
    "ninja",
    "make",
    "meson",
    "merge-pr",
    "xtask",
    "goodfetch-bench",
    "goodfetch-bench-dhat-worker",
    "pytest",
    "vitest",
    "jest",
    "playwright",
    "docusaurus",
    "oxlint",
    "tsc",
    "tsgo",
    "eslint",
    "biome",
    "ruff",
    "mypy",
    "pyright",
    "webpack",
    "vite",
    "esbuild",
    "swc",
    "turbo",
    "valgrind",
    "samply",
    "perf",
    "stress",
    "stress-ng",
    "sysbench",
    "fio",
];

/// Conflicting `just` recipe names (build, test, lint, gate, benchmark, fuzz).
const CONFLICTING_JUST_RECIPES: &[&str] = &[
    "merge",
    "merge-pr",
    "test",
    "test-slice",
    "check",
    "lint",
    "lint-documents",
    "clippy",
    "build",
    "gate",
    "t2",
    "t3-run",
    "fuzz",
    "fuzz-nightly",
    "counts",
    "bench",
    "compare",
    "release-ci",
];

/// Script/module stems recognized when launched via an interpreter (`node`,
/// `python*`, `bash`, `sh`, `npx`, `pnpx`, `bunx`, `uv`, `pnpm`, `npm`, `yarn`).
const CONFLICTING_INTERPRETER_TOOLS: &[&str] = &[
    "cargo",
    "cargo-nextest",
    "merge-pr",
    "xtask",
    "goodfetch-bench",
    "pytest",
    "vitest",
    "jest",
    "playwright",
    "docusaurus",
    "oxlint",
    "tsc",
    "tsgo",
    "eslint",
    "biome",
    "ruff",
    "mypy",
    "pyright",
    "webpack",
    "vite",
    "esbuild",
    "swc",
    "turbo",
    "valgrind",
    "samply",
    "fuzz-nightly",
];

/// Package manager script subcommands (`pnpm test`, `npm run build`, etc.)
/// recognized as conflicting host builds, test runs, linters, or benchmarks.
const CONFLICTING_PACKAGE_SCRIPTS: &[&str] = &[
    "test",
    "build",
    "lint",
    "typecheck",
    "check",
    "bench",
    "e2e",
    "coverage",
];

fn argv_basename(arg: &str) -> &str {
    let base = arg.rsplit('/').next().unwrap_or(arg);
    base.strip_prefix('-').unwrap_or(base)
}

fn strip_script_extension(name: &str) -> &str {
    for ext in [".mjs", ".cjs", ".js", ".ts", ".py", ".sh"] {
        if let Some(stem) = name.strip_suffix(ext)
            && !stem.is_empty()
        {
            return stem;
        }
    }
    name
}

fn is_versioned_suffix(rest: &str) -> bool {
    let mut bytes = rest.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_digit() || b == b'.')
}

fn strip_optional_version_suffix(name: &str) -> &str {
    if let Some((prefix, suffix)) = name.rsplit_once('-')
        && !prefix.is_empty()
        && is_versioned_suffix(suffix)
    {
        return prefix;
    }
    name
}

fn match_exact_binary(name: &str) -> Option<&'static str> {
    if name == "valgrind.bin"
        || name.starts_with("memcheck-")
        || name.starts_with("dhat-")
        || name.starts_with("callgrind-")
        || name.starts_with("cachegrind-")
        || name.starts_with("massif-")
    {
        return Some("valgrind");
    }
    let unversioned = strip_optional_version_suffix(name);
    for (tool, canonical) in [
        ("gcc", "gcc"),
        ("g++", "g++"),
        ("clang", "clang"),
        ("clang++", "clang++"),
        ("cc", "cc"),
        ("c++", "c++"),
        ("ld", "ld"),
        ("ld.lld", "ld.lld"),
        ("ld.bfd", "ld.bfd"),
        ("ld.gold", "ld.gold"),
        ("ld.mold", "ld.mold"),
    ] {
        if unversioned == tool
            || unversioned
                .strip_suffix(tool)
                .is_some_and(|prefix| prefix.ends_with('-'))
        {
            return Some(canonical);
        }
    }
    if matches!(unversioned, "lld" | "rust-lld" | "ld64.lld") {
        return Some(match unversioned {
            "lld" => "lld",
            "rust-lld" => "rust-lld",
            _ => "ld64.lld",
        });
    }
    CONFLICTING_EXACT_BINARIES
        .iter()
        .copied()
        .find(|&candidate| candidate == name)
}

fn first_subcommand_skipping_value_opts<'a>(
    args: &'a [String],
    value_opts: &[&str],
) -> Option<&'a str> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            return args.get(i + 1).map(String::as_str);
        }
        if value_opts.contains(&arg) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(arg);
    }
    None
}

fn is_lsp_server_invocation(tool: &str, tool_args: &[String]) -> bool {
    match tool {
        "tsc" | "tsgo" | "oxlint" => tool_args
            .iter()
            .any(|arg| arg == "--lsp" || arg == "--language-server"),
        "ruff" => {
            // Only `ruff [opts] server` (first positional subcommand), never `ruff check server.py`.
            let first_subcmd = first_subcommand_skipping_value_opts(
                tool_args,
                &[
                    "--config",
                    "--cache-dir",
                    "--line-length",
                    "--target-version",
                ],
            );
            first_subcmd == Some("server")
        }
        "biome" => {
            // Only `biome [opts] lsp-proxy` / `biome [opts] __run_server`, never `biome check ...`.
            let first_subcmd = first_subcommand_skipping_value_opts(
                tool_args,
                &[
                    "--config-path",
                    "--colors",
                    "--log-level",
                    "--log-kind",
                    "--log-prefix-name",
                    "--diagnostic-level",
                    "--max-diagnostics",
                    "--vcs-client-kind",
                    "--vcs-root",
                ],
            );
            matches!(first_subcmd, Some("lsp-proxy" | "__run_server"))
        }
        "pyright" => tool_args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "--lsp" | "--stdio" | "--node-ipc" | "--socket" | "--pipe"
            ) || arg.starts_with("--socket=")
                || arg.starts_with("--pipe=")
        }),
        _ => false,
    }
}

fn classify_sccache_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(
            arg,
            "--start-server"
                | "--stop-server"
                | "--show-stats"
                | "--show-adv-stats"
                | "--zero-stats"
                | "--dist-status"
                | "--dist-auth"
                | "--version"
                | "-V"
                | "--help"
                | "-h"
        ) {
            return None;
        }
        if matches!(arg, "--stats-format" | "--color") {
            i += 2;
            continue;
        }
        if arg.starts_with("--stats-format=") || arg.starts_with("--color=") {
            i += 1;
            continue;
        }
        if arg == "--" {
            i += 1;
            break;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return Some("sccache".to_owned());
    }
    args.get(i).map(|_| "sccache".to_owned())
}

fn match_interpreter_tool_name(candidate_name: &str) -> Option<&'static str> {
    CONFLICTING_INTERPRETER_TOOLS
        .iter()
        .copied()
        .find(|&candidate| candidate == candidate_name)
}

fn match_interpreter_tool(arg: &str) -> Option<&'static str> {
    let base = argv_basename(arg);
    let stem = strip_script_extension(base);
    if let Some(found) = match_interpreter_tool_name(stem) {
        return Some(found);
    }
    // Handle `node .../node_modules/<tool>/cli.js` and scoped
    // `node .../node_modules/@<scope>/<pkg>/...` (e.g. `@playwright/test/cli.js`,
    // `@vitest/runner/index.js`, `@biomejs/biome/bin/biome`).
    let mut after_node_modules = 0u8;
    for segment in arg.split('/') {
        if after_node_modules == 1 {
            if let Some(found) = match_interpreter_tool_name(segment) {
                return Some(found);
            }
            if let Some(scoped) = segment.strip_prefix('@') {
                if let Some(found) = match_interpreter_tool_name(scoped) {
                    return Some(found);
                }
                // Scoped package `@org/<pkg>`: also inspect `<pkg>` on the next segment.
                after_node_modules = 2;
                continue;
            }
            after_node_modules = 0;
        } else if after_node_modules == 2 {
            if let Some(found) = match_interpreter_tool_name(segment) {
                return Some(found);
            }
            after_node_modules = 0;
        } else if segment == "node_modules" {
            after_node_modules = 1;
        }
    }
    None
}

fn classify_matched_tool(tool: &'static str, tool_args: &[String]) -> Option<String> {
    (!is_lsp_server_invocation(tool, tool_args)).then(|| tool.to_owned())
}

fn is_python_interpreter(base: &str) -> bool {
    base == "python"
        || base == "python3"
        || base == "python2"
        || base
            .strip_prefix("python3.")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn split_env_s_tokens(raw: &str, tail: &[String]) -> Vec<String> {
    let mut out: Vec<String> = raw
        .split_whitespace()
        .map(|tok| tok.trim_matches(['"', '\'']).to_owned())
        .filter(|tok| !tok.is_empty())
        .collect();
    out.extend(tail.iter().cloned());
    out
}

fn classify_env_wrapper(rest: &[String], comm: Option<&str>) -> Option<String> {
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        if arg == "--" {
            i += 1;
            break;
        }
        if matches!(arg, "-S" | "--split-string") {
            let split_raw = rest.get(i + 1)?;
            let expanded = split_env_s_tokens(split_raw, rest.get(i + 2..).unwrap_or(&[]));
            return classify_env_wrapper(&expanded, comm);
        }
        if let Some(split_raw) = arg
            .strip_prefix("--split-string=")
            .or_else(|| arg.strip_prefix("-S").filter(|s| !s.is_empty()))
        {
            let expanded = split_env_s_tokens(split_raw, rest.get(i + 1..).unwrap_or(&[]));
            return classify_env_wrapper(&expanded, comm);
        }
        if matches!(arg, "-u" | "-C" | "--unset" | "--chdir") {
            i += 2;
            continue;
        }
        if arg.starts_with('-') || arg.contains('=') {
            i += 1;
            continue;
        }
        break;
    }
    if i < rest.len() {
        classify_conflicting_process(&rest[i..], comm)
    } else {
        None
    }
}

fn is_node_value_option(arg: &str) -> bool {
    matches!(
        arg,
        "-r" | "--require"
            | "--loader"
            | "--experimental-loader"
            | "--import"
            | "-C"
            | "--conditions"
            | "--max-old-space-size"
            | "--max-semi-space-size"
            | "--max-http-header-size"
            | "--stack-size"
            | "--v8-pool-size"
            | "--env-file"
            | "--env-file-if-exists"
            | "--input-type"
            | "--title"
            | "--diagnostic-dir"
            | "--cpu-prof-dir"
            | "--cpu-prof-name"
            | "--heap-prof-dir"
            | "--heap-prof-name"
            | "--heapsnapshot-signal"
    )
}

fn match_node_package_runner(arg: &str) -> Option<&'static str> {
    let base = argv_basename(arg);
    let stem = strip_script_extension(base);
    match stem {
        "npm" | "npm-cli" => Some("npm"),
        "npx" | "npx-cli" => Some("npx"),
        "pnpm" | "pnpm-cli" => Some("pnpm"),
        "pnpx" => Some("pnpx"),
        "yarn" | "yarn-cli" => Some("yarn"),
        _ => None,
    }
}

fn classify_node_script(script: &str, script_args: &[String]) -> Option<String> {
    if let Some(runner) = match_node_package_runner(script) {
        return classify_package_runner_args(runner, script_args);
    }
    match_interpreter_tool(script).and_then(|tool| classify_matched_tool(tool, script_args))
}

fn classify_node_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--test" {
            return Some("node".to_owned());
        }
        if matches!(arg, "-e" | "--eval" | "-p" | "--print") {
            return None;
        }
        if is_node_value_option(arg) {
            i += 2;
            continue;
        }
        if arg == "--" {
            i += 1;
            break;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return classify_node_script(arg, &args[i + 1..]);
    }
    args.get(i)
        .and_then(|arg| classify_node_script(arg, args.get(i + 1..).unwrap_or(&[])))
}

fn classify_python_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            i += 1;
            break;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() >= 2 {
            let flags = &arg[1..];
            let mut consumes_next = false;
            for (idx, ch) in flags.char_indices() {
                match ch {
                    'c' => return None,
                    'm' => {
                        let attached = &flags[idx + ch.len_utf8()..];
                        let (module, tool_args) = if attached.is_empty() {
                            let next_mod = args.get(i + 1)?;
                            (next_mod.as_str(), args.get(i + 2..).unwrap_or(&[]))
                        } else {
                            (attached, args.get(i + 1..).unwrap_or(&[]))
                        };
                        let root_mod = module.split('.').next().unwrap_or(module);
                        return match_interpreter_tool(root_mod)
                            .and_then(|tool| classify_matched_tool(tool, tool_args));
                    }
                    'W' | 'X' => {
                        let attached = &flags[idx + ch.len_utf8()..];
                        consumes_next = attached.is_empty();
                        break;
                    }
                    _ => {}
                }
            }
            i += if consumes_next { 2 } else { 1 };
            continue;
        }
        if arg.starts_with("--") {
            i += 1;
            continue;
        }
        return match_interpreter_tool(arg)
            .and_then(|tool| classify_matched_tool(tool, &args[i + 1..]));
    }
    args.get(i).and_then(|arg| {
        match_interpreter_tool(arg)
            .and_then(|tool| classify_matched_tool(tool, args.get(i + 1..).unwrap_or(&[])))
    })
}

fn classify_shell_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            i += 1;
            break;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() >= 2 {
            let flags = &arg[1..];
            if flags.contains('c') {
                return None;
            }
            if flags.ends_with('o') || flags.ends_with('O') {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if arg.starts_with('+') && arg.len() >= 2 {
            if arg.ends_with('o') || arg.ends_with('O') {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if arg.starts_with("--") {
            i += 1;
            continue;
        }
        return match_interpreter_tool(arg)
            .and_then(|tool| classify_matched_tool(tool, &args[i + 1..]));
    }
    args.get(i).and_then(|arg| {
        match_interpreter_tool(arg)
            .and_then(|tool| classify_matched_tool(tool, args.get(i + 1..).unwrap_or(&[])))
    })
}

fn classify_just_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(
            arg,
            "--list"
                | "-l"
                | "--summary"
                | "--show"
                | "--dump"
                | "--evaluate"
                | "--help"
                | "-h"
                | "--version"
                | "-V"
                | "--dry-run"
                | "-n"
        ) {
            return None;
        }
        if arg == "--" {
            break;
        }
        if arg == "--set" {
            i += 3;
            continue;
        }
        if matches!(
            arg,
            "-f" | "--justfile"
                | "-d"
                | "--working-directory"
                | "--dotenv-path"
                | "--dotenv-filename"
                | "--shell"
                | "--shell-arg"
                | "--color"
                | "--chooser"
                | "--tempdir"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') || arg.contains('=') {
            i += 1;
            continue;
        }
        if CONFLICTING_JUST_RECIPES.contains(&arg) {
            return Some("just".to_owned());
        }
        i += 1;
    }
    None
}

fn is_conflicting_package_script(script: &str) -> bool {
    CONFLICTING_PACKAGE_SCRIPTS.contains(&script)
        || script
            .split_once(':')
            .is_some_and(|(prefix, _)| CONFLICTING_PACKAGE_SCRIPTS.contains(&prefix))
}

fn is_package_runner_value_option(arg: &str) -> bool {
    matches!(
        arg,
        "-p" | "--package"
            | "-C"
            | "--dir"
            | "--filter"
            | "--python"
            | "--with"
            | "--with-editable"
            | "--with-requirements"
            | "--from"
            | "--directory"
            | "--project"
            | "--index-url"
            | "--extra-index-url"
            | "--extra"
            | "--group"
            | "--only-group"
            | "--no-group"
            | "--env-file"
            | "--prefix"
            | "-w"
            | "--workspace"
    )
}

fn classify_package_runner_args(runner: &str, args: &[String]) -> Option<String> {
    let is_js_pkg_manager = matches!(runner, "pnpm" | "npm" | "yarn" | "bun");
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if is_package_runner_value_option(arg) {
            i += 2;
            continue;
        }
        if arg == "--" {
            i += 1;
            break;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        if runner == "uv" && arg == "tool" && args.get(i + 1).map(String::as_str) == Some("run") {
            i += 2;
            continue;
        }
        if matches!(arg, "run" | "exec" | "dlx") || (runner == "bun" && arg == "x") {
            i += 1;
            continue;
        }
        if is_js_pkg_manager && is_conflicting_package_script(arg) {
            return Some(runner.to_owned());
        }
        return classify_conflicting_process(&args[i..], None).or_else(|| {
            match_interpreter_tool(arg).and_then(|tool| classify_matched_tool(tool, &args[i + 1..]))
        });
    }
    args.get(i).and_then(|arg| {
        if is_js_pkg_manager && is_conflicting_package_script(arg) {
            return Some(runner.to_owned());
        }
        classify_conflicting_process(&args[i..], None).or_else(|| {
            match_interpreter_tool(arg)
                .and_then(|tool| classify_matched_tool(tool, args.get(i + 1..).unwrap_or(&[])))
        })
    })
}

/// Classifies a live non-kernel Linux process from its parsed `/proc/<pid>/cmdline`
/// (and optional `/proc/<pid>/stat` `comm`) into a canonical conflicting tool
/// label, or `None` when the process is unrelated to builds/tests/gates.
#[must_use]
pub fn classify_conflicting_process(cmdline: &[String], comm: Option<&str>) -> Option<String> {
    let argv0 = cmdline.first()?;
    let base = argv_basename(argv0);
    let rest = &cmdline[1..];

    if base == "sccache" {
        return classify_sccache_args(rest);
    }

    if let Some(matched) = match_exact_binary(base) {
        return classify_matched_tool(matched, rest);
    }

    let matched = match base {
        "env" => classify_env_wrapper(rest, comm),
        "node" | "nodejs" => classify_node_args(rest),
        b if is_python_interpreter(b) => classify_python_args(rest),
        "bash" | "sh" | "dash" | "zsh" => classify_shell_args(rest),
        "just" => classify_just_args(rest),
        "npx" | "pnpx" | "bunx" | "bun" | "uv" | "uvx" | "pnpm" | "npm" | "yarn" => {
            classify_package_runner_args(base, rest)
        }
        _ => None,
    };
    if matched.is_some() {
        return matched;
    }

    if comm == Some("sccache") {
        return classify_sccache_args(rest);
    }

    // Fallback: match exact binary name from `comm` (for symlinks or `/proc/self/exe`
    // invocations where `argv[0]` was rewritten, while still requiring non-empty cmdline).
    comm.and_then(match_exact_binary)
        .and_then(|matched| classify_matched_tool(matched, rest))
}

#[cfg(test)]
mod tests {
    use crate::platform::accumulate_ram_gb_seconds;
    use crate::platform::linux::parse::{
        CgroupCpuStat, ProcPidCpuTicks, ProcStatCpuTicks, PsiSomeMetrics,
        classify_conflicting_process, classify_thermal_millicelsius, compute_cpu_idle_percent,
        compute_cpu_steal_percent, compute_disk_busy_percent, compute_reserved_cores_idle_percent,
        compute_reserved_cores_steal_percent, effective_external_cgroup_psi_avg10,
        format_allowed_cpus, is_own_goodfetch_scope_path, is_same_or_descendant_cgroup,
        parse_cgroup_v2_path, parse_cpu_stat, parse_diskstats_io_ms, parse_meminfo,
        parse_proc_cmdline, parse_proc_pid_stat_cpu_ticks, parse_proc_stat_cpu,
        parse_proc_stat_per_cpu, parse_proc_stat_summary, parse_psi_some_avg10,
        parse_psi_some_metrics, parse_smaps_rollup,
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
                steal_ticks: 0,
                total_ticks: 1000
            }
        );
        let idle = compute_cpu_idle_percent(before, after).expect("idle pct");
        assert!((idle - 90.0).abs() < 1e-9);
        assert!((compute_cpu_steal_percent(before, after).expect("steal pct") - 0.0).abs() < 1e-9);

        let before_per_cpu = parse_proc_stat_per_cpu(
            "cpu  100 0 50 850 0 0 0 0\ncpu0 50 0 25 425 0 0 0 0\ncpu1 50 0 25 425 0 0 0 0\n",
        );
        let after_per_cpu = parse_proc_stat_per_cpu(
            "cpu  140 0 50 900 0 0 0 10\ncpu0 90 0 25 475 0 0 0 10\ncpu1 50 0 25 525 0 0 0 0\n",
        );
        let steal_reserved =
            compute_reserved_cores_steal_percent(&before_per_cpu, &after_per_cpu, &[0, 1])
                .expect("reserved steal pct");
        assert!((steal_reserved - 5.0).abs() < 1e-9);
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

    #[rstest::rstest]
    #[case::missing_waited_children("17 23")]
    #[case::negative_child_ticks("17 23 -7 125 20 0 1 0 789")]
    fn tree_cpu_requires_all_four_unsigned_counters(#[case] counters: &str) {
        let stat = format!("42 (worker) S 1 1 1 0 -1 0 0 0 0 0 {counters}");

        assert!(parse_proc_pid_stat_cpu_ticks(&stat).is_none());
    }

    #[test]
    fn parses_proc_cmdline_and_stat_summary_with_parenthesized_comm() {
        assert_eq!(parse_proc_cmdline(b""), Vec::<String>::new());
        assert_eq!(parse_proc_cmdline(b"\0"), Vec::<String>::new());
        assert_eq!(
            parse_proc_cmdline(b"/usr/bin/cargo\0nextest\0run\0"),
            vec!["/usr/bin/cargo", "nextest", "run"]
        );

        let zombie = "4242 (cargo (bg)) Z 100 100 100 0 -1 0\n";
        let summary = parse_proc_stat_summary(zombie).expect("zombie stat summary");
        assert_eq!(summary.comm, "cargo (bg)");
        assert_eq!(summary.state, 'Z');
        assert_eq!(summary.ppid, 100);
    }

    #[test]
    fn matches_own_goodfetch_scopes_without_excluding_shared_self_cgroup() {
        // Own sibling warm/bench scopes (matching self_pid) are excluded; other PID's scopes are not.
        assert!(is_own_goodfetch_scope_path(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-warm-500-1-12345.scope",
            500,
        ));
        assert!(is_own_goodfetch_scope_path(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-bench-500-99999.scope",
            500,
        ));
        assert!(!is_own_goodfetch_scope_path(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-warm-5001-1-12345.scope",
            500,
        ));
        // Shared session/service cgroups must never match as own SUT scopes.
        assert!(!is_own_goodfetch_scope_path(
            "/user.slice/user-1000.slice/session-812.scope",
            500,
        ));
        assert!(!is_own_goodfetch_scope_path("/", 500));

        // Segment-boundary checks for `is_same_or_descendant_cgroup`.
        let self_cg = "/user.slice/user-1000.slice/session-1.scope";
        assert!(is_same_or_descendant_cgroup(self_cg, self_cg));
        assert!(is_same_or_descendant_cgroup(
            "/user.slice/user-1000.slice/session-1.scope/leaf",
            self_cg,
        ));
        assert!(!is_same_or_descendant_cgroup(
            "/user.slice/user-1000.slice/session-10.scope",
            self_cg,
        ));
        assert!(!is_same_or_descendant_cgroup(
            "/user.slice/user-1000.slice/session-2.scope",
            "/",
        ));
    }

    #[test]
    fn classifies_exact_and_interpreter_conflicting_processes_without_false_positives() {
        let s = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();

        assert_eq!(
            classify_conflicting_process(&s(&["/home/dev/.cargo/bin/cargo", "build"]), None),
            Some("cargo".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["/usr/bin/cargo-nextest", "run"]), None),
            Some("cargo-nextest".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["/usr/lib/gcc/cc1plus", "-O2", "a.cc"]), None),
            Some("cc1plus".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(
                &s(&["node", "/repo/node_modules/.bin/playwright", "test"]),
                None
            ),
            Some("playwright".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(
                &s(&["node", "/repo/node_modules/playwright/cli.js", "test"]),
                None
            ),
            Some("playwright".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["python3", "-m", "pytest", "tests/"]), None),
            Some("pytest".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(
                &s(&[
                    "/usr/bin/env",
                    "RUST_LOG=info",
                    "python3.12",
                    "-m",
                    "ruff",
                    "check"
                ]),
                None
            ),
            Some("ruff".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["bash", "/repo/scripts/merge-pr.sh", "123"]), None),
            Some("merge-pr".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["just", "merge", "4743"]), None),
            Some("just".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["npx", "-y", "vitest", "run"]), None),
            Some("vitest".to_owned())
        );

        // Non-conflicting processes and empty kernel-thread cmdlines must never trigger.
        assert_eq!(classify_conflicting_process(&[], Some("kworker/0:1")), None);
        assert_eq!(
            classify_conflicting_process(&s(&["node", "/opt/lsp/server.js"]), Some("node")),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["python3", "http_server.py"]), Some("python3")),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["bash", "-c", "echo cargo test"]), Some("bash")),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["just", "--list"]), Some("just")),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["/usr/sbin/sshd", "-D"]), Some("sshd")),
            None
        );
    }

    #[test]
    fn excludes_idle_lsp_daemons_while_flagging_batch_linters_and_typecheckers() {
        let s = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();

        // Persistent idle LSP daemons must NEVER trigger host-conflict invalidation.
        assert_eq!(
            classify_conflicting_process(
                &s(&["/opt/tools/lib/tsc", "--lsp", "--stdio"]),
                Some("tsc")
            ),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["tsgo", "--lsp", "--stdio"]), Some("tsgo")),
            None
        );
        assert_eq!(
            classify_conflicting_process(
                &s(&["node", "/repo/node_modules/.bin/tsc", "--lsp", "--stdio"]),
                Some("node"),
            ),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["/usr/bin/ruff", "server"]), Some("ruff")),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["python3", "-m", "ruff", "server"]), Some("python3")),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["uv", "run", "ruff", "server"]), Some("uv")),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["biome", "lsp-proxy"]), Some("biome")),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["npx", "biome", "lsp-proxy"]), Some("npx")),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["oxlint", "--lsp"]), Some("oxlint")),
            None
        );
        assert_eq!(
            classify_conflicting_process(
                &s(&["node", "/repo/node_modules/.bin/oxlint", "--lsp"]),
                Some("node"),
            ),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["/usr/bin/rust-analyzer"]), Some("rust-analyzer")),
            None
        );
        assert_eq!(
            classify_conflicting_process(
                &s(&["pyright-langserver", "--stdio"]),
                Some("pyright-langser"),
            ),
            None
        );
        assert_eq!(
            classify_conflicting_process(
                &s(&["node", "/opt/pyright/dist/pyright-langserver.js", "--stdio"]),
                Some("node"),
            ),
            None
        );
        assert_eq!(
            classify_conflicting_process(&s(&["/proc/self/exe", "--lsp", "--stdio"]), Some("tsc")),
            None
        );

        // Real batch compiler/linter runs MUST still be flagged.
        assert_eq!(
            classify_conflicting_process(&s(&["tsc", "--noEmit"]), Some("tsc")),
            Some("tsc".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["tsgo", "--project", "tsconfig.json"]), Some("tsgo")),
            Some("tsgo".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["ruff", "check", "server.py"]), Some("ruff")),
            Some("ruff".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["biome", "check", "."]), Some("biome")),
            Some("biome".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["oxlint", "src/"]), Some("oxlint")),
            Some("oxlint".to_owned())
        );
        assert_eq!(
            classify_conflicting_process(&s(&["pyright", "src/"]), Some("pyright")),
            Some("pyright".to_owned())
        );
    }

    #[test]
    fn closes_classifier_bypasses_for_shells_wrappers_runners_compilers_and_valgrind() {
        let cases: &[(&[&str], Option<&str>, &str)] = &[
            (
                &["bash", "-euo", "pipefail", "ci/merge-pr.sh", "4967"],
                Some("bash"),
                "merge-pr",
            ),
            (
                &["just", "--set", "KEY", "VALUE", "merge", "4743"],
                Some("just"),
                "just",
            ),
            (
                &["node", "/repo/node_modules/@playwright/test/cli.js", "test"],
                Some("node"),
                "playwright",
            ),
            (
                &["node", "/repo/node_modules/@vitest/runner/index.js"],
                Some("node"),
                "vitest",
            ),
            (
                &[
                    "node",
                    "/repo/node_modules/@biomejs/biome/bin/biome",
                    "check",
                ],
                Some("node"),
                "biome",
            ),
            (
                &["python3", "-mpytest", "tests/"],
                Some("python3"),
                "pytest",
            ),
            (&["env", "-S", "cargo build"], Some("env"), "cargo"),
            (
                &["/usr/bin/env", "-S", "RUST_LOG=debug cargo test"],
                Some("env"),
                "cargo",
            ),
            (
                &["uv", "run", "--python", "3.12", "pytest", "tests/"],
                Some("uv"),
                "pytest",
            ),
            (
                &["uv", "run", "--with", "foo", "pytest"],
                Some("uv"),
                "pytest",
            ),
            (
                &[
                    "node",
                    "--max-old-space-size",
                    "4096",
                    "/repo/node_modules/vitest/vitest.mjs",
                    "run",
                ],
                Some("node"),
                "vitest",
            ),
            (&["pnpm", "test"], Some("pnpm"), "pnpm"),
            (&["pnpm", "build"], Some("pnpm"), "pnpm"),
            (&["npm", "run", "build"], Some("npm"), "npm"),
            (&["yarn", "test"], Some("yarn"), "yarn"),
            (&["/usr/bin/gcc-13", "-O2", "a.c"], None, "gcc"),
            (&["/usr/bin/clang-18", "-O2", "a.c"], None, "clang"),
            (&["/usr/bin/ld.bfd", "a.o"], None, "ld.bfd"),
            (&["/usr/bin/ld.mold", "a.o"], None, "ld.mold"),
            (&["/usr/bin/sccache", "rustc"], None, "sccache"),
            (
                &["/usr/libexec/valgrind/callgrind-amd64-linux"],
                None,
                "valgrind",
            ),
            (
                &["/usr/libexec/valgrind/cachegrind-amd64-linux"],
                None,
                "valgrind",
            ),
            (
                &["/usr/libexec/valgrind/massif-amd64-linux"],
                None,
                "valgrind",
            ),
        ];
        for &(argv, comm, expected) in cases {
            let cmdline: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
            assert_eq!(
                classify_conflicting_process(&cmdline, comm),
                Some(expected.to_owned()),
                "bypass regression for argv={argv:?}"
            );
        }
    }

    #[test]
    fn parses_psi_metrics_and_computes_external_cgroup_delta_rate() {
        let raw =
            "some avg10=1.25 avg60=0.50 avg300=0.10 total=350000\nfull avg10=0.50 total=100000\n";
        assert_eq!(
            parse_psi_some_metrics(raw),
            Some(PsiSomeMetrics {
                avg10: 1.25,
                total_usec: 350_000,
            })
        );
        assert_eq!(parse_psi_some_metrics("full avg10=1.00 total=100\n"), None);

        // Unticked external burst (<2s ticker window): avg10=0.00 yet delta_total=350ms -> 3.50%.
        let unticked_ext = PsiSomeMetrics {
            avg10: 0.0,
            total_usec: 1_350_000,
        };
        assert!(
            (effective_external_cgroup_psi_avg10(unticked_ext, Some(1_000_000), 1.5) - 3.5).abs()
                < 1e-9
        );
        // Without a baseline snapshot, pre-existing lifetime `total_usec` must NOT inflate avg10.
        assert!((effective_external_cgroup_psi_avg10(unticked_ext, None, 1.5) - 0.0).abs() < 1e-9);
        // Over a long 30s interval, steady 1.0% stalls (300ms total) stay at 1.0%, never 3.0%.
        let steady_long = PsiSomeMetrics {
            avg10: 0.9,
            total_usec: 1_300_000,
        };
        assert!(
            (effective_external_cgroup_psi_avg10(steady_long, Some(1_000_000), 30.0) - 1.0).abs()
                < 1e-9
        );
        // When kernel avg10 already exceeds the delta rate, keep avg10.
        let ticked = PsiSomeMetrics {
            avg10: 4.2,
            total_usec: 1_100_000,
        };
        assert!(
            (effective_external_cgroup_psi_avg10(ticked, Some(1_000_000), 2.5) - 4.2).abs() < 1e-9
        );
        // Unticked <2s tail burst inside the <=10s sliding baseline window MUST NOT be diluted.
        let tail_10s = PsiSomeMetrics {
            avg10: 0.0,
            total_usec: 1_550_000,
        };
        assert!(
            (effective_external_cgroup_psi_avg10(tail_10s, Some(1_000_000), 10.0) - 5.5).abs()
                < 1e-9,
            "550ms unticked tail burst on <=10s sliding window must report 5.5%, got {}",
            effective_external_cgroup_psi_avg10(tail_10s, Some(1_000_000), 10.0)
        );
        // Decaying sub-threshold early noise (e.g. 1.0% for 20s then 0.0% for 10s, avg10=0.0%)
        // MUST NOT false-trigger above 2.0% when elapsed > 10s.
        let decaying_30s = PsiSomeMetrics {
            avg10: 0.0,
            total_usec: 1_210_000,
        };
        assert!(
            (effective_external_cgroup_psi_avg10(decaying_30s, Some(1_000_000), 30.0) - 0.7).abs()
                < 1e-9,
            "210ms decaying sub-threshold noise over 30s must report 0.7%, got {}",
            effective_external_cgroup_psi_avg10(decaying_30s, Some(1_000_000), 30.0)
        );
        // Steady 1.5% background noise over 60s (900ms total, avg10=1.45%) must stay <= 2.0%.
        let steady_60s = PsiSomeMetrics {
            avg10: 1.45,
            total_usec: 1_900_000,
        };
        assert!(
            (effective_external_cgroup_psi_avg10(steady_60s, Some(1_000_000), 60.0) - 1.5).abs()
                < 1e-9
        );
    }

    #[test]
    fn excludes_idle_sccache_daemon_and_control_commands_while_flagging_active_compiles() {
        let s = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();

        for idle_or_control in [
            &["/Users/jb/.cargo/bin/sccache"][..],
            &["sccache", "--start-server"][..],
            &["sccache", "--stop-server"][..],
            &["sccache", "--show-stats"][..],
            &["sccache", "--show-adv-stats"][..],
            &["sccache", "--stats-format", "json", "--show-stats"][..],
            &["sccache", "--zero-stats"][..],
            &["sccache", "--dist-status"][..],
            &["sccache", "--version"][..],
            &["sccache", "-V"][..],
            &["sccache", "--help"][..],
            &["sccache", "-h"][..],
        ] {
            assert_eq!(
                classify_conflicting_process(&s(idle_or_control), Some("sccache")),
                None,
                "idle/control sccache must not be flagged: {idle_or_control:?}"
            );
        }
        assert_eq!(
            classify_conflicting_process(&s(&["/proc/self/exe"]), Some("sccache")),
            None
        );

        for active in [
            &[
                "/Users/jb/.cargo/bin/sccache",
                "/Users/jb/.rustup/toolchains/stable/bin/rustc",
                "--crate-name",
                "foo",
            ][..],
            &["sccache", "gcc", "-O2", "a.c"][..],
            &["sccache", "clang++", "-O2", "a.cc"][..],
            &["/proc/self/exe", "rustc", "src/lib.rs"][..],
        ] {
            assert_eq!(
                classify_conflicting_process(&s(active), Some("sccache")),
                Some("sccache".to_owned()),
                "active sccache compile must be flagged: {active:?}"
            );
        }
    }

    #[test]
    fn excludes_idle_lsp_flags_and_benign_wrapper_invocations() {
        let s = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();

        // Idle LSP servers with option-taking flags, __run_server, and --socket=/--pipe= forms.
        for idle_lsp in [
            &["ruff", "--config", "ruff.toml", "server"][..],
            &["biome", "--config-path", "biome.json", "lsp-proxy"][..],
            &["biome", "__run_server"][..],
            &[
                "node",
                "/repo/node_modules/pyright/langserver.index.js",
                "--socket=12345",
            ][..],
            &[
                "node",
                "/repo/node_modules/pyright/langserver.index.js",
                "--pipe=/tmp/pyright.sock",
            ][..],
            &["python3", "-um", "ruff", "--config", "ruff.toml", "server"][..],
            // Non-conflicting invocations of newly covered wrappers.
            &["node", "/usr/local/bin/npm", "--version"][..],
            &["bun", "server.ts"][..],
            &["uv", "tool", "list"][..],
            &["just", "--show", "test"][..],
            &["python3", "-uc", "import pytest"][..],
            &["clangd", "--background-index"][..],
        ] {
            assert_eq!(
                classify_conflicting_process(&s(idle_lsp), None),
                None,
                "benign/idle invocation must not be flagged: {idle_lsp:?}"
            );
        }
    }

    #[test]
    fn closes_node_shebang_and_runner_classifier_gaps() {
        let s = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let flagged: &[(&[&str], Option<&str>, &str)] = &[
            (
                &["node", "/usr/local/bin/npm", "run", "build"],
                Some("node"),
                "npm",
            ),
            (
                &[
                    "node",
                    "/usr/local/lib/node_modules/npm/bin/npm-cli.js",
                    "run",
                    "test:e2e",
                ],
                Some("node"),
                "npm",
            ),
            (
                &["node", "/usr/local/bin/npx", "vitest", "run"],
                Some("node"),
                "vitest",
            ),
            (
                &[
                    "node",
                    "/usr/local/lib/node_modules/npm/bin/npx-cli.js",
                    "playwright",
                    "test",
                ],
                Some("node"),
                "playwright",
            ),
            (
                &["node", "/usr/local/bin/pnpm", "test"],
                Some("node"),
                "pnpm",
            ),
            (
                &[
                    "node",
                    "/usr/local/lib/node_modules/pnpm/bin/pnpm.cjs",
                    "run",
                    "build:ci",
                ],
                Some("node"),
                "pnpm",
            ),
            (
                &[
                    "node",
                    "/usr/local/lib/node_modules/yarn/bin/yarn.js",
                    "test",
                ],
                Some("node"),
                "yarn",
            ),
            (&["node", "--test", "tests/"], Some("node"), "node"),
            (&["node", "--test"], Some("node"), "node"),
            (&["bun", "test"], Some("bun"), "bun"),
            (&["bun", "build", "src/index.ts"], Some("bun"), "bun"),
            (&["bun", "run", "test:unit"], Some("bun"), "bun"),
            (&["pnpm", "run", "test:e2e"], Some("pnpm"), "pnpm"),
            (&["npm", "run", "build:prod"], Some("npm"), "npm"),
            (&["npm", "-w", "pkg", "run", "build"], Some("npm"), "npm"),
            (
                &["npm", "--workspace", "pkg", "run", "test"],
                Some("npm"),
                "npm",
            ),
            (&["yarn", "run", "lint:fix"], Some("yarn"), "yarn"),
        ];
        for &(argv, comm, expected) in flagged {
            assert_eq!(
                classify_conflicting_process(&s(argv), comm),
                Some(expected.to_owned()),
                "node/runner classifier gap regression for argv={argv:?}"
            );
        }
    }

    #[test]
    fn closes_compiler_shell_just_uv_and_python_classifier_gaps() {
        let s = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let flagged: &[(&[&str], Option<&str>, &str)] = &[
            (
                &["ruff", "--config", "ruff.toml", "check", "server.py"],
                Some("ruff"),
                "ruff",
            ),
            (
                &["biome", "--config-path", "biome.json", "check", "."],
                Some("biome"),
                "biome",
            ),
            (&["cc", "-O2", "foo.c"], Some("cc"), "cc"),
            (&["aarch64-linux-gnu-cc", "-O2", "foo.c"], None, "cc"),
            (&["x86_64-linux-gnu-c++", "-O2", "foo.cc"], None, "c++"),
            (&["x86_64-linux-gnu-gcc-13", "-O2", "a.c"], None, "gcc"),
            (&["aarch64-linux-gnu-clang-18", "-O2", "a.c"], None, "clang"),
            (&["x86_64-linux-gnu-g++-13", "-O2", "a.cc"], None, "g++"),
            (&["ld.lld-18", "a.o"], None, "ld.lld"),
            (&["x86_64-linux-gnu-ld.lld-18", "a.o"], None, "ld.lld"),
            (&["x86_64-linux-gnu-ld", "a.o"], None, "ld"),
            (
                &[
                    "/Users/jb/.rustup/toolchains/1.99/lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld/rust-lld",
                    "-flavor",
                    "gnu",
                ],
                Some("rust-lld"),
                "rust-lld",
            ),
            (
                &["uv", "tool", "run", "pytest", "tests/"],
                Some("uv"),
                "pytest",
            ),
            (&["just", "fmt", "test"], Some("just"), "just"),
            (
                &["bash", "-O", "extglob", "scripts/merge-pr.sh"],
                Some("bash"),
                "merge-pr",
            ),
            (
                &["python3", "-um", "pytest.main"],
                Some("python3"),
                "pytest",
            ),
            (&["python3", "-umpytest.main"], Some("python3"), "pytest"),
        ];
        for &(argv, comm, expected) in flagged {
            assert_eq!(
                classify_conflicting_process(&s(argv), comm),
                Some(expected.to_owned()),
                "compiler/shell/python classifier gap regression for argv={argv:?}"
            );
        }
    }
}
