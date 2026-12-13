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

/// Computes the effective 10-second PSI `avg10` contribution of a short-lived
/// benchmark scope right before teardown (or a brand-new live scope whose own
/// 2-second PSI ticker has not fired yet) (#4743).
///
/// Linux PSI updates per-cgroup `avg10` every 2 seconds, so a `<2s` scope can
/// accumulate hundreds of milliseconds in `total=<usec>` (which DOES feed the
/// host-wide `/proc/pressure/*` 10-second EMA) while its own `avg10` still
/// reads `0.00`. For scopes with lifetime `<= 4.0s`, this combines `avg10` with
/// the continuous 10-second impulse `total_usec / 100_000.0` (10s window =
/// `10_000_000` µs -> `* 100%`). Longer-lived scopes (`> 4.0s`) use `avg10`
/// strictly so historical stalls never over-subtract.
#[expect(
    clippy::cast_precision_loss,
    reason = "short-lived scope PSI stall microseconds fit comfortably within f64 precision"
)]
#[must_use]
pub fn effective_cold_scope_psi_avg10(metrics: PsiSomeMetrics, lifetime_secs: f64) -> f64 {
    let avg10 = if metrics.avg10.is_finite() {
        metrics.avg10.clamp(0.0, 100.0)
    } else {
        0.0
    };
    if lifetime_secs.is_finite() && (0.0..=4.0).contains(&lifetime_secs) {
        let impulse = ((metrics.total_usec as f64) / 100_000.0).clamp(0.0, 100.0);
        avg10.max(impulse)
    } else {
        avg10
    }
}

/// Decays a recorded PSI `avg10` contribution over `elapsed_secs` using Linux
/// PSI's 10-second exponential moving average time constant (`exp(-dt / 10)`).
#[must_use]
pub fn decayed_psi_avg10(initial_avg10: f64, elapsed_secs: f64) -> f64 {
    if !initial_avg10.is_finite() || initial_avg10 <= 0.0 || !elapsed_secs.is_finite() {
        return 0.0;
    }
    let dt = elapsed_secs.max(0.0);
    (initial_avg10 * (-dt / 10.0).exp()).clamp(0.0, 100.0)
}

/// Subtracts benchmark-owned cgroup PSI `avg10` contributions from host-wide
/// PSI `avg10`, clamping at `0.0` so SUT-induced pressure clears while external
/// host pressure remains visible.
#[must_use]
pub fn subtract_scoped_psi_avg10(
    host_avg10: Option<f64>,
    own_contributions: &[f64],
) -> Option<f64> {
    let host = host_avg10?;
    if !host.is_finite() {
        return Some(host);
    }
    let own_sum: f64 = own_contributions
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .sum();
    Some((host - own_sum).max(0.0))
}

/// Extracts the creation UNIX-epoch nanosecond timestamp embedded in a
/// `goodfetch-bench-<pid>-<stamp>` or `goodfetch-warm-<pid>-<seq>-<stamp>`
/// scope directory name owned by `self_pid`.
#[must_use]
pub fn parse_goodfetch_scope_stamp_nanos(scope_name: &str, self_pid: u32) -> Option<u128> {
    let base = scope_name.strip_suffix(".scope").unwrap_or(scope_name);
    let bench_prefix = format!("goodfetch-bench-{self_pid}-");
    if let Some(rest) = base.strip_prefix(&bench_prefix) {
        return rest.parse::<u128>().ok();
    }
    let warm_prefix = format!("goodfetch-warm-{self_pid}-");
    if let Some(rest) = base.strip_prefix(&warm_prefix) {
        let (_, stamp) = rest.split_once('-')?;
        return stamp.parse::<u128>().ok();
    }
    None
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

/// Summary fields extracted from `/proc/<pid>/stat` for conflict scanning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcStatSummary {
    /// Process short name (`comm`, inside parentheses).
    pub comm: String,
    /// Single-character kernel process state (`R`, `S`, `D`, `Z`, `T`, `X`, etc.).
    pub state: char,
    /// Parent PID (`ppid`).
    pub ppid: u32,
}

/// Parses `comm`, `state`, and `ppid` from `/proc/<pid>/stat`, safely handling
/// process names containing spaces or parentheses.
#[must_use]
pub fn parse_proc_stat_summary(raw: &str) -> Option<ProcStatSummary> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = raw[open + 1..close].to_owned();
    let after = &raw[close + 1..];
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    Some(ProcStatSummary { comm, state, ppid })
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

/// Returns `true` when `proc_cgroup` belongs to the benchmark harness's own
/// cgroup (when `self_cgroup != "/"`) or one of its sibling
/// `goodfetch-{bench,warm}-<self_pid>-*` SUT scopes.
#[must_use]
pub fn is_own_cgroup_or_sibling_scope(
    proc_cgroup: &str,
    self_cgroup: Option<&str>,
    self_pid: u32,
) -> bool {
    if let Some(self_cg) = self_cgroup
        && is_same_or_descendant_cgroup(proc_cgroup, self_cg)
    {
        return true;
    }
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
    "cc1",
    "cc1plus",
    "ld",
    "ld.lld",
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

fn match_exact_binary(name: &str) -> Option<&'static str> {
    if name == "valgrind.bin" || name.starts_with("memcheck-") || name.starts_with("dhat-") {
        return Some("valgrind");
    }
    CONFLICTING_EXACT_BINARIES
        .iter()
        .copied()
        .find(|&candidate| candidate == name)
}

fn match_interpreter_tool(arg: &str) -> Option<&'static str> {
    let base = argv_basename(arg);
    let stem = strip_script_extension(base);
    if let Some(found) = CONFLICTING_INTERPRETER_TOOLS
        .iter()
        .copied()
        .find(|&candidate| candidate == stem)
    {
        return Some(found);
    }
    // Handle `node .../node_modules/<tool>/cli.js` (e.g. `playwright/cli.js`).
    let mut prev_was_node_modules = false;
    for segment in arg.split('/') {
        if prev_was_node_modules {
            if let Some(found) = CONFLICTING_INTERPRETER_TOOLS
                .iter()
                .copied()
                .find(|&candidate| candidate == segment)
            {
                return Some(found);
            }
            prev_was_node_modules = false;
        } else if segment == "node_modules" {
            prev_was_node_modules = true;
        }
    }
    None
}

fn is_python_interpreter(base: &str) -> bool {
    base == "python"
        || base == "python3"
        || base == "python2"
        || base
            .strip_prefix("python3.")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn classify_env_wrapper(rest: &[String], comm: Option<&str>) -> Option<String> {
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        if arg == "--" {
            i += 1;
            break;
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

fn classify_node_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-e" | "--eval" | "-p" | "--print") {
            return None;
        }
        if matches!(
            arg,
            "-r" | "--require" | "--loader" | "--import" | "-C" | "--conditions"
        ) {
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
        return match_interpreter_tool(arg).map(str::to_owned);
    }
    args.get(i)
        .and_then(|arg| match_interpreter_tool(arg))
        .map(str::to_owned)
}

fn classify_python_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "-c" {
            return None;
        }
        if arg == "-m" {
            return args
                .get(i + 1)
                .and_then(|module| match_interpreter_tool(module))
                .map(str::to_owned);
        }
        if matches!(arg, "-W" | "-X") {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return match_interpreter_tool(arg).map(str::to_owned);
    }
    None
}

fn classify_shell_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "-c" {
            return None;
        }
        if arg == "-o" || arg == "+o" {
            i += 2;
            continue;
        }
        if arg == "--" {
            i += 1;
            break;
        }
        if arg.starts_with('-') || arg.starts_with('+') {
            i += 1;
            continue;
        }
        return match_interpreter_tool(arg).map(str::to_owned);
    }
    args.get(i)
        .and_then(|arg| match_interpreter_tool(arg))
        .map(str::to_owned)
}

fn classify_just_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(
            arg,
            "-f" | "--justfile" | "-d" | "--working-directory" | "--set" | "--dotenv-path"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') || arg.contains('=') {
            i += 1;
            continue;
        }
        return CONFLICTING_JUST_RECIPES
            .contains(&arg)
            .then(|| "just".to_owned());
    }
    None
}

fn classify_package_runner_args(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-p" | "--package" | "-C" | "--dir" | "--filter") {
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
        if matches!(arg, "run" | "exec" | "dlx") {
            i += 1;
            continue;
        }
        return match_interpreter_tool(arg).map(str::to_owned);
    }
    args.get(i)
        .and_then(|arg| match_interpreter_tool(arg))
        .map(str::to_owned)
}

/// Classifies a live non-kernel Linux process from its parsed `/proc/<pid>/cmdline`
/// (and optional `/proc/<pid>/stat` `comm`) into a canonical conflicting tool
/// label, or `None` when the process is unrelated to builds/tests/gates.
#[must_use]
pub fn classify_conflicting_process(cmdline: &[String], comm: Option<&str>) -> Option<String> {
    let argv0 = cmdline.first()?;
    let base = argv_basename(argv0);

    if let Some(matched) = match_exact_binary(base) {
        return Some(matched.to_owned());
    }

    let rest = &cmdline[1..];
    let matched = match base {
        "env" => classify_env_wrapper(rest, comm),
        "node" | "nodejs" => classify_node_args(rest),
        b if is_python_interpreter(b) => classify_python_args(rest),
        "bash" | "sh" | "dash" | "zsh" => classify_shell_args(rest),
        "just" => classify_just_args(rest),
        "npx" | "pnpx" | "bunx" | "uv" | "uvx" | "pnpm" | "npm" | "yarn" => {
            classify_package_runner_args(rest)
        }
        _ => None,
    };
    if matched.is_some() {
        return matched;
    }

    // Fallback: match exact binary name from `comm` (for symlinks or `/proc/self/exe`
    // invocations where `argv[0]` was rewritten, while still requiring non-empty cmdline).
    comm.and_then(match_exact_binary).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use crate::platform::accumulate_ram_gb_seconds;
    use crate::platform::linux::parse::{
        CgroupCpuStat, ProcPidCpuTicks, ProcStatCpuTicks, PsiSomeMetrics,
        classify_conflicting_process, classify_thermal_millicelsius, compute_cpu_idle_percent,
        compute_disk_busy_percent, compute_reserved_cores_idle_percent, decayed_psi_avg10,
        effective_cold_scope_psi_avg10, format_allowed_cpus, is_own_cgroup_or_sibling_scope,
        parse_cgroup_v2_path, parse_cpu_stat, parse_diskstats_io_ms,
        parse_goodfetch_scope_stamp_nanos, parse_meminfo, parse_proc_cmdline,
        parse_proc_pid_stat_cpu_ticks, parse_proc_stat_cpu, parse_proc_stat_per_cpu,
        parse_proc_stat_summary, parse_psi_some_avg10, parse_psi_some_metrics, parse_smaps_rollup,
        subtract_scoped_psi_avg10,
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
    fn matches_own_cgroup_and_sibling_goodfetch_scopes_strictly() {
        let self_cg = Some("/user.slice/user-1000.slice/session-1.scope");
        assert!(is_own_cgroup_or_sibling_scope(
            "/user.slice/user-1000.slice/session-1.scope",
            self_cg,
            500,
        ));
        assert!(is_own_cgroup_or_sibling_scope(
            "/user.slice/user-1000.slice/session-1.scope/leaf",
            self_cg,
            500,
        ));
        assert!(!is_own_cgroup_or_sibling_scope(
            "/user.slice/user-1000.slice/session-10.scope",
            self_cg,
            500,
        ));
        // Own sibling warm/bench scopes (matching self_pid) are excluded; other PID's scopes are not.
        assert!(is_own_cgroup_or_sibling_scope(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-warm-500-1-12345.scope",
            self_cg,
            500,
        ));
        assert!(is_own_cgroup_or_sibling_scope(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-bench-500-99999.scope",
            self_cg,
            500,
        ));
        assert!(!is_own_cgroup_or_sibling_scope(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-warm-5001-1-12345.scope",
            self_cg,
            500,
        ));
        // Root cgroup `/` must never exclude unrelated cgroups on the host.
        assert!(!is_own_cgroup_or_sibling_scope(
            "/user.slice/user-1000.slice/session-2.scope",
            Some("/"),
            500,
        ));
        assert!(!is_own_cgroup_or_sibling_scope("/", Some("/"), 500));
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
    fn parses_psi_metrics_and_computes_cold_impulse_decay_and_scoped_subtraction() {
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

        // Short <2s cold scope where kernel avg10 hasn't ticked yet uses total_usec impulse.
        let unticked = PsiSomeMetrics {
            avg10: 0.0,
            total_usec: 350_000,
        };
        assert!((effective_cold_scope_psi_avg10(unticked, 0.9) - 3.5).abs() < 1e-9);
        // When kernel avg10 already exceeds impulse, keep avg10 without double-counting.
        let ticked = PsiSomeMetrics {
            avg10: 4.2,
            total_usec: 350_000,
        };
        assert!((effective_cold_scope_psi_avg10(ticked, 2.5) - 4.2).abs() < 1e-9);
        // Long-lived scope (>4s) must rely strictly on avg10, never stale lifetime total_usec.
        let long_lived = PsiSomeMetrics {
            avg10: 0.4,
            total_usec: 5_000_000,
        };
        assert!((effective_cold_scope_psi_avg10(long_lived, 30.0) - 0.4).abs() < 1e-9);

        // 10s exponential decay matches Linux PSI EXP_10 time constant.
        assert!((decayed_psi_avg10(4.0, 0.0) - 4.0).abs() < 1e-9);
        assert!((decayed_psi_avg10(4.0, 10.0) - 4.0 * (-1.0_f64).exp()).abs() < 1e-9);
        assert_eq!(decayed_psi_avg10(0.0, 5.0), 0.0);

        // Scoped subtraction clamps at 0.0 for SUT-only pressure and preserves external spikes.
        assert_eq!(subtract_scoped_psi_avg10(None, &[1.0]), None);
        assert_eq!(subtract_scoped_psi_avg10(Some(3.5), &[4.2]), Some(0.0));
        let remaining = subtract_scoped_psi_avg10(Some(6.8), &[3.2, 0.4]).expect("remaining");
        assert!((remaining - 3.2).abs() < 1e-9);

        // Scope creation timestamp extraction for young live-scope impulse handling.
        assert_eq!(
            parse_goodfetch_scope_stamp_nanos("goodfetch-bench-500-1700000000000000000.scope", 500),
            Some(1_700_000_000_000_000_000)
        );
        assert_eq!(
            parse_goodfetch_scope_stamp_nanos(
                "goodfetch-warm-500-3-1700000000000000000.scope",
                500
            ),
            Some(1_700_000_000_000_000_000)
        );
        assert_eq!(
            parse_goodfetch_scope_stamp_nanos(
                "goodfetch-warm-999-3-1700000000000000000.scope",
                500
            ),
            None
        );
    }
}
