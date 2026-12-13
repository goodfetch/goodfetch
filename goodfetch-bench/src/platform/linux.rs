//! Native Linux [`crate::HostBackend`] backed by rootless user `cgroup v2`
//! scopes, Linux PSI, `/proc` accounting, and `POSIX_FADV_DONTNEED` (#4153).
//!
//! Size: one concern, the native Linux `HostBackend` implementation (host calm
//! probes, two-tier identity metadata, persistent cgroup v2 containment,
//! decoupled `waitid` timing, and `/proc` + cgroup process-tree accounting).

pub mod parse;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::types::{CpuTopology, ListenOverflowCounters, PhysicalCore};

pub use parse::{
    CgroupCpuStat, ProcPidCpuTicks, ProcStatCpuTicks, classify_thermal_millicelsius,
    compute_cpu_idle_percent, compute_disk_busy_percent, compute_reserved_cores_idle_percent,
    format_allowed_cpus, parse_cgroup_v2_path, parse_cpu_stat, parse_diskstats_io_ms,
    parse_meminfo, parse_proc_pid_stat_cpu_ticks, parse_proc_stat_cpu, parse_proc_stat_per_cpu,
    parse_psi_some_avg10, parse_smaps_rollup,
};

/// Parses `inactive_file <bytes>` from Linux `cgroup v2` `memory.stat`.
#[must_use]
pub fn parse_cgroup_memory_stat_inactive_file(raw: &str) -> Option<u64> {
    raw.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(val)) = (parts.next(), parts.next()) else {
            return None;
        };
        (key == "inactive_file")
            .then(|| val.parse::<u64>().ok())
            .flatten()
    })
}

/// Computes `cgroup v2` working set bytes (`memory.current - inactive_file`).
#[must_use]
pub const fn compute_cgroup_working_set_bytes(
    memory_current: u64,
    inactive_file: Option<u64>,
) -> u64 {
    match inactive_file {
        Some(inactive) => memory_current.saturating_sub(inactive),
        None => memory_current,
    }
}

/// Parses whitespace-separated child PIDs from `/proc/<pid>/task/<tid>/children`.
#[must_use]
pub fn parse_proc_children_line(raw: &str) -> Vec<u32> {
    raw.split_whitespace()
        .filter_map(|tok| tok.parse::<u32>().ok())
        .collect()
}

/// Parses PPID from a `/proc/<pid>/stat` line, safely skipping parenthesized `comm`.
#[must_use]
pub fn parse_ppid_from_stat(stat: &str) -> Option<u32> {
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.split_whitespace().nth(1)?.parse::<u32>().ok()
}

/// Walks recursive child processes starting at `root_pid` inside `proc_root`
/// (typically `/proc`), preferring `/proc/<pid>/task/*/children` and falling
/// back to PPID links from `/proc/*/stat` when the kernel omits `task/*/children`.
/// Never filters by `pgid`.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous /proc filesystem tree traversal for process-tree metrology (STYLE.md)"
)]
#[must_use]
pub fn collect_proc_children_in_root(proc_root: &Path, root_pid: u32) -> Vec<u32> {
    let mut visited = BTreeSet::new();
    let mut stack = vec![root_pid];
    let mut out = Vec::new();
    let mut saw_task_children_file = false;

    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        out.push(pid);
        let task_dir = proc_root.join(pid.to_string()).join("task");
        if let Ok(entries) = std::fs::read_dir(task_dir) {
            for entry in entries.flatten() {
                let children_path = entry.path().join("children");
                if let Ok(raw) = std::fs::read_to_string(children_path) {
                    saw_task_children_file = true;
                    stack.extend(parse_proc_children_line(&raw));
                }
            }
        }
    }

    if saw_task_children_file {
        return out;
    }

    // Kernel built without CONFIG_CHECKPOINT_RESTORE omits `/proc/<pid>/task/*/children`:
    // traverse recursive parent->child PPID links across `/proc/*/stat` (still never pgid-filtered).
    let mut children_map: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(proc_root) {
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let stat_path = entry.path().join("stat");
            if let Ok(stat) = std::fs::read_to_string(stat_path)
                && let Some(ppid) = parse_ppid_from_stat(&stat)
            {
                children_map.entry(ppid).or_default().push(pid);
            }
        }
    }

    let mut fallback_visited = BTreeSet::new();
    let mut fallback_stack = vec![root_pid];
    let mut fallback_out = Vec::new();
    while let Some(pid) = fallback_stack.pop() {
        if fallback_visited.insert(pid) {
            fallback_out.push(pid);
            if let Some(kids) = children_map.get(&pid) {
                fallback_stack.extend(kids.iter().copied());
            }
        }
    }
    fallback_out
}

/// Parses a Linux kernel CPU list (such as `"0-3,8,10-11"`) into sorted,
/// deduplicated logical CPU IDs (#4690).
#[must_use]
pub fn parse_cpu_list(raw: &str) -> Vec<u32> {
    let mut cpus = BTreeSet::new();
    for segment in raw.trim().split(',') {
        let token = segment.trim();
        if token.is_empty() {
            continue;
        }
        if let Some((start_s, end_s)) = token.split_once('-') {
            if let (Ok(start), Ok(end)) =
                (start_s.trim().parse::<u32>(), end_s.trim().parse::<u32>())
                && start <= end
            {
                for cpu in start..=end {
                    cpus.insert(cpu);
                }
            }
        } else if let Ok(cpu) = token.parse::<u32>() {
            cpus.insert(cpu);
        }
    }
    cpus.into_iter().collect()
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CoreGroupKey {
    Siblings {
        numa_node: u32,
        package_id: u32,
        siblings: Vec<u32>,
    },
    PackageCore {
        numa_node: u32,
        package_id: u32,
        core_id: u32,
    },
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous sysfs CPU topology inspection for SMT/NUMA core pinning (STYLE.md)"
)]
fn read_online_cpu_ids(cpu_root: &Path) -> Option<BTreeSet<u32>> {
    let entries = std::fs::read_dir(cpu_root).ok()?;
    let mut cpu_ids = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if let Some(rest) = text.strip_prefix("cpu")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Ok(cpu_id) = rest.parse::<u32>()
        {
            // Respect offline CPUs when `/sys/devices/system/cpu/cpu<N>/online` exists.
            let online_path = entry.path().join("online");
            if let Ok(online) = std::fs::read_to_string(&online_path)
                && online.trim() == "0"
            {
                continue;
            }
            cpu_ids.insert(cpu_id);
        }
    }
    (!cpu_ids.is_empty()).then_some(cpu_ids)
}

/// Discovers SMT- and NUMA-aware [`CpuTopology`] from a Linux `/sys`-shaped
/// root directory (`<sys_root>/devices/system/{cpu,node}`) (#4690).
///
/// Deduplicates SMT sibling threads using each CPU's `topology/thread_siblings_list`
/// (falling back to `(physical_package_id, core_id)` when `thread_siblings_list`
/// is absent) and maps each physical core to its NUMA node from `node/node*/cpulist`.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous sysfs CPU topology inspection for SMT/NUMA core pinning (STYLE.md)"
)]
#[must_use]
pub fn discover_cpu_topology_in_root(sys_root: &Path) -> Option<CpuTopology> {
    let cpu_root = sys_root.join("devices/system/cpu");
    let cpu_ids = read_online_cpu_ids(&cpu_root)?;

    let mut cpu_to_numa: BTreeMap<u32, u32> = BTreeMap::new();
    if let Ok(node_entries) = std::fs::read_dir(sys_root.join("devices/system/node")) {
        for entry in node_entries.flatten() {
            let name = entry.file_name();
            let text = name.to_string_lossy();
            let Some(rest) = text.strip_prefix("node") else {
                continue;
            };
            let Ok(node_id) = rest.parse::<u32>() else {
                continue;
            };
            if let Ok(raw) = std::fs::read_to_string(entry.path().join("cpulist")) {
                for cpu in parse_cpu_list(&raw) {
                    cpu_to_numa.insert(cpu, node_id);
                }
            }
        }
    }

    // Group logical CPUs into physical cores keyed by sibling set (or package+core
    // fallback when `thread_siblings_list` is absent or empty).
    let mut by_core_key: BTreeMap<CoreGroupKey, PhysicalCore> = BTreeMap::new();
    for &cpu_id in &cpu_ids {
        let topo_dir = cpu_root.join(format!("cpu{cpu_id}/topology"));
        let package_id = std::fs::read_to_string(topo_dir.join("physical_package_id"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let core_id = std::fs::read_to_string(topo_dir.join("core_id"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(cpu_id);
        let mut siblings = std::fs::read_to_string(topo_dir.join("thread_siblings_list"))
            .ok()
            .map(|raw| parse_cpu_list(&raw))
            .unwrap_or_default();
        siblings.retain(|id| cpu_ids.contains(id));
        siblings.sort_unstable();
        siblings.dedup();

        if let Some(&primary_cpu) = siblings.first() {
            let numa_node = cpu_to_numa
                .get(&primary_cpu)
                .or_else(|| cpu_to_numa.get(&cpu_id))
                .copied()
                .unwrap_or(0);
            let key = CoreGroupKey::Siblings {
                numa_node,
                package_id,
                siblings: siblings.clone(),
            };
            by_core_key.entry(key).or_insert(PhysicalCore {
                numa_node,
                package_id,
                core_id,
                primary_cpu,
                thread_siblings: siblings,
            });
        } else {
            let numa_node = cpu_to_numa.get(&cpu_id).copied().unwrap_or(0);
            let key = CoreGroupKey::PackageCore {
                numa_node,
                package_id,
                core_id,
            };
            by_core_key
                .entry(key)
                .and_modify(|core| {
                    if !core.thread_siblings.contains(&cpu_id) {
                        core.thread_siblings.push(cpu_id);
                        core.thread_siblings.sort_unstable();
                    }
                    core.primary_cpu = core.primary_cpu.min(cpu_id);
                })
                .or_insert(PhysicalCore {
                    numa_node,
                    package_id,
                    core_id,
                    primary_cpu: cpu_id,
                    thread_siblings: vec![cpu_id],
                });
        }
    }

    let cores: Vec<PhysicalCore> = by_core_key.into_values().collect();
    (!cores.is_empty()).then(|| CpuTopology::from_physical_cores(cores))
}

/// Parses `TcpExt` `ListenOverflows` and `ListenDrops` counters from Linux
/// `/proc/net/netstat` (#4690).
#[must_use]
pub fn parse_netstat_listen_overflows(raw: &str) -> Option<ListenOverflowCounters> {
    let mut lines = raw.lines();
    while let Some(header_line) = lines.next() {
        let Some(header_rest) = header_line.strip_prefix("TcpExt:") else {
            continue;
        };
        let values_line = lines.next()?;
        let values_rest = values_line.strip_prefix("TcpExt:")?;
        let mut listen_overflows = None;
        let mut listen_drops = None;
        for (key, val) in header_rest
            .split_whitespace()
            .zip(values_rest.split_whitespace())
        {
            match key {
                "ListenOverflows" => listen_overflows = val.parse::<u64>().ok(),
                "ListenDrops" => listen_drops = val.parse::<u64>().ok(),
                _ => {}
            }
        }
        return Some(ListenOverflowCounters {
            listen_overflows: listen_overflows?,
            listen_drops: listen_drops.unwrap_or(0),
        });
    }
    None
}

/// Aggregated `/proc/<pid>/smaps_rollup` reading across a live process tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinuxSmapsAggregate {
    /// Sum of proportional set size (`Pss`) across all readable PIDs in bytes.
    pub total_pss_bytes: u64,
    /// Sum of unique set size (`Private_Clean + Private_Dirty`) across all readable PIDs in bytes.
    pub total_uss_bytes: u64,
    /// Sum of anonymous RSS (`Anonymous`) across all readable PIDs in bytes.
    pub total_anon_bytes: u64,
    /// Whether at least one process produced a readable `Pss` value.
    pub saw_any: bool,
    /// Count of PIDs that returned `PermissionDenied` on `smaps_rollup`.
    pub denied_count: usize,
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench Linux backend is synchronous and reads /proc, /sys, and cgroup v2 files with blocking I/O and clocks (STYLE.md)"
)]
mod native {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::{File, OpenOptions};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use crate::backend::{HostBackend, IdentityContext};
    use crate::identity::{HostIdentity, HostSystemMetadata, format_utc_now};
    use crate::platform::linux::parse::{
        CgroupCpuStat, ProcPidCpuTicks, classify_thermal_millicelsius, compute_cpu_idle_percent,
        compute_disk_busy_percent, compute_reserved_cores_idle_percent, format_allowed_cpus,
        parse_cgroup_v2_path, parse_cpu_stat, parse_diskstats_io_ms, parse_meminfo,
        parse_proc_pid_stat_cpu_ticks, parse_proc_stat_cpu, parse_proc_stat_per_cpu,
        parse_psi_some_avg10, parse_smaps_rollup,
    };
    use crate::platform::linux::{
        LinuxSmapsAggregate, collect_proc_children_in_root, compute_cgroup_working_set_bytes,
        discover_cpu_topology_in_root, parse_cgroup_memory_stat_inactive_file,
        parse_netstat_listen_overflows,
    };
    use crate::platform::{accumulate_ram_gb_seconds, read_through_file};
    use crate::types::{
        CommandSpec, CoreIsolationMode, CpuTopology, CpuUsage, HostCapabilities, HostError,
        HostProbe, ListenOverflowCounters, MemorySample, Metric, MissingReason,
        OptionalCapabilities, OptionalCapabilityState, PageCacheMode, ProcessTreeUsage,
        RunTermination, TransparentHugePagesState, WorkloadRun,
    };

    /// Native Linux [`HostBackend`] backed by rootless user `cgroup v2` scopes,
    /// Linux PSI, `/proc` accounting, and `POSIX_FADV_DONTNEED`.
    #[derive(Clone, Debug, Default)]
    pub struct LinuxHostBackend;

    impl LinuxHostBackend {
        /// Creates a new native Linux host backend.
        pub const fn new() -> Self {
            Self
        }
    }

    impl HostBackend for LinuxHostBackend {
        fn capabilities(&self) -> HostCapabilities {
            let cgroup_v2 = probe_cgroup_v2();
            let tc_netem = probe_tc_netem();
            let can_use_tc_netem = matches!(tc_netem, OptionalCapabilityState::Available { .. });
            let core_isolation = if matches!(cgroup_v2, OptionalCapabilityState::Available { .. }) {
                CoreIsolationMode::LinuxCgroupCpuset
            } else {
                CoreIsolationMode::Unsupported
            };

            HostCapabilities {
                os: "linux".to_owned(),
                core_isolation,
                can_evict_executable_page_cache: true,
                can_use_tc_netem,
                supports_uncached_data_reads: true,
                optional: OptionalCapabilities {
                    perf_event_paranoid: probe_perf_event_paranoid(),
                    cgroup_v2,
                    tc_netem,
                    valgrind: probe_cli_tool("valgrind", &["--version"]),
                    samply: probe_cli_tool("samply", &["--version"]),
                },
            }
        }

        fn probe(&self) -> Result<HostProbe, HostError> {
            Ok(probe_linux(&[]))
        }

        fn probe_reserved_cores(&self, reserved_cores: &[u32]) -> Result<HostProbe, HostError> {
            Ok(probe_linux(reserved_cores))
        }

        fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
            let caps = self.capabilities();
            let probe = self.probe()?;
            let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
            let (physical_memory_bytes, _) = parse_meminfo(&meminfo);
            let cpu_model = read_cpu_model();
            let cpu_stepping = read_cpuinfo_field("stepping");
            let cpu_microcode = read_cpuinfo_field("microcode");
            let kernel =
                read_trimmed("/proc/sys/kernel/osrelease").unwrap_or_else(|| "unknown".to_owned());
            let os = read_os_pretty_name().unwrap_or_else(|| "Linux".to_owned());
            let hardware = read_dmi_product_name().unwrap_or_else(|| cpu_model.clone());
            let smt_enabled = read_trimmed("/sys/devices/system/cpu/smt/active")
                .and_then(|s| s.parse::<u8>().ok())
                .map(|v| v != 0);
            let numa_nodes = read_numa_node_count();
            let cpu_governor =
                read_trimmed("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
                    .filter(|s| !s.is_empty());
            let turbo_enabled = read_turbo_enabled();
            let hostname = read_trimmed("/proc/sys/kernel/hostname").filter(|s| !s.is_empty());

            Ok(HostIdentity::from_parts(
                HostSystemMetadata {
                    hardware,
                    os,
                    kernel,
                    arch: std::env::consts::ARCH.to_owned(),
                    cpu_model,
                    cpu_stepping,
                    cpu_microcode,
                    logical_cpus: std::thread::available_parallelism()
                        .map_or(1, std::num::NonZero::get),
                    physical_memory_bytes,
                    smt_enabled,
                    numa_nodes,
                    cpu_governor,
                    turbo_enabled,
                    hostname,
                    captured_at: Some(format_utc_now()),
                    transient_notes: BTreeMap::new(),
                },
                caps,
                probe.thp_state,
                ctx.to_build_params(),
            ))
        }

        fn prepare_page_cache(
            &self,
            executable: &Path,
            mode: PageCacheMode,
        ) -> Result<(), HostError> {
            match mode {
                PageCacheMode::Cold => drop_page_cache_linux(executable),
                PageCacheMode::Warm => read_through_file(executable),
                PageCacheMode::Unchanged => Ok(()),
            }
        }

        fn run_workload(&self, spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
            self.prepare_page_cache(&spec.program, spec.page_cache)?;
            run_in_rootless_cgroup(spec)
        }
    }

    fn probe_linux(reserved_cores: &[u32]) -> HostProbe {
        let before_stat = std::fs::read_to_string("/proc/stat").ok();
        let before_disk = read_disk_io_ms();
        let sample_start = Instant::now();
        std::thread::sleep(Duration::from_millis(50));
        let elapsed_ms = sample_start.elapsed().as_secs_f64() * 1000.0;
        let after_stat = std::fs::read_to_string("/proc/stat").ok();
        let after_disk = read_disk_io_ms();

        let cpu_idle_percent = match (
            before_stat.as_deref().and_then(parse_proc_stat_cpu),
            after_stat.as_deref().and_then(parse_proc_stat_cpu),
        ) {
            (Some(b), Some(a)) => compute_cpu_idle_percent(b, a),
            _ => None,
        };
        let reserved_cores_idle_percent = if reserved_cores.is_empty() {
            cpu_idle_percent
        } else {
            match (before_stat.as_deref(), after_stat.as_deref()) {
                (Some(b), Some(a)) => compute_reserved_cores_idle_percent(
                    &parse_proc_stat_per_cpu(b),
                    &parse_proc_stat_per_cpu(a),
                    reserved_cores,
                ),
                _ => None,
            }
        };
        let disk_busy_percent = match (before_disk, after_disk) {
            (Some(b), Some(a)) => compute_disk_busy_percent(&b, &a, elapsed_ms),
            _ => None,
        };

        let cpu_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/cpu")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));
        let memory_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/memory")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));
        let io_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/io")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));

        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let (_, memory_available_percent) = parse_meminfo(&meminfo);
        let memory_pressure_critical = memory_available_percent.is_some_and(|pct| pct < 5.0)
            || memory_psi_some_avg10.is_some_and(|psi| psi >= 10.0);

        let thermal_state = classify_thermal_millicelsius(read_max_thermal_millic());
        let thp_state = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
            .map_or(TransparentHugePagesState::Unknown, |s| {
                TransparentHugePagesState::parse_linux_sysfs(&s)
            });

        HostProbe {
            cpu_idle_percent,
            cpu_psi_some_avg10,
            memory_psi_some_avg10,
            memory_available_percent,
            memory_pressure_critical,
            io_psi_some_avg10,
            disk_busy_percent,
            thermal_state,
            reserved_cores_idle_percent,
            thp_state,
            active_conflicting_processes: Vec::new(),
        }
    }

    #[expect(
        unsafe_code,
        reason = "Linux executable page-cache eviction requires libc::posix_fadvise(POSIX_FADV_DONTNEED) (STYLE.md)"
    )]
    fn drop_page_cache_linux(path: &Path) -> Result<(), HostError> {
        use std::os::fd::AsRawFd as _;

        let file = File::open(path).map_err(|source| HostError::Io {
            context: format!("opening `{}` for page-cache eviction", path.display()),
            source,
        })?;
        file.sync_data().map_err(|source| HostError::Io {
            context: format!("syncing `{}` before page-cache eviction", path.display()),
            source,
        })?;
        // SAFETY: `file` holds a valid open file descriptor for the duration of the call.
        let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        if rc != 0 {
            return Err(HostError::Io {
                context: format!("posix_fadvise(DONTNEED) on `{}`", path.display()),
                source: std::io::Error::from_raw_os_error(rc),
            });
        }
        Ok(())
    }

    #[derive(Default)]
    struct SampleAccumulator {
        cpu_stat: CgroupCpuStat,
        saw_cgroup_cpu: bool,
        per_pid_cpu: BTreeMap<u32, ProcPidCpuTicks>,
        root_pid: u32,
        has_cgroup: bool,
        peak_memory_bytes: Option<u64>,
        cgroup_peak_bytes: Option<u64>,
        cgroup_working_set_bytes: Option<u64>,
        ram_gb_seconds: f64,
        memory_samples: u64,
        peak_pss_bytes: Option<u64>,
        peak_uss_bytes: Option<u64>,
        peak_anon_bytes: Option<u64>,
        smaps_denied: bool,
        smaps_partial_reason: Option<String>,
        max_processes: u32,
    }

    impl SampleAccumulator {
        fn into_usage(self, wall_seconds: f64) -> ProcessTreeUsage {
            let cpu = if self.saw_cgroup_cpu && self.cpu_stat.usage_usec > 0 {
                Metric::Measured(self.cpu_stat.to_cpu_usage())
            } else if !self.per_pid_cpu.is_empty() {
                Metric::Measured(fallback_proc_cpu_usage(&self.per_pid_cpu, self.root_pid))
            } else if self.saw_cgroup_cpu {
                Metric::Measured(self.cpu_stat.to_cpu_usage())
            } else {
                Metric::Missing(MissingReason::ProcessExitedBeforeSample)
            };

            let wrap_smaps = |val: Option<u64>| match (val, &self.smaps_partial_reason) {
                (Some(v), Some(reason)) => Metric::Partial {
                    value: v,
                    reason: reason.clone(),
                },
                (Some(v), None) => Metric::Measured(v),
                (None, _) if self.smaps_denied => Metric::Denied,
                (None, _) => Metric::Missing(MissingReason::ProcessExitedBeforeSample),
            };

            let cgroup_metric = |val: Option<u64>| {
                if self.has_cgroup {
                    val.map_or(
                        Metric::Missing(MissingReason::ProcessExitedBeforeSample),
                        Metric::Measured,
                    )
                } else {
                    Metric::Unsupported
                }
            };

            let memory_sample = MemorySample {
                sum_pss_bytes: wrap_smaps(self.peak_pss_bytes),
                sum_uss_bytes: wrap_smaps(self.peak_uss_bytes),
                rss_anon_bytes: wrap_smaps(self.peak_anon_bytes),
                cgroup_working_set_bytes: cgroup_metric(self.cgroup_working_set_bytes),
                cgroup_peak_bytes: cgroup_metric(self.cgroup_peak_bytes),
                phys_footprint_bytes: Metric::Unsupported,
                private_working_set_bytes: Metric::Unsupported,
                max_rss_bytes: Metric::NotApplicable,
                idle_memory_bytes: Metric::NotApplicable,
            };

            let peak_memory_bytes = self.peak_memory_bytes.map_or(
                if self.smaps_denied && !self.has_cgroup {
                    Metric::Denied
                } else {
                    Metric::Missing(MissingReason::NoSamplesCollected)
                },
                Metric::Measured,
            );

            let ram_gb_seconds = if self.memory_samples > 0 {
                Metric::Measured(self.ram_gb_seconds)
            } else if self.smaps_denied && !self.has_cgroup {
                Metric::Denied
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
            };

            ProcessTreeUsage {
                cpu,
                peak_memory_bytes,
                ram_gb_seconds,
                memory_samples: self.memory_samples,
                memory_sample,
                processes_observed: self.max_processes.max(1),
                wall_seconds,
            }
        }
    }

    #[expect(
        unsafe_code,
        reason = "converting /proc/<pid>/stat ticks to seconds requires libc::sysconf(_SC_CLK_TCK) (STYLE.md)"
    )]
    #[expect(
        clippy::cast_precision_loss,
        reason = "clock tick counts convert cleanly to CPU seconds as f64"
    )]
    fn fallback_proc_cpu_usage(
        per_pid: &BTreeMap<u32, ProcPidCpuTicks>,
        root_pid: u32,
    ) -> CpuUsage {
        // SAFETY: `sysconf(_SC_CLK_TCK)` is a read-only POSIX query.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let ticks_per_sec = if hz > 0 { hz as f64 } else { 100.0 };
        let sum_user: u64 = per_pid.values().map(|t| t.utime).sum();
        let sum_sys: u64 = per_pid.values().map(|t| t.stime).sum();
        let (root_user, root_sys) = per_pid.get(&root_pid).map_or((0, 0), |r| {
            (
                r.utime.saturating_add(r.cutime),
                r.stime.saturating_add(r.cstime),
            )
        });
        CpuUsage {
            user_seconds: sum_user.max(root_user) as f64 / ticks_per_sec,
            system_seconds: sum_sys.max(root_sys) as f64 / ticks_per_sec,
        }
    }

    /// Guard guaranteeing atomic termination of the entire process tree and
    /// cgroup scope on timeout, cancellation, error, or panic drop.
    struct ScopeGuard {
        child: Child,
        cgroup_dir: Option<PathBuf>,
        /// Direct persistent leaf cgroup v2 directory created by this runner (removed on drop).
        owned_cgroup_dir: Option<PathBuf>,
        seen_pids: BTreeSet<u32>,
        reaped: bool,
    }

    impl ScopeGuard {
        fn send_kill_signals(&mut self) {
            if let Some(cg) = &self.cgroup_dir {
                let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
                for pid in read_cgroup_pids(cg) {
                    self.seen_pids.insert(pid);
                    send_sigkill(pid);
                }
            }
            send_sigkill_pgroup(self.child.id());
            let _ = self.child.kill();
            for &pid in &self.seen_pids {
                send_sigkill(pid);
            }
        }

        fn terminate_tree(&mut self) -> u32 {
            self.send_kill_signals();
            if !self.reaped {
                let _ = self.child.wait();
                self.reaped = true;
            }
            let settle_deadline = Instant::now() + Duration::from_millis(500);
            loop {
                let alive = self.count_surviving_pids();
                if alive == 0 || Instant::now() >= settle_deadline {
                    return alive;
                }
                if let Some(cg) = &self.cgroup_dir {
                    let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
                }
                for &pid in &self.seen_pids {
                    send_sigkill(pid);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn count_surviving_pids(&self) -> u32 {
            let mut survivors = BTreeSet::new();
            if let Some(cg) = &self.cgroup_dir {
                for pid in read_cgroup_pids(cg) {
                    if is_pid_alive_not_zombie(pid) {
                        survivors.insert(pid);
                    }
                }
            }
            for &pid in &self.seen_pids {
                if is_pid_alive_not_zombie(pid) {
                    survivors.insert(pid);
                }
            }
            u32::try_from(survivors.len()).unwrap_or(u32::MAX)
        }
    }

    impl Drop for ScopeGuard {
        fn drop(&mut self) {
            if !self.reaped {
                let _ = self.terminate_tree();
            }
            if let Some(dir) = self.owned_cgroup_dir.take() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }

    #[expect(
        unsafe_code,
        reason = "blocking process-exit wait without reaping requires libc::waitid(P_PID, WEXITED | WNOWAIT) (STYLE.md)"
    )]
    fn wait_for_child_blocking(root_pid: u32) -> Result<Instant, std::io::Error> {
        let id = libc::id_t::from(root_pid);
        loop {
            // SAFETY: zeroed `siginfo_t` is valid for `waitid` output.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `WNOWAIT` blocks until `root_pid` exits without reaping it so
            // the parent reads final cgroup/proc counters before calling `child.wait()`.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    id,
                    &raw mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                return Ok(Instant::now());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    struct ContainedLaunch {
        child: Child,
        cgroup_dir: Option<PathBuf>,
        owned_cgroup_dir: Option<PathBuf>,
        use_systemd_scope: bool,
    }

    fn launch_contained_child(
        spec: &CommandSpec,
        leaf_name: &str,
        unit_name: &str,
    ) -> Result<ContainedLaunch, HostError> {
        if let Some((dir, procs_file)) = try_create_persistent_cgroup(spec, leaf_name) {
            return match spawn_in_persistent_cgroup(spec, procs_file) {
                Ok(child) => Ok(ContainedLaunch {
                    child,
                    cgroup_dir: Some(dir.clone()),
                    owned_cgroup_dir: Some(dir),
                    use_systemd_scope: false,
                }),
                Err(err) => {
                    let _ = std::fs::remove_dir(&dir);
                    Err(err)
                }
            };
        }
        let use_systemd_scope =
            matches!(probe_cgroup_v2(), OptionalCapabilityState::Available { .. });
        if !use_systemd_scope && !spec.pinned_cores.is_empty() {
            return Err(HostError::UnsupportedOnOs {
                capability: "core pinning (AllowedCPUs)".to_owned(),
                os: "linux".to_owned(),
                detail: "rootless cgroup v2 scope is unavailable, so hard core pinning cannot be enforced; enable user cgroup v2 delegation or run without pinned cores".to_owned(),
            });
        }
        let child = if use_systemd_scope {
            spawn_in_systemd_scope(spec, unit_name)?
        } else {
            spawn_in_process_group(spec)?
        };
        Ok(ContainedLaunch {
            child,
            cgroup_dir: None,
            owned_cgroup_dir: None,
            use_systemd_scope,
        })
    }

    fn run_in_rootless_cgroup(spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let leaf_name = format!("goodfetch-bench-{}-{stamp}", std::process::id());
        let unit_name = format!("{leaf_name}.scope");
        let launch = launch_contained_child(spec, &leaf_name, &unit_name)?;

        let started = Instant::now();
        let root_pid = launch.child.id();
        let mut guard = ScopeGuard {
            child: launch.child,
            cgroup_dir: launch.cgroup_dir,
            owned_cgroup_dir: launch.owned_cgroup_dir,
            seen_pids: BTreeSet::from([root_pid]),
            reaped: false,
        };

        let deadline = started + spec.timeout;
        let sample_interval = spec
            .sample_interval
            .clamp(Duration::from_millis(5), Duration::from_millis(250));
        let mut last_tick = started;
        let mut acc = SampleAccumulator {
            root_pid,
            has_cgroup: guard.cgroup_dir.is_some(),
            ..SampleAccumulator::default()
        };

        // Decouple wall-clock exit detection (blocking `waitid(WNOWAIT)` on a
        // dedicated waiter thread) from the periodic memory-sampler loop so
        // sub-25ms workloads are never quantized to `sample_interval` (#4697).
        let (wait_tx, wait_rx) = mpsc::sync_channel::<Result<Instant, std::io::Error>>(1);
        let mut wait_result: Option<Result<Instant, std::io::Error>> = None;
        let mut timed_out = false;

        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _ = wait_tx.send(wait_for_child_blocking(root_pid));
            });

            loop {
                if launch.use_systemd_scope && guard.cgroup_dir.is_none() {
                    guard.cgroup_dir = discover_scope_cgroup(root_pid, &unit_name);
                }
                let now = Instant::now();
                let dt = now.saturating_duration_since(last_tick).as_secs_f64();
                last_tick = now;
                sample_linux_tree(&mut guard, dt, &mut acc);

                let now = Instant::now();
                if now >= deadline {
                    timed_out = true;
                    guard.send_kill_signals();
                    break;
                }
                let sleep_for = sample_interval.min(deadline.saturating_duration_since(now));
                match wait_rx.recv_timeout(sleep_for) {
                    Ok(res) => {
                        wait_result = Some(res);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        finalize_linux_run(&mut guard, &mut acc, started, timed_out, wait_result)
    }

    fn finalize_linux_run(
        guard: &mut ScopeGuard,
        acc: &mut SampleAccumulator,
        started: Instant,
        timed_out: bool,
        wait_result: Option<Result<Instant, std::io::Error>>,
    ) -> Result<WorkloadRun, HostError> {
        if timed_out {
            let surviving_children = guard.terminate_tree();
            read_final_cgroup_counters(guard, acc);
            return Ok(WorkloadRun {
                termination: RunTermination::TimedOut,
                usage: std::mem::take(acc).into_usage(started.elapsed().as_secs_f64()),
                surviving_children,
            });
        }

        let finished_at = match wait_result {
            Some(Ok(ts)) => ts,
            Some(Err(source)) => {
                return Err(HostError::Io {
                    context: "waiting for workload exit status via waitid".to_owned(),
                    source,
                });
            }
            None => Instant::now(),
        };

        let root_pid = acc.root_pid;
        if let Ok(raw) = std::fs::read_to_string(format!("/proc/{root_pid}/stat"))
            && let Some(ticks) = parse_proc_pid_stat_cpu_ticks(&raw)
        {
            acc.per_pid_cpu
                .entry(root_pid)
                .and_modify(|prev| {
                    prev.utime = prev.utime.max(ticks.utime);
                    prev.stime = prev.stime.max(ticks.stime);
                    prev.cutime = prev.cutime.max(ticks.cutime);
                    prev.cstime = prev.cstime.max(ticks.cstime);
                })
                .or_insert(ticks);
        }
        read_final_cgroup_counters(guard, acc);

        let status = guard.child.wait().map_err(|source| HostError::Io {
            context: "reaping exited workload child".to_owned(),
            source,
        })?;
        guard.reaped = true;
        read_final_cgroup_counters(guard, acc);

        let surviving_children = if guard.count_surviving_pids() > 0 {
            guard.terminate_tree()
        } else {
            0
        };
        Ok(WorkloadRun {
            termination: RunTermination::Exited {
                code: status.code(),
            },
            usage: std::mem::take(acc)
                .into_usage(finished_at.saturating_duration_since(started).as_secs_f64()),
            surviving_children,
        })
    }

    fn read_final_cgroup_counters(guard: &ScopeGuard, acc: &mut SampleAccumulator) {
        if let Some(cg) = &guard.cgroup_dir {
            acc.has_cgroup = true;
            if let Ok(raw) = std::fs::read_to_string(cg.join("cpu.stat")) {
                let parsed = parse_cpu_stat(&raw);
                acc.saw_cgroup_cpu = true;
                if parsed.usage_usec >= acc.cpu_stat.usage_usec {
                    acc.cpu_stat = parsed;
                }
            }
            if let Ok(raw) = std::fs::read_to_string(cg.join("memory.peak"))
                && let Ok(peak) = raw.trim().parse::<u64>()
            {
                acc.cgroup_peak_bytes = Some(acc.cgroup_peak_bytes.map_or(peak, |p| p.max(peak)));
                acc.peak_memory_bytes = Some(acc.peak_memory_bytes.map_or(peak, |p| p.max(peak)));
            }
        }
    }

    fn sample_linux_tree(guard: &mut ScopeGuard, dt: f64, acc: &mut SampleAccumulator) {
        let pids: Vec<u32> = if let Some(cg) = &guard.cgroup_dir {
            acc.has_cgroup = true;
            read_final_cgroup_counters(guard, acc);
            if let Ok(raw) = std::fs::read_to_string(cg.join("memory.current"))
                && let Ok(current) = raw.trim().parse::<u64>()
            {
                acc.cgroup_working_set_bytes = Some(
                    acc.cgroup_working_set_bytes
                        .map_or(current, |prev| prev.max(current)),
                );
                acc.peak_memory_bytes =
                    Some(acc.peak_memory_bytes.map_or(current, |p| p.max(current)));
                acc.ram_gb_seconds += accumulate_ram_gb_seconds(current, dt);
                acc.memory_samples = acc.memory_samples.saturating_add(1);
            }
            let cg_pids = read_cgroup_pids(cg);
            for &pid in &cg_pids {
                guard.seen_pids.insert(pid);
            }
            cg_pids
        } else {
            let tree = collect_proc_descendants(guard.child.id());
            for &pid in &tree {
                guard.seen_pids.insert(pid);
            }
            tree
        };

        let proc_count = u32::try_from(pids.len()).unwrap_or(u32::MAX);
        acc.max_processes = acc.max_processes.max(proc_count);

        for &pid in &pids {
            if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                && let Some(ticks) = parse_proc_pid_stat_cpu_ticks(&raw)
            {
                acc.per_pid_cpu
                    .entry(pid)
                    .and_modify(|prev| {
                        prev.utime = prev.utime.max(ticks.utime);
                        prev.stime = prev.stime.max(ticks.stime);
                        prev.cutime = prev.cutime.max(ticks.cutime);
                        prev.cstime = prev.cstime.max(ticks.cstime);
                    })
                    .or_insert(ticks);
            }
        }

        let mut total_pss = 0u64;
        let mut unique_set_total = 0u64;
        let mut total_anon = 0u64;
        let mut saw_any = false;
        let mut denied_in_sample = 0usize;
        for pid in &pids {
            match std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
                Ok(raw) => {
                    let sample = parse_smaps_rollup(&raw);
                    if let Some(pss) = sample.sum_pss_bytes.copied_value() {
                        total_pss = total_pss.saturating_add(pss);
                        saw_any = true;
                    }
                    if let Some(uss) = sample.sum_uss_bytes.copied_value() {
                        unique_set_total = unique_set_total.saturating_add(uss);
                    }
                    if let Some(anon) = sample.rss_anon_bytes.copied_value() {
                        total_anon = total_anon.saturating_add(anon);
                    }
                }
                Err(err) => {
                    if err.kind() == std::io::ErrorKind::PermissionDenied {
                        acc.smaps_denied = true;
                        denied_in_sample += 1;
                    }
                }
            }
        }
        if saw_any {
            if guard.cgroup_dir.is_none() {
                acc.peak_memory_bytes = Some(
                    acc.peak_memory_bytes
                        .map_or(total_pss, |p| p.max(total_pss)),
                );
                acc.ram_gb_seconds += accumulate_ram_gb_seconds(total_pss, dt);
                acc.memory_samples = acc.memory_samples.saturating_add(1);
            }
            if total_pss >= acc.peak_pss_bytes.unwrap_or(0) {
                acc.peak_pss_bytes = Some(total_pss);
                acc.peak_uss_bytes = Some(unique_set_total);
                acc.peak_anon_bytes = Some(total_anon);
                acc.smaps_partial_reason = (denied_in_sample > 0).then(|| {
                    format!("{denied_in_sample} child process(es) denied smaps_rollup read")
                });
            }
        }
    }

    /// Attempts to create a persistent rootless leaf cgroup v2 directory under
    /// the current process's delegated cgroup so cold trials run without
    /// `systemd-run` wrapper startup latency and counters remain readable after
    /// child exit until `ScopeGuard` drops.
    fn try_create_persistent_cgroup(
        spec: &CommandSpec,
        leaf_name: &str,
    ) -> Option<(PathBuf, File)> {
        let raw = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let rel = parse_cgroup_v2_path(&raw)?;
        let parent = PathBuf::from(format!("/sys/fs/cgroup{rel}"));
        let subtree = std::fs::read_to_string(parent.join("cgroup.subtree_control")).ok()?;
        let has_cpu = subtree.split_whitespace().any(|c| c == "cpu");
        let has_memory = subtree.split_whitespace().any(|c| c == "memory");
        let has_cpuset = subtree.split_whitespace().any(|c| c == "cpuset");
        if !has_cpu || !has_memory {
            return None;
        }
        if !spec.pinned_cores.is_empty() && !has_cpuset {
            return None;
        }
        let leaf = parent.join(leaf_name);
        std::fs::create_dir(&leaf).ok()?;
        if !spec.pinned_cores.is_empty() {
            let cpus = format_allowed_cpus(&spec.pinned_cores);
            if std::fs::write(leaf.join("cpuset.cpus"), cpus.as_bytes()).is_err() {
                let _ = std::fs::remove_dir(&leaf);
                return None;
            }
        }
        if let Ok(procs_file) = OpenOptions::new()
            .write(true)
            .open(leaf.join("cgroup.procs"))
        {
            Some((leaf, procs_file))
        } else {
            let _ = std::fs::remove_dir(&leaf);
            None
        }
    }

    #[expect(
        unsafe_code,
        reason = "placing a child directly into a persistent leaf cgroup v2 and dedicated process group requires setpgid and write(cgroup.procs) in pre_exec (STYLE.md)"
    )]
    fn spawn_in_persistent_cgroup(
        spec: &CommandSpec,
        procs_file: File,
    ) -> Result<Child, HostError> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;

        let procs_fd = procs_file.as_raw_fd();
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        cmd.envs(&spec.env);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setpgid(0, 0)` and `write(procs_fd, "0\n", 2)` are both
        // async-signal-safe POSIX syscalls; `procs_file` stays open across `spawn`.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let self_pid = b"0\n";
                let written = libc::write(
                    procs_fd,
                    self_pid.as_ptr().cast::<libc::c_void>(),
                    self_pid.len(),
                );
                if written < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|source| HostError::Io {
            context: format!("spawning `{}` in persistent cgroup", spec.program.display()),
            source,
        })?;
        drop(procs_file);
        Ok(child)
    }

    fn spawn_in_systemd_scope(spec: &CommandSpec, unit_name: &str) -> Result<Child, HostError> {
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--user",
            "--scope",
            "--quiet",
            &format!("--unit={unit_name}"),
            "-p",
            "MemoryAccounting=yes",
        ]);
        if !spec.pinned_cores.is_empty() {
            cmd.args([
                "-p",
                &format!("AllowedCPUs={}", format_allowed_cpus(&spec.pinned_cores)),
            ]);
        }
        cmd.arg("--").arg(&spec.program).args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        cmd.envs(&spec.env);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn().map_err(|source| HostError::Io {
            context: format!(
                "spawning `{}` in rootless cgroup v2 scope `{unit_name}`",
                spec.program.display()
            ),
            source,
        })
    }

    #[expect(
        unsafe_code,
        reason = "process-group isolation fallback calls libc::setpgid in pre_exec (STYLE.md)"
    )]
    fn spawn_in_process_group(spec: &CommandSpec) -> Result<Child, HostError> {
        use std::os::unix::process::CommandExt as _;

        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        cmd.envs(&spec.env);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and places the child in
        // its own process group before exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().map_err(|source| HostError::Io {
            context: format!("spawning `{}`", spec.program.display()),
            source,
        })
    }

    pub(crate) fn read_cgroup_cpu_stat(cg: &Path) -> Option<CgroupCpuStat> {
        std::fs::read_to_string(cg.join("cpu.stat"))
            .ok()
            .map(|raw| parse_cpu_stat(&raw))
    }

    pub(crate) fn read_cgroup_working_set_bytes(cg: &Path) -> Option<u64> {
        let current = std::fs::read_to_string(cg.join("memory.current"))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?;
        let inactive_file = std::fs::read_to_string(cg.join("memory.stat"))
            .ok()
            .and_then(|raw| parse_cgroup_memory_stat_inactive_file(&raw));
        Some(compute_cgroup_working_set_bytes(current, inactive_file))
    }

    pub(crate) fn read_cgroup_memory_peak_bytes(cg: &Path) -> Option<u64> {
        std::fs::read_to_string(cg.join("memory.peak"))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    }

    pub(crate) fn kill_cgroup_unit(cg: &Path) {
        let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
        for pid in read_cgroup_pids(cg) {
            send_sigkill(pid);
        }
    }

    pub(crate) fn sample_pids_smaps(pids: &[u32]) -> LinuxSmapsAggregate {
        let mut agg = LinuxSmapsAggregate::default();
        for &pid in pids {
            match std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
                Ok(raw) => {
                    let sample = parse_smaps_rollup(&raw);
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
                    }
                }
            }
        }
        agg
    }

    pub(crate) fn sample_pids_cpu_ticks(pids: &[u32]) -> BTreeMap<u32, ProcPidCpuTicks> {
        let mut out = BTreeMap::new();
        for &pid in pids {
            if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                && let Some(ticks) = parse_proc_pid_stat_cpu_ticks(&raw)
            {
                out.insert(pid, ticks);
            }
        }
        out
    }

    #[expect(
        unsafe_code,
        reason = "converting /proc/<pid>/stat tick deltas to seconds requires libc::sysconf(_SC_CLK_TCK) (STYLE.md)"
    )]
    #[expect(
        clippy::cast_precision_loss,
        reason = "clock tick deltas convert cleanly to CPU seconds as f64"
    )]
    pub(crate) fn proc_ticks_delta_to_cpu_usage(
        before: &BTreeMap<u32, ProcPidCpuTicks>,
        after: &BTreeMap<u32, ProcPidCpuTicks>,
        root_pid: u32,
    ) -> CpuUsage {
        // SAFETY: `sysconf(_SC_CLK_TCK)` is a read-only POSIX query.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let ticks_per_sec = if hz > 0 { hz as f64 } else { 100.0 };
        let mut sum_user = 0u64;
        let mut sum_sys = 0u64;
        for (&pid, &aft) in after {
            let bef = before.get(&pid).copied().unwrap_or_default();
            sum_user = sum_user.saturating_add(aft.utime.saturating_sub(bef.utime));
            sum_sys = sum_sys.saturating_add(aft.stime.saturating_sub(bef.stime));
        }
        let bef_root = before.get(&root_pid).copied().unwrap_or_default();
        let aft_root = after.get(&root_pid).copied().unwrap_or_default();
        let root_user = aft_root
            .utime
            .saturating_add(aft_root.cutime)
            .saturating_sub(bef_root.utime.saturating_add(bef_root.cutime));
        let root_sys = aft_root
            .stime
            .saturating_add(aft_root.cstime)
            .saturating_sub(bef_root.stime.saturating_add(bef_root.cstime));
        CpuUsage {
            user_seconds: sum_user.max(root_user) as f64 / ticks_per_sec,
            system_seconds: sum_sys.max(root_sys) as f64 / ticks_per_sec,
        }
    }

    pub(crate) fn discover_scope_cgroup(pid: u32, unit_name: &str) -> Option<PathBuf> {
        if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
            && let Some(rel) = parse_cgroup_v2_path(&raw)
            && rel.ends_with(unit_name)
        {
            let full = PathBuf::from(format!("/sys/fs/cgroup{rel}"));
            if full.is_dir() {
                return Some(full);
            }
        }
        None
    }

    pub(crate) fn read_cgroup_pids(cg: &Path) -> Vec<u32> {
        std::fs::read_to_string(cg.join("cgroup.procs"))
            .ok()
            .map(|raw| {
                raw.lines()
                    .filter_map(|line| line.trim().parse::<u32>().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn collect_proc_descendants(root: u32) -> Vec<u32> {
        collect_proc_children_in_root(Path::new("/proc"), root)
            .into_iter()
            .filter(|&pid| is_pid_alive_not_zombie(pid))
            .collect()
    }

    #[expect(
        unsafe_code,
        reason = "sending SIGKILL to isolated workload PIDs requires libc::kill (STYLE.md)"
    )]
    pub(crate) fn send_sigkill(pid: u32) {
        if let Ok(raw_pid) = libc::pid_t::try_from(pid)
            && raw_pid > 1
        {
            // SAFETY: `raw_pid` is a validated positive PID in our workload tree.
            let _ = unsafe { libc::kill(raw_pid, libc::SIGKILL) };
        }
    }

    #[expect(
        unsafe_code,
        reason = "killing a dedicated process group requires libc::killpg (STYLE.md)"
    )]
    pub(crate) fn send_sigkill_pgroup(pgid: u32) {
        if let Ok(raw_pgid) = libc::pid_t::try_from(pgid)
            && raw_pgid > 1
        {
            // SAFETY: `raw_pgid` is the child's dedicated process group ID.
            let _ = unsafe { libc::killpg(raw_pgid, libc::SIGKILL) };
        }
    }

    #[expect(
        unsafe_code,
        reason = "liveness probe for zero-orphan verification uses libc::kill(pid, 0) (STYLE.md)"
    )]
    pub(crate) fn is_pid_alive_not_zombie(pid: u32) -> bool {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if raw_pid <= 1 {
            return false;
        }
        // SAFETY: signal 0 only checks process existence without delivering a signal.
        let exists = unsafe { libc::kill(raw_pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !exists {
            return false;
        }
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(after) = stat.rsplit_once(')').map(|(_, r)| r)
            && after.split_whitespace().next() == Some("Z")
        {
            return false;
        }
        true
    }

    fn probe_cgroup_v2() -> OptionalCapabilityState {
        if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
            return OptionalCapabilityState::Unavailable {
                reason: "cgroup v2 unified hierarchy not mounted".to_owned(),
            };
        }
        match Command::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                "-p",
                "MemoryAccounting=yes",
                "--",
                "true",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => OptionalCapabilityState::Available {
                detail: "rootless systemd-run user scope".to_owned(),
            },
            Ok(status) => OptionalCapabilityState::Unavailable {
                reason: format!("systemd-run --user --scope exited {status}"),
            },
            Err(err) => OptionalCapabilityState::Unavailable {
                reason: format!("systemd-run unavailable: {err}"),
            },
        }
    }

    fn probe_perf_event_paranoid() -> OptionalCapabilityState {
        match read_trimmed("/proc/sys/kernel/perf_event_paranoid") {
            Some(val) => match val.parse::<i32>() {
                Ok(n) if n <= 1 => OptionalCapabilityState::Available {
                    detail: format!("perf_event_paranoid={n}"),
                },
                Ok(n) => OptionalCapabilityState::Unavailable {
                    reason: format!("perf_event_paranoid={n} (requires <= 1)"),
                },
                Err(_) => OptionalCapabilityState::Unavailable {
                    reason: format!("unparsed value `{val}`"),
                },
            },
            None => OptionalCapabilityState::Unavailable {
                reason: "/proc/sys/kernel/perf_event_paranoid unreadable".to_owned(),
            },
        }
    }

    fn probe_tc_netem() -> OptionalCapabilityState {
        crate::network::NetworkShapingCapabilities::probe().to_optional_state()
    }

    fn probe_cli_tool(program: &str, args: &[&str]) -> OptionalCapabilityState {
        match Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => {
                let first_line = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("installed")
                    .trim()
                    .to_owned();
                OptionalCapabilityState::Available { detail: first_line }
            }
            _ => OptionalCapabilityState::Unavailable {
                reason: format!("`{program}` not installed"),
            },
        }
    }

    fn read_disk_io_ms() -> Option<BTreeMap<String, u64>> {
        let raw = std::fs::read_to_string("/proc/diskstats").ok()?;
        let map = parse_diskstats_io_ms(&raw);
        (!map.is_empty()).then_some(map)
    }

    fn read_max_thermal_millic() -> Option<i64> {
        let entries = std::fs::read_dir("/sys/class/thermal").ok()?;
        let mut max_temp: Option<i64> = None;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with("thermal_zone") {
                continue;
            }
            if let Some(temp) =
                read_trimmed(entry.path().join("temp")).and_then(|s| s.parse::<i64>().ok())
            {
                max_temp = Some(max_temp.map_or(temp, |prev| prev.max(temp)));
            }
        }
        max_temp
    }

    fn read_cpu_model() -> String {
        read_cpuinfo_field("model name").unwrap_or_else(|| "unknown CPU".to_owned())
    }

    fn read_cpuinfo_field(prefix: &str) -> Option<String> {
        std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix(prefix))
                    .map(|rest| rest.trim_start_matches([' ', '\t', ':']).trim().to_owned())
            })
            .filter(|s| !s.is_empty())
    }

    fn read_numa_node_count() -> Option<u32> {
        let entries = std::fs::read_dir("/sys/devices/system/node").ok()?;
        let mut count = 0u32;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if let Some(rest) = text.strip_prefix("node")
                && !rest.is_empty()
                && rest.bytes().all(|b| b.is_ascii_digit())
            {
                count = count.saturating_add(1);
            }
        }
        (count > 0).then_some(count)
    }

    fn read_os_pretty_name() -> Option<String> {
        let text = std::fs::read_to_string("/etc/os-release").ok()?;
        text.lines().find_map(|line| {
            let value = line.strip_prefix("PRETTY_NAME=")?;
            Some(value.trim().trim_matches('"').to_owned())
        })
    }

    fn read_dmi_product_name() -> Option<String> {
        read_trimmed("/sys/devices/virtual/dmi/id/product_name").filter(|s| !s.is_empty())
    }

    fn read_turbo_enabled() -> Option<bool> {
        if let Some(no_turbo) = read_trimmed("/sys/devices/system/cpu/intel_pstate/no_turbo")
            && let Ok(val) = no_turbo.parse::<u8>()
        {
            return Some(val == 0);
        }
        if let Some(boost) = read_trimmed("/sys/devices/system/cpu/cpufreq/boost")
            && let Ok(val) = boost.parse::<u8>()
        {
            return Some(val != 0);
        }
        None
    }

    /// Discovers the live Linux host's SMT/NUMA [`CpuTopology`] from `/sys`.
    #[must_use]
    pub fn discover_native_cpu_topology() -> Option<CpuTopology> {
        discover_cpu_topology_in_root(Path::new("/sys"))
    }

    /// Reads cumulative Linux `TcpExt` `ListenOverflows` and `ListenDrops`
    /// counters from `/proc/net/netstat`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Io`] or [`HostError::ExecutionFailed`] if
    /// `/proc/net/netstat` is unreadable or omits `TcpExt.ListenOverflows`.
    pub fn read_linux_listen_overflows() -> Result<ListenOverflowCounters, HostError> {
        let raw = std::fs::read_to_string("/proc/net/netstat").map_err(|source| HostError::Io {
            context: "reading /proc/net/netstat for ListenOverflows".to_owned(),
            source,
        })?;
        parse_netstat_listen_overflows(&raw).ok_or_else(|| HostError::ExecutionFailed {
            detail: "failed to parse `TcpExt.ListenOverflows` from `/proc/net/netstat`".to_owned(),
        })
    }

    /// Applies hard Linux CPU affinity (`sched_setaffinity`) to `cmd` via
    /// `CommandExt::pre_exec` so the spawned child and all of its worker
    /// threads execute strictly on `pinned_cores`.
    ///
    /// # Errors
    ///
    /// Returns an `InvalidInput` I/O error if any core index exceeds `CPU_SETSIZE`.
    #[expect(
        unsafe_code,
        reason = "hard Linux CPU affinity for spawned benchmark processes requires libc::sched_setaffinity in pre_exec (STYLE.md)"
    )]
    pub fn apply_linux_core_affinity_pre_exec(
        cmd: &mut Command,
        pinned_cores: &[u32],
    ) -> Result<(), std::io::Error> {
        use std::os::unix::process::CommandExt as _;

        if pinned_cores.is_empty() {
            return Ok(());
        }

        // SAFETY: `cpu_set_t` is a POD bitset initialized via `CPU_ZERO`.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: `set` is a valid stack `cpu_set_t`.
        unsafe { libc::CPU_ZERO(&mut set) };

        let max_cpus = usize::try_from(libc::CPU_SETSIZE).unwrap_or(1024);
        for &core in pinned_cores {
            let Ok(idx) = usize::try_from(core) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("core index {core} cannot be represented as usize"),
                ));
            };
            if idx >= max_cpus {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("core index {core} exceeds Linux CPU_SETSIZE ({max_cpus})"),
                ));
            }
            // SAFETY: `idx < max_cpus <= CPU_SETSIZE` was verified above.
            unsafe { libc::CPU_SET(idx, &mut set) };
        }

        // SAFETY: `sched_setaffinity(0, size_of::<cpu_set_t>(), &set)` is an
        // async-signal-safe Linux syscall operating on a copied POD `cpu_set_t`.
        unsafe {
            cmd.pre_exec(move || {
                let rc = libc::sched_setaffinity(
                    0,
                    std::mem::size_of::<libc::cpu_set_t>(),
                    &raw const set,
                );
                if rc != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(())
    }

    fn read_trimmed(path: impl AsRef<Path>) -> Option<String> {
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_owned())
    }
}

#[cfg(target_os = "linux")]
pub use native::{
    LinuxHostBackend, apply_linux_core_affinity_pre_exec, discover_native_cpu_topology,
    read_linux_listen_overflows,
};
#[cfg(target_os = "linux")]
pub(crate) use native::{
    collect_proc_descendants, discover_scope_cgroup, is_pid_alive_not_zombie, kill_cgroup_unit,
    proc_ticks_delta_to_cpu_usage, read_cgroup_cpu_stat, read_cgroup_memory_peak_bytes,
    read_cgroup_pids, read_cgroup_working_set_bytes, sample_pids_cpu_ticks, sample_pids_smaps,
    send_sigkill, send_sigkill_pgroup,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inactive_file_and_computes_cgroup_working_set() {
        let stat = "anon 12582912\nfile 8388608\ninactive_file 4194304\nactive_file 4194304\n";
        assert_eq!(
            parse_cgroup_memory_stat_inactive_file(stat),
            Some(4_194_304)
        );
        assert_eq!(
            compute_cgroup_working_set_bytes(20_971_520, Some(4_194_304)),
            16_777_216
        );
        assert_eq!(compute_cgroup_working_set_bytes(1_000, Some(5_000)), 0);
        assert_eq!(compute_cgroup_working_set_bytes(10_000, None), 10_000);
    }

    #[test]
    fn collects_recursive_proc_task_children_without_pgid_filtering() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Root 100 -> child 200 (in its own pgrp 200) -> grandchild 300 (in pgrp 300)
        std::fs::create_dir_all(dir.path().join("100/task/100")).expect("mkdir 100");
        std::fs::write(dir.path().join("100/task/100/children"), "200 201\n").expect("write");
        std::fs::create_dir_all(dir.path().join("200/task/200")).expect("mkdir 200");
        std::fs::write(dir.path().join("200/task/200/children"), "300\n").expect("write");
        std::fs::create_dir_all(dir.path().join("201/task/201")).expect("mkdir 201");
        std::fs::write(dir.path().join("201/task/201/children"), "").expect("write");
        std::fs::create_dir_all(dir.path().join("300/task/300")).expect("mkdir 300");
        std::fs::write(dir.path().join("300/task/300/children"), "").expect("write");

        let mut pids = collect_proc_children_in_root(dir.path(), 100);
        pids.sort_unstable();
        assert_eq!(pids, vec![100, 200, 201, 300]);
    }

    #[test]
    fn collects_recursive_ppid_tree_when_task_children_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Kernel without CONFIG_CHECKPOINT_RESTORE: no task/*/children files;
        // child 200 has pgid 200 != 100, grandchild 300 has pgid 300 != 100.
        for (pid, ppid, pgid) in [
            (100, 1, 100),
            (200, 100, 200),
            (300, 200, 300),
            (999, 1, 999),
        ] {
            std::fs::create_dir_all(dir.path().join(pid.to_string())).expect("mkdir");
            std::fs::write(
                dir.path().join(format!("{pid}/stat")),
                format!("{pid} (proc) S {ppid} {pgid} 100 0 -1 0\n"),
            )
            .expect("write stat");
        }
        let mut pids = collect_proc_children_in_root(dir.path(), 100);
        pids.sort_unstable();
        assert_eq!(pids, vec![100, 200, 300]);
    }

    #[test]
    fn parses_linux_cpu_lists_ranges_and_singles() {
        assert_eq!(parse_cpu_list("0-3,8,10-11\n"), vec![0, 1, 2, 3, 8, 10, 11]);
        assert_eq!(parse_cpu_list("0,16"), vec![0, 16]);
        assert_eq!(parse_cpu_list("7"), vec![7]);
        assert_eq!(parse_cpu_list(""), Vec::<u32>::new());
    }

    #[test]
    fn discovers_smt_and_numa_topology_from_sysfs_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        // 2 NUMA nodes, 4 physical cores total, 2-way strided SMT:
        // Node 0: core 0 -> (0, 4), core 1 -> (1, 5)
        // Node 1: core 2 -> (2, 6), core 3 -> (3, 7)
        let node0 = dir.path().join("devices/system/node/node0");
        let node1 = dir.path().join("devices/system/node/node1");
        std::fs::create_dir_all(&node0).expect("mkdir node0");
        std::fs::create_dir_all(&node1).expect("mkdir node1");
        std::fs::write(node0.join("cpulist"), "0-1,4-5\n").expect("write node0");
        std::fs::write(node1.join("cpulist"), "2-3,6-7\n").expect("write node1");

        for (cpu, pkg, core, siblings) in [
            (0u32, 0u32, 0u32, "0,4"),
            (4, 0, 0, "0,4"),
            (1, 0, 1, "1,5"),
            (5, 0, 1, "1,5"),
            (2, 1, 0, "2,6"),
            (6, 1, 0, "2,6"),
            (3, 1, 1, "3,7"),
            (7, 1, 1, "3,7"),
        ] {
            let topo = dir
                .path()
                .join(format!("devices/system/cpu/cpu{cpu}/topology"));
            std::fs::create_dir_all(&topo).expect("mkdir cpu topo");
            std::fs::write(topo.join("physical_package_id"), format!("{pkg}\n")).expect("pkg");
            std::fs::write(topo.join("core_id"), format!("{core}\n")).expect("core");
            std::fs::write(topo.join("thread_siblings_list"), format!("{siblings}\n"))
                .expect("siblings");
        }

        let topo = discover_cpu_topology_in_root(dir.path()).expect("discover topology");
        assert!(topo.has_smt());
        assert_eq!(topo.numa_node_count(), 2);
        assert_eq!(topo.logical_cpu_count(), 8);
        assert_eq!(topo.physical_cores.len(), 4);
        assert_eq!(topo.physical_cores[0].numa_node, 0);
        assert_eq!(topo.physical_cores[0].primary_cpu, 0);
        assert_eq!(topo.physical_cores[0].thread_siblings, vec![0, 4]);
        assert_eq!(topo.physical_cores[2].numa_node, 1);
        assert_eq!(topo.physical_cores[2].primary_cpu, 2);
        assert_eq!(topo.physical_cores[2].thread_siblings, vec![2, 6]);
    }

    #[test]
    fn discovers_smt_topology_fallback_by_package_and_core_id_without_siblings_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let node0 = dir.path().join("devices/system/node/node0");
        std::fs::create_dir_all(&node0).expect("mkdir node0");
        std::fs::write(node0.join("cpulist"), "0-1,4-5\n").expect("write node0");

        for (cpu, pkg, core) in [(0u32, 0u32, 0u32), (4, 0, 0), (1, 0, 1), (5, 0, 1)] {
            let topo = dir
                .path()
                .join(format!("devices/system/cpu/cpu{cpu}/topology"));
            std::fs::create_dir_all(&topo).expect("mkdir cpu topo");
            std::fs::write(topo.join("physical_package_id"), format!("{pkg}\n")).expect("pkg");
            std::fs::write(topo.join("core_id"), format!("{core}\n")).expect("core");
        }

        let topo = discover_cpu_topology_in_root(dir.path()).expect("discover fallback topology");
        assert!(topo.has_smt());
        assert_eq!(topo.logical_cpu_count(), 4);
        assert_eq!(topo.physical_cores.len(), 2);
        assert_eq!(topo.physical_cores[0].primary_cpu, 0);
        assert_eq!(topo.physical_cores[0].thread_siblings, vec![0, 4]);
        assert_eq!(topo.physical_cores[1].primary_cpu, 1);
        assert_eq!(topo.physical_cores[1].thread_siblings, vec![1, 5]);
    }

    #[test]
    fn parses_proc_net_netstat_listen_overflows_and_drops() {
        let raw = "\
TcpExt: SyncookiesSent DelayedACKs ListenOverflows ListenDrops TCPHPHits
TcpExt: 0 42 7 9 12345
IpExt: InNoRoutes OutOctets
IpExt: 0 99999
";
        let counters = parse_netstat_listen_overflows(raw).expect("parse netstat");
        assert_eq!(
            counters,
            ListenOverflowCounters {
                listen_overflows: 7,
                listen_drops: 9,
            }
        );
        assert_eq!(
            parse_netstat_listen_overflows("IpExt: Foo\nIpExt: 1\n"),
            None
        );
    }
}
