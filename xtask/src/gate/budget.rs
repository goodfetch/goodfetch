//! Portable host-capacity detection and gate resource budgeting (`S1`, spec `#4312` / `#4328`).
//!
//! Serves `T1`, `T2`, and `T3` gates consistently across Linux `cgroup v2` hosts,
//! nested containers, GitHub Actions runners, macOS, and Windows:
//! - Parses Linux `cgroup v2` `cpuset.cpus.effective` (preserving non-contiguous
//!   CPU IDs) and intersects with ancestor `cpu.max` fractional quotas.
//! - Walks ancestor `cgroup v2` `memory.max` and `memory.high` limits up to the
//!   cgroup root and intersects the tightest finite ceiling with physical RAM.
//! - Falls back cleanly to OS logical parallelism, physical memory, and explicit
//!   thread/job caps on macOS, Windows, and Linux hosts without systemd user scopes.

use std::collections::BTreeSet;
use std::path::{Component, Path};
use std::process::Command as Process;

use anyhow::{Result, bail};

/// Default core target for `Standard` (`T1`/`T2`) gates when no override or
/// elastic policy overrides it.
pub(super) const DEFAULT_GATE_CORES: usize = 12;

/// Default minimum free disk space (GB) required before a gate starts (`#4201`).
pub(super) const DEFAULT_MIN_FREE_GB: u64 = 65;

/// Operating system family for gate resource isolation planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostOs {
    Linux,
    MacOs,
    Windows,
}

/// Gate budget profile selecting how the target CPU and memory allocation is
/// derived from effective host capacity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum BudgetProfile {
    /// Standard `T1`/`T2` merge-gate budget.
    #[default]
    Standard,
    /// `T3` `--mode quiet-window`: consumes full effective host capacity.
    T3QuietWindow,
    /// `T3` `--mode disjoint-cores`: portable half-host partition (`effective_cpus / 2`,
    /// proportional memory) so functional suites and fuzzing run disjoint from co-tenants.
    T3DisjointCores,
}

#[cfg(test)]
impl BudgetProfile {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::T3QuietWindow => "t3-quiet-window",
            Self::T3DisjointCores => "t3-disjoint-cores",
        }
    }
}

/// Parsed Linux `cgroup v2` constraints along the process's ancestor chain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CgroupV2Limits {
    /// Sorted, deduplicated effective CPU IDs from `cpuset.cpus.effective`.
    pub(super) effective_cpus: Option<Vec<usize>>,
    /// Tightest fractional CPU quota ceiling (`floor(quota / period)`, floored
    /// at 1) across the process's cgroup and its ancestors.
    pub(super) cpu_quota_cores: Option<usize>,
    /// Tightest finite memory ceiling (GiB) across `memory.max` and `memory.high`
    /// from the process's cgroup up to the cgroup v2 root.
    pub(super) memory_limit_gib: Option<u64>,
}

/// Effective capacity and rootless cgroup capability detected on a gate host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HostCapacity {
    pub(super) os: HostOs,
    /// Effective usable CPU count after intersecting `cpuset.cpus.effective`
    /// with any ancestor `cpu.max` quota.
    pub(super) total_cpus: usize,
    /// Ordered effective CPU IDs available to the gate. When empty (for
    /// compact test literals), callers treat the set as `0..total_cpus`.
    pub(super) effective_cpus: Vec<usize>,
    /// Effective usable memory (GiB) after intersecting physical RAM with the
    /// tightest finite ancestor `memory.max` / `memory.high` limit.
    pub(super) total_memory_gib: u64,
    pub(super) systemd_user_cgroup_v2: bool,
}

impl HostCapacity {
    /// Builds a capacity descriptor with contiguous CPU IDs `0..total_cpus`.
    #[cfg(test)]
    pub(super) fn simple(
        os: HostOs,
        total_cpus: usize,
        total_memory_gib: u64,
        systemd_user_cgroup_v2: bool,
    ) -> Self {
        let total_cpus = total_cpus.max(1);
        Self {
            os,
            total_cpus,
            effective_cpus: (0..total_cpus).collect(),
            total_memory_gib: total_memory_gib.max(1),
            systemd_user_cgroup_v2,
        }
    }

    fn effective_cpu_ids(&self) -> Vec<usize> {
        if self.effective_cpus.is_empty() {
            (0..self.total_cpus.max(1)).collect()
        } else {
            self.effective_cpus.clone()
        }
    }
}

/// Optional explicit overrides supplied via CLI flags or `GOODFETCH_GATE_*` /
/// `GOODFETCH_T3_*` variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct BudgetOverrides {
    pub(super) cores: Option<usize>,
    pub(super) cpus_spec: Option<String>,
    pub(super) memory_high_gib: Option<u64>,
}

impl BudgetOverrides {
    /// Validates explicit overrides, failing closed on zero or malformed CPU lists.
    pub(super) fn validate(&self) -> Result<()> {
        if let Some(0) = self.cores {
            bail!("core budget override must be a positive integer, not 0");
        }
        if let Some(0) = self.memory_high_gib {
            bail!("memory high override must be a positive integer (GiB), not 0");
        }
        if let Some(spec) = self.cpus_spec.as_deref() {
            parse_cpuset_list(spec)?;
        }
        Ok(())
    }
}

/// How the gate isolates its CPU and memory footprint on the host OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum IsolationMode {
    LinuxCgroupV2 {
        allowed_cpus: String,
        memory_high_gib: u64,
    },
    ExplicitCapsFallback {
        reason: &'static str,
    },
}

/// Explicit per-runner concurrency and memory grants derived deterministically
/// from a computed gate [`ResourceBudget`] (`S2`, spec `#4312` / `#4329`).
///
/// Delivered under the fingerprint-invariant `GOODFETCH_GATE_RUNTIME_GRANT_*`
/// prefix so varying worker counts across host/elastic budgets never busts
/// incremental gate-record reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RunnerGrants {
    pub(super) playwright_workers: usize,
    pub(super) docs_page_concurrency: usize,
    pub(super) docs_axe_concurrency: usize,
    pub(super) vitest_workers: usize,
    pub(super) pytest_workers: usize,
    pub(super) tlc_workers: usize,
    pub(super) tlc_heap_mb: u64,
    pub(super) miri_jobs: usize,
    pub(super) miri_threads: usize,
    pub(super) loom_jobs: usize,
    pub(super) loom_threads: usize,
}

impl RunnerGrants {
    /// Returns the `GOODFETCH_GATE_RUNTIME_GRANT_*` environment variable pairs
    /// exported for child runners inside a gate.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "consumed by S3 DAG executor (#4331) and S2 grant parity tests"
        )
    )]
    pub(super) fn env_vars(&self) -> [(&'static str, String); 11] {
        [
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS",
                self.playwright_workers.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_DOCS_PAGE_CONCURRENCY",
                self.docs_page_concurrency.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_DOCS_AXE_CONCURRENCY",
                self.docs_axe_concurrency.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS",
                self.vitest_workers.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS",
                self.pytest_workers.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_TLC_WORKERS",
                self.tlc_workers.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_TLC_HEAP_MB",
                self.tlc_heap_mb.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_MIRI_JOBS",
                self.miri_jobs.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_MIRI_THREADS",
                self.miri_threads.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_LOOM_JOBS",
                self.loom_jobs.to_string(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_GRANT_LOOM_THREADS",
                self.loom_threads.to_string(),
            ),
        ]
    }
}

/// Derives bounded per-runner worker and memory grants from the gate's
/// allocated CPU cores and `memory_high_gib` (`S2`, spec `#4312` / `#4329`).
pub(super) fn derive_runner_grants(allocated_cpus: usize, memory_high_gib: u64) -> RunnerGrants {
    let cores = allocated_cpus.max(1);
    let mem_gib = memory_high_gib.max(1);

    // Playwright: `clamp(budget_cores / 2, 2, 16)`.
    let playwright_workers = (cores / 2).clamp(2, 16);

    // Docs-site page concurrency and axe concurrency scale from Playwright's
    // worker grant and per-worker memory headroom so wide hosts accelerate
    // while low-RAM containers never OOM.
    let pw_u64 = u64::try_from(playwright_workers).unwrap_or(u64::MAX);
    let page_from_grant = ((playwright_workers * 2) / 3).clamp(2, 6);
    let page_mem_cap = usize::try_from((mem_gib / pw_u64).clamp(1, 6)).unwrap_or(6);
    let docs_page_concurrency = page_from_grant.min(page_mem_cap).max(1);

    let axe_from_pages = (docs_page_concurrency / 2).clamp(1, 3);
    let axe_mem_cap =
        usize::try_from((mem_gib / (pw_u64.saturating_mul(2))).clamp(1, 3)).unwrap_or(3);
    let docs_axe_concurrency = axe_from_pages.min(axe_mem_cap).max(1);

    // Vitest & pytest: `clamp(round(budget_cores * 0.65), 2, 12)` using exact
    // integer half-up rounding for shell parity.
    let vitest_workers = ((cores.saturating_mul(65) + 50) / 100).clamp(2, 12);
    let pytest_workers = vitest_workers;

    // TLC: bounded worker threads and JVM heap (25% of MemoryHigh, 512 MiB..16 GiB).
    let tlc_workers = (cores / 2).clamp(1, 12);
    let tlc_heap_mb = mem_gib.saturating_mul(256).clamp(512, 16_384);

    // Miri & Loom: bounded build jobs and libtest threads within CPU & RAM caps.
    let ram_cap = usize::try_from((mem_gib / 2).max(1)).unwrap_or(usize::MAX);
    let formal_cap = (cores / 2).clamp(1, 8).min(ram_cap).max(1);

    RunnerGrants {
        playwright_workers,
        docs_page_concurrency,
        docs_axe_concurrency,
        vitest_workers,
        pytest_workers,
        tlc_workers,
        tlc_heap_mb,
        miri_jobs: formal_cap,
        miri_threads: formal_cap,
        loom_jobs: formal_cap,
        loom_threads: formal_cap,
    }
}

/// Computed CPU, memory, and thread/job budget for a gate run (`#4201`, `#4328`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResourceBudget {
    pub(super) effective_cpus: usize,
    pub(super) effective_memory_gib: u64,
    pub(super) allocated_cpus: usize,
    pub(super) allowed_cpus_spec: String,
    pub(super) memory_high_gib: u64,
    pub(super) nextest_test_threads: usize,
    pub(super) cargo_build_jobs: usize,
    pub(super) grants: RunnerGrants,
    pub(super) isolation: IsolationMode,
}

/// Parses a Linux cpuset list (e.g. `"0-3,8,10-11"`) into sorted, deduplicated
/// CPU IDs. Fails on empty input, malformed numbers, or descending ranges.
pub(super) fn parse_cpuset_list(text: &str) -> Result<Vec<usize>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("cpuset list is empty");
    }
    let mut cpus = BTreeSet::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            bail!("malformed cpuset list `{trimmed}`: empty segment");
        }
        if let Some((start_raw, end_raw)) = token.split_once('-') {
            let start: usize = start_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid cpuset range start `{token}`"))?;
            let end: usize = end_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid cpuset range end `{token}`"))?;
            if start > end {
                bail!("descending cpuset range `{token}`");
            }
            for cpu in start..=end {
                cpus.insert(cpu);
            }
        } else {
            let cpu: usize = token
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid CPU id `{token}`"))?;
            cpus.insert(cpu);
        }
    }
    if cpus.is_empty() {
        bail!("cpuset list `{trimmed}` selected no CPUs");
    }
    Ok(cpus.into_iter().collect())
}

/// Formats an ordered list of CPU IDs into compact Linux cpuset syntax
/// (e.g. `[0, 1, 2, 4, 8, 9]` -> `"0-2,4,8-9"`).
pub(super) fn format_cpuset_list(cpus: &[usize]) -> String {
    if cpus.is_empty() {
        return "0".to_owned();
    }
    let mut ranges = Vec::new();
    let mut start = cpus[0];
    let mut prev = cpus[0];
    for &cpu in &cpus[1..] {
        if cpu == prev.saturating_add(1) {
            prev = cpu;
        } else {
            push_cpuset_range(&mut ranges, start, prev);
            start = cpu;
            prev = cpu;
        }
    }
    push_cpuset_range(&mut ranges, start, prev);
    ranges.join(",")
}

fn push_cpuset_range(ranges: &mut Vec<String>, start: usize, end: usize) {
    if start == end {
        ranges.push(start.to_string());
    } else {
        ranges.push(format!("{start}-{end}"));
    }
}

/// Parses Linux cgroup v2 `cpu.max` (`"<quota> <period>"`), returning `None`
/// for `"max"` and `Some(floor(quota / period).max(1))` for a finite quota.
pub(super) fn parse_cpu_max(text: &str) -> Result<Option<usize>> {
    let mut parts = text.split_whitespace();
    let Some(quota_raw) = parts.next() else {
        bail!("empty cpu.max");
    };
    let Some(period_raw) = parts.next() else {
        bail!("missing period in cpu.max `{}`", text.trim());
    };
    if parts.next().is_some() {
        bail!("unexpected trailing token in cpu.max `{}`", text.trim());
    }
    let period: u64 = period_raw
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid cpu.max period `{period_raw}`"))?;
    if period == 0 {
        bail!("zero cpu.max period");
    }
    if quota_raw == "max" {
        return Ok(None);
    }
    let quota: u64 = quota_raw
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid cpu.max quota `{quota_raw}`"))?;
    let cores = usize::try_from(quota / period).unwrap_or(usize::MAX).max(1);
    Ok(Some(cores))
}

/// Parses Linux cgroup v2 `memory.max` or `memory.high` bytes (`"max"` -> `None`).
pub(super) fn parse_cgroup_memory_bytes(text: &str) -> Result<Option<u64>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("empty cgroup memory limit");
    }
    if trimmed == "max" {
        return Ok(None);
    }
    let bytes: u64 = trimmed
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid cgroup memory limit `{trimmed}`"))?;
    Ok(Some(bytes))
}

/// Extracts the unified cgroup v2 relative path from `/proc/self/cgroup`
/// (`0::<path>`).
pub(super) fn parse_proc_self_cgroup_v2_path(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix("0::")?;
        Some(rest.trim())
    })
}

/// Walks the Linux `cgroup v2` hierarchy from the process's leaf cgroup up to
/// `cgroup_root`, collecting effective CPUs, tightest `cpu.max` quota, and
/// tightest `memory.max` / `memory.high` ceiling. Missing or invalid files are
/// ignored cleanly so callers fall back to host totals.
pub(super) fn read_linux_cgroup_limits(
    cgroup_root: &Path,
    proc_self_cgroup: &str,
) -> CgroupV2Limits {
    let Some(rel_raw) = parse_proc_self_cgroup_v2_path(proc_self_cgroup) else {
        return CgroupV2Limits::default();
    };
    let mut chain = Vec::new();
    let mut current = cgroup_root.to_path_buf();
    chain.push(current.clone());
    for component in Path::new(rel_raw).components() {
        if let Component::Normal(segment) = component {
            current.push(segment);
            chain.push(current.clone());
        }
    }

    let mut effective_cpus: Option<Vec<usize>> = None;
    let mut cpu_quota_cores: Option<usize> = None;
    let mut min_memory_bytes: Option<u64> = None;

    // Walk leaf -> root so `cpuset.cpus.effective` picks the closest effective
    // set while `cpu.max` and `memory.{max,high}` intersect every ancestor.
    for dir in chain.iter().rev() {
        if effective_cpus.is_none()
            && let Ok(raw) = std::fs::read_to_string(dir.join("cpuset.cpus.effective"))
            && let Ok(parsed) = parse_cpuset_list(&raw)
        {
            effective_cpus = Some(parsed);
        }
        if let Ok(raw) = std::fs::read_to_string(dir.join("cpu.max"))
            && let Ok(Some(cores)) = parse_cpu_max(&raw)
        {
            cpu_quota_cores = Some(cpu_quota_cores.map_or(cores, |prev| prev.min(cores)));
        }
        for file in ["memory.max", "memory.high"] {
            if let Ok(raw) = std::fs::read_to_string(dir.join(file))
                && let Ok(Some(bytes)) = parse_cgroup_memory_bytes(&raw)
            {
                min_memory_bytes = Some(min_memory_bytes.map_or(bytes, |prev| prev.min(bytes)));
            }
        }
    }

    let memory_limit_gib = min_memory_bytes.map(|bytes| (bytes / 1_073_741_824).max(1));
    CgroupV2Limits {
        effective_cpus,
        cpu_quota_cores,
        memory_limit_gib,
    }
}

/// Combines OS logical parallelism and physical RAM with Linux `cgroup v2`
/// limits into a portable [`HostCapacity`].
pub(super) fn resolve_host_capacity(
    os: HostOs,
    logical_cpus: usize,
    physical_memory_gib: u64,
    cgroup: &CgroupV2Limits,
    systemd_user_cgroup_v2: bool,
) -> HostCapacity {
    let logical_cpus = logical_cpus.max(1);
    let physical_memory_gib = physical_memory_gib.max(1);

    let effective_cpus = match (os, &cgroup.effective_cpus) {
        (HostOs::Linux, Some(list)) if !list.is_empty() => list.clone(),
        _ => (0..logical_cpus).collect(),
    };
    let cpuset_count = effective_cpus.len().max(1);
    let total_cpus = match (os, cgroup.cpu_quota_cores) {
        (HostOs::Linux, Some(quota)) => cpuset_count.min(quota.max(1)).max(1),
        _ => cpuset_count,
    };
    let total_memory_gib = match (os, cgroup.memory_limit_gib) {
        (HostOs::Linux, Some(limit)) => physical_memory_gib.min(limit.max(1)).max(1),
        _ => physical_memory_gib,
    };

    HostCapacity {
        os,
        total_cpus,
        effective_cpus,
        total_memory_gib,
        systemd_user_cgroup_v2: os == HostOs::Linux && systemd_user_cgroup_v2,
    }
}

/// Computes the gate's dynamic CPU/RAM budget and `NEXTEST_TEST_THREADS` /
/// `CARGO_BUILD_JOBS` caps for the standard `T1`/`T2` profile.
#[cfg(test)]
pub(super) fn compute_budget(host: &HostCapacity, overrides: BudgetOverrides) -> ResourceBudget {
    compute_budget_for_profile(host, BudgetProfile::Standard, overrides)
}

/// Computes the gate's portable CPU/RAM budget for `profile` (`Standard`,
/// `T3QuietWindow`, or `T3DisjointCores`) and explicit `overrides`.
pub(super) fn compute_budget_for_profile(
    host: &HostCapacity,
    profile: BudgetProfile,
    overrides: BudgetOverrides,
) -> ResourceBudget {
    let effective_cpus_count = host.total_cpus.max(1);
    let effective_memory_gib = host.total_memory_gib.max(1);
    let effective_ids = host.effective_cpu_ids();

    let default_cores = match profile {
        BudgetProfile::Standard => DEFAULT_GATE_CORES,
        BudgetProfile::T3QuietWindow => effective_cpus_count,
        BudgetProfile::T3DisjointCores => (effective_cpus_count / 2).max(1),
    };
    let requested_cores = overrides.cores.unwrap_or(default_cores).max(1);
    let allocated_cpus = requested_cores.min(effective_cpus_count);

    let allowed_cpus_spec = overrides.cpus_spec.unwrap_or_else(|| {
        let count = allocated_cpus.min(effective_ids.len());
        format_cpuset_list(&effective_ids[..count])
    });

    let memory_high_gib = overrides.memory_high_gib.map_or_else(
        || {
            let proportional =
                effective_memory_gib * (allocated_cpus as u64) / (effective_cpus_count as u64);
            let floored = if effective_memory_gib >= 4 {
                proportional.max(4)
            } else {
                proportional.max(1)
            };
            floored.min(effective_memory_gib)
        },
        |explicit| explicit.max(1),
    );

    let ram_cap = usize::try_from((memory_high_gib / 2).max(1)).unwrap_or(usize::MAX);
    let cargo_build_jobs = allocated_cpus.min(ram_cap).max(1);
    let nextest_test_threads = allocated_cpus.min(ram_cap).max(1);
    let grants = derive_runner_grants(allocated_cpus, memory_high_gib);

    let isolation = match host.os {
        HostOs::Linux if host.systemd_user_cgroup_v2 => IsolationMode::LinuxCgroupV2 {
            allowed_cpus: allowed_cpus_spec.clone(),
            memory_high_gib,
        },
        HostOs::Linux => IsolationMode::ExplicitCapsFallback {
            reason: "systemd-run --user --scope unavailable",
        },
        HostOs::MacOs => IsolationMode::ExplicitCapsFallback {
            reason: "macOS has no cgroup v2; using explicit thread/job caps",
        },
        HostOs::Windows => IsolationMode::ExplicitCapsFallback {
            reason: "Windows uses explicit thread/job caps",
        },
    };

    ResourceBudget {
        effective_cpus: effective_cpus_count,
        effective_memory_gib,
        allocated_cpus,
        allowed_cpus_spec,
        memory_high_gib,
        nextest_test_threads,
        cargo_build_jobs,
        grants,
        isolation,
    }
}

/// Detects the current host's OS, effective CPU set/count, effective memory,
/// and rootless systemd cgroup v2 capability for `xtask gate host-check`.
#[cfg(test)]
pub(super) fn detect_host_capacity() -> HostCapacity {
    detect_host_capacity_with_paths(None, None)
}

/// Detects host capacity, optionally reading Linux cgroup v2 limits from
/// custom paths (used by shell-bootstrap parity tests).
pub(super) fn detect_host_capacity_with_paths(
    cgroup_root: Option<&Path>,
    proc_cgroup: Option<&Path>,
) -> HostCapacity {
    let os = if cfg!(target_os = "linux") {
        HostOs::Linux
    } else if cfg!(target_os = "macos") {
        HostOs::MacOs
    } else {
        HostOs::Windows
    };
    let logical_cpus = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    let physical_memory_gib = detect_physical_memory_gib(os).unwrap_or(8);
    let cgroup = if os == HostOs::Linux {
        let root = cgroup_root.unwrap_or_else(|| Path::new("/sys/fs/cgroup"));
        let proc_path = proc_cgroup.unwrap_or_else(|| Path::new("/proc/self/cgroup"));
        std::fs::read_to_string(proc_path)
            .map(|proc_cg| read_linux_cgroup_limits(root, &proc_cg))
            .unwrap_or_default()
    } else {
        CgroupV2Limits::default()
    };
    let systemd_user_cgroup_v2 = os == HostOs::Linux
        && Process::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                "-p",
                "MemoryAccounting=yes",
                "--",
                "true",
            ])
            .status()
            .is_ok_and(|status| status.success());
    resolve_host_capacity(
        os,
        logical_cpus,
        physical_memory_gib,
        &cgroup,
        systemd_user_cgroup_v2,
    )
}

fn detect_physical_memory_gib(os: HostOs) -> Option<u64> {
    match os {
        HostOs::Linux => {
            let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
            parse_meminfo_total_gib(&meminfo)
        }
        HostOs::MacOs => {
            let output = Process::new("sysctl")
                .args(["-n", "hw.memsize"])
                .output()
                .ok()?;
            let bytes: u64 = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse()
                .ok()?;
            Some((bytes / 1_073_741_824).max(1))
        }
        HostOs::Windows => None,
    }
}

pub(super) fn parse_meminfo_total_gib(meminfo: &str) -> Option<u64> {
    let kib: u64 = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some((kib / 1_048_576).max(1))
}

/// Renders a [`ResourceBudget`] as `key=value` lines.
pub(super) fn render_budget(budget: &ResourceBudget) -> String {
    let isolation = match &budget.isolation {
        IsolationMode::LinuxCgroupV2 { .. } => "linux-cgroup-v2",
        IsolationMode::ExplicitCapsFallback { .. } => "explicit-caps-fallback",
    };
    let g = &budget.grants;
    format!(
        "effective_cpus={}\neffective_memory_gib={}\nallocated_cpus={}\nallowed_cpus={}\nmemory_high_gib={}\nnextest_test_threads={}\ncargo_build_jobs={}\nplaywright_workers={}\ndocs_page_concurrency={}\ndocs_axe_concurrency={}\nvitest_workers={}\npytest_workers={}\ntlc_workers={}\ntlc_heap_mb={}\nmiri_jobs={}\nmiri_threads={}\nloom_jobs={}\nloom_threads={}\nmin_free_gb={}\nisolation={isolation}",
        budget.effective_cpus,
        budget.effective_memory_gib,
        budget.allocated_cpus,
        budget.allowed_cpus_spec,
        budget.memory_high_gib,
        budget.nextest_test_threads,
        budget.cargo_build_jobs,
        g.playwright_workers,
        g.docs_page_concurrency,
        g.docs_axe_concurrency,
        g.vitest_workers,
        g.pytest_workers,
        g.tlc_workers,
        g.tlc_heap_mb,
        g.miri_jobs,
        g.miri_threads,
        g.loom_jobs,
        g.loom_threads,
        DEFAULT_MIN_FREE_GB,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpuset_parsing_and_formatting_preserve_non_contiguous_ids() {
        let parsed = parse_cpuset_list("0-1, 4, 8-10, 4, 15").expect("valid cpuset");
        assert_eq!(parsed, vec![0, 1, 4, 8, 9, 10, 15]);
        assert_eq!(format_cpuset_list(&parsed), "0-1,4,8-10,15");
        assert_eq!(format_cpuset_list(&[7]), "7");
        assert_eq!(format_cpuset_list(&[2, 3, 4]), "2-4");

        assert!(parse_cpuset_list("").is_err());
        assert!(parse_cpuset_list("4-2").is_err());
        assert!(parse_cpuset_list("0,,2").is_err());
        assert!(parse_cpuset_list("abc").is_err());
    }

    #[test]
    fn cpu_max_parsing_floors_fractional_quotas_at_one() {
        assert_eq!(parse_cpu_max("max 100000").unwrap(), None);
        assert_eq!(parse_cpu_max("350000 100000").unwrap(), Some(3));
        assert_eq!(parse_cpu_max("50000 100000").unwrap(), Some(1));
        assert_eq!(parse_cpu_max("0 100000").unwrap(), Some(1));
        assert_eq!(parse_cpu_max("1200000 100000").unwrap(), Some(12));

        assert!(parse_cpu_max("").is_err());
        assert!(parse_cpu_max("100000 0").is_err());
        assert!(parse_cpu_max("100000").is_err());
        assert!(parse_cpu_max("abc 100000").is_err());
    }

    #[test]
    fn cgroup_v2_reader_intersects_ancestors_and_falls_back_on_invalid_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let slice = root.join("user.slice/goodfetch.slice");
        let leaf = slice.join("gate.scope");
        std::fs::create_dir_all(&leaf).unwrap();

        // Ancestor tightens memory.high to 24 GiB and cpu.max to 6.5 cores.
        std::fs::write(root.join("memory.max"), "max\n").unwrap();
        std::fs::write(slice.join("memory.high"), format!("{}\n", 24u64 << 30)).unwrap();
        std::fs::write(slice.join("cpu.max"), "650000 100000\n").unwrap();

        // Leaf has non-contiguous cpuset of 8 CPUs, looser memory.max (40 GiB),
        // and unbounded cpu.max.
        std::fs::write(leaf.join("cpuset.cpus.effective"), "2-5,10-11,16,20\n").unwrap();
        std::fs::write(leaf.join("memory.max"), format!("{}\n", 40u64 << 30)).unwrap();
        std::fs::write(leaf.join("cpu.max"), "max 100000\n").unwrap();

        let limits = read_linux_cgroup_limits(root, "0::/user.slice/goodfetch.slice/gate.scope\n");
        assert_eq!(
            limits.effective_cpus,
            Some(vec![2, 3, 4, 5, 10, 11, 16, 20])
        );
        assert_eq!(limits.cpu_quota_cores, Some(6));
        assert_eq!(limits.memory_limit_gib, Some(24));

        // Resolving against a 32-core / 128 GiB host yields 6 CPUs (from quota)
        // and 24 GiB RAM (from ancestor memory.high), slicing non-contiguous CPUs.
        let capacity = resolve_host_capacity(HostOs::Linux, 32, 128, &limits, true);
        assert_eq!(capacity.total_cpus, 6);
        assert_eq!(capacity.total_memory_gib, 24);
        let budget = compute_budget(&capacity, BudgetOverrides::default());
        assert_eq!(budget.allocated_cpus, 6);
        assert_eq!(budget.allowed_cpus_spec, "2-5,10-11");
        assert_eq!(budget.memory_high_gib, 24);
        assert_eq!(budget.nextest_test_threads, 6);
        assert_eq!(budget.cargo_build_jobs, 6);
        assert_eq!(
            budget.isolation,
            IsolationMode::LinuxCgroupV2 {
                allowed_cpus: "2-5,10-11".to_owned(),
                memory_high_gib: 24,
            }
        );

        // Missing or corrupted cgroup files fall back cleanly to host totals.
        let bad_dir = tempfile::tempdir().expect("tempdir");
        let bad_leaf = bad_dir.path().join("broken");
        std::fs::create_dir_all(&bad_leaf).unwrap();
        std::fs::write(bad_leaf.join("cpuset.cpus.effective"), "not-a-cpuset").unwrap();
        std::fs::write(bad_leaf.join("cpu.max"), "bogus 0").unwrap();
        std::fs::write(bad_leaf.join("memory.max"), "nan").unwrap();

        let bad_limits = read_linux_cgroup_limits(bad_dir.path(), "0::/broken\n");
        assert_eq!(bad_limits, CgroupV2Limits::default());
        let fallback_cap = resolve_host_capacity(HostOs::Linux, 8, 32, &bad_limits, false);
        assert_eq!(fallback_cap.total_cpus, 8);
        assert_eq!(fallback_cap.effective_cpus, (0..8).collect::<Vec<_>>());
        assert_eq!(fallback_cap.total_memory_gib, 32);
        let fallback_budget = compute_budget(&fallback_cap, BudgetOverrides::default());
        assert_eq!(fallback_budget.allocated_cpus, 8);
        assert_eq!(fallback_budget.allowed_cpus_spec, "0-7");
        assert_eq!(fallback_budget.memory_high_gib, 32);
        assert!(matches!(
            fallback_budget.isolation,
            IsolationMode::ExplicitCapsFallback { .. }
        ));
    }

    #[test]
    fn platform_profiles_and_t3_modes_are_deterministic() {
        // 1. Unprivileged Linux container / GHA runner (4 cores, 16 GiB, no systemd).
        let gha = compute_budget(
            &HostCapacity::simple(HostOs::Linux, 4, 16, false),
            BudgetOverrides::default(),
        );
        assert_eq!(gha.allocated_cpus, 4);
        assert_eq!(gha.allowed_cpus_spec, "0-3");
        assert_eq!(gha.memory_high_gib, 16);
        assert_eq!(gha.nextest_test_threads, 4);
        assert_eq!(gha.cargo_build_jobs, 4);
        assert!(matches!(
            gha.isolation,
            IsolationMode::ExplicitCapsFallback { .. }
        ));

        // 2. macOS & Windows laptops.
        for os in [HostOs::MacOs, HostOs::Windows] {
            let laptop = compute_budget(
                &HostCapacity::simple(os, 10, 32, true),
                BudgetOverrides::default(),
            );
            assert_eq!(laptop.allocated_cpus, 10);
            assert_eq!(laptop.allowed_cpus_spec, "0-9");
            assert_eq!(laptop.memory_high_gib, 32);
            assert_eq!(laptop.nextest_test_threads, 10);
            assert_eq!(laptop.cargo_build_jobs, 10);
            assert!(matches!(
                laptop.isolation,
                IsolationMode::ExplicitCapsFallback { .. }
            ));
        }

        // 3. T3 quiet-window consumes full effective host capacity.
        let host32 = HostCapacity::simple(HostOs::Linux, 32, 122, true);
        let quiet = compute_budget_for_profile(
            &host32,
            BudgetProfile::T3QuietWindow,
            BudgetOverrides::default(),
        );
        assert_eq!(quiet.allocated_cpus, 32);
        assert_eq!(quiet.allowed_cpus_spec, "0-31");
        assert_eq!(quiet.memory_high_gib, 122);
        assert_eq!(quiet.nextest_test_threads, 32);
        assert_eq!(quiet.cargo_build_jobs, 32);

        // 4. T3 disjoint-cores takes portable half-host partition.
        let disjoint = compute_budget_for_profile(
            &host32,
            BudgetProfile::T3DisjointCores,
            BudgetOverrides::default(),
        );
        assert_eq!(disjoint.allocated_cpus, 16);
        assert_eq!(disjoint.allowed_cpus_spec, "0-15");
        assert_eq!(disjoint.memory_high_gib, 61);
        assert_eq!(disjoint.nextest_test_threads, 16);
        assert_eq!(disjoint.cargo_build_jobs, 16);

        // 5. Explicit T3 overrides take precedence and invalid values fail closed.
        let overridden = compute_budget_for_profile(
            &host32,
            BudgetProfile::T3DisjointCores,
            BudgetOverrides {
                cores: Some(8),
                cpus_spec: Some("2-5,10-13".to_owned()),
                memory_high_gib: Some(32),
            },
        );
        assert_eq!(overridden.allocated_cpus, 8);
        assert_eq!(overridden.allowed_cpus_spec, "2-5,10-13");
        assert_eq!(overridden.memory_high_gib, 32);

        assert!(
            BudgetOverrides {
                cores: Some(0),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            BudgetOverrides {
                memory_high_gib: Some(0),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            BudgetOverrides {
                cpus_spec: Some("5-2".to_owned()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn runner_grants_scale_across_representative_budgets_and_respect_ram_bounds() {
        // 4 cores / 16 GiB (GHA runner / small laptop)
        let g4 = derive_runner_grants(4, 16);
        assert_eq!(g4.playwright_workers, 2);
        assert_eq!(g4.docs_page_concurrency, 2);
        assert_eq!(g4.docs_axe_concurrency, 1);
        assert_eq!(g4.vitest_workers, 3);
        assert_eq!(g4.pytest_workers, 3);
        assert_eq!(g4.tlc_workers, 2);
        assert_eq!(g4.tlc_heap_mb, 4096);
        assert_eq!(g4.miri_jobs, 2);
        assert_eq!(g4.miri_threads, 2);
        assert_eq!(g4.loom_jobs, 2);
        assert_eq!(g4.loom_threads, 2);

        // 12 cores / 45 GiB (CCX53 shared gate sweet spot)
        let g12 = derive_runner_grants(12, 45);
        assert_eq!(g12.playwright_workers, 6);
        assert_eq!(g12.docs_page_concurrency, 4);
        assert_eq!(g12.docs_axe_concurrency, 2);
        assert_eq!(g12.vitest_workers, 8);
        assert_eq!(g12.pytest_workers, 8);
        assert_eq!(g12.tlc_workers, 6);
        assert_eq!(g12.tlc_heap_mb, 11_520);
        assert_eq!(g12.miri_jobs, 6);
        assert_eq!(g12.miri_threads, 6);
        assert_eq!(g12.loom_jobs, 6);
        assert_eq!(g12.loom_threads, 6);

        // 20 cores / 76 GiB (overlap threshold)
        let g20 = derive_runner_grants(20, 76);
        assert_eq!(g20.playwright_workers, 10);
        assert_eq!(g20.docs_page_concurrency, 6);
        assert_eq!(g20.docs_axe_concurrency, 3);
        assert_eq!(g20.vitest_workers, 12);
        assert_eq!(g20.pytest_workers, 12);
        assert_eq!(g20.tlc_workers, 10);
        assert_eq!(g20.tlc_heap_mb, 16_384);
        assert_eq!(g20.miri_jobs, 8);
        assert_eq!(g20.miri_threads, 8);
        assert_eq!(g20.loom_jobs, 8);
        assert_eq!(g20.loom_threads, 8);

        // 28 cores / 106 GiB (idle CCX53 elastic budget)
        let g28 = derive_runner_grants(28, 106);
        assert_eq!(g28.playwright_workers, 14);
        assert_eq!(g28.docs_page_concurrency, 6);
        assert_eq!(g28.docs_axe_concurrency, 3);
        assert_eq!(g28.vitest_workers, 12);
        assert_eq!(g28.pytest_workers, 12);
        assert_eq!(g28.tlc_workers, 12);
        assert_eq!(g28.tlc_heap_mb, 16_384);
        assert_eq!(g28.miri_jobs, 8);
        assert_eq!(g28.miri_threads, 8);
        assert_eq!(g28.loom_jobs, 8);
        assert_eq!(g28.loom_threads, 8);

        // Tight RAM (12 cores / 12 GiB) clamps docs page/axe concurrency safely.
        let tight = derive_runner_grants(12, 12);
        assert_eq!(tight.playwright_workers, 6);
        assert_eq!(tight.docs_page_concurrency, 2);
        assert_eq!(tight.docs_axe_concurrency, 1);
        assert_eq!(tight.tlc_heap_mb, 3072);

        // Very tight RAM (12 cores / 4 GiB) clamps Miri/Loom to RAM cap (2).
        let tiny_ram = derive_runner_grants(12, 4);
        assert_eq!(tiny_ram.miri_jobs, 2);
        assert_eq!(tiny_ram.miri_threads, 2);
        assert_eq!(tiny_ram.loom_jobs, 2);
        assert_eq!(tiny_ram.loom_threads, 2);
        assert_eq!(tiny_ram.tlc_heap_mb, 1024);

        // Extreme high core count (64 cores) clamps Playwright at 16, Vitest/pytest at 12.
        let huge = derive_runner_grants(64, 256);
        assert_eq!(huge.playwright_workers, 16);
        assert_eq!(huge.vitest_workers, 12);
        assert_eq!(huge.pytest_workers, 12);
        assert_eq!(huge.tlc_workers, 12);
    }
}
