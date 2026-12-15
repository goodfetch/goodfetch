//! Native Linux [`crate::HostBackend`] backed by rootless user `cgroup v2`
//! scopes, Linux PSI, `/proc` accounting, and `POSIX_FADV_DONTNEED` (#4153).
//!
//! Size: one concern, the native Linux `HostBackend` implementation (host calm
//! probes, two-tier identity metadata, persistent cgroup v2 containment,
//! decoupled `waitid` timing, and `/proc` + cgroup process-tree accounting).

pub mod parse;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::types::{CpuTopology, ListenOverflowCounters, PhysicalCore};

pub use parse::{
    CgroupCpuStat, ProcPidCpuTicks, ProcStatCpuTicks, ProcStatSummary, PsiSomeMetrics,
    classify_conflicting_process, classify_thermal_millicelsius, compute_cpu_idle_percent,
    compute_disk_busy_percent, compute_reserved_cores_idle_percent,
    effective_external_cgroup_psi_avg10, format_allowed_cpus, is_own_goodfetch_scope_path,
    is_own_goodfetch_scope_segment, is_same_or_descendant_cgroup, parse_cgroup_v2_path,
    parse_cpu_stat, parse_diskstats_io_ms, parse_meminfo, parse_proc_cmdline,
    parse_proc_pid_stat_cpu_ticks, parse_proc_stat_cpu, parse_proc_stat_per_cpu,
    parse_proc_stat_summary, parse_psi_some_avg10, parse_psi_some_metrics, parse_smaps_rollup,
    psi_delta_usec_to_pct,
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

/// Walks the ancestor `ppid` chain starting at `start_pid` inside `proc_root`
/// (typically `/proc`), guarding against cycles and stopping at PID 0/1 or
/// unreadable entries (#4743).
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous /proc stat read to exclude own launching ancestor chain (STYLE.md)"
)]
#[must_use]
pub fn collect_proc_ancestors_in_root(proc_root: &Path, start_pid: u32) -> Vec<u32> {
    let mut visited = BTreeSet::new();
    let mut out = Vec::new();
    let mut current = start_pid;
    while current > 0 && visited.insert(current) {
        out.push(current);
        let stat_path = proc_root.join(current.to_string()).join("stat");
        let Ok(stat_raw) = std::fs::read_to_string(stat_path) else {
            break;
        };
        let Some(ppid) = parse_ppid_from_stat(&stat_raw) else {
            break;
        };
        if ppid == 0 || ppid == current {
            break;
        }
        current = ppid;
    }
    out
}

/// Combined output of a single `/proc` scan: canonical conflicting tool labels,
/// external non-kernel userland cgroups, and own SUT scopes/container cgroups (#4743).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcConflictScan {
    /// Sorted, deduplicated canonical names of live conflicting host tools.
    pub active_conflicting_processes: Vec<String>,
    /// Relative `cgroup v2` paths (e.g. `"/"`, `"/system.slice/foo.service"`)
    /// directly containing at least one non-self, non-kernel userland process.
    pub external_userland_cgroups: BTreeSet<String>,
    /// Relative `cgroup v2` paths hosting live own SUT scopes or own rootless
    /// container cgroups (descendants of `self_pid` or `conmon` pods belonging
    /// to `goodfetch-{bench,warm}-<self_pid>`), never including `self_cgroup`
    /// or shared systemd slices/sessions (#4743).
    pub own_sut_cgroups: BTreeSet<String>,
    /// Container IDs extracted from own `goodfetch-{bench,warm}-<self_pid>`
    /// `conmon` processes (`-c <cid>`) so sibling container cgroups under
    /// `app.slice/<cid>` or `libpod-<cid>.scope` are excluded cleanly (#4743).
    pub own_container_ids: BTreeSet<String>,
}

fn is_shared_systemd_cgroup_leaf(leaf: &str) -> bool {
    Path::new(leaf)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("slice"))
        || leaf.starts_with("user@")
        || leaf.starts_with("session-")
        || leaf == "init.scope"
}

fn is_container_cgroup_segment(seg: &str) -> bool {
    (seg.len() == 64 && seg.bytes().all(|b| b.is_ascii_hexdigit()))
        || seg.starts_with("libpod-")
        || seg.starts_with("libpod_rootless_")
        || seg.starts_with("docker-")
        || seg.starts_with("crio-")
}

fn is_container_cgroup_path(proc_cg: &str) -> bool {
    proc_cg.split('/').any(is_container_cgroup_segment)
}

fn is_eligible_own_sut_cgroup(proc_cg: &str, self_cgroup: Option<&str>, self_pid: u32) -> bool {
    if is_own_goodfetch_scope_path(proc_cg, self_pid) {
        return true;
    }
    let trimmed = proc_cg.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    if self_cgroup.is_some_and(|self_cg| {
        is_same_or_descendant_cgroup(proc_cg, self_cg)
            || is_same_or_descendant_cgroup(self_cg, proc_cg)
    }) {
        return false;
    }
    let leaf = trimmed.rsplit('/').next().unwrap_or("");
    !leaf.is_empty() && !is_shared_systemd_cgroup_leaf(leaf) && is_container_cgroup_path(proc_cg)
}

fn contains_own_goodfetch_token(text: &str, self_pid: u32) -> bool {
    for prefix in [
        format!("goodfetch-bench-{self_pid}"),
        format!("goodfetch-warm-{self_pid}"),
    ] {
        let mut rest = text;
        while let Some(idx) = rest.find(&prefix) {
            let after = &rest[idx + prefix.len()..];
            if after.chars().next().is_none_or(|c| !c.is_ascii_digit()) {
                return true;
            }
            rest = &rest[idx + prefix.len()..];
        }
    }
    false
}

fn is_conmon_process(cmdline: &[String], comm: &str) -> bool {
    let argv0_base = cmdline
        .first()
        .map_or("", |a| a.rsplit('/').next().unwrap_or(a.as_str()));
    argv0_base == "conmon" || comm == "conmon"
}

/// Extracts the container ID (`-c <cid>` / `--cid <cid>` / `--cid=<cid>`)
/// from a `conmon` command line (#4743).
#[must_use]
pub(crate) fn extract_conmon_container_id(cmdline: &[String]) -> Option<String> {
    let mut i = 1;
    while i < cmdline.len() {
        let arg = cmdline[i].as_str();
        if matches!(arg, "-c" | "--cid") {
            if let Some(val) = cmdline.get(i + 1)
                && !val.is_empty()
                && !val.starts_with('-')
            {
                return Some(val.clone());
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg
            .strip_prefix("--cid=")
            .or_else(|| arg.strip_prefix("-c="))
            .filter(|s| !s.is_empty())
        {
            return Some(val.to_owned());
        }
        i += 1;
    }
    None
}

enum OwnConmonMatch {
    NotOwn,
    Own { container_id: Option<String> },
}

fn match_own_conmon_process(
    cmdline: &[String],
    comm: &str,
    self_pid: u32,
    inside_own_scope_or_descendant: bool,
) -> OwnConmonMatch {
    if !is_conmon_process(cmdline, comm) {
        return OwnConmonMatch::NotOwn;
    }
    if !inside_own_scope_or_descendant
        && !cmdline
            .iter()
            .any(|arg| contains_own_goodfetch_token(arg, self_pid))
    {
        return OwnConmonMatch::NotOwn;
    }
    OwnConmonMatch::Own {
        container_id: extract_conmon_container_id(cmdline),
    }
}

/// Normalizes a nested own SUT scope or container cgroup path (such as
/// `.../app.slice/<64-hex>/container`, `.../libpod-<cid>.scope/container`, or
/// `.../goodfetch-bench-<pid>-*.scope/sub`) to its outermost own SUT root
/// segment so parent container roots are never promoted into `ancestors` and
/// nested children are never double-counted (#4743).
fn canonical_own_sut_cgroup_root(
    cg_path: &str,
    self_pid: u32,
    own_container_ids: &BTreeSet<String>,
) -> String {
    let trimmed = cg_path.trim_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    // Priority 1: outermost explicit own-SUT marker (`goodfetch-{bench,warm}-<self_pid>`
    // or own container ID) so containerized hosts or shared slices such as
    // `libpod_rootless_<uid>.slice` never collapse own SUT exclusion onto a parent
    // container or shared slice (#4743).
    if let Some(idx) = segments.iter().position(|seg| {
        is_own_goodfetch_scope_segment(seg, self_pid)
            || cgroup_matches_own_container_id(seg, own_container_ids)
    }) {
        return format!("/{}", segments[..=idx].join("/"));
    }
    // Priority 2: fallback to the innermost individual container segment
    // (never a shared `*.slice` or `libpod_rootless_*` container group).
    if let Some(idx) = segments.iter().rposition(|seg| {
        !is_shared_systemd_cgroup_leaf(seg)
            && !seg.starts_with("libpod_rootless_")
            && is_container_cgroup_segment(seg)
    }) {
        return format!("/{}", segments[..=idx].join("/"));
    }
    format!("/{}", segments.join("/"))
}

/// Normalizes every own SUT cgroup path to its outermost own SUT root and
/// collapses nested descendants so the returned set is an antichain (#4743).
fn normalize_own_sut_cgroups(
    own_sut_cgroups: &BTreeSet<String>,
    self_pid: u32,
    own_container_ids: &BTreeSet<String>,
) -> BTreeSet<String> {
    let canonical: BTreeSet<String> = own_sut_cgroups
        .iter()
        .map(|cg| canonical_own_sut_cgroup_root(cg, self_pid, own_container_ids))
        .collect();
    canonical
        .iter()
        .filter(|cg| {
            !canonical.iter().any(|other| {
                other.as_str() != cg.as_str() && is_same_or_descendant_cgroup(cg, other)
            })
        })
        .cloned()
        .collect()
}

fn cgroup_matches_own_container_id(segment: &str, own_container_ids: &BTreeSet<String>) -> bool {
    if own_container_ids.is_empty() {
        return false;
    }
    own_container_ids.contains(segment)
        || segment
            .strip_prefix("libpod-")
            .and_then(|s| s.strip_suffix(".scope"))
            .is_some_and(|id| own_container_ids.contains(id))
        || segment
            .strip_prefix("libpod-conmon-")
            .and_then(|s| s.strip_suffix(".scope"))
            .is_some_and(|id| own_container_ids.contains(id))
}

fn cgroup_path_matches_own_container_id(
    cg_path: &str,
    own_container_ids: &BTreeSet<String>,
) -> bool {
    !own_container_ids.is_empty()
        && cg_path
            .split('/')
            .any(|seg| cgroup_matches_own_container_id(seg, own_container_ids))
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous /proc cgroup reads for own descendant container discovery (STYLE.md)"
)]
fn collect_descendant_sut_cgroups(
    proc_root: &Path,
    descendant_pids: &BTreeSet<u32>,
    self_cgroup: Option<&str>,
    self_pid: u32,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for &pid in descendant_pids {
        if pid == self_pid {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(proc_root.join(pid.to_string()).join("cgroup"))
            && let Some(cg) = parse_cgroup_v2_path(&raw)
            && is_eligible_own_sut_cgroup(&cg, self_cgroup, self_pid)
        {
            out.insert(cg);
        }
    }
    out
}

struct ObservedProc {
    pid: u32,
    comm: String,
    cgroup: Option<String>,
    cmdline: Vec<String>,
}

fn finalize_proc_conflict_scan(
    proc_root: &Path,
    self_pid: u32,
    self_cgroup: Option<&str>,
    own_conmon_pids: &BTreeSet<u32>,
    own_container_ids: BTreeSet<String>,
    mut candidate_own_sut_cgroups: BTreeSet<String>,
    observed_procs: Vec<ObservedProc>,
) -> ProcConflictScan {
    let mut conmon_descendants = BTreeSet::new();
    for &conmon_pid in own_conmon_pids {
        conmon_descendants.extend(collect_proc_children_in_root(proc_root, conmon_pid));
    }

    let mut conflicts = BTreeSet::new();
    let mut external_userland_cgroups = BTreeSet::new();
    for proc in observed_procs {
        let is_own_container_proc = conmon_descendants.contains(&proc.pid)
            || proc
                .cgroup
                .as_deref()
                .is_some_and(|cg| cgroup_path_matches_own_container_id(cg, &own_container_ids));
        if is_own_container_proc {
            if let Some(cg) = proc.cgroup
                && is_eligible_own_sut_cgroup(&cg, self_cgroup, self_pid)
            {
                candidate_own_sut_cgroups.insert(cg);
            }
            continue;
        }
        if let Some(cg) = proc.cgroup {
            external_userland_cgroups.insert(cg);
        }
        if let Some(label) = classify_conflicting_process(&proc.cmdline, Some(&proc.comm)) {
            conflicts.insert(label);
        }
    }

    let filtered_own: BTreeSet<String> = candidate_own_sut_cgroups
        .into_iter()
        .map(|cg| canonical_own_sut_cgroup_root(&cg, self_pid, &own_container_ids))
        .filter(|cg| {
            is_own_goodfetch_scope_path(cg, self_pid)
                || (!self_cgroup.is_some_and(|self_cg| {
                    is_same_or_descendant_cgroup(self_cg, cg)
                        || is_same_or_descendant_cgroup(cg, self_cg)
                }) && !external_userland_cgroups
                    .iter()
                    .any(|ext| is_same_or_descendant_cgroup(ext, cg)))
        })
        .collect();
    let own_sut_cgroups = normalize_own_sut_cgroups(&filtered_own, self_pid, &own_container_ids);

    ProcConflictScan {
        active_conflicting_processes: conflicts.into_iter().collect(),
        external_userland_cgroups,
        own_sut_cgroups,
        own_container_ids,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous /proc cmdline read for own-scope conmon container discovery (STYLE.md)"
)]
fn inspect_own_conmon_in_dir(
    pid_dir: &Path,
    pid: u32,
    comm: &str,
    self_pid: u32,
    own_conmon_pids: &mut BTreeSet<u32>,
    own_container_ids: &mut BTreeSet<String>,
) {
    let Ok(cmdline_bytes) = std::fs::read(pid_dir.join("cmdline")) else {
        return;
    };
    let cmdline = parse_proc_cmdline(&cmdline_bytes);
    if let OwnConmonMatch::Own { container_id } =
        match_own_conmon_process(&cmdline, comm, self_pid, true)
    {
        own_conmon_pids.insert(pid);
        if let Some(cid) = container_id {
            own_container_ids.insert(cid);
        }
    }
}

/// Scans a Linux `/proc`-shaped root directory in a single pass for:
/// 1. Live conflicting build, test, gate, lint, or competing benchmark processes.
/// 2. The set of `cgroup v2` relative paths hosting any live external userland
///    process (used by mid-block PSI partitioning to fail closed when external
///    userland processes live directly inside an ancestor cgroup such as `"/"`).
/// 3. Live own SUT scopes and rootless container cgroups (descendants of
///    `self_pid` or `conmon` pods belonging to `goodfetch-{bench,warm}-<self_pid>`).
///
/// Excludes ONLY:
/// - `self_pid` and its descendants (`collect_proc_children_in_root`),
/// - `self_pid`'s launching ancestor `ppid` chain (`collect_proc_ancestors_in_root`),
/// - processes inside `self_pid`'s own `goodfetch-{bench,warm}-<self_pid>-*` scopes,
/// - `conmon` processes (and their container descendants) belonging to `self_pid`'s
///   own `goodfetch-{bench,warm}-<self_pid>` pods.
///
/// Never excludes `self_cgroup` unconditionally, so peer builds sharing a
/// session or service cgroup with the harness are always detected (#4743).
/// Skips zombies (`Z`), dead processes (`X`/`x`), kernel threads (empty
/// `cmdline`), and transient `ENOENT`/`EACCES` races.
struct ProcScanAccumulator {
    own_conmon_pids: BTreeSet<u32>,
    own_container_ids: BTreeSet<String>,
    candidate_own_sut_cgroups: BTreeSet<String>,
    observed_procs: Vec<ObservedProc>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous /proc per-PID read for quiet-host conflict detection (STYLE.md)"
)]
fn scan_single_proc_entry(
    pid_dir: &Path,
    pid: u32,
    self_pid: u32,
    self_cgroup: Option<&str>,
    descendant_pids: &BTreeSet<u32>,
    excluded_pids: &BTreeSet<u32>,
    acc: &mut ProcScanAccumulator,
) {
    if excluded_pids.contains(&pid) {
        if pid != self_pid
            && descendant_pids.contains(&pid)
            && let Ok(stat_raw) = std::fs::read_to_string(pid_dir.join("stat"))
            && let Some(summary) = parse_proc_stat_summary(&stat_raw)
            && !matches!(summary.state, 'Z' | 'X' | 'x')
        {
            inspect_own_conmon_in_dir(
                pid_dir,
                pid,
                &summary.comm,
                self_pid,
                &mut acc.own_conmon_pids,
                &mut acc.own_container_ids,
            );
        }
        return;
    }
    let Ok(stat_raw) = std::fs::read_to_string(pid_dir.join("stat")) else {
        return;
    };
    let Some(summary) = parse_proc_stat_summary(&stat_raw) else {
        return;
    };
    if matches!(summary.state, 'Z' | 'X' | 'x') {
        return;
    }
    let proc_cg = std::fs::read_to_string(pid_dir.join("cgroup"))
        .ok()
        .and_then(|raw| parse_cgroup_v2_path(&raw));
    if let Some(cg) = proc_cg.as_deref()
        && is_own_goodfetch_scope_path(cg, self_pid)
    {
        acc.candidate_own_sut_cgroups.insert(cg.to_owned());
        // Rootless Podman under `cgroupfs` double-forks `conmon` (`PPID=1`)
        // inside the caller's own `goodfetch-{bench,warm}-<self_pid>-*.scope`
        // with `-c <64-hex>` and `-n <container_name>` (no `goodfetch-` token).
        // Inspect `conmon` BEFORE skipping own-scope processes so sibling
        // `app.slice/<64-hex>` container cgroups are recognized (#4743).
        inspect_own_conmon_in_dir(
            pid_dir,
            pid,
            &summary.comm,
            self_pid,
            &mut acc.own_conmon_pids,
            &mut acc.own_container_ids,
        );
        return;
    }
    let Ok(cmdline_bytes) = std::fs::read(pid_dir.join("cmdline")) else {
        return;
    };
    let cmdline = parse_proc_cmdline(&cmdline_bytes);
    if cmdline.is_empty() {
        return;
    }
    if let OwnConmonMatch::Own { container_id } =
        match_own_conmon_process(&cmdline, &summary.comm, self_pid, false)
    {
        acc.own_conmon_pids.insert(pid);
        if let Some(cid) = container_id {
            acc.own_container_ids.insert(cid);
        }
        if let Some(cg) = proc_cg
            && is_eligible_own_sut_cgroup(&cg, self_cgroup, self_pid)
        {
            acc.candidate_own_sut_cgroups.insert(cg);
        }
        return;
    }
    acc.observed_procs.push(ObservedProc {
        pid,
        comm: summary.comm,
        cgroup: proc_cg,
        cmdline,
    });
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous /proc filesystem scan for quiet-host conflict detection (STYLE.md)"
)]
#[must_use]
pub fn scan_proc_conflicts_and_cgroups_in_root(
    proc_root: &Path,
    self_pid: u32,
) -> ProcConflictScan {
    let descendant_pids: BTreeSet<u32> = collect_proc_children_in_root(proc_root, self_pid)
        .into_iter()
        .collect();
    let mut excluded_pids = descendant_pids.clone();
    excluded_pids.extend(collect_proc_ancestors_in_root(proc_root, self_pid));

    let self_cgroup = std::fs::read_to_string(proc_root.join(self_pid.to_string()).join("cgroup"))
        .ok()
        .and_then(|raw| parse_cgroup_v2_path(&raw));
    let mut acc = ProcScanAccumulator {
        own_conmon_pids: BTreeSet::new(),
        own_container_ids: BTreeSet::new(),
        candidate_own_sut_cgroups: collect_descendant_sut_cgroups(
            proc_root,
            &descendant_pids,
            self_cgroup.as_deref(),
            self_pid,
        ),
        observed_procs: Vec::new(),
    };

    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return ProcConflictScan::default();
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        scan_single_proc_entry(
            &entry.path(),
            pid,
            self_pid,
            self_cgroup.as_deref(),
            &descendant_pids,
            &excluded_pids,
            &mut acc,
        );
    }

    finalize_proc_conflict_scan(
        proc_root,
        self_pid,
        self_cgroup.as_deref(),
        &acc.own_conmon_pids,
        acc.own_container_ids,
        acc.candidate_own_sut_cgroups,
        acc.observed_procs,
    )
}

/// Scans a Linux `/proc`-shaped root directory for live conflicting build, test,
/// gate, lint, or competing benchmark processes outside `self_pid`, its
/// descendants, its launching ancestors, and its own
/// `goodfetch-{bench,warm}-<self_pid>-*` SUT scopes (#4743).
#[must_use]
pub fn scan_conflicting_processes_in_root(proc_root: &Path, self_pid: u32) -> Vec<String> {
    scan_proc_conflicts_and_cgroups_in_root(proc_root, self_pid).active_conflicting_processes
}

/// Final cumulative PSI `some total=<usec>` counters recorded for an own SUT
/// scope right before reaping so exited SUT scopes remain accounted for in
/// shared-ancestor `total_usec` deltas (#4743).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletedSutScopePsi {
    /// Absolute cgroup v2 directory path of the exited own SUT scope.
    pub cgroup_dir: PathBuf,
    /// Final CPU PSI `some total=<usec>` captured before reaping.
    pub cpu_total_usec: u64,
    /// Final I/O PSI `some total=<usec>` captured before reaping.
    pub io_total_usec: u64,
}

/// Captured cumulative PSI `some total=<usec>` counters across the disjoint
/// external cgroup covering set, shared ancestors, and live own SUT scopes
/// for detecting unticked `<2s` bursts and exited transient external cgroups (#4743).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalCgroupPsiSnapshot {
    /// Ancestor directories whose direct child cgroups were inspected.
    pub scanned_parents: BTreeSet<PathBuf>,
    /// Direct child directories under `scanned_parents` that were intentionally
    /// skipped (either because they were ancestor nodes being descended into or
    /// because they matched an own SUT scope / container cgroup).
    /// Any directory under `scanned_parents` absent from both `*_totals_usec`
    /// and `skipped_children` is guaranteed to have been created after this
    /// snapshot, so its cumulative counter started at `0`.
    pub skipped_children: BTreeSet<PathBuf>,
    /// Cumulative CPU PSI `some total=<usec>` per external cgroup directory.
    pub cpu_totals_usec: BTreeMap<PathBuf, u64>,
    /// Cumulative I/O PSI `some total=<usec>` per external cgroup directory.
    pub io_totals_usec: BTreeMap<PathBuf, u64>,
    /// Cumulative CPU PSI `some total=<usec>` per shared ancestor cgroup directory (#4743).
    pub ancestor_cpu_totals_usec: BTreeMap<PathBuf, u64>,
    /// Cumulative I/O PSI `some total=<usec>` per shared ancestor cgroup directory (#4743).
    pub ancestor_io_totals_usec: BTreeMap<PathBuf, u64>,
    /// Cumulative CPU PSI `some total=<usec>` per live own SUT scope/container directory (#4743).
    pub own_sut_cpu_totals_usec: BTreeMap<PathBuf, u64>,
    /// Cumulative I/O PSI `some total=<usec>` per live own SUT scope/container directory (#4743).
    pub own_sut_io_totals_usec: BTreeMap<PathBuf, u64>,
    /// Cumulative CPU PSI `some total=<usec>` per lingering (already-completed or
    /// unpopulated) own SUT scope/container directory kept out of live `own_sut_*`
    /// so a later restart (`podman start`) anchors its delta accurately (#4743).
    pub lingering_sut_cpu_totals_usec: BTreeMap<PathBuf, u64>,
    /// Cumulative I/O PSI `some total=<usec>` per lingering (already-completed or
    /// unpopulated) own SUT scope/container directory (#4743).
    pub lingering_sut_io_totals_usec: BTreeMap<PathBuf, u64>,
}

impl ExternalCgroupPsiSnapshot {
    fn prev_sut_cpu_total(&self, dir: &Path) -> u64 {
        self.own_sut_cpu_totals_usec
            .get(dir)
            .or_else(|| self.lingering_sut_cpu_totals_usec.get(dir))
            .or_else(|| self.cpu_totals_usec.get(dir))
            .copied()
            .unwrap_or(0)
    }

    fn prev_sut_io_total(&self, dir: &Path) -> u64 {
        self.own_sut_io_totals_usec
            .get(dir)
            .or_else(|| self.lingering_sut_io_totals_usec.get(dir))
            .or_else(|| self.io_totals_usec.get(dir))
            .copied()
            .unwrap_or(0)
    }

    fn is_live_own_sut_dir(&self, dir: &Path) -> bool {
        self.own_sut_cpu_totals_usec
            .keys()
            .chain(self.own_sut_io_totals_usec.keys())
            .any(|live| dir == live || dir.starts_with(live))
    }

    fn has_sut_baseline(&self, dir: &Path) -> bool {
        self.own_sut_cpu_totals_usec.contains_key(dir)
            || self.own_sut_io_totals_usec.contains_key(dir)
            || self.lingering_sut_cpu_totals_usec.contains_key(dir)
            || self.lingering_sut_io_totals_usec.contains_key(dir)
            || self.cpu_totals_usec.contains_key(dir)
            || self.io_totals_usec.contains_key(dir)
    }

    fn baseline_still_matches_or_exceeds(&self, scope: &CompletedSutScopePsi) -> bool {
        self.has_sut_baseline(&scope.cgroup_dir)
            && self.prev_sut_cpu_total(&scope.cgroup_dir) >= scope.cpu_total_usec
            && self.prev_sut_io_total(&scope.cgroup_dir) >= scope.io_total_usec
    }

    fn exact_live_matches_completed(&self, scope: &CompletedSutScopePsi) -> bool {
        (self.own_sut_cpu_totals_usec.contains_key(&scope.cgroup_dir)
            || self.own_sut_io_totals_usec.contains_key(&scope.cgroup_dir))
            && self
                .own_sut_cpu_totals_usec
                .get(&scope.cgroup_dir)
                .copied()
                .unwrap_or(0)
                == scope.cpu_total_usec
            && self
                .own_sut_io_totals_usec
                .get(&scope.cgroup_dir)
                .copied()
                .unwrap_or(0)
                == scope.io_total_usec
    }
}

/// Inputs for kernel-accurate Linux mid-block external PSI measurement (#4743).
#[derive(Clone, Debug)]
pub struct MidBlockPsiScopeRequest<'a> {
    /// Root of the Linux `cgroup v2` hierarchy (typically `/sys/fs/cgroup`).
    pub cgroup_root: &'a Path,
    /// Harness process cgroup v2 relative path from `/proc/self/cgroup`.
    pub self_cgroup: Option<&'a str>,
    /// Harness process PID (`std::process::id()`).
    pub self_pid: u32,
    /// Effective UID of the harness process.
    pub user_uid: Option<u32>,
    /// Host-wide `/proc/pressure/cpu` `some avg10`.
    pub host_cpu_psi: Option<f64>,
    /// Host-wide `/proc/pressure/io` `some avg10`.
    pub host_io_psi: Option<f64>,
    /// Relative cgroup parent paths (e.g. `"/user.slice/.../app.slice"`) where
    /// recently completed cold SUT scopes ran. Carries zero PSI subtraction
    /// credit: it only tells the partitioner which parent slice hosted own SUT
    /// scopes so non-SUT external cgroups remain fully observed.
    pub recent_sut_parent_cgroups: &'a [String],
    /// Relative `cgroup v2` paths currently hosting live external non-kernel
    /// userland processes (from [`scan_proc_conflicts_and_cgroups_in_root`]).
    /// If any ancestor of a SUT scope directly hosts an external userland
    /// process (e.g. a flat container in `"/"`), scoping fails closed to host PSI.
    pub external_userland_cgroups: &'a BTreeSet<String>,
    /// Relative `cgroup v2` paths of live own SUT scopes and rootless container
    /// cgroups (from [`ProcConflictScan::own_sut_cgroups`]).
    pub own_sut_cgroups: &'a BTreeSet<String>,
    /// Container IDs of own `goodfetch-{bench,warm}-<self_pid>` `conmon` pods
    /// (from [`ProcConflictScan::own_container_ids`]).
    pub own_container_ids: &'a BTreeSet<String>,
    /// Own SUT scopes that completed at or after `prev_snapshot`'s timestamp so
    /// ancestor `total_usec` deltas subtract exited SUT stall time without
    /// carrying cross-block credit (#4743).
    pub completed_sut_scopes: &'a [CompletedSutScopePsi],
    /// Optional previous external-cgroup snapshot and elapsed seconds since it
    /// was captured, used to detect `<2s` unticked external bursts and exited
    /// transient external cgroups via `delta_total`.
    pub prev_snapshot: Option<(&'a ExternalCgroupPsiSnapshot, f64)>,
}

/// Result of Linux mid-block external PSI measurement (#4743).
#[derive(Clone, Debug, PartialEq)]
pub struct MidBlockPsiScopeResult {
    /// External-only CPU PSI `some avg10` (or host fallback when fail-closed).
    pub cpu_psi_some_avg10: Option<f64>,
    /// External-only I/O PSI `some avg10` (or host fallback when fail-closed).
    pub io_psi_some_avg10: Option<f64>,
    /// Fresh external-cgroup cumulative PSI snapshot for subsequent probes.
    pub snapshot: ExternalCgroupPsiSnapshot,
}

fn cgroup_rel_path(cgroup_root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(cgroup_root).ok()?;
    let mut out = String::new();
    for component in rel.components() {
        let part = component.as_os_str().to_str()?;
        out.push('/');
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('/');
    }
    Some(out)
}

fn cgroup_path_from_rel(cgroup_root: &Path, rel: &str) -> PathBuf {
    let trimmed = rel.trim_matches('/');
    if trimmed.is_empty() {
        cgroup_root.to_path_buf()
    } else {
        cgroup_root.join(trimmed)
    }
}

fn user_app_slice_dirs(
    cgroup_root: &Path,
    self_cgroup: Option<&str>,
    user_uid: Option<u32>,
) -> BTreeSet<PathBuf> {
    let mut dirs = BTreeSet::new();
    if let Some(self_cg) = self_cgroup {
        let trimmed = self_cg.trim_matches('/');
        if !trimmed.is_empty() {
            let segments: Vec<&str> = trimmed.split('/').collect();
            for (idx, seg) in segments.iter().enumerate() {
                if let Some(uid_str) = seg
                    .strip_prefix("user-")
                    .and_then(|s| s.strip_suffix(".slice"))
                    && !uid_str.is_empty()
                    && uid_str.bytes().all(|b| b.is_ascii_digit())
                {
                    let mut user_slice = cgroup_root.to_path_buf();
                    for part in &segments[..=idx] {
                        user_slice.push(part);
                    }
                    dirs.insert(user_slice.join(format!("user@{uid_str}.service/app.slice")));
                }
            }
        }
    }
    if let Some(uid) = user_uid {
        dirs.insert(cgroup_root.join(format!(
            "user.slice/user-{uid}.slice/user@{uid}.service/app.slice"
        )));
    }
    dirs
}

fn candidate_scope_parent_dirs(
    cgroup_root: &Path,
    self_cgroup: Option<&str>,
    user_uid: Option<u32>,
) -> BTreeSet<PathBuf> {
    let mut dirs = user_app_slice_dirs(cgroup_root, self_cgroup, user_uid);
    if let Some(self_cg) = self_cgroup {
        let trimmed = self_cg.trim_matches('/');
        if trimmed.is_empty() {
            // Root cgroup `/` can host persistent leaf scopes directly under `cgroup_root`.
            dirs.insert(cgroup_root.to_path_buf());
        } else {
            // Persistent leaf scopes may be created directly under `self_cgroup`.
            dirs.insert(cgroup_root.join(trimmed));
            // Sibling slice/directory of `self_cgroup` (e.g. `app.slice` or `cgroup_root` for 1-segment `/init.scope`).
            let segments: Vec<&str> = trimmed.split('/').collect();
            if segments.len() >= 2 {
                let parent_rel = segments[..segments.len() - 1].join("/");
                dirs.insert(cgroup_root.join(parent_rel));
            } else {
                dirs.insert(cgroup_root.to_path_buf());
            }
        }
    }
    dirs
}

fn collect_ancestor_chain(
    cgroup_root: &Path,
    parent_dirs: &BTreeSet<PathBuf>,
) -> BTreeSet<PathBuf> {
    let mut ancestors = BTreeSet::new();
    for parent in parent_dirs {
        let mut cursor = Some(parent.as_path());
        while let Some(path) = cursor {
            if !path.starts_with(cgroup_root) {
                break;
            }
            ancestors.insert(path.to_path_buf());
            if path == cgroup_root {
                break;
            }
            cursor = path.parent();
        }
    }
    ancestors
}

fn is_benign_cgroup_teardown_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::NotFound {
        return true;
    }
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::ENODEV)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

struct CoveringDirs {
    external_dirs: BTreeSet<PathBuf>,
    own_sut_dirs: BTreeSet<PathBuf>,
    lingering_sut_dirs: BTreeSet<PathBuf>,
    snapshot: ExternalCgroupPsiSnapshot,
    any_parent_access_denied: bool,
}

fn is_own_sut_or_descendant_dir(
    dir: &Path,
    cgroup_root: &Path,
    self_pid: u32,
    normalized_own_suts: &BTreeSet<String>,
    lingering_excluded_suts: &BTreeSet<String>,
    own_container_ids: &BTreeSet<String>,
) -> bool {
    let Some(rel) = cgroup_rel_path(cgroup_root, dir) else {
        return false;
    };
    is_own_goodfetch_scope_path(&rel, self_pid)
        || cgroup_path_matches_own_container_id(&rel, own_container_ids)
        || normalized_own_suts
            .iter()
            .chain(lingering_excluded_suts.iter())
            .any(|own| is_same_or_descendant_cgroup(&rel, own))
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous cgroup v2 directory enumeration for external PSI partitioning (STYLE.md)"
)]
fn collect_covering_dirs(
    ancestors: &BTreeSet<PathBuf>,
    cgroup_root: &Path,
    self_pid: u32,
    own_sut_cgroups: &BTreeSet<String>,
    lingering_excluded_cgroups: &BTreeSet<String>,
    own_container_ids: &BTreeSet<String>,
) -> CoveringDirs {
    let normalized_own = normalize_own_sut_cgroups(own_sut_cgroups, self_pid, own_container_ids);
    let own_sut_abs_dirs: BTreeSet<PathBuf> = normalized_own
        .iter()
        .map(|rel| cgroup_path_from_rel(cgroup_root, rel))
        .collect();
    let lingering_excluded_abs_dirs: BTreeSet<PathBuf> = lingering_excluded_cgroups
        .iter()
        .map(|rel| cgroup_path_from_rel(cgroup_root, rel))
        .collect();
    let mut external_dirs = BTreeSet::new();
    let mut own_sut_dirs = BTreeSet::new();
    let mut lingering_sut_dirs = BTreeSet::new();
    let mut snapshot = ExternalCgroupPsiSnapshot::default();
    let mut any_parent_access_denied = false;

    for ancestor in ancestors {
        let entries = match std::fs::read_dir(ancestor) {
            Ok(entries) => entries,
            Err(err) => {
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    any_parent_access_denied = true;
                }
                continue;
            }
        };
        snapshot.scanned_parents.insert(ancestor.clone());
        for entry in entries.flatten() {
            let child_path = entry.path();
            if !child_path.is_dir() {
                continue;
            }
            let is_ancestor = ancestors.contains(&child_path);
            if is_ancestor {
                snapshot.skipped_children.insert(child_path);
                continue;
            }
            let is_live_own_sut = own_sut_abs_dirs.contains(&child_path);
            let is_lingering_completed = lingering_excluded_abs_dirs
                .iter()
                .any(|ling| child_path == *ling || child_path.starts_with(ling))
                && !is_live_own_sut;
            if is_lingering_completed {
                // Keep lingering already-completed own SUT cgroups excluded from
                // `external_dirs` without populating `own_sut_*_totals_usec` so
                // their eventual unlink can never trigger phantom credit, while
                // recording their lingering baseline in case they later restart (#4743).
                snapshot.skipped_children.insert(child_path.clone());
                lingering_sut_dirs.insert(child_path);
                continue;
            }
            let is_own_scope = is_live_own_sut
                || entry.file_name().to_str().is_some_and(|name| {
                    is_own_goodfetch_scope_segment(name, self_pid)
                        || cgroup_matches_own_container_id(name, own_container_ids)
                });
            if is_own_scope {
                snapshot.skipped_children.insert(child_path.clone());
                if !is_live_own_sut && is_cgroup_unpopulated(&child_path) {
                    // Never admit an unpopulated (`populated 0`) own scope into live
                    // `own_sut_*_totals_usec` (even after `prune_completed_scopes`
                    // evicts it past 60s), while keeping it excluded from
                    // `external_dirs` and recording its baseline in case it restarts (#4743).
                    lingering_sut_dirs.insert(child_path);
                } else {
                    own_sut_dirs.insert(child_path);
                }
                continue;
            }
            external_dirs.insert(child_path);
        }
    }
    for dir in own_sut_abs_dirs {
        if dir.is_dir()
            && !ancestors.contains(&dir)
            && !own_sut_dirs
                .iter()
                .any(|existing| existing != &dir && dir.starts_with(existing))
        {
            own_sut_dirs.insert(dir);
        }
    }
    for dir in lingering_excluded_abs_dirs {
        if dir.is_dir()
            && !ancestors.contains(&dir)
            && !own_sut_dirs
                .iter()
                .any(|live| dir == *live || dir.starts_with(live))
            && !lingering_sut_dirs
                .iter()
                .any(|existing| existing != &dir && dir.starts_with(existing))
        {
            lingering_sut_dirs.insert(dir);
        }
    }
    CoveringDirs {
        external_dirs,
        own_sut_dirs,
        lingering_sut_dirs,
        snapshot,
        any_parent_access_denied,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous cgroup v2 pressure read for external PSI baseline capture (STYLE.md)"
)]
fn read_psi_totals_into(
    dirs: &BTreeSet<PathBuf>,
    cpu_totals: &mut BTreeMap<PathBuf, u64>,
    io_totals: &mut BTreeMap<PathBuf, u64>,
) {
    for dir in dirs {
        if let Ok(raw) = std::fs::read_to_string(dir.join("cpu.pressure"))
            && let Some(m) = parse_psi_some_metrics(&raw)
        {
            cpu_totals.insert(dir.clone(), m.total_usec);
        }
        if let Ok(raw) = std::fs::read_to_string(dir.join("io.pressure"))
            && let Some(m) = parse_psi_some_metrics(&raw)
        {
            io_totals.insert(dir.clone(), m.total_usec);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper capturing external and live-own cgroup PSI totals while keeping lingering completed SUT paths excluded"
)]
fn snapshot_external_cgroups_with_lingering(
    cgroup_root: &Path,
    self_cgroup: Option<&str>,
    self_pid: u32,
    user_uid: Option<u32>,
    recent_sut_parent_cgroups: &[String],
    own_sut_cgroups: &BTreeSet<String>,
    lingering_excluded_cgroups: &BTreeSet<String>,
    own_container_ids: &BTreeSet<String>,
) -> ExternalCgroupPsiSnapshot {
    let normalized_own = normalize_own_sut_cgroups(own_sut_cgroups, self_pid, own_container_ids);
    let normalized_lingering =
        normalize_own_sut_cgroups(lingering_excluded_cgroups, self_pid, own_container_ids);
    let mut parent_dirs = BTreeSet::new();
    let mut try_insert_parent = |dir: PathBuf| {
        if dir.is_dir()
            && !is_own_sut_or_descendant_dir(
                &dir,
                cgroup_root,
                self_pid,
                &normalized_own,
                &normalized_lingering,
                own_container_ids,
            )
        {
            parent_dirs.insert(dir);
        }
    };
    for dir in candidate_scope_parent_dirs(cgroup_root, self_cgroup, user_uid) {
        try_insert_parent(dir);
    }
    for rel in recent_sut_parent_cgroups {
        try_insert_parent(cgroup_path_from_rel(cgroup_root, rel));
    }
    for rel in normalized_own.iter().chain(normalized_lingering.iter()) {
        let dir = cgroup_path_from_rel(cgroup_root, rel);
        if let Some(parent) = dir.parent()
            && parent.starts_with(cgroup_root)
        {
            try_insert_parent(parent.to_path_buf());
        }
    }
    if parent_dirs.is_empty() {
        parent_dirs.insert(cgroup_root.to_path_buf());
    }
    let ancestors = collect_ancestor_chain(cgroup_root, &parent_dirs);
    let mut covering = collect_covering_dirs(
        &ancestors,
        cgroup_root,
        self_pid,
        &normalized_own,
        &normalized_lingering,
        own_container_ids,
    );
    // Read live own SUT scopes BEFORE ancestors at snapshot capture so baseline
    // ancestor totals are never behind baseline SUT totals.
    read_psi_totals_into(
        &covering.own_sut_dirs,
        &mut covering.snapshot.own_sut_cpu_totals_usec,
        &mut covering.snapshot.own_sut_io_totals_usec,
    );
    read_psi_totals_into(
        &ancestors,
        &mut covering.snapshot.ancestor_cpu_totals_usec,
        &mut covering.snapshot.ancestor_io_totals_usec,
    );
    read_psi_totals_into(
        &covering.lingering_sut_dirs,
        &mut covering.snapshot.lingering_sut_cpu_totals_usec,
        &mut covering.snapshot.lingering_sut_io_totals_usec,
    );
    read_psi_totals_into(
        &covering.external_dirs,
        &mut covering.snapshot.cpu_totals_usec,
        &mut covering.snapshot.io_totals_usec,
    );
    covering.snapshot
}

fn lookup_prev_external_total(
    prev: Option<(&ExternalCgroupPsiSnapshot, f64)>,
    ext_dir: &Path,
    totals_selector: fn(&ExternalCgroupPsiSnapshot) -> &BTreeMap<PathBuf, u64>,
    ancestor_totals_selector: fn(&ExternalCgroupPsiSnapshot) -> &BTreeMap<PathBuf, u64>,
) -> Option<(u64, f64)> {
    let (snap, elapsed_secs) = prev?;
    if let Some(&prev_total) = totals_selector(snap)
        .get(ext_dir)
        .or_else(|| ancestor_totals_selector(snap).get(ext_dir))
    {
        return Some((prev_total, elapsed_secs));
    }
    // Only treat a missing cgroup as newly created (`prev_total = 0`) when its
    // parent directory was scanned AND this child did not exist as a skipped
    // ancestor or own scope at snapshot time.
    let parent_scanned = ext_dir
        .parent()
        .is_some_and(|parent| snap.scanned_parents.contains(parent));
    if parent_scanned && !snap.skipped_children.contains(ext_dir) {
        return Some((0, elapsed_secs));
    }
    None
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous cgroup v2 directory scan to locate active SUT scope parents (STYLE.md)"
)]
fn discover_active_sut_parents(
    req: &MidBlockPsiScopeRequest<'_>,
    normalized_own_suts: &BTreeSet<String>,
    lingering_excluded_suts: &BTreeSet<String>,
) -> BTreeSet<PathBuf> {
    let mut active_sut_parents = BTreeSet::new();
    for parent_dir in candidate_scope_parent_dirs(req.cgroup_root, req.self_cgroup, req.user_uid) {
        if is_own_sut_or_descendant_dir(
            &parent_dir,
            req.cgroup_root,
            req.self_pid,
            normalized_own_suts,
            lingering_excluded_suts,
            req.own_container_ids,
        ) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&parent_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.path().is_dir()
                && entry.file_name().to_str().is_some_and(|name| {
                    is_own_goodfetch_scope_segment(name, req.self_pid)
                        || cgroup_matches_own_container_id(name, req.own_container_ids)
                })
            {
                active_sut_parents.insert(parent_dir.clone());
                break;
            }
        }
    }
    for rel_parent in req.recent_sut_parent_cgroups {
        let dir = cgroup_path_from_rel(req.cgroup_root, rel_parent);
        if dir.is_dir()
            && !is_own_sut_or_descendant_dir(
                &dir,
                req.cgroup_root,
                req.self_pid,
                normalized_own_suts,
                lingering_excluded_suts,
                req.own_container_ids,
            )
        {
            active_sut_parents.insert(dir);
        }
    }
    for rel_own in normalized_own_suts
        .iter()
        .chain(lingering_excluded_suts.iter())
    {
        let dir = cgroup_path_from_rel(req.cgroup_root, rel_own);
        if let Some(parent) = dir.parent()
            && parent.starts_with(req.cgroup_root)
            && parent.is_dir()
            && !is_own_sut_or_descendant_dir(
                parent,
                req.cgroup_root,
                req.self_pid,
                normalized_own_suts,
                lingering_excluded_suts,
                req.own_container_ids,
            )
        {
            active_sut_parents.insert(parent.to_path_buf());
        }
    }
    active_sut_parents
}

fn is_cold_goodfetch_scope_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("goodfetch-bench-"))
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "elapsed_secs is checked finite and positive and clamped to u64 microseconds"
)]
fn compute_sut_credit_for_ancestor(
    ancestor: &Path,
    live_sut_deltas: &BTreeMap<PathBuf, u64>,
    completed_sut_deltas: &BTreeMap<PathBuf, u64>,
    elapsed_secs: f64,
) -> u64 {
    // Linux PSI `some total_usec` is the time union of stalled tasks in a subtree,
    // never an arithmetic sum across concurrent sibling cgroups. Bound concurrent
    // live own SUT deltas by `max` so overlapping sibling SUT cgroups (such as
    // multiple rootless Podman containers) never generate phantom subtraction credit.
    let live_max = live_sut_deltas
        .iter()
        .filter(|(sut_dir, _)| *sut_dir != ancestor && sut_dir.starts_with(ancestor))
        .map(|(_, &d)| d)
        .max()
        .unwrap_or(0);

    // Completed cold `goodfetch-bench-*` scopes execute strictly sequentially in
    // one harness process (disjoint time intervals), while exited container or
    // warm scopes can overlap each other or a live scope.
    let mut sequential_cold_sum = 0u64;
    let mut concurrent_completed_max = 0u64;
    for (sut_dir, &d) in completed_sut_deltas {
        if *sut_dir == ancestor || !sut_dir.starts_with(ancestor) {
            continue;
        }
        if is_cold_goodfetch_scope_dir(sut_dir) {
            sequential_cold_sum = sequential_cold_sum.saturating_add(d);
        } else {
            concurrent_completed_max = concurrent_completed_max.max(d);
        }
    }

    let raw_credit = sequential_cold_sum
        .saturating_add(live_max)
        .max(concurrent_completed_max);
    if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
        let max_interval_usec = (elapsed_secs * 1_000_000.0).ceil().min(u64::MAX as f64) as u64;
        raw_credit.min(max_interval_usec)
    } else {
        raw_credit
    }
}

fn compute_ancestor_excess_pct(
    ancestors: &BTreeSet<PathBuf>,
    ancestor_metrics: &BTreeMap<PathBuf, PsiSomeMetrics>,
    prev_ancestor_totals: &BTreeMap<PathBuf, u64>,
    live_sut_deltas: &BTreeMap<PathBuf, u64>,
    completed_sut_deltas: &BTreeMap<PathBuf, u64>,
    elapsed_secs: f64,
) -> f64 {
    if !elapsed_secs.is_finite() || elapsed_secs < 0.0 {
        return 0.0;
    }
    let mut max_excess_pct = 0.0_f64;
    for ancestor in ancestors {
        let (Some(&cur_m), Some(&prev_total)) = (
            ancestor_metrics.get(ancestor),
            prev_ancestor_totals.get(ancestor),
        ) else {
            continue;
        };
        let ancestor_delta = cur_m.total_usec.saturating_sub(prev_total);
        let sut_credit = compute_sut_credit_for_ancestor(
            ancestor,
            live_sut_deltas,
            completed_sut_deltas,
            elapsed_secs,
        );
        let excess_usec = ancestor_delta.saturating_sub(sut_credit);
        if excess_usec == 0 {
            continue;
        }
        max_excess_pct = max_excess_pct.max(psi_delta_usec_to_pct(excess_usec, elapsed_secs));
    }
    max_excess_pct
}

/// Computes excess stall microseconds for one ancestor across a single atomic
/// sub-interval (`prev_snap -> next_snap`) given the own SUT scopes that
/// completed within that sub-interval (#4743).
#[expect(
    clippy::too_many_arguments,
    reason = "pure single-step ancestor PSI excess computation over CPU or I/O maps"
)]
fn compute_step_ancestor_excess_usec(
    ancestor: &Path,
    prev_ancestor_total: u64,
    next_ancestor_total: u64,
    prev_snap: &ExternalCgroupPsiSnapshot,
    prev_sut_total: fn(&ExternalCgroupPsiSnapshot, &Path) -> u64,
    next_suts: &BTreeMap<PathBuf, u64>,
    step_completed: &[&CompletedSutScopePsi],
    completed_value: fn(&CompletedSutScopePsi) -> u64,
    dt_secs: f64,
) -> u64 {
    let ancestor_delta = next_ancestor_total.saturating_sub(prev_ancestor_total);
    if ancestor_delta == 0 {
        return 0;
    }
    let mut live_deltas = BTreeMap::new();
    for (sut_dir, &next_val) in next_suts {
        let prev_val = prev_sut_total(prev_snap, sut_dir);
        live_deltas.insert(sut_dir.clone(), next_val.saturating_sub(prev_val));
    }
    let mut completed_deltas = BTreeMap::new();
    for scope in step_completed {
        if next_suts
            .keys()
            .any(|live| scope.cgroup_dir.starts_with(live))
        {
            continue;
        }
        let prev_val = prev_sut_total(prev_snap, &scope.cgroup_dir);
        let delta = completed_value(scope).saturating_sub(prev_val);
        completed_deltas
            .entry(scope.cgroup_dir.clone())
            .and_modify(|v: &mut u64| *v = (*v).max(delta))
            .or_insert(delta);
    }
    let credit =
        compute_sut_credit_for_ancestor(ancestor, &live_deltas, &completed_deltas, dt_secs);
    ancestor_delta.saturating_sub(credit)
}

/// Immutable point-in-time view of the selected sliding baseline, coalesced
/// per-ancestor excess up to the newest checkpoint, post-checkpoint completed
/// SUT scopes, and retained completed SUT directories for exclusion (#4743).
#[derive(Clone, Debug)]
pub struct MidBlockPsiWindow {
    baseline_ts: Instant,
    baseline_seq: u64,
    baseline_cum_excess_cpu_usec: BTreeMap<PathBuf, u64>,
    baseline_cum_excess_io_usec: BTreeMap<PathBuf, u64>,
    latest_ts: Instant,
    latest_snap: ExternalCgroupPsiSnapshot,
    latest_cum_excess_cpu_usec: BTreeMap<PathBuf, u64>,
    latest_cum_excess_io_usec: BTreeMap<PathBuf, u64>,
    continuous_since_cpu: BTreeMap<PathBuf, u64>,
    continuous_since_io: BTreeMap<PathBuf, u64>,
    tail_completed_scopes: Vec<CompletedSutScopePsi>,
    lingering_completed_dirs: Vec<PathBuf>,
    now: Instant,
}

impl MidBlockPsiWindow {
    /// Evaluates coalesced external CPU and I/O ancestor PSI excess percentages
    /// from the selected baseline through `cur_snap` across any number of
    /// sub-50ms checkpoints without overflowing the sliding ring (#4743).
    #[must_use]
    pub fn ancestor_excess_pct(
        &self,
        ancestors: &BTreeSet<PathBuf>,
        cur_snap: &ExternalCgroupPsiSnapshot,
    ) -> (f64, f64) {
        (
            compute_window_history_ancestor_excess_pct(
                ancestors,
                self,
                cur_snap,
                |s| &s.ancestor_cpu_totals_usec,
                |s| &s.own_sut_cpu_totals_usec,
                ExternalCgroupPsiSnapshot::prev_sut_cpu_total,
                &self.baseline_cum_excess_cpu_usec,
                &self.latest_cum_excess_cpu_usec,
                &self.continuous_since_cpu,
                |c| c.cpu_total_usec,
            ),
            compute_window_history_ancestor_excess_pct(
                ancestors,
                self,
                cur_snap,
                |s| &s.ancestor_io_totals_usec,
                |s| &s.own_sut_io_totals_usec,
                ExternalCgroupPsiSnapshot::prev_sut_io_total,
                &self.baseline_cum_excess_io_usec,
                &self.latest_cum_excess_io_usec,
                &self.continuous_since_io,
                |c| c.io_total_usec,
            ),
        )
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure coalesced window ancestor PSI excess computation over CPU or I/O maps"
)]
fn compute_window_history_ancestor_excess_pct(
    ancestors: &BTreeSet<PathBuf>,
    history: &MidBlockPsiWindow,
    cur_snap: &ExternalCgroupPsiSnapshot,
    ancestor_selector: fn(&ExternalCgroupPsiSnapshot) -> &BTreeMap<PathBuf, u64>,
    sut_selector: fn(&ExternalCgroupPsiSnapshot) -> &BTreeMap<PathBuf, u64>,
    prev_sut_total: fn(&ExternalCgroupPsiSnapshot, &Path) -> u64,
    cum_excess_baseline: &BTreeMap<PathBuf, u64>,
    cum_excess_latest: &BTreeMap<PathBuf, u64>,
    continuous_since: &BTreeMap<PathBuf, u64>,
    completed_value: fn(&CompletedSutScopePsi) -> u64,
) -> f64 {
    let total_elapsed = history
        .now
        .saturating_duration_since(history.baseline_ts)
        .as_secs_f64();
    if !total_elapsed.is_finite() || total_elapsed < 0.0 {
        return 0.0;
    }
    let tail_dt_secs = history
        .now
        .saturating_duration_since(history.latest_ts)
        .as_secs_f64();
    let tail_completed: Vec<&CompletedSutScopePsi> = history.tail_completed_scopes.iter().collect();
    let latest_ancestors = ancestor_selector(&history.latest_snap);
    let cur_ancestors = ancestor_selector(cur_snap);
    let cur_suts = sut_selector(cur_snap);

    let mut max_excess_pct = 0.0_f64;
    for ancestor in ancestors {
        let (Some(&prev_total), Some(&cur_total)) =
            (latest_ancestors.get(ancestor), cur_ancestors.get(ancestor))
        else {
            continue;
        };
        let is_continuous = continuous_since
            .get(ancestor)
            .is_some_and(|&start_seq| start_seq <= history.baseline_seq);
        if !is_continuous {
            continue;
        }
        let (Some(&base_cum), Some(&latest_cum)) = (
            cum_excess_baseline.get(ancestor),
            cum_excess_latest.get(ancestor),
        ) else {
            continue;
        };
        let coalesced_excess = latest_cum.saturating_sub(base_cum);
        let tail_excess = compute_step_ancestor_excess_usec(
            ancestor,
            prev_total,
            cur_total,
            &history.latest_snap,
            prev_sut_total,
            cur_suts,
            &tail_completed,
            completed_value,
            tail_dt_secs,
        );
        let total_excess_usec = coalesced_excess.saturating_add(tail_excess);
        if total_excess_usec > 0 {
            max_excess_pct =
                max_excess_pct.max(psi_delta_usec_to_pct(total_excess_usec, total_elapsed));
        }
    }
    max_excess_pct
}

#[derive(Default)]
struct ResourceExternalPsi {
    max_pct: f64,
    sum_pct: f64,
    saw_any_file: bool,
    access_denied: bool,
}

impl ResourceExternalPsi {
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous cgroup v2 pressure file read across external cgroups (STYLE.md)"
    )]
    fn accumulate(
        &mut self,
        ext_dir: &Path,
        filename: &str,
        prev_snapshot: Option<(&ExternalCgroupPsiSnapshot, f64)>,
        totals_selector: fn(&ExternalCgroupPsiSnapshot) -> &BTreeMap<PathBuf, u64>,
        ancestor_totals_selector: fn(&ExternalCgroupPsiSnapshot) -> &BTreeMap<PathBuf, u64>,
        snapshot_totals: &mut BTreeMap<PathBuf, u64>,
    ) {
        match std::fs::read_to_string(ext_dir.join(filename)) {
            Ok(raw) => {
                if let Some(metrics) = parse_psi_some_metrics(&raw) {
                    self.saw_any_file = true;
                    snapshot_totals.insert(ext_dir.to_path_buf(), metrics.total_usec);
                    let (prev_total, elapsed) = lookup_prev_external_total(
                        prev_snapshot,
                        ext_dir,
                        totals_selector,
                        ancestor_totals_selector,
                    )
                    .map_or((None, 0.0), |(t, dt)| (Some(t), dt));
                    let eff = effective_external_cgroup_psi_avg10(metrics, prev_total, elapsed);
                    self.max_pct = self.max_pct.max(eff);
                    self.sum_pct += eff;
                }
            }
            Err(err) => {
                // Fail closed on any non-teardown error (including `EACCES`/`EPERM`
                // on a recently-emptied `populated 0` cgroup whose PSI may still be hot).
                if !is_benign_cgroup_teardown_error(&err) {
                    self.access_denied = true;
                }
            }
        }
    }

    fn resolve(
        &self,
        host_psi: Option<f64>,
        external_dirs_empty: bool,
        root_delta_rate: f64,
        max_ancestor_excess: f64,
    ) -> Option<f64> {
        host_psi.map(|host| {
            if !host.is_finite()
                || self.access_denied
                || (!external_dirs_empty && !self.saw_any_file)
            {
                host
            } else {
                let host_bound = host.max(root_delta_rate);
                let live_ext = self.max_pct.max(self.sum_pct.min(host_bound));
                live_ext.max(max_ancestor_excess)
            }
        })
    }
}

struct ExternalPsiAggregate {
    cpu: ResourceExternalPsi,
    io: ResourceExternalPsi,
}

fn scan_external_dirs_psi(
    external_dirs: &BTreeSet<PathBuf>,
    prev_snapshot: Option<(&ExternalCgroupPsiSnapshot, f64)>,
    snapshot: &mut ExternalCgroupPsiSnapshot,
) -> ExternalPsiAggregate {
    let mut cpu = ResourceExternalPsi::default();
    let mut io = ResourceExternalPsi::default();
    for ext_dir in external_dirs {
        cpu.accumulate(
            ext_dir,
            "cpu.pressure",
            prev_snapshot,
            |s| &s.cpu_totals_usec,
            |s| &s.ancestor_cpu_totals_usec,
            &mut snapshot.cpu_totals_usec,
        );
        io.accumulate(
            ext_dir,
            "io.pressure",
            prev_snapshot,
            |s| &s.io_totals_usec,
            |s| &s.ancestor_io_totals_usec,
            &mut snapshot.io_totals_usec,
        );
    }
    ExternalPsiAggregate { cpu, io }
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous cgroup v2 pressure read on ancestors and own SUT scopes (STYLE.md)"
)]
fn read_ancestor_and_sut_psi(
    ancestors: &BTreeSet<PathBuf>,
    own_sut_dirs: &BTreeSet<PathBuf>,
    lingering_sut_dirs: &BTreeSet<PathBuf>,
    snapshot: &mut ExternalCgroupPsiSnapshot,
) -> (
    BTreeMap<PathBuf, PsiSomeMetrics>,
    BTreeMap<PathBuf, PsiSomeMetrics>,
) {
    // Read shared ancestors BEFORE live own SUT scopes so `cur_ancestor` is never
    // ahead of `cur_sut` during active SUT execution.
    let mut ancestor_cpu_metrics = BTreeMap::new();
    let mut ancestor_io_metrics = BTreeMap::new();
    for ancestor in ancestors {
        if let Ok(raw) = std::fs::read_to_string(ancestor.join("cpu.pressure"))
            && let Some(m) = parse_psi_some_metrics(&raw)
        {
            snapshot
                .ancestor_cpu_totals_usec
                .insert(ancestor.clone(), m.total_usec);
            ancestor_cpu_metrics.insert(ancestor.clone(), m);
        }
        if let Ok(raw) = std::fs::read_to_string(ancestor.join("io.pressure"))
            && let Some(m) = parse_psi_some_metrics(&raw)
        {
            snapshot
                .ancestor_io_totals_usec
                .insert(ancestor.clone(), m.total_usec);
            ancestor_io_metrics.insert(ancestor.clone(), m);
        }
    }
    for sut_dir in own_sut_dirs {
        if let Ok(raw) = std::fs::read_to_string(sut_dir.join("cpu.pressure"))
            && let Some(m) = parse_psi_some_metrics(&raw)
        {
            snapshot
                .own_sut_cpu_totals_usec
                .insert(sut_dir.clone(), m.total_usec);
        }
        if let Ok(raw) = std::fs::read_to_string(sut_dir.join("io.pressure"))
            && let Some(m) = parse_psi_some_metrics(&raw)
        {
            snapshot
                .own_sut_io_totals_usec
                .insert(sut_dir.clone(), m.total_usec);
        }
    }
    read_psi_totals_into(
        lingering_sut_dirs,
        &mut snapshot.lingering_sut_cpu_totals_usec,
        &mut snapshot.lingering_sut_io_totals_usec,
    );
    (ancestor_cpu_metrics, ancestor_io_metrics)
}

struct AncestorExcessSummary {
    max_excess_cpu: f64,
    max_excess_io: f64,
    root_cpu_delta_rate: f64,
    root_io_delta_rate: f64,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper summarizing single-interval ancestor PSI excess for CPU and I/O"
)]
fn compute_single_interval_ancestor_excess(
    req: &MidBlockPsiScopeRequest<'_>,
    ancestors: &BTreeSet<PathBuf>,
    own_sut_dirs: &BTreeSet<PathBuf>,
    ancestor_cpu_metrics: &BTreeMap<PathBuf, PsiSomeMetrics>,
    ancestor_io_metrics: &BTreeMap<PathBuf, PsiSomeMetrics>,
    prev_snap: &ExternalCgroupPsiSnapshot,
    snapshot: &ExternalCgroupPsiSnapshot,
    elapsed_secs: f64,
) -> (f64, f64) {
    let mut live_cpu_deltas: BTreeMap<PathBuf, u64> = BTreeMap::new();
    let mut live_io_deltas: BTreeMap<PathBuf, u64> = BTreeMap::new();
    for sut_dir in own_sut_dirs {
        if let Some(&cur) = snapshot.own_sut_cpu_totals_usec.get(sut_dir) {
            let base = prev_snap.prev_sut_cpu_total(sut_dir);
            live_cpu_deltas.insert(sut_dir.clone(), cur.saturating_sub(base));
        }
        if let Some(&cur) = snapshot.own_sut_io_totals_usec.get(sut_dir) {
            let base = prev_snap.prev_sut_io_total(sut_dir);
            live_io_deltas.insert(sut_dir.clone(), cur.saturating_sub(base));
        }
    }
    let mut completed_cpu_deltas: BTreeMap<PathBuf, u64> = BTreeMap::new();
    let mut completed_io_deltas: BTreeMap<PathBuf, u64> = BTreeMap::new();
    for completed in req.completed_sut_scopes {
        if !live_cpu_deltas
            .keys()
            .any(|live| completed.cgroup_dir.starts_with(live))
        {
            let base_cpu = prev_snap.prev_sut_cpu_total(&completed.cgroup_dir);
            let delta_cpu = completed.cpu_total_usec.saturating_sub(base_cpu);
            completed_cpu_deltas
                .entry(completed.cgroup_dir.clone())
                .and_modify(|v| *v = (*v).max(delta_cpu))
                .or_insert(delta_cpu);
        }

        if !live_io_deltas
            .keys()
            .any(|live| completed.cgroup_dir.starts_with(live))
        {
            let base_io = prev_snap.prev_sut_io_total(&completed.cgroup_dir);
            let delta_io = completed.io_total_usec.saturating_sub(base_io);
            completed_io_deltas
                .entry(completed.cgroup_dir.clone())
                .and_modify(|v| *v = (*v).max(delta_io))
                .or_insert(delta_io);
        }
    }

    (
        compute_ancestor_excess_pct(
            ancestors,
            ancestor_cpu_metrics,
            &prev_snap.ancestor_cpu_totals_usec,
            &live_cpu_deltas,
            &completed_cpu_deltas,
            elapsed_secs,
        ),
        compute_ancestor_excess_pct(
            ancestors,
            ancestor_io_metrics,
            &prev_snap.ancestor_io_totals_usec,
            &live_io_deltas,
            &completed_io_deltas,
            elapsed_secs,
        ),
    )
}

fn summarize_ancestor_excess(
    req: &MidBlockPsiScopeRequest<'_>,
    ancestors: &BTreeSet<PathBuf>,
    own_sut_dirs: &BTreeSet<PathBuf>,
    ancestor_cpu_metrics: &BTreeMap<PathBuf, PsiSomeMetrics>,
    ancestor_io_metrics: &BTreeMap<PathBuf, PsiSomeMetrics>,
    snapshot: &ExternalCgroupPsiSnapshot,
    window_history: Option<&MidBlockPsiWindow>,
) -> AncestorExcessSummary {
    let Some((prev_snap, elapsed_secs)) = req.prev_snapshot else {
        return AncestorExcessSummary {
            max_excess_cpu: 0.0,
            max_excess_io: 0.0,
            root_cpu_delta_rate: 0.0,
            root_io_delta_rate: 0.0,
        };
    };

    let (max_excess_cpu, max_excess_io) = if let Some(history) = window_history {
        history.ancestor_excess_pct(ancestors, snapshot)
    } else {
        compute_single_interval_ancestor_excess(
            req,
            ancestors,
            own_sut_dirs,
            ancestor_cpu_metrics,
            ancestor_io_metrics,
            prev_snap,
            snapshot,
            elapsed_secs,
        )
    };

    let root_cpu_delta_rate = match (
        ancestor_cpu_metrics.get(req.cgroup_root),
        prev_snap.ancestor_cpu_totals_usec.get(req.cgroup_root),
    ) {
        (Some(&cur), Some(&prev)) => {
            effective_external_cgroup_psi_avg10(cur, Some(prev), elapsed_secs)
        }
        _ => 0.0,
    };
    let root_io_delta_rate = match (
        ancestor_io_metrics.get(req.cgroup_root),
        prev_snap.ancestor_io_totals_usec.get(req.cgroup_root),
    ) {
        (Some(&cur), Some(&prev)) => {
            effective_external_cgroup_psi_avg10(cur, Some(prev), elapsed_secs)
        }
        _ => 0.0,
    };
    AncestorExcessSummary {
        max_excess_cpu,
        max_excess_io,
        root_cpu_delta_rate,
        root_io_delta_rate,
    }
}

fn filter_safe_lingering_completed_suts(
    live_own: &BTreeSet<String>,
    lingering_rels: &BTreeSet<String>,
    self_cgroup: Option<&str>,
    self_pid: u32,
    own_container_ids: &BTreeSet<String>,
    external_userland_cgroups: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut safe = BTreeSet::new();
    for rel in lingering_rels {
        let canonical = canonical_own_sut_cgroup_root(rel, self_pid, own_container_ids);
        if live_own
            .iter()
            .any(|live| is_same_or_descendant_cgroup(&canonical, live))
        {
            continue;
        }
        let is_own_scope = is_own_goodfetch_scope_path(&canonical, self_pid);
        let overlaps_self = self_cgroup.is_some_and(|self_cg| {
            is_same_or_descendant_cgroup(self_cg, &canonical)
                || (!is_own_scope && is_same_or_descendant_cgroup(&canonical, self_cg))
        });
        let has_external_userland = external_userland_cgroups
            .iter()
            .any(|ext| is_same_or_descendant_cgroup(ext, &canonical));
        if is_own_scope || (!overlaps_self && !has_external_userland) {
            safe.insert(canonical);
        }
    }
    normalize_own_sut_cgroups(&safe, self_pid, own_container_ids)
}

fn collect_lingering_completed_suts(
    req: &MidBlockPsiScopeRequest<'_>,
    normalized_own: &BTreeSet<String>,
    extra_lingering_rels: &BTreeSet<String>,
    window_history: Option<&MidBlockPsiWindow>,
) -> BTreeSet<String> {
    let mut raw_lingering = extra_lingering_rels.clone();
    for completed in req.completed_sut_scopes {
        if completed.cgroup_dir.is_dir()
            && let Some(rel) = cgroup_rel_path(req.cgroup_root, &completed.cgroup_dir)
        {
            raw_lingering.insert(rel);
        }
    }
    if let Some(history) = window_history {
        for dir in &history.lingering_completed_dirs {
            if dir.is_dir()
                && let Some(rel) = cgroup_rel_path(req.cgroup_root, dir)
            {
                raw_lingering.insert(rel);
            }
        }
    }
    filter_safe_lingering_completed_suts(
        normalized_own,
        &raw_lingering,
        req.self_cgroup,
        req.self_pid,
        req.own_container_ids,
        req.external_userland_cgroups,
    )
}

fn scope_mid_block_psi_with_window(
    req: &MidBlockPsiScopeRequest<'_>,
    extra_lingering_rels: &BTreeSet<String>,
    window_history: Option<&MidBlockPsiWindow>,
) -> MidBlockPsiScopeResult {
    let normalized_own =
        normalize_own_sut_cgroups(req.own_sut_cgroups, req.self_pid, req.own_container_ids);
    let lingering_excluded = collect_lingering_completed_suts(
        req,
        &normalized_own,
        extra_lingering_rels,
        window_history,
    );
    let active_sut_parents = discover_active_sut_parents(req, &normalized_own, &lingering_excluded);
    let fail_closed = || MidBlockPsiScopeResult {
        cpu_psi_some_avg10: req.host_cpu_psi,
        io_psi_some_avg10: req.host_io_psi,
        snapshot: snapshot_external_cgroups_with_lingering(
            req.cgroup_root,
            req.self_cgroup,
            req.self_pid,
            req.user_uid,
            req.recent_sut_parent_cgroups,
            &normalized_own,
            &lingering_excluded,
            req.own_container_ids,
        ),
    };

    if active_sut_parents.is_empty() {
        return fail_closed();
    }

    let ancestors = collect_ancestor_chain(req.cgroup_root, &active_sut_parents);
    if ancestors.iter().any(|ancestor| {
        cgroup_rel_path(req.cgroup_root, ancestor)
            .is_some_and(|rel| req.external_userland_cgroups.contains(&rel))
    }) {
        return fail_closed();
    }

    let CoveringDirs {
        external_dirs,
        own_sut_dirs,
        lingering_sut_dirs,
        mut snapshot,
        any_parent_access_denied,
    } = collect_covering_dirs(
        &ancestors,
        req.cgroup_root,
        req.self_pid,
        &normalized_own,
        &lingering_excluded,
        req.own_container_ids,
    );
    if any_parent_access_denied {
        return fail_closed();
    }

    let (ancestor_cpu_metrics, ancestor_io_metrics) = read_ancestor_and_sut_psi(
        &ancestors,
        &own_sut_dirs,
        &lingering_sut_dirs,
        &mut snapshot,
    );
    let ext = scan_external_dirs_psi(&external_dirs, req.prev_snapshot, &mut snapshot);
    let excess = summarize_ancestor_excess(
        req,
        &ancestors,
        &own_sut_dirs,
        &ancestor_cpu_metrics,
        &ancestor_io_metrics,
        &snapshot,
        window_history,
    );

    let cpu_psi_some_avg10 = ext.cpu.resolve(
        req.host_cpu_psi,
        external_dirs.is_empty(),
        excess.root_cpu_delta_rate,
        excess.max_excess_cpu,
    );
    let io_psi_some_avg10 = ext.io.resolve(
        req.host_io_psi,
        external_dirs.is_empty(),
        excess.root_io_delta_rate,
        excess.max_excess_io,
    );

    MidBlockPsiScopeResult {
        cpu_psi_some_avg10,
        io_psi_some_avg10,
        snapshot,
    }
}

/// Evaluates external-only mid-block PSI using an optional coalesced
/// [`MidBlockPsiWindow`] from [`MidBlockPsiState::select_window`] so rapid
/// `<50ms` sequential warm arms and lingering exited own containers are
/// accounted consistently across every OS (#4743).
#[must_use]
pub fn scope_mid_block_psi_in_root_with_window(
    req: &MidBlockPsiScopeRequest<'_>,
    window: Option<&MidBlockPsiWindow>,
) -> MidBlockPsiScopeResult {
    scope_mid_block_psi_with_window(req, &BTreeSet::new(), window)
}

/// Measures external-only mid-block `(cpu_psi_some_avg10, io_psi_some_avg10)` by
/// partitioning the Linux `cgroup v2` hierarchy into the minimal covering set of
/// external cgroups outside `self_pid`'s own `goodfetch-{bench,warm}-<self_pid>-*`
/// SUT scopes, own rootless container cgroups, and their ancestor chain (#4743).
///
/// Combines:
/// - Bounded multi-cgroup sum `max_ext.max(sum_ext.min(host_bound))` across live
///   disjoint external cgroups so split external contention is never under-reported
///   while remaining bounded by host PSI.
/// - Per-ancestor `total_usec` excess accounting (`delta_total(ancestor) -
///   sut_credit`, with concurrent sibling SUTs bounded by `max` rather than linear
///   sum) so transient external cgroups that exit and are unlinked by systemd
///   before `probe_mid_block` remain caught without false-triggering on SUT load.
/// - Strict fail-closed fallback to raw host PSI whenever no SUT scope parent
///   exists, when any ancestor hosts an external userland process, or when any
///   external cgroup returns a non-teardown error (including `EACCES`/`EPERM` on
///   recently-emptied `populated 0` cgroups).
#[must_use]
pub fn scope_mid_block_psi_in_root(req: &MidBlockPsiScopeRequest<'_>) -> MidBlockPsiScopeResult {
    scope_mid_block_psi_in_root_with_window(req, None)
}

/// Retention window for recently used SUT scope parent directory paths and
/// completed SUT scope final `total_usec` records.
const RECENT_SUT_PARENT_RETENTION: Duration = Duration::from_secs(60);

/// Minimum spacing before advancing the sliding external-PSI baseline so
/// back-to-back probes within Linux's 2-second PSI tick window never drop an
/// unticked external burst.
pub(crate) const BASELINE_ADVANCE_MIN_INTERVAL: Duration = Duration::from_millis(2_500);

/// Target upper age for selecting a sliding recent-interval baseline (`avg10`
/// window) so `>10s` blocks never dilute fresh `<2s` tail bursts (#4743).
const RECENT_BASELINE_MAX_WINDOW: Duration = Duration::from_secs(10);

/// Maximum retention age for entries in the sliding post-block-start snapshot ring.
const SLIDING_RING_RETENTION: Duration = Duration::from_secs(12);

/// Minimum spacing between retained entries in the sliding post-block-start
/// snapshot ring so rapid `<50ms` trial-boundary checkpoints coalesce exact
/// per-arm excess onto the monotonic accumulator without overflowing
/// `SLIDING_RING_MAX_LEN` or evicting `>= 2.5s` baseline history (#4743).
const CHECKPOINT_RING_SPACING: Duration = Duration::from_millis(500);

/// Hard cap on entries retained in the sliding post-block-start snapshot ring.
const SLIDING_RING_MAX_LEN: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompletedSutScopeRecord {
    scope: CompletedSutScopePsi,
    completed_at: Instant,
    seq: u64,
}

#[derive(Clone, Debug)]
struct SlidingRingEntry {
    ts: Instant,
    seq: u64,
    snapshot: ExternalCgroupPsiSnapshot,
    cum_excess_cpu_usec: BTreeMap<PathBuf, u64>,
    cum_excess_io_usec: BTreeMap<PathBuf, u64>,
}

/// Tracks post-block-start sliding external PSI baselines, latched in-block
/// external PSI peaks, recent SUT scope parents, and completed SUT scope final
/// `total_usec` records (#4743).
///
/// Cross-platform pure state machine so block-start anchoring, peak latching,
/// and `<=10s` sliding-window selection are unit-tested on every OS.
#[derive(Clone, Debug, Default)]
pub struct MidBlockPsiState {
    next_seq: u64,
    recent_sut_parents: BTreeMap<String, Instant>,
    completed_sut_scopes: Vec<CompletedSutScopeRecord>,
    snapshots: VecDeque<SlidingRingEntry>,
    latest_checkpoint: Option<SlidingRingEntry>,
    continuous_since_cpu: BTreeMap<PathBuf, u64>,
    continuous_since_io: BTreeMap<PathBuf, u64>,
    peak_external_cpu_psi: Option<f64>,
    peak_external_io_psi: Option<f64>,
}

impl MidBlockPsiState {
    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn merge_peak(existing: Option<f64>, observed: Option<f64>) -> Option<f64> {
        match (existing, observed) {
            (Some(a), Some(b)) if a.is_finite() && b.is_finite() => Some(a.max(b)),
            (Some(a), _) if a.is_finite() => Some(a),
            (_, Some(b)) if b.is_finite() => Some(b),
            _ => existing.or(observed),
        }
    }

    fn init_fresh_entry(
        &mut self,
        now: Instant,
        snap: ExternalCgroupPsiSnapshot,
    ) -> SlidingRingEntry {
        let seq = self.alloc_seq();
        self.continuous_since_cpu.clear();
        self.continuous_since_io.clear();
        let mut cum_excess_cpu_usec = BTreeMap::new();
        let mut cum_excess_io_usec = BTreeMap::new();
        for ancestor in snap.ancestor_cpu_totals_usec.keys() {
            cum_excess_cpu_usec.insert(ancestor.clone(), 0);
            self.continuous_since_cpu.insert(ancestor.clone(), seq);
        }
        for ancestor in snap.ancestor_io_totals_usec.keys() {
            cum_excess_io_usec.insert(ancestor.clone(), 0);
            self.continuous_since_io.insert(ancestor.clone(), seq);
        }
        let entry = SlidingRingEntry {
            ts: now,
            seq,
            snapshot: snap,
            cum_excess_cpu_usec,
            cum_excess_io_usec,
        };
        self.latest_checkpoint = Some(entry.clone());
        entry
    }

    fn advance_checkpoint(
        &mut self,
        now: Instant,
        snap: ExternalCgroupPsiSnapshot,
    ) -> SlidingRingEntry {
        let Some(prev) = self.latest_checkpoint.clone() else {
            return self.init_fresh_entry(now, snap);
        };
        let seq = self.alloc_seq();
        let dt_secs = now.saturating_duration_since(prev.ts).as_secs_f64();
        let step_completed: Vec<&CompletedSutScopePsi> = self
            .completed_sut_scopes
            .iter()
            .filter(|rec| rec.seq > prev.seq && rec.seq <= seq)
            .map(|rec| &rec.scope)
            .collect();

        let mut cum_excess_cpu_usec = BTreeMap::new();
        for (ancestor, &next_total) in &snap.ancestor_cpu_totals_usec {
            if let Some(&prev_total) = prev.snapshot.ancestor_cpu_totals_usec.get(ancestor) {
                let prev_cum = prev.cum_excess_cpu_usec.get(ancestor).copied().unwrap_or(0);
                let step_excess = compute_step_ancestor_excess_usec(
                    ancestor,
                    prev_total,
                    next_total,
                    &prev.snapshot,
                    ExternalCgroupPsiSnapshot::prev_sut_cpu_total,
                    &snap.own_sut_cpu_totals_usec,
                    &step_completed,
                    |c| c.cpu_total_usec,
                    dt_secs,
                );
                cum_excess_cpu_usec.insert(ancestor.clone(), prev_cum.saturating_add(step_excess));
                self.continuous_since_cpu
                    .entry(ancestor.clone())
                    .or_insert(prev.seq);
            } else {
                cum_excess_cpu_usec.insert(ancestor.clone(), 0);
                self.continuous_since_cpu.insert(ancestor.clone(), seq);
            }
        }
        self.continuous_since_cpu
            .retain(|ancestor, _| snap.ancestor_cpu_totals_usec.contains_key(ancestor));

        let mut cum_excess_io_usec = BTreeMap::new();
        for (ancestor, &next_total) in &snap.ancestor_io_totals_usec {
            if let Some(&prev_total) = prev.snapshot.ancestor_io_totals_usec.get(ancestor) {
                let prev_cum = prev.cum_excess_io_usec.get(ancestor).copied().unwrap_or(0);
                let step_excess = compute_step_ancestor_excess_usec(
                    ancestor,
                    prev_total,
                    next_total,
                    &prev.snapshot,
                    ExternalCgroupPsiSnapshot::prev_sut_io_total,
                    &snap.own_sut_io_totals_usec,
                    &step_completed,
                    |c| c.io_total_usec,
                    dt_secs,
                );
                cum_excess_io_usec.insert(ancestor.clone(), prev_cum.saturating_add(step_excess));
                self.continuous_since_io
                    .entry(ancestor.clone())
                    .or_insert(prev.seq);
            } else {
                cum_excess_io_usec.insert(ancestor.clone(), 0);
                self.continuous_since_io.insert(ancestor.clone(), seq);
            }
        }
        self.continuous_since_io
            .retain(|ancestor, _| snap.ancestor_io_totals_usec.contains_key(ancestor));

        // Clear any stale prior-run completion record for paths that resurrected
        // back to live in `snap` or were at-or-before the oldest retained ring
        // baseline and have since unlinked or reset to lower PSI counters
        // (`!baseline_still_matches_or_exceeds`), preserving in-window
        // completions still needed by retained baselines (#4743).
        let oldest_retained_seq = self.snapshots.front().map_or(prev.seq, |entry| entry.seq);
        self.completed_sut_scopes.retain(|rec| {
            !snap.is_live_own_sut_dir(&rec.scope.cgroup_dir)
                && (rec.seq > oldest_retained_seq
                    || snap.baseline_still_matches_or_exceeds(&rec.scope))
        });

        let entry = SlidingRingEntry {
            ts: now,
            seq,
            snapshot: snap,
            cum_excess_cpu_usec,
            cum_excess_io_usec,
        };
        self.latest_checkpoint = Some(entry.clone());
        entry
    }

    /// Anchors the sliding baseline strictly to `now` when a non-scoped
    /// host-wide block-start `probe()` runs, clearing any pre-block snapshots
    /// and resetting latched in-block external PSI peaks so settled pre-block
    /// bursts can never false-trigger on a quiet block (#4743).
    pub fn anchor_block_start(&mut self, now: Instant, snap: ExternalCgroupPsiSnapshot) {
        self.snapshots.clear();
        // Evict prior-block completion records whose cgroup unlinked or reset
        // to lower PSI counters before this block started
        // (`!baseline_still_matches_or_exceeds`) or resurrected back to live
        // with distinct/reset counters, while keeping still-monotonic lingering
        // on-disk records so recreated `libpod-<cid>.scope` paths neither drop
        // Block-2 credit nor inherit phantom `.max()` credit (#4743).
        self.completed_sut_scopes.retain(|rec| {
            snap.baseline_still_matches_or_exceeds(&rec.scope)
                && (!snap.is_live_own_sut_dir(&rec.scope.cgroup_dir)
                    || snap.exact_live_matches_completed(&rec.scope))
        });
        let entry = self.init_fresh_entry(now, snap);
        self.snapshots.push_back(entry);
        self.peak_external_cpu_psi = None;
        self.peak_external_io_psi = None;
        self.prune_completed_scopes(now);
    }

    /// Latches the maximum observed external CPU and I/O PSI for the active
    /// block so advancing the sliding snapshot ring on `>10s`/`>12s` trials can
    /// never erase an earlier in-block external burst (#4743).
    pub fn latch_external_psi(&mut self, cpu_psi: Option<f64>, io_psi: Option<f64>) {
        self.peak_external_cpu_psi = Self::merge_peak(self.peak_external_cpu_psi, cpu_psi);
        self.peak_external_io_psi = Self::merge_peak(self.peak_external_io_psi, io_psi);
    }

    /// Combines the current scoped observation with the block's latched peak
    /// external CPU and I/O PSI (`max(current, latched_peak)`).
    #[must_use]
    pub fn apply_latched_peaks(
        &self,
        cpu_psi: Option<f64>,
        io_psi: Option<f64>,
    ) -> (Option<f64>, Option<f64>) {
        (
            Self::merge_peak(self.peak_external_cpu_psi, cpu_psi),
            Self::merge_peak(self.peak_external_io_psi, io_psi),
        )
    }

    fn prune_sliding_ring(&mut self, now: Instant) {
        while self.snapshots.len() > 2
            && self.snapshots.front().is_some_and(|entry| {
                now.saturating_duration_since(entry.ts) > SLIDING_RING_RETENTION
            })
        {
            self.snapshots.pop_front();
        }
        while self.snapshots.len() > SLIDING_RING_MAX_LEN {
            if self.snapshots.front().is_some_and(|entry| {
                now.saturating_duration_since(entry.ts) <= SLIDING_RING_RETENTION
            }) && self.snapshots.len() > 2
            {
                let _ = self.snapshots.remove(1);
            } else {
                self.snapshots.pop_front();
            }
        }
        self.evict_unlinked_pre_window_completed_scopes();
    }

    fn evict_unlinked_pre_window_completed_scopes(&mut self) {
        let Some(latest) = self.latest_checkpoint.as_ref() else {
            return;
        };
        let oldest_retained_seq = self.snapshots.front().map_or(latest.seq, |entry| entry.seq);
        self.completed_sut_scopes.retain(|rec| {
            rec.seq > oldest_retained_seq
                || latest
                    .snapshot
                    .baseline_still_matches_or_exceeds(&rec.scope)
        });
    }

    /// Advances the post-block-start sliding snapshot ring if at least
    /// `BASELINE_ADVANCE_MIN_INTERVAL` has elapsed since the newest snapshot.
    pub fn push_sliding_snapshot(&mut self, now: Instant, snap: ExternalCgroupPsiSnapshot) {
        let should_push = self.snapshots.back().is_none_or(|back| {
            now.saturating_duration_since(back.ts) >= BASELINE_ADVANCE_MIN_INTERVAL
        });
        if should_push {
            let entry = self.advance_checkpoint(now, snap);
            self.snapshots.push_back(entry);
            self.prune_sliding_ring(now);
        }
        self.prune_completed_scopes(now);
    }

    /// Records an explicit trial- or probe-boundary checkpoint snapshot,
    /// coalescing exact per-arm ancestor excess onto the monotonic accumulator
    /// on every call (including rapid `<50ms` warm arms) while spacing retained
    /// ring entries by at least `CHECKPOINT_RING_SPACING` so the ring never
    /// overflows `SLIDING_RING_MAX_LEN` or evicts `>= 2.5s` history (#4743).
    pub fn push_checkpoint_snapshot(&mut self, now: Instant, snap: ExternalCgroupPsiSnapshot) {
        let entry = self.advance_checkpoint(now, snap);
        let should_push_ring = self
            .snapshots
            .back()
            .is_none_or(|back| now.saturating_duration_since(back.ts) >= CHECKPOINT_RING_SPACING);
        if should_push_ring {
            self.snapshots.push_back(entry);
            self.prune_sliding_ring(now);
        }
        self.prune_completed_scopes(now);
    }

    /// Returns `true` when at least `BASELINE_ADVANCE_MIN_INTERVAL` has elapsed
    /// since the newest snapshot (or no snapshot exists yet).
    #[must_use]
    pub fn should_advance_sliding_snapshot(&self, now: Instant) -> bool {
        self.snapshots.back().is_none_or(|back| {
            now.saturating_duration_since(back.ts) >= BASELINE_ADVANCE_MIN_INTERVAL
        })
    }

    fn select_baseline_index(&self, now: Instant) -> Option<usize> {
        if let Some(idx) = self.snapshots.iter().position(|entry| {
            let elapsed = now.saturating_duration_since(entry.ts);
            elapsed >= BASELINE_ADVANCE_MIN_INTERVAL && elapsed <= RECENT_BASELINE_MAX_WINDOW
        }) {
            return Some(idx);
        }
        if let Some(idx) = self.snapshots.iter().rposition(|entry| {
            now.saturating_duration_since(entry.ts) >= BASELINE_ADVANCE_MIN_INTERVAL
        }) {
            return Some(idx);
        }
        (!self.snapshots.is_empty()).then_some(0)
    }

    /// Selects the optimal post-block-start baseline snapshot for `now`:
    /// 1. Oldest snapshot in `[2.5s, 10.0s]` ago (covers the full 10s `avg10`
    ///    window without `>10s` tail-burst dilution).
    /// 2. Otherwise newest snapshot `>= 2.5s` ago (if no intermediate snapshot
    ///    fired inside 10s).
    /// 3. Otherwise the oldest post-block-start snapshot (i.e. `block_start`
    ///    itself when `<2.5s` into the block — never pre-block!).
    #[must_use]
    pub fn select_baseline(
        &self,
        now: Instant,
    ) -> Option<(Instant, ExternalCgroupPsiSnapshot, f64)> {
        let idx = self.select_baseline_index(now)?;
        let entry = self.snapshots.get(idx)?;
        Some((
            entry.ts,
            entry.snapshot.clone(),
            now.saturating_duration_since(entry.ts).as_secs_f64(),
        ))
    }

    /// Returns the retained spaced snapshots from the selected baseline through
    /// the newest ring slot (#4743).
    #[must_use]
    pub fn select_window_snapshots(
        &self,
        now: Instant,
    ) -> Vec<(Instant, ExternalCgroupPsiSnapshot)> {
        let Some(idx) = self.select_baseline_index(now) else {
            return Vec::new();
        };
        self.snapshots
            .iter()
            .skip(idx)
            .map(|entry| (entry.ts, entry.snapshot.clone()))
            .collect()
    }

    /// Builds an immutable [`MidBlockPsiWindow`] spanning the selected sliding
    /// baseline through the newest checkpoint so callers can evaluate coalesced
    /// ancestor excess and lingering own-container exclusions outside the lock (#4743).
    #[must_use]
    pub fn select_window(&self, now: Instant) -> Option<MidBlockPsiWindow> {
        let idx = self.select_baseline_index(now)?;
        let baseline = self.snapshots.get(idx)?;
        let latest = self.latest_checkpoint.as_ref().unwrap_or(baseline);
        let tail_completed_scopes = self
            .completed_sut_scopes
            .iter()
            .filter(|rec| rec.seq > latest.seq)
            .map(|rec| rec.scope.clone())
            .collect();
        let lingering_completed_dirs = self
            .completed_sut_scopes
            .iter()
            .map(|rec| rec.scope.cgroup_dir.clone())
            .collect();
        Some(MidBlockPsiWindow {
            baseline_ts: baseline.ts,
            baseline_seq: baseline.seq,
            baseline_cum_excess_cpu_usec: baseline.cum_excess_cpu_usec.clone(),
            baseline_cum_excess_io_usec: baseline.cum_excess_io_usec.clone(),
            latest_ts: latest.ts,
            latest_snap: latest.snapshot.clone(),
            latest_cum_excess_cpu_usec: latest.cum_excess_cpu_usec.clone(),
            latest_cum_excess_io_usec: latest.cum_excess_io_usec.clone(),
            continuous_since_cpu: self.continuous_since_cpu.clone(),
            continuous_since_io: self.continuous_since_io.clone(),
            tail_completed_scopes,
            lingering_completed_dirs,
            now,
        })
    }

    fn is_completed_at_or_above(
        &self,
        cgroup_dir: &Path,
        cpu_total_usec: u64,
        io_total_usec: u64,
    ) -> bool {
        self.completed_sut_scopes.iter().any(|rec| {
            rec.scope.cgroup_dir == cgroup_dir
                && rec.scope.cpu_total_usec >= cpu_total_usec
                && rec.scope.io_total_usec >= io_total_usec
        })
    }

    fn clear_completed_for_live_dirs(&mut self, live_own_sut_dirs: &BTreeSet<PathBuf>) {
        if live_own_sut_dirs.is_empty() {
            return;
        }
        self.completed_sut_scopes.retain(|rec| {
            !live_own_sut_dirs
                .iter()
                .any(|live| rec.scope.cgroup_dir == *live || rec.scope.cgroup_dir.starts_with(live))
        });
    }

    /// Detects previously-live own SUT cgroups (such as rootless Podman
    /// containers) that were present in the newest checkpoint and are absent
    /// from `live_own_sut_dirs`, preserving their last known (or still-readable)
    /// `total_usec` counters in `completed_sut_scopes` while clearing stale
    /// completed records for paths that resurrected back to live and skipping
    /// unprogressed prior-block completions (#4743).
    pub fn record_disappeared_own_suts(
        &mut self,
        now: Instant,
        cgroup_root: &Path,
        live_own_sut_dirs: &BTreeSet<PathBuf>,
        read_final_totals: impl Fn(&Path) -> (u64, u64),
    ) {
        self.clear_completed_for_live_dirs(live_own_sut_dirs);
        let Some(latest) = self.latest_checkpoint.as_ref().map(|entry| &entry.snapshot) else {
            return;
        };
        let mut disappeared = Vec::new();
        let all_prev_dirs: BTreeSet<&PathBuf> = latest
            .own_sut_cpu_totals_usec
            .keys()
            .chain(latest.own_sut_io_totals_usec.keys())
            .collect();
        for dir in all_prev_dirs {
            if live_own_sut_dirs.contains(dir) {
                continue;
            }
            let prev_cpu = latest
                .own_sut_cpu_totals_usec
                .get(dir)
                .copied()
                .unwrap_or(0);
            let prev_io = latest.own_sut_io_totals_usec.get(dir).copied().unwrap_or(0);
            let (cur_cpu, cur_io) = read_final_totals(dir);
            let final_cpu = prev_cpu.max(cur_cpu);
            let final_io = prev_io.max(cur_io);
            if self.is_completed_at_or_above(dir, final_cpu, final_io) {
                continue;
            }
            let parent_rel = dir
                .parent()
                .and_then(|parent| cgroup_rel_path(cgroup_root, parent));
            disappeared.push((
                parent_rel,
                CompletedSutScopePsi {
                    cgroup_dir: dir.clone(),
                    cpu_total_usec: final_cpu,
                    io_total_usec: final_io,
                },
            ));
        }
        for (parent_rel, scope) in disappeared {
            self.record_completed_sut_scope(now, parent_rel, Some(scope));
        }
    }

    /// Records a SUT scope parent path and (when available) the exited SUT
    /// scope's final `total_usec` counters captured right before reaping.
    pub fn record_completed_sut_scope(
        &mut self,
        now: Instant,
        parent_rel: Option<String>,
        completed: Option<CompletedSutScopePsi>,
    ) {
        if let Some(rel) = parent_rel {
            self.recent_sut_parents
                .retain(|_, ts| now.saturating_duration_since(*ts) <= RECENT_SUT_PARENT_RETENTION);
            self.recent_sut_parents.insert(rel, now);
        }
        if let Some(scope) = completed {
            self.prune_completed_scopes(now);
            if let Some(idx) = self
                .completed_sut_scopes
                .iter()
                .position(|rec| rec.scope.cgroup_dir == scope.cgroup_dir)
            {
                let replace_stale = self.latest_checkpoint.as_ref().is_some_and(|latest| {
                    let existing = &self.completed_sut_scopes[idx];
                    existing.seq <= latest.seq
                        && !latest
                            .snapshot
                            .baseline_still_matches_or_exceeds(&existing.scope)
                });
                if replace_stale {
                    // Prior completion belonged to a cgroup that unlinked or
                    // reset to lower PSI counters by `latest_checkpoint`, so
                    // this new completion belongs to a recreated cgroup:
                    // replace outright rather than `.max()`-merging stale
                    // totals (#4743).
                    let seq = self.alloc_seq();
                    let existing = &mut self.completed_sut_scopes[idx];
                    existing.scope = scope;
                    existing.completed_at = now;
                    existing.seq = seq;
                } else {
                    let progressed = {
                        let existing = &mut self.completed_sut_scopes[idx];
                        let progressed = scope.cpu_total_usec > existing.scope.cpu_total_usec
                            || scope.io_total_usec > existing.scope.io_total_usec;
                        existing.scope.cpu_total_usec =
                            existing.scope.cpu_total_usec.max(scope.cpu_total_usec);
                        existing.scope.io_total_usec =
                            existing.scope.io_total_usec.max(scope.io_total_usec);
                        progressed
                    };
                    if progressed {
                        // Counter strictly advanced on a restarted container path
                        // (e.g. `podman start <cid>` completing between checkpoints):
                        // refresh `completed_at` and causal `seq` so the new run gets
                        // delta credit against its lingering baseline (#4743).
                        let seq = self.alloc_seq();
                        let existing = &mut self.completed_sut_scopes[idx];
                        existing.completed_at = now;
                        existing.seq = seq;
                    }
                }
            } else {
                let seq = self.alloc_seq();
                self.completed_sut_scopes.push(CompletedSutScopeRecord {
                    scope,
                    completed_at: now,
                    seq,
                });
            }
        }
    }

    /// Returns completed own SUT scopes recorded causally after `baseline_ts`,
    /// guaranteeing zero cross-block or cross-window credit (#4743).
    #[must_use]
    pub fn completed_scopes_since(
        &self,
        baseline_ts: Option<Instant>,
    ) -> Vec<CompletedSutScopePsi> {
        let Some(since) = baseline_ts else {
            return Vec::new();
        };
        let baseline_seq = self
            .snapshots
            .iter()
            .rev()
            .find(|entry| entry.ts == since)
            .or_else(|| {
                self.latest_checkpoint
                    .as_ref()
                    .filter(|entry| entry.ts == since)
            })
            .map(|entry| entry.seq);
        self.completed_sut_scopes
            .iter()
            .filter(|rec| {
                baseline_seq.map_or(rec.completed_at > since, |seq| {
                    rec.seq > seq && rec.completed_at >= since
                })
            })
            .map(|rec| rec.scope.clone())
            .collect()
    }

    /// Returns relative cgroup paths of retained completed own SUT scopes whose
    /// directories still exist on disk so lingering teardown or non-`--rm` own
    /// containers stay excluded from `external_dirs` across sliding-baseline
    /// advances and block-start snapshots without carrying cross-window credit (#4743).
    #[cfg(target_os = "linux")]
    fn existing_completed_sut_rel_paths(&self, cgroup_root: &Path) -> BTreeSet<String> {
        self.completed_sut_scopes
            .iter()
            .filter(|rec| rec.scope.cgroup_dir.is_dir())
            .filter_map(|rec| cgroup_rel_path(cgroup_root, &rec.scope.cgroup_dir))
            .collect()
    }

    /// Prunes expired SUT parent entries and returns active parent paths.
    pub fn prune_and_list_parents(&mut self, now: Instant) -> Vec<String> {
        self.recent_sut_parents
            .retain(|_, ts| now.saturating_duration_since(*ts) <= RECENT_SUT_PARENT_RETENTION);
        self.prune_completed_scopes(now);
        self.recent_sut_parents.keys().cloned().collect()
    }

    fn prune_completed_scopes(&mut self, now: Instant) {
        self.completed_sut_scopes.retain(|rec| {
            now.saturating_duration_since(rec.completed_at) <= RECENT_SUT_PARENT_RETENTION
        });
    }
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

#[cfg(any(target_os = "linux", test))]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous cgroup v2 pressure read for tracked own container cgroups (STYLE.md)"
)]
pub(crate) fn read_cgroup_psi_totals(dir: &Path) -> (u64, u64) {
    let cpu = std::fs::read_to_string(dir.join("cpu.pressure"))
        .ok()
        .and_then(|raw| parse_psi_some_metrics(&raw))
        .map_or(0, |m| m.total_usec);
    let io = std::fs::read_to_string(dir.join("io.pressure"))
        .ok()
        .and_then(|raw| parse_psi_some_metrics(&raw))
        .map_or(0, |m| m.total_usec);
    (cpu, io)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_comm_state_starttime(raw: &str) -> Option<(&str, char, u64)> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = &raw[open + 1..close];
    let after = &raw[close + 1..];
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // Field 3 is `state` (consumed above); field 22 is `starttime` (18 tokens further).
    let starttime = fields.nth(18)?.parse::<u64>().ok()?;
    Some((comm, state, starttime))
}

#[cfg(any(target_os = "linux", test))]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous /proc/<pid>/stat liveness and starttime check for conmon PID reuse guard (STYLE.md)"
)]
fn is_process_instance_alive_in_root(proc_root: &Path, pid: u32, expected_starttime: u64) -> bool {
    let Ok(raw) = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) else {
        return false;
    };
    parse_proc_stat_comm_state_starttime(&raw).is_some_and(|(_, state, starttime)| {
        starttime == expected_starttime && !matches!(state, 'Z' | 'X' | 'x')
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous cgroup v2 cgroup.events read to detect unpopulated lingering scopes and containers (STYLE.md)"
)]
fn is_cgroup_unpopulated(dir: &Path) -> bool {
    let Ok(events) = std::fs::read_to_string(dir.join("cgroup.events")) else {
        return !dir.is_dir();
    };
    events.lines().any(|line| line.trim() == "populated 0")
}

#[cfg(any(target_os = "linux", test))]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous /proc and cgroup v2 inspection for own conmon container discovery (STYLE.md)"
)]
fn discover_conmon_container_cgroup_in_root(
    proc_root: &Path,
    scope_dir: &Path,
    pid: u32,
) -> Option<(PathBuf, u64)> {
    let pid_dir = proc_root.join(pid.to_string());
    let stat_raw = std::fs::read_to_string(pid_dir.join("stat")).ok()?;
    let (comm, state, starttime) = parse_proc_stat_comm_state_starttime(&stat_raw)?;
    if matches!(state, 'Z' | 'X' | 'x') || comm != "conmon" {
        return None;
    }
    let cmdline_bytes = std::fs::read(pid_dir.join("cmdline")).ok()?;
    let cmdline = parse_proc_cmdline(&cmdline_bytes);
    if cmdline.is_empty() {
        return None;
    }
    let cid = extract_conmon_container_id(&cmdline)?;
    let parent = scope_dir.parent()?;
    let container_dir = [
        parent.join(&cid),
        parent.join(format!("libpod-{cid}.scope")),
    ]
    .into_iter()
    .find(|candidate| candidate.is_dir())?;
    Some((container_dir, starttime))
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TrackedContainerPsi {
    max_cpu_usec: u64,
    max_io_usec: u64,
    owner_conmon: Option<(u32, u64)>,
}

/// Tracks own rootless container cgroups discovered via `conmon` processes inside
/// a `goodfetch-{bench,warm}-<self_pid>-*` scope, keeping non-`conmon` children
/// and transient empty `/proc/<pid>/cmdline` races retryable, pruning exited PIDs,
/// and validating `/proc/<pid>/stat` `starttime` against PID reuse (#4743).
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Default)]
pub(crate) struct ConmonContainerTracker {
    resolved_conmon_pids: BTreeMap<u32, u64>,
    tracked_containers: BTreeMap<PathBuf, TrackedContainerPsi>,
}

#[cfg(any(target_os = "linux", test))]
impl ConmonContainerTracker {
    pub(crate) fn track_pids_in_root(&mut self, proc_root: &Path, scope_dir: &Path, pids: &[u32]) {
        let live_pids: BTreeSet<u32> = pids.iter().copied().collect();
        self.resolved_conmon_pids
            .retain(|pid, _| live_pids.contains(pid));

        for &pid in pids {
            if let Some(&cached_starttime) = self.resolved_conmon_pids.get(&pid) {
                if is_process_instance_alive_in_root(proc_root, pid, cached_starttime) {
                    continue;
                }
                self.resolved_conmon_pids.remove(&pid);
            }
            if let Some((container_dir, starttime)) =
                discover_conmon_container_cgroup_in_root(proc_root, scope_dir, pid)
            {
                self.resolved_conmon_pids.insert(pid, starttime);
                let entry = self.tracked_containers.entry(container_dir).or_default();
                entry.owner_conmon = Some((pid, starttime));
            }
        }
        self.sample_totals();
    }

    pub(crate) fn sample_totals(&mut self) {
        for (container_dir, state) in &mut self.tracked_containers {
            let (cur_cpu, cur_io) = read_cgroup_psi_totals(container_dir);
            state.max_cpu_usec = state.max_cpu_usec.max(cur_cpu);
            state.max_io_usec = state.max_io_usec.max(cur_io);
        }
    }

    pub(crate) fn flush_exited_in_root(
        &mut self,
        proc_root: &Path,
        mut on_completed: impl FnMut(&Path, u64, u64),
    ) {
        let exited: Vec<PathBuf> = self
            .tracked_containers
            .iter()
            .filter(|(dir, state)| {
                if !dir.is_dir() {
                    return true;
                }
                let owner_exited = state.owner_conmon.is_none_or(|(pid, starttime)| {
                    !is_process_instance_alive_in_root(proc_root, pid, starttime)
                });
                owner_exited && is_cgroup_unpopulated(dir)
            })
            .map(|(dir, _)| dir.clone())
            .collect();
        for dir in exited {
            if let Some(mut state) = self.tracked_containers.remove(&dir) {
                if dir.is_dir() {
                    let (cur_cpu, cur_io) = read_cgroup_psi_totals(&dir);
                    state.max_cpu_usec = state.max_cpu_usec.max(cur_cpu);
                    state.max_io_usec = state.max_io_usec.max(cur_io);
                }
                on_completed(&dir, state.max_cpu_usec, state.max_io_usec);
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn track_pids(&mut self, scope_dir: &Path, pids: &[u32]) {
        self.track_pids_in_root(Path::new("/proc"), scope_dir, pids);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn flush_exited(&mut self, on_completed: impl FnMut(&Path, u64, u64)) {
        self.flush_exited_in_root(Path::new("/proc"), on_completed);
    }

    pub(crate) fn drain_all(&mut self, mut on_completed: impl FnMut(&Path, u64, u64)) {
        self.sample_totals();
        let remaining = std::mem::take(&mut self.tracked_containers);
        self.resolved_conmon_pids.clear();
        for (dir, state) in remaining {
            on_completed(&dir, state.max_cpu_usec, state.max_io_usec);
        }
    }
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
    use std::sync::Arc;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use crate::backend::{HostBackend, IdentityContext};
    use crate::identity::{HostIdentity, HostSystemMetadata, format_utc_now};
    use crate::platform::linux::parse::{
        CgroupCpuStat, ProcPidCpuTicks, classify_thermal_millicelsius, compute_cpu_idle_percent,
        compute_disk_busy_percent, compute_reserved_cores_idle_percent, format_allowed_cpus,
        parse_cgroup_v2_path, parse_cpu_stat, parse_diskstats_io_ms, parse_meminfo,
        parse_proc_pid_stat_cpu_ticks, parse_proc_stat_cpu, parse_proc_stat_per_cpu,
        parse_psi_some_avg10, parse_psi_some_metrics, parse_smaps_rollup,
    };
    use crate::platform::linux::{
        BASELINE_ADVANCE_MIN_INTERVAL, CompletedSutScopePsi, ConmonContainerTracker,
        LinuxSmapsAggregate, MidBlockPsiScopeRequest, MidBlockPsiState, ProcConflictScan,
        cgroup_path_from_rel, collect_proc_children_in_root, compute_cgroup_working_set_bytes,
        discover_cpu_topology_in_root, filter_safe_lingering_completed_suts,
        normalize_own_sut_cgroups, parse_cgroup_memory_stat_inactive_file,
        parse_netstat_listen_overflows, read_cgroup_psi_totals,
        scan_proc_conflicts_and_cgroups_in_root, scope_mid_block_psi_with_window,
        snapshot_external_cgroups_with_lingering,
    };
    use crate::platform::{accumulate_ram_gb_seconds, read_through_file};
    use crate::types::{
        CommandSpec, CoreIsolationMode, CpuTopology, CpuUsage, HostCapabilities, HostError,
        HostProbe, ListenOverflowCounters, MemorySample, Metric, MissingReason,
        OptionalCapabilities, OptionalCapabilityState, PageCacheMode, ProcessTreeUsage,
        RunTermination, TransparentHugePagesState, WorkloadRun,
    };

    #[expect(
        clippy::disallowed_types,
        reason = "goodfetch-bench is a standalone synchronous benchmark harness without a loom sync wrapper (STYLE.md)"
    )]
    type MidBlockPsiStateLock = Arc<std::sync::Mutex<MidBlockPsiState>>;

    /// Native Linux [`HostBackend`] backed by rootless user `cgroup v2` scopes,
    /// Linux PSI, `/proc` accounting, and `POSIX_FADV_DONTNEED`.
    #[derive(Clone, Debug, Default)]
    pub struct LinuxHostBackend {
        mid_block_psi: MidBlockPsiStateLock,
    }

    impl LinuxHostBackend {
        /// Creates a new native Linux host backend.
        pub fn new() -> Self {
            Self::default()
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
            Ok(probe_linux(&[], &self.mid_block_psi, false))
        }

        fn probe_reserved_cores(&self, reserved_cores: &[u32]) -> Result<HostProbe, HostError> {
            Ok(probe_linux(reserved_cores, &self.mid_block_psi, false))
        }

        fn probe_mid_block(&self, reserved_cores: &[u32]) -> Result<HostProbe, HostError> {
            Ok(probe_linux(reserved_cores, &self.mid_block_psi, true))
        }

        fn refresh_mid_block_baseline(&self) {
            refresh_checkpoint_psi_snapshot(&self.mid_block_psi);
        }

        fn record_completed_sut_cgroup(
            &self,
            cgroup_dir: &Path,
            cpu_total_usec: u64,
            io_total_usec: u64,
        ) {
            record_sut_scope_completion(
                &self.mid_block_psi,
                Some(cgroup_dir),
                true,
                cpu_total_usec,
                io_total_usec,
            );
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
            run_in_rootless_cgroup(spec, &self.mid_block_psi)
        }
    }

    fn read_self_effective_uid() -> Option<u32> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        status.lines().find_map(|line| {
            let rest = line.strip_prefix("Uid:")?;
            let mut parts = rest.split_whitespace();
            let real_uid = parts.next()?.parse::<u32>().ok()?;
            let eff_uid = parts.next().and_then(|s| s.parse::<u32>().ok());
            Some(eff_uid.unwrap_or(real_uid))
        })
    }

    fn record_sut_scope_completion(
        state_lock: &MidBlockPsiStateLock,
        cgroup_dir: Option<&Path>,
        use_systemd_scope: bool,
        cpu_total_usec: u64,
        io_total_usec: u64,
    ) {
        let cgroup_root = Path::new("/sys/fs/cgroup");
        let parent_rel = cgroup_dir
            .and_then(Path::parent)
            .and_then(|parent| super::cgroup_rel_path(cgroup_root, parent))
            .or_else(|| {
                if !use_systemd_scope {
                    return None;
                }
                let uid = read_self_effective_uid()?;
                let rel = format!("/user.slice/user-{uid}.slice/user@{uid}.service/app.slice");
                super::cgroup_path_from_rel(cgroup_root, &rel)
                    .is_dir()
                    .then_some(rel)
            });
        let completed = cgroup_dir.map(|dir| CompletedSutScopePsi {
            cgroup_dir: dir.to_path_buf(),
            cpu_total_usec,
            io_total_usec,
        });
        if parent_rel.is_none() && completed.is_none() {
            return;
        }
        let now = Instant::now();
        if let Ok(mut state) = state_lock.lock() {
            state.record_completed_sut_scope(now, parent_rel, completed);
        }
    }

    fn evaluate_and_latch_scoped_psi(
        psi_state: &MidBlockPsiStateLock,
        self_pid: u32,
        proc_scan: &ProcConflictScan,
        now: Instant,
        push_as_checkpoint: bool,
    ) -> (Option<f64>, Option<f64>) {
        let cgroup_root = Path::new("/sys/fs/cgroup");
        let self_cgroup = std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|raw| parse_cgroup_v2_path(&raw));
        let user_uid = read_self_effective_uid();
        let normalized_own = normalize_own_sut_cgroups(
            &proc_scan.own_sut_cgroups,
            self_pid,
            &proc_scan.own_container_ids,
        );
        let live_own_abs: BTreeSet<PathBuf> = normalized_own
            .iter()
            .map(|rel| cgroup_path_from_rel(cgroup_root, rel))
            .collect();

        let (
            recent_sut_parents,
            lingering_completed_rels,
            window,
            prev_baseline,
            completed_sut_scopes,
        ) = psi_state.lock().map_or_else(
            |_| (Vec::new(), BTreeSet::new(), None, None, Vec::new()),
            |mut state| {
                state.record_disappeared_own_suts(
                    now,
                    cgroup_root,
                    &live_own_abs,
                    read_cgroup_psi_totals,
                );
                let parents = state.prune_and_list_parents(now);
                let lingering = state.existing_completed_sut_rel_paths(cgroup_root);
                let window = state.select_window(now);
                let baseline = state.select_baseline(now);
                let baseline_ts = baseline.as_ref().map(|(ts, _, _)| *ts);
                let completed = state.completed_scopes_since(baseline_ts);
                (parents, lingering, window, baseline, completed)
            },
        );

        let host_cpu_psi = std::fs::read_to_string("/proc/pressure/cpu")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));
        let host_io_psi = std::fs::read_to_string("/proc/pressure/io")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));

        let scoped = scope_mid_block_psi_with_window(
            &MidBlockPsiScopeRequest {
                cgroup_root,
                self_cgroup: self_cgroup.as_deref(),
                self_pid,
                user_uid,
                host_cpu_psi,
                host_io_psi,
                recent_sut_parent_cgroups: &recent_sut_parents,
                external_userland_cgroups: &proc_scan.external_userland_cgroups,
                own_sut_cgroups: &normalized_own,
                own_container_ids: &proc_scan.own_container_ids,
                completed_sut_scopes: &completed_sut_scopes,
                prev_snapshot: prev_baseline
                    .as_ref()
                    .map(|(_, snap, elapsed)| (snap, *elapsed)),
            },
            &lingering_completed_rels,
            window.as_ref(),
        );

        let mut latched = (scoped.cpu_psi_some_avg10, scoped.io_psi_some_avg10);
        if let Ok(mut state) = psi_state.lock() {
            state.latch_external_psi(scoped.cpu_psi_some_avg10, scoped.io_psi_some_avg10);
            latched =
                state.apply_latched_peaks(scoped.cpu_psi_some_avg10, scoped.io_psi_some_avg10);
            if push_as_checkpoint {
                state.push_checkpoint_snapshot(now, scoped.snapshot);
            } else {
                state.push_sliding_snapshot(now, scoped.snapshot);
            }
        }
        latched
    }

    fn refresh_sliding_psi_snapshot(psi_state: &MidBlockPsiStateLock) {
        let should_advance = psi_state
            .lock()
            .is_ok_and(|state| state.should_advance_sliding_snapshot(Instant::now()));
        if !should_advance {
            return;
        }
        let self_pid = std::process::id();
        let proc_scan = scan_proc_conflicts_and_cgroups_in_root(Path::new("/proc"), self_pid);
        let now = Instant::now();
        let _ = evaluate_and_latch_scoped_psi(psi_state, self_pid, &proc_scan, now, false);
    }

    fn refresh_checkpoint_psi_snapshot(psi_state: &MidBlockPsiStateLock) {
        let self_pid = std::process::id();
        let proc_scan = scan_proc_conflicts_and_cgroups_in_root(Path::new("/proc"), self_pid);
        let now = Instant::now();
        let _ = evaluate_and_latch_scoped_psi(psi_state, self_pid, &proc_scan, now, true);
    }

    fn read_linux_cpu_and_io_psi(
        psi_state: &MidBlockPsiStateLock,
        self_pid: u32,
        proc_scan: &ProcConflictScan,
        scope_mid_block: bool,
    ) -> (Option<f64>, Option<f64>) {
        let now = Instant::now();
        if scope_mid_block {
            return evaluate_and_latch_scoped_psi(psi_state, self_pid, proc_scan, now, true);
        }

        let cgroup_root = Path::new("/sys/fs/cgroup");
        let self_cgroup = std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|raw| parse_cgroup_v2_path(&raw));
        let user_uid = read_self_effective_uid();
        let (recent_sut_parents, lingering_completed_rels) = psi_state.lock().map_or_else(
            |_| (Vec::new(), BTreeSet::new()),
            |mut state| {
                let parents = state.prune_and_list_parents(now);
                let lingering = state.existing_completed_sut_rel_paths(cgroup_root);
                (parents, lingering)
            },
        );
        let normalized_own = normalize_own_sut_cgroups(
            &proc_scan.own_sut_cgroups,
            self_pid,
            &proc_scan.own_container_ids,
        );
        let safe_lingering = filter_safe_lingering_completed_suts(
            &normalized_own,
            &lingering_completed_rels,
            self_cgroup.as_deref(),
            self_pid,
            &proc_scan.own_container_ids,
            &proc_scan.external_userland_cgroups,
        );

        // Read `/proc/pressure/{cpu,io}` and cgroup v2 pressure files back-to-back
        // (after the `/proc` scan) to minimize cross-tick skew.
        let host_cpu_psi = std::fs::read_to_string("/proc/pressure/cpu")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));
        let host_io_psi = std::fs::read_to_string("/proc/pressure/io")
            .ok()
            .and_then(|s| parse_psi_some_avg10(&s));
        let baseline_snap = snapshot_external_cgroups_with_lingering(
            cgroup_root,
            self_cgroup.as_deref(),
            self_pid,
            user_uid,
            &recent_sut_parents,
            &normalized_own,
            &safe_lingering,
            &proc_scan.own_container_ids,
        );

        if let Ok(mut state) = psi_state.lock() {
            // Non-scoped `probe()` / `probe_reserved_cores()` anchors block start
            // and resets latched peaks so pre-block bursts never leak into subsequent
            // mid-block probes.
            state.anchor_block_start(now, baseline_snap);
        }
        (host_cpu_psi, host_io_psi)
    }

    fn probe_linux(
        reserved_cores: &[u32],
        psi_state: &MidBlockPsiStateLock,
        scope_mid_block: bool,
    ) -> HostProbe {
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

        let memory_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/memory")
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

        let self_pid = std::process::id();
        let proc_scan = scan_proc_conflicts_and_cgroups_in_root(Path::new("/proc"), self_pid);
        let (cpu_psi_some_avg10, io_psi_some_avg10) =
            read_linux_cpu_and_io_psi(psi_state, self_pid, &proc_scan, scope_mid_block);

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
            active_conflicting_processes: proc_scan.active_conflicting_processes,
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
        max_cgroup_cpu_psi_total: u64,
        max_cgroup_io_psi_total: u64,
        conmon_containers: ConmonContainerTracker,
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
                Metric::Missing(MissingReason::ProcessExitedBeforeSample {})
            };

            let wrap_smaps = |val: Option<u64>| match (val, &self.smaps_partial_reason) {
                (Some(v), Some(reason)) => Metric::Partial {
                    value: v,
                    reason: reason.clone(),
                },
                (Some(v), None) => Metric::Measured(v),
                (None, _) if self.smaps_denied => Metric::Denied,
                (None, _) => Metric::Missing(MissingReason::ProcessExitedBeforeSample {}),
            };

            let cgroup_metric = |val: Option<u64>| {
                if self.has_cgroup {
                    val.map_or(
                        Metric::Missing(MissingReason::ProcessExitedBeforeSample {}),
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
                    Metric::Missing(MissingReason::NoSamplesCollected {})
                },
                Metric::Measured,
            );

            let ram_gb_seconds = if self.memory_samples > 0 {
                Metric::Measured(self.ram_gb_seconds)
            } else if self.smaps_denied && !self.has_cgroup {
                Metric::Denied
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected {})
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
        use_systemd_scope: bool,
        unit_name: String,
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

    fn run_in_rootless_cgroup(
        spec: &CommandSpec,
        psi_state: &MidBlockPsiStateLock,
    ) -> Result<WorkloadRun, HostError> {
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
            use_systemd_scope: launch.use_systemd_scope,
            unit_name,
            seen_pids: BTreeSet::from([root_pid]),
            reaped: false,
        };

        let deadline = started + spec.timeout;
        let sample_interval = spec
            .sample_interval
            .clamp(Duration::from_millis(5), Duration::from_millis(250));
        let mut last_tick = started;
        let mut last_psi_refresh = started;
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
                if guard.use_systemd_scope && guard.cgroup_dir.is_none() {
                    guard.cgroup_dir = discover_scope_cgroup(root_pid, &guard.unit_name);
                }
                let now = Instant::now();
                let dt = now.saturating_duration_since(last_tick).as_secs_f64();
                last_tick = now;
                sample_linux_tree(&mut guard, dt, &mut acc);
                if now.saturating_duration_since(last_psi_refresh) >= BASELINE_ADVANCE_MIN_INTERVAL
                {
                    last_psi_refresh = now;
                    acc.conmon_containers.flush_exited(|dir, cpu, io| {
                        record_sut_scope_completion(
                            psi_state,
                            Some(dir),
                            guard.use_systemd_scope,
                            cpu,
                            io,
                        );
                    });
                    refresh_sliding_psi_snapshot(psi_state);
                }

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

        finalize_linux_run(
            &mut guard,
            &mut acc,
            started,
            timed_out,
            wait_result,
            psi_state,
        )
    }

    fn finalize_linux_run(
        guard: &mut ScopeGuard,
        acc: &mut SampleAccumulator,
        started: Instant,
        timed_out: bool,
        wait_result: Option<Result<Instant, std::io::Error>>,
        psi_state: &MidBlockPsiStateLock,
    ) -> Result<WorkloadRun, HostError> {
        if guard.use_systemd_scope && guard.cgroup_dir.is_none() {
            // Retry scope discovery right before reaping (`waitid(WNOWAIT)` keeps
            // `/proc/<root_pid>/cgroup` readable even for fast `<25ms` runs).
            guard.cgroup_dir = discover_scope_cgroup(acc.root_pid, &guard.unit_name);
        }

        if timed_out {
            let surviving_children = guard.terminate_tree();
            read_final_cgroup_counters(guard, acc);
            let wall_seconds = started.elapsed().as_secs_f64();
            record_sut_scope_completion(
                psi_state,
                guard.cgroup_dir.as_deref(),
                guard.use_systemd_scope,
                acc.max_cgroup_cpu_psi_total,
                acc.max_cgroup_io_psi_total,
            );
            acc.conmon_containers.drain_all(|dir, cpu, io| {
                record_sut_scope_completion(psi_state, Some(dir), guard.use_systemd_scope, cpu, io);
            });
            return Ok(WorkloadRun {
                termination: RunTermination::TimedOut,
                usage: std::mem::take(acc).into_usage(wall_seconds),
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
        let wall_seconds = finished_at.saturating_duration_since(started).as_secs_f64();
        record_sut_scope_completion(
            psi_state,
            guard.cgroup_dir.as_deref(),
            guard.use_systemd_scope,
            acc.max_cgroup_cpu_psi_total,
            acc.max_cgroup_io_psi_total,
        );
        acc.conmon_containers.drain_all(|dir, cpu, io| {
            record_sut_scope_completion(psi_state, Some(dir), guard.use_systemd_scope, cpu, io);
        });
        Ok(WorkloadRun {
            termination: RunTermination::Exited {
                code: status.code(),
            },
            usage: std::mem::take(acc).into_usage(wall_seconds),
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
            if let Ok(raw) = std::fs::read_to_string(cg.join("cpu.pressure"))
                && let Some(m) = parse_psi_some_metrics(&raw)
            {
                acc.max_cgroup_cpu_psi_total = acc.max_cgroup_cpu_psi_total.max(m.total_usec);
            }
            if let Ok(raw) = std::fs::read_to_string(cg.join("io.pressure"))
                && let Some(m) = parse_psi_some_metrics(&raw)
            {
                acc.max_cgroup_io_psi_total = acc.max_cgroup_io_psi_total.max(m.total_usec);
            }
        }
        acc.conmon_containers.sample_totals();
    }

    fn sample_linux_tree(guard: &mut ScopeGuard, dt: f64, acc: &mut SampleAccumulator) {
        let pids: Vec<u32> = if let Some(cg) = &guard.cgroup_dir {
            acc.has_cgroup = true;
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
            guard.seen_pids.extend(cg_pids.iter().copied());
            acc.conmon_containers.track_pids(cg, &cg_pids);
            read_final_cgroup_counters(guard, acc);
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

    fn snapshot_external_cgroups_in_root(
        cgroup_root: &Path,
        self_cgroup: Option<&str>,
        self_pid: u32,
        user_uid: Option<u32>,
        recent_sut_parent_cgroups: &[String],
        own_sut_cgroups: &BTreeSet<String>,
        own_container_ids: &BTreeSet<String>,
    ) -> ExternalCgroupPsiSnapshot {
        snapshot_external_cgroups_with_lingering(
            cgroup_root,
            self_cgroup,
            self_pid,
            user_uid,
            recent_sut_parent_cgroups,
            own_sut_cgroups,
            &BTreeSet::new(),
            own_container_ids,
        )
    }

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

    struct SyntheticProc<'a> {
        pid: u32,
        parent_pid: u32,
        comm: &'a str,
        state: char,
        cgroup: &'a str,
        cmdline: Option<&'a [u8]>,
    }

    fn write_synthetic_proc(root: &Path, proc_spec: &SyntheticProc<'_>) {
        let dir = root.join(proc_spec.pid.to_string());
        std::fs::create_dir_all(&dir).expect("mkdir pid");
        std::fs::write(
            dir.join("stat"),
            format!(
                "{} ({}) {} {} {} {} 0 -1 0\n",
                proc_spec.pid,
                proc_spec.comm,
                proc_spec.state,
                proc_spec.parent_pid,
                proc_spec.pid,
                proc_spec.pid,
            ),
        )
        .expect("write stat");
        std::fs::write(dir.join("cgroup"), format!("0::{}\n", proc_spec.cgroup))
            .expect("write cgroup");
        if let Some(bytes) = proc_spec.cmdline {
            std::fs::write(dir.join("cmdline"), bytes).expect("write cmdline");
        }
    }

    fn populate_excluded_synthetic_procs(root: &Path, self_pid: u32, self_cg: &str) {
        let excluded = [
            SyntheticProc {
                pid: self_pid,
                parent_pid: 1,
                comm: "goodfetch-bench",
                state: 'R',
                cgroup: self_cg,
                cmdline: Some(b"/usr/bin/goodfetch-bench\0compare\0"),
            },
            SyntheticProc {
                pid: 101,
                parent_pid: self_pid,
                comm: "playwright",
                state: 'S',
                cgroup: "/user.slice/user-1000.slice/other.scope",
                cmdline: Some(b"/usr/bin/playwright\0test\0"),
            },
            SyntheticProc {
                pid: 103,
                parent_pid: 1,
                comm: "node",
                state: 'S',
                cgroup: "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-warm-100-1-999.scope",
                cmdline: Some(b"node\0/repo/node_modules/playwright/cli.js\0"),
            },
            SyntheticProc {
                pid: 104,
                parent_pid: 1,
                comm: "rustc",
                state: 'S',
                cgroup: "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-bench-100-888.scope",
                cmdline: Some(b"/usr/bin/rustc\0--version\0"),
            },
            SyntheticProc {
                pid: 105,
                parent_pid: 1,
                comm: "cargo",
                state: 'Z',
                cgroup: "/user.slice/user-1000.slice/session-2.scope",
                cmdline: Some(b"/usr/bin/cargo\0build\0"),
            },
            SyntheticProc {
                pid: 106,
                parent_pid: 2,
                comm: "kworker/0:1",
                state: 'I',
                cgroup: "/",
                cmdline: Some(b""),
            },
            SyntheticProc {
                pid: 107,
                parent_pid: 1,
                comm: "cargo",
                state: 'R',
                cgroup: "/user.slice/user-1000.slice/session-2.scope",
                cmdline: None,
            },
            SyntheticProc {
                pid: 108,
                parent_pid: 1,
                comm: "sshd",
                state: 'S',
                cgroup: "/system.slice/ssh.service",
                cmdline: Some(b"/usr/sbin/sshd\0-D\0"),
            },
        ];
        for spec in &excluded {
            write_synthetic_proc(root, spec);
        }
    }

    #[test]
    fn scans_conflicting_processes_excluding_self_descendants_ancestors_and_own_scopes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 100u32;
        let self_cg = "/user.slice/user-1000.slice/session-1.scope";
        populate_excluded_synthetic_procs(dir.path(), self_pid, self_cg);

        let included = [
            // Peer `cargo test` in a shared `self_cgroup` MUST be detected (never blinded).
            SyntheticProc {
                pid: 102,
                parent_pid: 1,
                comm: "cargo",
                state: 'S',
                cgroup: "/user.slice/user-1000.slice/session-1.scope",
                cmdline: Some(b"/usr/bin/cargo\0test\0"),
            },
            SyntheticProc {
                pid: 201,
                parent_pid: 1,
                comm: "rustc",
                state: 'R',
                cgroup: "/user.slice/user-1000.slice/session-2.scope",
                cmdline: Some(b"/usr/bin/rustc\0src/lib.rs\0"),
            },
            SyntheticProc {
                pid: 202,
                parent_pid: 1,
                comm: "rustc",
                state: 'R',
                cgroup: "/user.slice/user-1000.slice/session-2.scope",
                cmdline: Some(b"/usr/bin/rustc\0src/main.rs\0"),
            },
            SyntheticProc {
                pid: 203,
                parent_pid: 1,
                comm: "cargo-nextest",
                state: 'S',
                cgroup: "/user.slice/user-1000.slice/session-10.scope",
                cmdline: Some(b"/usr/bin/cargo-nextest\0run\0"),
            },
            SyntheticProc {
                pid: 204,
                parent_pid: 1,
                comm: "node",
                state: 'S',
                cgroup: "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-warm-999-1-123.scope",
                cmdline: Some(b"node\0/repo/node_modules/.bin/playwright\0test\0"),
            },
            SyntheticProc {
                pid: 205,
                parent_pid: 1,
                comm: "valgrind",
                state: 'R',
                cgroup: "/",
                cmdline: Some(b"/usr/bin/valgrind\0./app\0"),
            },
        ];
        for spec in &included {
            write_synthetic_proc(dir.path(), spec);
        }

        let scan = scan_proc_conflicts_and_cgroups_in_root(dir.path(), self_pid);
        assert_eq!(
            scan.active_conflicting_processes,
            vec![
                "cargo".to_owned(),
                "cargo-nextest".to_owned(),
                "playwright".to_owned(),
                "rustc".to_owned(),
                "valgrind".to_owned(),
            ]
        );
        assert!(scan.external_userland_cgroups.contains("/"));
        assert!(scan.external_userland_cgroups.contains(self_cg));
        assert!(!scan.external_userland_cgroups.contains(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-warm-100-1-999.scope"
        ));
    }

    #[test]
    fn conflict_scan_detects_shared_cgroup_peers_and_excludes_launching_ancestors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 500u32;
        let shared_cg = "/user.slice/user-1000.slice/session-812.scope";

        // Ancestor chain: PID 10 (just bench compare) -> PID 20 (cargo run -p goodfetch-bench) -> PID 500 (self).
        for spec in [
            SyntheticProc {
                pid: 10,
                parent_pid: 1,
                comm: "just",
                state: 'S',
                cgroup: "/",
                cmdline: Some(b"/usr/bin/just\0bench\0compare\0"),
            },
            SyntheticProc {
                pid: 20,
                parent_pid: 10,
                comm: "cargo",
                state: 'S',
                cgroup: "/",
                cmdline: Some(b"/usr/bin/cargo\0run\0-p\0goodfetch-bench\0"),
            },
            SyntheticProc {
                pid: self_pid,
                parent_pid: 20,
                comm: "goodfetch-bench",
                state: 'R',
                cgroup: shared_cg,
                cmdline: Some(b"/usr/bin/goodfetch-bench\0compare\0"),
            },
            // Unrelated peer build in the SAME shared `session-812.scope` cgroup!
            SyntheticProc {
                pid: 600,
                parent_pid: 1,
                comm: "rustc",
                state: 'R',
                cgroup: shared_cg,
                cmdline: Some(b"/usr/bin/rustc\0src/lib.rs\0"),
            },
            // Idle LSP server in another scope must NOT be flagged.
            SyntheticProc {
                pid: 601,
                parent_pid: 1,
                comm: "tsc",
                state: 'S',
                cgroup: "/user.slice/user-1000.slice/session-999.scope",
                cmdline: Some(b"/opt/lib/tsc\0--lsp\0--stdio\0"),
            },
        ] {
            write_synthetic_proc(dir.path(), &spec);
        }

        let found = scan_conflicting_processes_in_root(dir.path(), self_pid);
        assert_eq!(
            found,
            vec!["rustc".to_owned()],
            "must detect shared-cgroup peer rustc and exclude launching ancestors + idle LSP, got {found:?}"
        );

        // `candidate_scope_parent_dirs` must include cgroup_root for `/` and 1-segment `/init.scope`.
        let root = Path::new("/sys/fs/cgroup");
        assert!(candidate_scope_parent_dirs(root, Some("/"), None).contains(root));
        assert!(candidate_scope_parent_dirs(root, Some("/init.scope"), None).contains(root));
    }

    fn write_psi_pair(dir: &Path, cpu_psi: &str, io_psi: &str) {
        std::fs::create_dir_all(dir).expect("mkdir cgroup dir");
        std::fs::write(dir.join("cpu.pressure"), cpu_psi).expect("write cpu.pressure");
        std::fs::write(dir.join("io.pressure"), io_psi).expect("write io.pressure");
    }

    fn setup_quiet_cgroup_tree(root: &Path, self_pid: u32) -> PathBuf {
        let app_slice = root.join("user.slice/user-1000.slice/user@1000.service/app.slice");
        for (rel, cpu, io) in [
            (
                "system.slice",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=100000\n",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=200000\n",
            ),
            (
                "user.slice/user-1000.slice/session-812.scope",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=500000\n",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=600000\n",
            ),
            (
                "user.slice/user-1000.slice/user@1000.service/goodfetch.slice",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=300000\n",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=400000\n",
            ),
            (
                "user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-disk-monitor.service",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=10000\n",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=20000\n",
            ),
        ] {
            write_psi_pair(&root.join(rel), cpu, io);
        }
        // >4s warm scope with 17x-weighted CPU avg10 (9.18%) + 2s ticker-skewed IO (avg10=0.00).
        write_psi_pair(
            &app_slice.join(format!(
                "goodfetch-warm-{self_pid}-1-1700000000000000000.scope"
            )),
            "some avg10=9.18 avg60=4.00 avg300=1.00 total=917600\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=34616\n",
        );
        // Lingering torn-down cold scope directory awaiting systemd unlink must also be skipped.
        write_psi_pair(
            &app_slice.join(format!(
                "goodfetch-bench-{self_pid}-1700000001000000000.scope"
            )),
            "some avg10=9.18 avg60=4.00 avg300=1.00 total=917600\n",
            "some avg10=2.50 avg60=1.00 avg300=0.50 total=250000\n",
        );
        app_slice
    }

    #[test]
    fn mid_block_psi_partition_isolates_sut_bursts_without_masking_external_contention() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let _app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let ext_userland =
            BTreeSet::from(["/system.slice/sshd.service".to_owned(), self_cg.to_owned()]);

        let empty_set = BTreeSet::new();
        let sut_only = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(2.40),
            host_io_psi: Some(3.80),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &ext_userland,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });
        assert_eq!(sut_only.cpu_psi_some_avg10, Some(0.0));
        assert_eq!(sut_only.io_psi_some_avg10, Some(0.0));

        // External contention in `goodfetch.slice` must NEVER be masked by SUT's 9.18% PSI.
        write_psi_pair(
            &dir.path()
                .join("user.slice/user-1000.slice/user@1000.service/goodfetch.slice"),
            "some avg10=5.27 avg60=2.00 avg300=1.00 total=800000\n",
            "some avg10=3.10 avg60=1.50 avg300=0.80 total=700000\n",
        );
        let with_ext = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(5.84),
            host_io_psi: Some(3.50),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &ext_userland,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: Some((&sut_only.snapshot, 2.0)),
        });
        assert!(with_ext.cpu_psi_some_avg10.expect("ext cpu") >= 5.27);
        assert!(with_ext.io_psi_some_avg10.expect("ext io") >= 3.10);

        // Peer contention in shared `self_cgroup` (`session-812.scope`) is ALSO caught.
        write_psi_pair(
            &dir.path()
                .join("user.slice/user-1000.slice/user@1000.service/goodfetch.slice"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=800000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=700000\n",
        );
        write_psi_pair(
            &dir.path()
                .join("user.slice/user-1000.slice/session-812.scope"),
            "some avg10=4.20 avg60=1.00 avg300=0.50 total=950000\n",
            "some avg10=2.80 avg60=1.00 avg300=0.50 total=900000\n",
        );
        let shared_self_cg = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(4.50),
            host_io_psi: Some(3.00),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &ext_userland,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: Some((&with_ext.snapshot, 2.0)),
        });
        assert!(shared_self_cg.cpu_psi_some_avg10.expect("shared self cpu") >= 4.20);
        assert!(shared_self_cg.io_psi_some_avg10.expect("shared self io") >= 2.80);
    }

    #[test]
    fn mid_block_psi_partition_catches_unticked_new_scopes_and_fails_closed_on_root_external() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let ext_userland =
            BTreeSet::from(["/system.slice/sshd.service".to_owned(), self_cg.to_owned()]);
        let empty_set = BTreeSet::new();

        let baseline = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(1.0),
            host_io_psi: Some(1.0),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &ext_userland,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });

        // Brand-new external scope under `app.slice` whose 2s `avg10` ticker hasn't fired yet.
        write_psi_pair(
            &app_slice.join("external-job-9999.scope"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=350000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=280000\n",
        );
        let unticked = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(1.80),
            host_io_psi: Some(1.50),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &ext_userland,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: Some((&baseline.snapshot, 1.5)),
        });
        assert!((unticked.cpu_psi_some_avg10.expect("unticked cpu") - 3.50).abs() < 1e-6);
        assert!((unticked.io_psi_some_avg10.expect("unticked io") - 2.80).abs() < 1e-6);

        // Fail closed when an external userland process lives directly in `/`.
        let flat_container = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some("/"),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(6.40),
            host_io_psi: Some(4.10),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &BTreeSet::from(["/".to_owned()]),
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });
        assert_eq!(flat_container.cpu_psi_some_avg10, Some(6.40));
        assert_eq!(flat_container.io_psi_some_avg10, Some(4.10));

        // Fail closed when no SUT scope (live or recent) exists.
        let empty_dir = tempfile::tempdir().expect("empty tempdir");
        let no_sut = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: empty_dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(4.50),
            host_io_psi: Some(3.20),
            recent_sut_parent_cgroups: &[],
            external_userland_cgroups: &BTreeSet::new(),
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });
        assert_eq!(no_sut.cpu_psi_some_avg10, Some(4.50));
        assert_eq!(no_sut.io_psi_some_avg10, Some(3.20));
    }

    #[test]
    fn mid_block_psi_partition_handles_persistent_leaf_under_root_and_dedicated_cgroup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 777u32;
        let empty_set = BTreeSet::new();

        // Dedicated root `/` persistent leaf alongside an external sibling cgroup.
        write_psi_pair(
            &dir.path().join(format!("goodfetch-bench-{self_pid}-12345")),
            "some avg10=12.00 avg60=5.00 avg300=1.00 total=1200000\n",
            "some avg10=8.00 avg60=3.00 avg300=1.00 total=800000\n",
        );
        write_psi_pair(
            &dir.path().join("other-workload"),
            "some avg10=2.60 avg60=1.00 avg300=0.50 total=260000\n",
            "some avg10=0.10 avg60=0.05 avg300=0.00 total=10000\n",
        );

        let res = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some("/"),
            self_pid,
            user_uid: None,
            host_cpu_psi: Some(4.50),
            host_io_psi: Some(3.00),
            recent_sut_parent_cgroups: &[],
            external_userland_cgroups: &BTreeSet::from(["/other-workload".to_owned()]),
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });
        assert!((res.cpu_psi_some_avg10.expect("cpu") - 2.60).abs() < 1e-6);
        assert!((res.io_psi_some_avg10.expect("io") - 0.10).abs() < 1e-6);
    }

    #[test]
    fn mid_block_psi_ancestor_total_accounting_catches_exited_transient_external_without_sut_false_positive()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let ext_userland =
            BTreeSet::from(["/system.slice/sshd.service".to_owned(), self_cg.to_owned()]);
        let empty_set = BTreeSet::new();

        // Populate baseline ancestor pressure files (as on real cgroup v2).
        write_psi_pair(
            &app_slice,
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=1000000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=500000\n",
        );
        let baseline = snapshot_external_cgroups_in_root(
            dir.path(),
            Some(self_cg),
            self_pid,
            Some(1000),
            &recent_parents,
            &empty_set,
            &empty_set,
        );

        // 1. Transient external scope under `app.slice` burned 800ms CPU + 450ms IO and was
        //    unlinked by systemd before `probe_mid_block` (absent from `external_dirs`), leaving
        //    its stall time only in `app.slice`'s `total_usec`.
        write_psi_pair(
            &app_slice,
            "some avg10=8.74 avg60=2.00 avg300=0.50 total=1800000\n",
            "some avg10=4.50 avg60=1.00 avg300=0.25 total=950000\n",
        );
        let exited_ext = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(3.50),
            host_io_psi: Some(2.60),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &ext_userland,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: Some((&baseline, 2.5)),
        });
        assert!(
            (exited_ext.cpu_psi_some_avg10.expect("exited ext cpu") - 8.0).abs() < 1e-6,
            "exited transient external scope must breach via ancestor total_usec delta, got {:?}",
            exited_ext.cpu_psi_some_avg10
        );
        assert!(
            (exited_ext.io_psi_some_avg10.expect("exited ext io") - 4.5).abs() < 1e-6,
            "exited transient external IO scope must breach via ancestor total_usec delta, got {:?}",
            exited_ext.io_psi_some_avg10
        );

        // 2. Same `app.slice` `total_usec` jump caused by our OWN exited cold SUT scope
        //    (recorded before reaping in `completed_sut_scopes`) must report 0.0% (no false positive).
        let completed_sut = [CompletedSutScopePsi {
            cgroup_dir: app_slice.join(format!("goodfetch-bench-{self_pid}-9999999999.scope")),
            cpu_total_usec: 800_000,
            io_total_usec: 450_000,
        }];
        let exited_sut = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(3.50),
            host_io_psi: Some(2.60),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &ext_userland,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &completed_sut,
            prev_snapshot: Some((&baseline, 2.5)),
        });
        assert_eq!(exited_sut.cpu_psi_some_avg10, Some(0.0));
        assert_eq!(exited_sut.io_psi_some_avg10, Some(0.0));
    }

    #[test]
    fn mid_block_psi_state_anchors_block_start_and_slides_recent_window_without_dilution() {
        let mut state = MidBlockPsiState::default();
        let t0 = Instant::now();
        let path = PathBuf::from("/sys/fs/cgroup/ext");

        let make_snap = |total: u64| {
            let mut snap = ExternalCgroupPsiSnapshot::default();
            snap.cpu_totals_usec.insert(path.clone(), total);
            snap
        };

        // Pre-block probe at t0 (`total=0`), pre-block burst settles at t0+4.0s (`total=268_528`).
        state.anchor_block_start(t0, make_snap(0));
        state.record_completed_sut_scope(
            t0 + Duration::from_secs(2),
            Some("/user.slice/app.slice".to_owned()),
            Some(CompletedSutScopePsi {
                cgroup_dir: PathBuf::from("/sys/fs/cgroup/old-sut.scope"),
                cpu_total_usec: 500_000,
                io_total_usec: 0,
            }),
        );

        // Block-start `probe()` at t0+4.0s MUST re-anchor strictly to t0+4.0s, discarding t0.
        let block_start = t0 + Duration::from_secs(4);
        state.anchor_block_start(block_start, make_snap(268_528));

        // Mid-block probe 0.4s (<2.5s) into the quiet block MUST select block_start (never t0).
        let (ts, snap, elapsed) = state
            .select_baseline(block_start + Duration::from_millis(400))
            .expect("anchored baseline");
        assert_eq!(ts, block_start);
        assert_eq!(snap.cpu_totals_usec.get(&path), Some(&268_528));
        assert!((elapsed - 0.4).abs() < 1e-6);
        // Pre-block completed SUT scopes must NOT carry cross-block credit after block_start.
        assert_eq!(
            state.completed_scopes_since(Some(ts)),
            Vec::<CompletedSutScopePsi>::new()
        );

        // Over a 60s block with sliding snapshots every 2.5s, `select_baseline` at t=60s
        // picks the oldest snapshot inside [2.5s, 10.0s] ago (t=50.0s -> elapsed=10.0s),
        // preventing >10s dilution on fresh <2s tail bursts.
        for step in 1..=23u64 {
            let ts_step = block_start + Duration::from_millis(step * 2_500);
            state.push_sliding_snapshot(ts_step, make_snap(268_528 + step * 10_000));
        }
        let t_60s = block_start + Duration::from_secs(60);
        let (sel_ts, _sel_snap, sel_elapsed) = state.select_baseline(t_60s).expect("60s baseline");
        assert_eq!(sel_ts, block_start + Duration::from_secs(50));
        assert!((sel_elapsed - 10.0).abs() < 1e-6);
    }

    fn setup_rootless_podman_fixture(
        proc_root: &Path,
        cg_root: &Path,
        self_pid: u32,
        self_cg: &str,
    ) -> (PathBuf, ProcConflictScan) {
        let app_slice = setup_quiet_cgroup_tree(cg_root, self_pid);
        let own_scope = format!(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-bench-{self_pid}-1700000000.scope"
        );
        let pod_cid = "1f1120309f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041441";
        let nested_cid = "0e0010299f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041440";
        let ext_cid = "2a2230409f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041442";
        let pod_nested_cg =
            format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{pod_cid}/container");
        let libpod_nested_cg = format!(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/libpod-{nested_cid}.scope/container"
        );
        let ext_cg = format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{ext_cid}");

        for spec in [
            SyntheticProc {
                pid: self_pid,
                parent_pid: 1,
                comm: "goodfetch-bench",
                state: 'R',
                cgroup: self_cg,
                cmdline: Some(b"/usr/bin/goodfetch-bench\0compare\0"),
            },
            SyntheticProc {
                pid: 4300,
                parent_pid: self_pid,
                comm: "podman",
                state: 'S',
                cgroup: &own_scope,
                cmdline: Some(b"/usr/bin/podman\0run\0--rm\0--name\0firecrawl-postgres-1\0"),
            },
            SyntheticProc {
                pid: 4400,
                parent_pid: 1,
                comm: "conmon",
                state: 'S',
                cgroup: &own_scope,
                cmdline: Some(
                    b"/usr/bin/conmon\x00--api-version\x001\x00-c\x001f1120309f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041441\x00-n\x00firecrawl-postgres-1\x00",
                ),
            },
            SyntheticProc {
                pid: 4401,
                parent_pid: 4400,
                comm: "cargo",
                state: 'S',
                cgroup: &pod_nested_cg,
                cmdline: Some(b"/usr/bin/cargo\0run\0"),
            },
            SyntheticProc {
                pid: 4410,
                parent_pid: 1,
                comm: "conmon",
                state: 'S',
                cgroup: &own_scope,
                cmdline: Some(
                    b"/usr/bin/conmon\x00--api-version\x001\x00-c\x000e0010299f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041440\x00-n\x00firecrawl-redis-1\x00",
                ),
            },
            SyntheticProc {
                pid: 4411,
                parent_pid: 4410,
                comm: "redis-server",
                state: 'S',
                cgroup: &libpod_nested_cg,
                cmdline: Some(b"/usr/bin/redis-server\0"),
            },
            SyntheticProc {
                pid: 4500,
                parent_pid: 1,
                comm: "conmon",
                state: 'S',
                cgroup: "/user.slice/user-1000.slice/user@1000.service/app.slice/other-workload.scope",
                cmdline: Some(
                    b"/usr/bin/conmon\x00--api-version\x001\x00-c\x002a2230409f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041442\x00-n\x00focused_elion\x00",
                ),
            },
            SyntheticProc {
                pid: 4501,
                parent_pid: 4500,
                comm: "rustc",
                state: 'R',
                cgroup: &ext_cg,
                cmdline: Some(b"/usr/bin/rustc\0--crate-name\0foo\0"),
            },
        ] {
            write_synthetic_proc(proc_root, &spec);
        }
        let scan = scan_proc_conflicts_and_cgroups_in_root(proc_root, self_pid);
        (app_slice, scan)
    }

    #[test]
    fn mid_block_psi_excludes_rootless_podman_sut_containers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc_root = dir.path().join("proc");
        let cg_root = dir.path().join("cgroup");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let (app_slice, scan) =
            setup_rootless_podman_fixture(&proc_root, &cg_root, self_pid, self_cg);

        let pod_cid = "1f1120309f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041441";
        let nested_cid = "0e0010299f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041440";
        let ext_cid = "2a2230409f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041442";
        let pod_root_cg =
            format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{pod_cid}");
        let libpod_root_cg = format!(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/libpod-{nested_cid}.scope"
        );
        let ext_cg = format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{ext_cid}");

        assert_eq!(scan.active_conflicting_processes, vec!["rustc".to_owned()]);
        assert!(scan.own_container_ids.contains(pod_cid));
        assert!(scan.own_container_ids.contains(nested_cid));
        assert!(!scan.own_container_ids.contains(ext_cid));
        assert!(scan.own_sut_cgroups.contains(&pod_root_cg));
        assert!(scan.own_sut_cgroups.contains(&libpod_root_cg));
        assert!(
            !scan
                .own_sut_cgroups
                .contains(&format!("{pod_root_cg}/container"))
        );
        assert!(!scan.own_sut_cgroups.contains(&ext_cg));
        assert!(!scan.own_sut_cgroups.contains(self_cg));

        for rel in [
            app_slice.clone(),
            app_slice.join(pod_cid),
            app_slice.join(pod_cid).join("container"),
            app_slice.join(format!("libpod-{nested_cid}.scope")),
            app_slice
                .join(format!("libpod-{nested_cid}.scope"))
                .join("container"),
        ] {
            write_psi_pair(
                &rel,
                "some avg10=12.00 avg60=5.00 avg300=1.00 total=1200000\n",
                "some avg10=9.00 avg60=4.00 avg300=1.00 total=900000\n",
            );
        }
        write_psi_pair(
            &app_slice.join(ext_cid),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );

        let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let own_pod_only = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: &cg_root,
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(8.50),
            host_io_psi: Some(6.00),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &scan.external_userland_cgroups,
            own_sut_cgroups: &scan.own_sut_cgroups,
            own_container_ids: &scan.own_container_ids,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });
        assert_eq!(own_pod_only.cpu_psi_some_avg10, Some(0.0));
        assert_eq!(own_pod_only.io_psi_some_avg10, Some(0.0));

        // External sibling Podman container spiking MUST still breach.
        write_psi_pair(
            &app_slice.join(ext_cid),
            "some avg10=5.50 avg60=2.00 avg300=0.50 total=550000\n",
            "some avg10=3.25 avg60=1.00 avg300=0.25 total=325000\n",
        );
        let ext_spike = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: &cg_root,
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(8.50),
            host_io_psi: Some(6.00),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &scan.external_userland_cgroups,
            own_sut_cgroups: &scan.own_sut_cgroups,
            own_container_ids: &scan.own_container_ids,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });
        assert!((ext_spike.cpu_psi_some_avg10.expect("ext cpu") - 5.50).abs() < 1e-6);
        assert!((ext_spike.io_psi_some_avg10.expect("ext io") - 3.25).abs() < 1e-6);
    }

    #[test]
    fn mid_block_psi_never_promotes_nested_own_container_root_into_ancestors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc_root = dir.path().join("proc");
        let cg_root = dir.path().join("cgroup");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let (app_slice, scan) =
            setup_rootless_podman_fixture(&proc_root, &cg_root, self_pid, self_cg);
        let pod_cid = "1f1120309f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041441";
        let nested_cid = "0e0010299f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041440";

        for rel in [
            app_slice.join(pod_cid),
            app_slice.join(pod_cid).join("container"),
            app_slice.join(format!("libpod-{nested_cid}.scope")),
            app_slice
                .join(format!("libpod-{nested_cid}.scope"))
                .join("container"),
        ] {
            write_psi_pair(
                &rel,
                "some avg10=12.00 avg60=5.00 avg300=1.00 total=1200000\n",
                "some avg10=9.00 avg60=4.00 avg300=1.00 total=900000\n",
            );
        }
        let unnormalized_own = BTreeSet::from([
            format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{pod_cid}/container"),
            format!(
                "/user.slice/user-1000.slice/user@1000.service/app.slice/libpod-{nested_cid}.scope/container"
            ),
        ]);
        let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let nested_direct = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: &cg_root,
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(8.50),
            host_io_psi: Some(6.00),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &scan.external_userland_cgroups,
            own_sut_cgroups: &unnormalized_own,
            own_container_ids: &scan.own_container_ids,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });
        assert_eq!(nested_direct.cpu_psi_some_avg10, Some(0.0));
        assert_eq!(nested_direct.io_psi_some_avg10, Some(0.0));
        assert!(
            !nested_direct
                .snapshot
                .ancestor_cpu_totals_usec
                .contains_key(&app_slice.join(pod_cid)),
            "own container root must never be promoted into ancestors"
        );
    }

    #[test]
    fn mid_block_psi_state_latches_early_burst_across_sliding_eviction_and_resets_on_anchor() {
        let mut state = MidBlockPsiState::default();
        let t0 = Instant::now();
        let path = PathBuf::from("/sys/fs/cgroup/ext");
        let make_snap = |total: u64| {
            let mut snap = ExternalCgroupPsiSnapshot::default();
            snap.cpu_totals_usec.insert(path.clone(), total);
            snap
        };

        state.anchor_block_start(t0, make_snap(0));
        // At t=5s, an external burst hits 15.0% CPU and 4.5% IO and is latched on refresh.
        state.latch_external_psi(Some(15.0), Some(4.5));
        // Advance the sliding ring every 2.5s until t=25s, evicting t=0..12.5s.
        for step in 1..=10u64 {
            let ts = t0 + Duration::from_millis(step * 2_500);
            state.push_sliding_snapshot(ts, make_snap(1_000_000));
            state.latch_external_psi(Some(0.0), Some(0.0));
        }

        // At t=25s, even though current scoped external PSI has decayed to 0.0%,
        // the latched peak MUST survive sliding-ring eviction for the block.
        assert_eq!(
            state.apply_latched_peaks(Some(0.0), Some(0.0)),
            (Some(15.0), Some(4.5))
        );

        // Next block's `anchor_block_start` MUST reset latched peaks cleanly.
        state.anchor_block_start(t0 + Duration::from_secs(30), make_snap(1_000_000));
        assert_eq!(
            state.apply_latched_peaks(Some(0.0), Some(0.0)),
            (Some(0.0), Some(0.0))
        );
    }

    #[test]
    fn mid_block_psi_bounds_concurrent_overlapping_suts_in_ancestor_excess() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let ext_userland =
            BTreeSet::from(["/system.slice/sshd.service".to_owned(), self_cg.to_owned()]);
        let p1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let p2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let own_cids = BTreeSet::from([p1.to_owned(), p2.to_owned()]);
        let own_suts = BTreeSet::from([
            format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{p1}"),
            format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{p2}"),
        ]);
        for rel in [app_slice.clone(), app_slice.join(p1), app_slice.join(p2)] {
            write_psi_pair(
                &rel,
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
            );
        }
        let base_concurrent = snapshot_external_cgroups_in_root(
            dir.path(),
            Some(self_cg),
            self_pid,
            Some(1000),
            &recent_parents,
            &own_suts,
            &own_cids,
        );
        // Overlapping concurrent SUTs (P1=500ms, P2=500ms) + 400ms exited external burst
        // -> `ancestor_delta = 900ms`, `live_max = 500ms`, `excess = 400ms` (4.0%).
        write_psi_pair(
            &app_slice,
            "some avg10=5.00 avg60=2.00 avg300=0.50 total=900000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        for cid in [p1, p2] {
            write_psi_pair(
                &app_slice.join(cid),
                "some avg10=5.00 avg60=2.00 avg300=0.50 total=500000\n",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
            );
        }
        let concurrent_res = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(5.00),
            host_io_psi: Some(0.00),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &ext_userland,
            own_sut_cgroups: &own_suts,
            own_container_ids: &own_cids,
            completed_sut_scopes: &[],
            prev_snapshot: Some((&base_concurrent, 2.5)),
        });
        assert!(
            (concurrent_res
                .cpu_psi_some_avg10
                .expect("concurrent excess")
                - 4.0)
                .abs()
                < 1e-6,
            "overlapping concurrent SUTs must not erase 400ms external excess, got {:?}",
            concurrent_res.cpu_psi_some_avg10
        );
    }

    #[test]
    fn mid_block_psi_telescopes_serial_warm_arms_and_accumulates_multi_tick_bursts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(2_500);
        let t2 = t0 + Duration::from_millis(5_000);
        let w1_dir = app_slice.join(format!("goodfetch-warm-{self_pid}-1-1.scope"));
        let w2_dir = app_slice.join(format!("goodfetch-warm-{self_pid}-2-2.scope"));
        let mut s0 = ExternalCgroupPsiSnapshot::default();
        s0.ancestor_cpu_totals_usec.insert(app_slice.clone(), 0);
        s0.own_sut_cpu_totals_usec.insert(w1_dir.clone(), 0);
        s0.own_sut_cpu_totals_usec.insert(w2_dir.clone(), 0);
        let mut s1 = ExternalCgroupPsiSnapshot::default();
        s1.ancestor_cpu_totals_usec
            .insert(app_slice.clone(), 250_000);
        s1.own_sut_cpu_totals_usec.insert(w1_dir.clone(), 250_000);
        s1.own_sut_cpu_totals_usec.insert(w2_dir.clone(), 0);
        let mut s2 = ExternalCgroupPsiSnapshot::default();
        s2.ancestor_cpu_totals_usec
            .insert(app_slice.clone(), 500_000);
        s2.own_sut_cpu_totals_usec.insert(w1_dir, 250_000);
        s2.own_sut_cpu_totals_usec.insert(w2_dir, 250_000);
        let ancestors = BTreeSet::from([app_slice.clone()]);
        let mut serial_state = MidBlockPsiState::default();
        serial_state.anchor_block_start(t0, s0.clone());
        serial_state.push_checkpoint_snapshot(t1, s1.clone());
        let (serial_excess, _) = serial_state
            .select_window(t2)
            .expect("serial window")
            .ancestor_excess_pct(&ancestors, &s2);
        assert!(
            serial_excess.abs() < 1e-6,
            "serial warm arms across consecutive sub-intervals must report 0.0%, got {serial_excess}"
        );

        // Multi-tick external burst (120ms in [0, 2.5s] + 120ms in [2.5s, 5.0s]) -> 240ms = 2.4%.
        s1.ancestor_cpu_totals_usec
            .insert(app_slice.clone(), 370_000);
        s2.ancestor_cpu_totals_usec.insert(app_slice, 740_000);
        let mut burst_state = MidBlockPsiState::default();
        burst_state.anchor_block_start(t0, s0);
        burst_state.push_checkpoint_snapshot(t1, s1);
        let (multi_tick_excess, _) = burst_state
            .select_window(t2)
            .expect("burst window")
            .ancestor_excess_pct(&ancestors, &s2);
        assert!(
            (multi_tick_excess - 2.4).abs() < 1e-6,
            "multi-tick 120ms+120ms external burst must accumulate to 2.4%, got {multi_tick_excess}"
        );
    }

    #[test]
    fn mid_block_psi_telescopes_sub_2500ms_warm_arms_and_exact_boundary_completed_warm_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(1_200);
        let t2 = t0 + Duration::from_millis(2_400);
        let w1_dir = app_slice.join(format!("goodfetch-warm-{self_pid}-1-1.scope"));
        let w2_dir = app_slice.join(format!("goodfetch-warm-{self_pid}-2-2.scope"));

        // Case 1: W1 runs 1.2s (300ms stall), times out and is force-killed at t1=1.2s
        // (exact boundary timestamp == checkpoint t1), then W2 runs 1.2s (300ms stall).
        let mut s0 = ExternalCgroupPsiSnapshot::default();
        s0.ancestor_cpu_totals_usec.insert(app_slice.clone(), 0);
        s0.own_sut_cpu_totals_usec.insert(w1_dir.clone(), 0);
        s0.own_sut_cpu_totals_usec.insert(w2_dir.clone(), 0);

        let mut s1 = ExternalCgroupPsiSnapshot::default();
        s1.ancestor_cpu_totals_usec
            .insert(app_slice.clone(), 300_000);
        s1.own_sut_cpu_totals_usec.insert(w2_dir.clone(), 0);

        let mut s2 = ExternalCgroupPsiSnapshot::default();
        s2.ancestor_cpu_totals_usec
            .insert(app_slice.clone(), 600_000);
        s2.own_sut_cpu_totals_usec.insert(w2_dir.clone(), 300_000);

        let mut state = MidBlockPsiState::default();
        state.anchor_block_start(t0, s0);
        state.record_completed_sut_scope(
            t1,
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()),
            Some(CompletedSutScopePsi {
                cgroup_dir: w1_dir.clone(),
                cpu_total_usec: 300_000,
                io_total_usec: 0,
            }),
        );
        state.push_checkpoint_snapshot(t1, s1);

        // Baseline must stay anchored at t0 (<2.5s), while window contains [t0, t1].
        let (base_ts, _, _) = state.select_baseline(t2).expect("baseline");
        assert_eq!(base_ts, t0);
        let window_snaps = state.select_window_snapshots(t2);
        assert_eq!(window_snaps.len(), 2);

        let ancestors = BTreeSet::from([app_slice]);
        let (excess, _) = state
            .select_window(t2)
            .expect("sub-2.5s window")
            .ancestor_excess_pct(&ancestors, &s2);
        assert!(
            excess.abs() < 1e-6,
            "sub-2.5s force-killed W1 at exact boundary t1 followed by W2 must report 0.0%, got {excess}"
        );
        // Once baseline advances to t1, W1 (recorded causally before s1 at t1) must NOT re-credit.
        assert!(
            state.completed_scopes_since(Some(t1)).is_empty(),
            "scope completed before checkpoint t1 must not re-credit when baseline slides to t1"
        );
    }

    #[test]
    fn mid_block_psi_preserves_exited_own_suts_and_block0_self_cgroup_baseline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let empty_set = BTreeSet::new();
        let p1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(2_500);
        let t2 = t0 + Duration::from_millis(5_000);

        let b0 = snapshot_external_cgroups_in_root(
            dir.path(),
            Some(self_cg),
            self_pid,
            Some(1000),
            &[],
            &empty_set,
            &empty_set,
        );
        let self_dir = cgroup_path_from_rel(dir.path(), self_cg);
        assert!(
            b0.scanned_parents.contains(&self_dir),
            "Block-0 snapshot must scan self_cgroup for persistent leaf scopes"
        );
        assert_eq!(
            lookup_prev_external_total(
                Some((&b0, 2.0)),
                &self_dir,
                |s| &s.cpu_totals_usec,
                |s| &s.ancestor_cpu_totals_usec,
            ),
            Some((500_000, 2.0))
        );

        let mut state = MidBlockPsiState::default();
        state.anchor_block_start(t0, b0);
        let mut live_snap = ExternalCgroupPsiSnapshot::default();
        live_snap
            .own_sut_cpu_totals_usec
            .insert(app_slice.join(p1), 600_000);
        state.push_sliding_snapshot(t1, live_snap);
        state.record_disappeared_own_suts(t2, dir.path(), &BTreeSet::new(), |_| (650_000, 0));
        let recorded = state.completed_scopes_since(Some(t0));
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].cgroup_dir, app_slice.join(p1));
        assert_eq!(recorded[0].cpu_total_usec, 650_000);
    }

    #[test]
    fn mid_block_psi_bounds_multi_cgroup_sum_by_host_psi() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let _app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let empty_set = BTreeSet::new();

        // 3 disjoint external cgroups each at 1.5% (sum=4.5%): bounded by host_cpu_psi=4.2%,
        // and reported as 4.5% when host_io_psi=5.0% (never under-reported as 1.5%).
        for rel in [
            "system.slice",
            "user.slice/user-1000.slice/session-812.scope",
            "user.slice/user-1000.slice/user@1000.service/goodfetch.slice",
        ] {
            write_psi_pair(
                &dir.path().join(rel),
                "some avg10=1.50 avg60=0.50 avg300=0.10 total=150000\n",
                "some avg10=1.50 avg60=0.50 avg300=0.10 total=150000\n",
            );
        }
        let multi_ext = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(4.20),
            host_io_psi: Some(5.00),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &empty_set,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });
        assert!((multi_ext.cpu_psi_some_avg10.expect("bounded cpu sum") - 4.20).abs() < 1e-6);
        assert!((multi_ext.io_psi_some_avg10.expect("exact io sum") - 4.50).abs() < 1e-6);
    }

    #[cfg(unix)]
    #[test]
    fn mid_block_psi_fails_closed_on_partial_eacces_among_external_cgroups() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let empty_set = BTreeSet::new();

        let restricted_dir = app_slice.join("restricted.service");
        let restricted = restricted_dir.join("cpu.pressure");
        write_psi_pair(
            &restricted_dir,
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        // Even if `cgroup.events` reads `populated 0` (recently-emptied cgroup whose
        // pressure counters may still be hot), `EACCES` MUST still fail closed!
        std::fs::write(
            restricted_dir.join("cgroup.events"),
            "populated 0\nfrozen 0\n",
        )
        .expect("write cgroup.events");
        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000 cpu.pressure");
        let is_denied = std::fs::read_to_string(&restricted).is_err();
        if is_denied {
            let denied = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
                cgroup_root: dir.path(),
                self_cgroup: Some(self_cg),
                self_pid,
                user_uid: Some(1000),
                host_cpu_psi: Some(7.75),
                host_io_psi: Some(5.00),
                recent_sut_parent_cgroups: &recent_parents,
                external_userland_cgroups: &empty_set,
                own_sut_cgroups: &empty_set,
                own_container_ids: &empty_set,
                completed_sut_scopes: &[],
                prev_snapshot: None,
            });
            assert_eq!(
                denied.cpu_psi_some_avg10,
                Some(7.75),
                "partial EACCES on any external cgroup (even populated 0) must fail closed to host_cpu_psi"
            );
        }
        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o644))
            .expect("restore permissions");
    }

    #[test]
    fn canonical_own_sut_root_prefers_specific_own_markers_over_outer_container_or_shared_slice() {
        let self_pid = 4242u32;
        let outer_cid = "0000000000000000000000000000000000000000000000000000000000000001";
        let own_cid = "1f1120309f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041441";
        let own_cids = BTreeSet::from([own_cid.to_owned()]);

        // 1. Containerized host: outer `docker-*` must NOT swallow inner own `goodfetch-bench-*` scope.
        let nested_in_docker = format!(
            "/system.slice/docker-{outer_cid}.scope/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-bench-{self_pid}-1.scope/sub"
        );
        assert_eq!(
            canonical_own_sut_cgroup_root(&nested_in_docker, self_pid, &own_cids),
            format!(
                "/system.slice/docker-{outer_cid}.scope/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-bench-{self_pid}-1.scope"
            )
        );

        // 2. Shared `libpod_rootless_<uid>.slice`: must NOT collapse own `libpod-<cid>.scope` into the shared slice.
        let in_rootless_slice = format!(
            "/user.slice/user-1000.slice/user@1000.service/libpod_rootless_1000.slice/libpod-{own_cid}.scope/container"
        );
        assert_eq!(
            canonical_own_sut_cgroup_root(&in_rootless_slice, self_pid, &own_cids),
            format!(
                "/user.slice/user-1000.slice/user@1000.service/libpod_rootless_1000.slice/libpod-{own_cid}.scope"
            )
        );
        assert_eq!(
            canonical_own_sut_cgroup_root(&in_rootless_slice, self_pid, &BTreeSet::new()),
            format!(
                "/user.slice/user-1000.slice/user@1000.service/libpod_rootless_1000.slice/libpod-{own_cid}.scope"
            ),
            "generic fallback must still skip shared libpod_rootless_*.slice"
        );

        // 3. Container-in-container fallback without own_container_ids picks innermost container segment.
        let inner_container =
            format!("/system.slice/docker-{outer_cid}.scope/app.slice/{own_cid}/container");
        assert_eq!(
            canonical_own_sut_cgroup_root(&inner_container, self_pid, &BTreeSet::new()),
            format!("/system.slice/docker-{outer_cid}.scope/app.slice/{own_cid}")
        );
    }

    #[test]
    fn mid_block_psi_keeps_shared_libpod_rootless_slice_uncollapsed_with_sibling_external_container()
     {
        let self_pid = 4242u32;
        let own_cid = "1f1120309f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041441";
        let ext_cid = "2a2230409f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041442";
        let dir = tempfile::tempdir().expect("tempdir");
        let proc_root = dir.path().join("proc");
        let cg_root = dir.path().join("cgroup");
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let _app_slice = setup_quiet_cgroup_tree(&cg_root, self_pid);
        let slice_rel = "/user.slice/user-1000.slice/user@1000.service/libpod_rootless_1000.slice";
        let rootless_slice = cgroup_path_from_rel(&cg_root, slice_rel);
        let own_scope = format!(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-bench-{self_pid}-99.scope"
        );
        let own_container_cg = format!("{slice_rel}/libpod-{own_cid}.scope/container");
        let ext_container_cg = format!("{slice_rel}/libpod-{ext_cid}.scope/container");
        let conmon_cmd = format!("/usr/bin/conmon\0--api-version\01\0-c\0{own_cid}\0-n\0own-sut\0");

        for (pid, parent_pid, comm, state, cgroup, cmdline) in [
            (
                self_pid,
                1,
                "goodfetch-bench",
                'R',
                self_cg,
                &b"/usr/bin/goodfetch-bench\0compare\0"[..],
            ),
            (
                4400,
                1,
                "conmon",
                'S',
                own_scope.as_str(),
                conmon_cmd.as_bytes(),
            ),
            (
                4401,
                4400,
                "node",
                'R',
                own_container_cg.as_str(),
                &b"/usr/bin/node\0server.js\0"[..],
            ),
            (
                4501,
                1,
                "rustc",
                'R',
                ext_container_cg.as_str(),
                &b"/usr/bin/rustc\0--crate-name\0ext\0"[..],
            ),
        ] {
            write_synthetic_proc(
                &proc_root,
                &SyntheticProc {
                    pid,
                    parent_pid,
                    comm,
                    state,
                    cgroup,
                    cmdline: Some(cmdline),
                },
            );
        }

        let scan = scan_proc_conflicts_and_cgroups_in_root(&proc_root, self_pid);
        let expected_own_root = format!("{slice_rel}/libpod-{own_cid}.scope");
        assert!(scan.own_sut_cgroups.contains(&expected_own_root));
        assert!(!scan.own_sut_cgroups.contains(slice_rel));

        let hot_cpu = "some avg10=12.00 avg60=4.00 avg300=1.00 total=1200000\n";
        let ext_cpu = "some avg10=4.50 avg60=1.50 avg300=0.50 total=450000\n";
        let zero_io = "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        write_psi_pair(&rootless_slice, hot_cpu, zero_io);
        write_psi_pair(
            &rootless_slice.join(format!("libpod-{own_cid}.scope")),
            hot_cpu,
            zero_io,
        );
        write_psi_pair(
            &rootless_slice.join(format!("libpod-{ext_cid}.scope")),
            ext_cpu,
            zero_io,
        );

        let scoped = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: &cg_root,
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(12.00),
            host_io_psi: Some(0.00),
            recent_sut_parent_cgroups: &[],
            external_userland_cgroups: &scan.external_userland_cgroups,
            own_sut_cgroups: &scan.own_sut_cgroups,
            own_container_ids: &scan.own_container_ids,
            completed_sut_scopes: &[],
            prev_snapshot: None,
        });
        assert!(
            (scoped.cpu_psi_some_avg10.expect("ext cpu") - 4.50).abs() < 1e-6,
            "must exclude own 12% container while reporting external sibling 4.5% container, got {:?}",
            scoped.cpu_psi_some_avg10
        );
    }

    #[test]
    fn mid_block_psi_excludes_lingering_exited_own_container_cgroup_from_external_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let empty_set = BTreeSet::new();

        let base = snapshot_external_cgroups_in_root(
            dir.path(),
            Some(self_cg),
            self_pid,
            Some(1000),
            &recent_parents,
            &empty_set,
            &empty_set,
        );

        // Container + conmon exited (absent from `own_sut_cgroups` and `own_container_ids`),
        // but its cgroup directories (`app.slice/<cid>` and `app.slice/libpod-<cid2>.scope`)
        // linger on disk during teardown / non-`--rm` with hot `avg10` and `total_usec`.
        let cid1 = "3c3340509f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041443";
        let cid2 = "4d4450609f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041444";
        let lingering_cg1 = app_slice.join(cid1);
        let lingering_cg2 = app_slice.join(format!("libpod-{cid2}.scope"));
        write_psi_pair(
            &app_slice,
            "some avg10=12.00 avg60=4.00 avg300=1.00 total=600000\n",
            "some avg10=5.00 avg60=2.00 avg300=0.50 total=250000\n",
        );
        write_psi_pair(
            &lingering_cg1,
            "some avg10=12.00 avg60=4.00 avg300=1.00 total=600000\n",
            "some avg10=5.00 avg60=2.00 avg300=0.50 total=250000\n",
        );
        write_psi_pair(
            &lingering_cg2,
            "some avg10=8.00 avg60=3.00 avg300=0.80 total=400000\n",
            "some avg10=3.00 avg60=1.00 avg300=0.20 total=150000\n",
        );

        let completed = [
            CompletedSutScopePsi {
                cgroup_dir: lingering_cg1.clone(),
                cpu_total_usec: 600_000,
                io_total_usec: 250_000,
            },
            CompletedSutScopePsi {
                cgroup_dir: lingering_cg2.clone(),
                cpu_total_usec: 400_000,
                io_total_usec: 150_000,
            },
        ];
        let scoped = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: dir.path(),
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(12.00),
            host_io_psi: Some(5.00),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &empty_set,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &completed,
            prev_snapshot: Some((&base, 2.5)),
        });
        assert_eq!(
            scoped.cpu_psi_some_avg10,
            Some(0.0),
            "lingering exited own container cgroups must never be classified as external CPU PSI"
        );
        assert_eq!(
            scoped.io_psi_some_avg10,
            Some(0.0),
            "lingering exited own container cgroups must never be classified as external IO PSI"
        );
        assert!(
            !scoped.snapshot.cpu_totals_usec.contains_key(&lingering_cg1)
                && !scoped.snapshot.cpu_totals_usec.contains_key(&lingering_cg2),
            "lingering own container cgroups must stay out of external snapshot totals"
        );
        assert!(
            scoped.snapshot.skipped_children.contains(&lingering_cg1)
                && scoped.snapshot.skipped_children.contains(&lingering_cg2),
            "lingering own container cgroups must be recorded in skipped_children"
        );
    }

    #[test]
    fn mid_block_psi_preserves_sub_50ms_trial_boundary_checkpoints_for_sequential_warm_arms() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let t0 = Instant::now();
        let w1_dir = app_slice.join(format!("goodfetch-warm-{self_pid}-1-1.scope"));
        let w2_dir = app_slice.join(format!("goodfetch-warm-{self_pid}-2-2.scope"));
        let w3_dir = app_slice.join(format!("goodfetch-warm-{self_pid}-3-3.scope"));

        let make_snap = |ancestor: u64, w1: u64, w2: u64, w3: u64| {
            let mut snap = ExternalCgroupPsiSnapshot::default();
            snap.ancestor_cpu_totals_usec
                .insert(app_slice.clone(), ancestor);
            snap.own_sut_cpu_totals_usec.insert(w1_dir.clone(), w1);
            snap.own_sut_cpu_totals_usec.insert(w2_dir.clone(), w2);
            snap.own_sut_cpu_totals_usec.insert(w3_dir.clone(), w3);
            snap
        };

        let mut state = MidBlockPsiState::default();
        state.anchor_block_start(t0, make_snap(0, 0, 0, 0));

        // Three sequential 20ms (<50ms) warm arms, each stalling 15ms on `app.slice`.
        // Trial-boundary checkpoints at +20ms and +40ms MUST NOT be dropped.
        let t1 = t0 + Duration::from_millis(20);
        let t2 = t0 + Duration::from_millis(40);
        let t3 = t0 + Duration::from_millis(60);
        state.push_checkpoint_snapshot(t1, make_snap(15_000, 15_000, 0, 0));
        state.push_checkpoint_snapshot(t2, make_snap(30_000, 15_000, 15_000, 0));

        let s3 = make_snap(45_000, 15_000, 15_000, 15_000);
        let ancestors = BTreeSet::from([app_slice]);
        let (excess, _) = state
            .select_window(t3)
            .expect("coalesced sub-50ms window")
            .ancestor_excess_pct(&ancestors, &s3);
        assert!(
            excess.abs() < 1e-6,
            "sequential <50ms warm arms must telescope cleanly to 0.0% excess, got {excess}"
        );
    }

    #[test]
    fn conmon_tracker_retries_fork_and_empty_cmdline_races_and_guards_pid_reuse_with_starttime() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc_root = dir.path().join("proc");
        let app_slice = dir
            .path()
            .join("cgroup/user.slice/user-1000.slice/user@1000.service/app.slice");
        let scope_dir = app_slice.join("goodfetch-bench-4242-1.scope");
        std::fs::create_dir_all(&scope_dir).expect("mkdir scope");

        let write_stat = |pid: u32, comm: &str, state: char, starttime: u64| {
            let pid_dir = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&pid_dir).expect("mkdir pid");
            // 18 fields between `state` (field 3) and `starttime` (field 22).
            let stat = format!(
                "{pid} ({comm}) {state} 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {starttime} 0 0\n"
            );
            std::fs::write(pid_dir.join("stat"), stat).expect("write stat");
        };

        let cid1 = "5e5560709f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041445";
        let cid2 = "6f6670809f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041446";
        let cg1 = app_slice.join(cid1);
        let cg2 = app_slice.join(format!("libpod-{cid2}.scope"));
        write_psi_pair(
            &cg1,
            "some avg10=5.00 avg60=2.00 avg300=0.50 total=500000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        std::fs::write(cg1.join("cgroup.events"), "populated 0\nfrozen 0\n").expect("events");

        let mut tracker = ConmonContainerTracker::default();

        // 1. Pre-execve fork from a non-`podman` parent (`python3`): MUST NOT cache NotConmon.
        write_stat(7001, "python3", 'S', 10_000);
        std::fs::write(proc_root.join("7001/cmdline"), b"/usr/bin/python3\0").expect("cmdline");
        tracker.track_pids_in_root(&proc_root, &scope_dir, &[7001]);

        // 2. Transient empty `/proc/<pid>/cmdline` right after `execve("conmon")`: MUST stay retryable.
        write_stat(7001, "conmon", 'S', 10_000);
        std::fs::write(proc_root.join("7001/cmdline"), b"").expect("empty cmdline");
        tracker.track_pids_in_root(&proc_root, &scope_dir, &[7001]);

        // 3. Once `cmdline` populates, PID 7001 discovers `cg1` and samples 500_000 usec.
        std::fs::write(
            proc_root.join("7001/cmdline"),
            format!("/usr/bin/conmon\0--api-version\01\0-c\0{cid1}\0-n\0sut-1\0"),
        )
        .expect("conmon cmdline");
        tracker.track_pids_in_root(&proc_root, &scope_dir, &[7001]);

        // While conmon 7001 is STILL alive, `populated 0` during container startup MUST NOT flush `cg1`.
        let mut flushed = Vec::new();
        tracker.flush_exited_in_root(&proc_root, |dir, cpu, io| {
            flushed.push((dir.to_path_buf(), cpu, io));
        });
        assert!(
            flushed.is_empty(),
            "live conmon must not flush starting container while populated 0"
        );

        // 4. Conmon 7001 exits while `cg1` lingers on disk (`populated 0`): flush MUST emit `cg1`.
        std::fs::remove_dir_all(proc_root.join("7001")).expect("rm 7001");
        tracker.track_pids_in_root(&proc_root, &scope_dir, &[]);
        tracker.flush_exited_in_root(&proc_root, |dir, cpu, io| {
            flushed.push((dir.to_path_buf(), cpu, io));
        });
        assert_eq!(flushed, vec![(cg1, 500_000, 0)]);

        // 5. Same PID 7001 is reused by a NEW conmon (different starttime) for `cg2`,
        //    AND even same-tick reuse (without an empty-pids tick) MUST detect starttime change.
        write_psi_pair(
            &cg2,
            "some avg10=4.00 avg60=1.00 avg300=0.20 total=400000\n",
            "some avg10=1.00 avg60=0.50 avg300=0.10 total=100000\n",
        );
        write_stat(7001, "conmon", 'S', 20_000);
        std::fs::write(
            proc_root.join("7001/cmdline"),
            format!("/usr/bin/conmon\0--api-version\01\0-c\0{cid2}\0-n\0sut-2\0"),
        )
        .expect("conmon2 cmdline");
        tracker.track_pids_in_root(&proc_root, &scope_dir, &[7001]);

        // Same-tick PID reuse: PID 7001 replaced by starttime 30_000 for a 3rd container.
        let cid3 = "7a7780909f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041447";
        let cg3 = app_slice.join(cid3);
        write_psi_pair(
            &cg3,
            "some avg10=2.00 avg60=1.00 avg300=0.10 total=200000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        write_stat(7001, "conmon", 'S', 30_000);
        std::fs::write(
            proc_root.join("7001/cmdline"),
            format!("/usr/bin/conmon\0--api-version\01\0-c\0{cid3}\0-n\0sut-3\0"),
        )
        .expect("conmon3 cmdline");
        tracker.track_pids_in_root(&proc_root, &scope_dir, &[7001]);

        let mut drained = Vec::new();
        tracker.drain_all(|dir, cpu, io| drained.push((dir.to_path_buf(), cpu, io)));
        assert_eq!(drained, vec![(cg3, 200_000, 0), (cg2, 400_000, 100_000)]);
    }

    #[test]
    fn cold_mid_trial_flush_before_refresh_credits_unlinked_own_container_without_latching_breach()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc_root = dir.path().join("proc");
        let cg_root = dir.path().join("cgroup");
        let self_pid = 4242u32;
        let self_cg = "/user.slice/user-1000.slice/session-812.scope";
        let app_slice = setup_quiet_cgroup_tree(&cg_root, self_pid);
        let scope_dir = app_slice.join(format!("goodfetch-bench-{self_pid}-77.scope"));
        std::fs::create_dir_all(&scope_dir).expect("mkdir cold scope");

        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(2_500);
        let empty_set = BTreeSet::new();
        let base = snapshot_external_cgroups_in_root(
            &cg_root,
            Some(self_cg),
            self_pid,
            Some(1000),
            &[],
            &empty_set,
            &empty_set,
        );
        let mut psi_state = MidBlockPsiState::default();
        psi_state.anchor_block_start(t0, base);

        // Container starts AFTER t0 inside cold workload, stalls 500ms on `app.slice`,
        // then exits and unlinks its cgroup directory BEFORE t1 = 2.5s refresh.
        let cid = "8b8890a09f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041448";
        let container_cg = app_slice.join(cid);
        write_psi_pair(
            &container_cg,
            "some avg10=5.00 avg60=2.00 avg300=0.50 total=500000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        let pid_dir = proc_root.join("8800");
        std::fs::create_dir_all(&pid_dir).expect("mkdir conmon");
        std::fs::write(
            pid_dir.join("stat"),
            "8800 (conmon) S 1 8800 8800 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 50000 0 0\n",
        )
        .expect("stat");
        std::fs::write(
            pid_dir.join("cmdline"),
            format!("/usr/bin/conmon\0--api-version\01\0-c\0{cid}\0-n\0ephemeral\0"),
        )
        .expect("cmdline");

        let mut tracker = ConmonContainerTracker::default();
        tracker.track_pids_in_root(&proc_root, &scope_dir, &[8800]);

        // Container exits and unlinks before t1 = 2.5s, leaving 500ms in `app.slice`.
        std::fs::remove_dir_all(&container_cg).expect("unlink container cg");
        std::fs::remove_dir_all(&pid_dir).expect("rm conmon proc");
        write_psi_pair(
            &app_slice,
            "some avg10=5.00 avg60=2.00 avg300=0.50 total=500000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );

        // Flush exited entries from tracker BEFORE refreshing sliding PSI snapshot (bug #4 fix).
        tracker.flush_exited_in_root(&proc_root, |completed_dir, cpu, io| {
            let parent_rel = completed_dir
                .parent()
                .and_then(|p| cgroup_rel_path(&cg_root, p));
            psi_state.record_completed_sut_scope(
                t1,
                parent_rel,
                Some(CompletedSutScopePsi {
                    cgroup_dir: completed_dir.to_path_buf(),
                    cpu_total_usec: cpu,
                    io_total_usec: io,
                }),
            );
        });

        let parents = psi_state.prune_and_list_parents(t1);
        let baseline = psi_state.select_baseline(t1);
        let baseline_ts = baseline.as_ref().map(|(ts, _, _)| *ts);
        let completed = psi_state.completed_scopes_since(baseline_ts);
        let scoped = scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: &cg_root,
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(5.00),
            host_io_psi: Some(0.00),
            recent_sut_parent_cgroups: &parents,
            external_userland_cgroups: &empty_set,
            own_sut_cgroups: &empty_set,
            own_container_ids: &empty_set,
            completed_sut_scopes: &completed,
            prev_snapshot: baseline.as_ref().map(|(_, snap, dt)| (snap, *dt)),
        });
        psi_state.latch_external_psi(scoped.cpu_psi_some_avg10, scoped.io_psi_some_avg10);
        assert_eq!(
            psi_state.apply_latched_peaks(Some(0.0), Some(0.0)),
            (Some(0.0), Some(0.0)),
            "flushing exited own container before >=2.5s refresh must credit app.slice without latching a breach"
        );
    }

    #[test]
    fn mid_block_psi_100_rapid_20ms_warm_arms_preserve_full_credit_and_2500ms_baseline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let t0 = Instant::now();
        let w1_dir = app_slice.join(format!("goodfetch-warm-{self_pid}-1-1.scope"));
        let w2_dir = app_slice.join(format!("goodfetch-warm-{self_pid}-2-2.scope"));

        let make_snap = |ancestor: u64, w1: u64, w2: u64| {
            let mut snap = ExternalCgroupPsiSnapshot::default();
            snap.ancestor_cpu_totals_usec
                .insert(app_slice.clone(), ancestor);
            snap.own_sut_cpu_totals_usec.insert(w1_dir.clone(), w1);
            snap.own_sut_cpu_totals_usec.insert(w2_dir.clone(), w2);
            snap
        };

        let mut state = MidBlockPsiState::default();
        state.anchor_block_start(t0, make_snap(0, 0, 0));

        // Simulate 100 rapid sequential 20ms (<50ms) warm arms (alternating W1 and W2,
        // each stalling 15ms on `app.slice`) -> 2.0s total elapsed.
        let mut ancestor_total = 0u64;
        let mut w1 = 0u64;
        let mut w2 = 0u64;
        for arm in 1..=100u64 {
            let ts = t0 + Duration::from_millis(arm * 20);
            ancestor_total += 15_000;
            if arm % 2 == 1 {
                w1 += 15_000;
            } else {
                w2 += 15_000;
            }
            state.push_checkpoint_snapshot(ts, make_snap(ancestor_total, w1, w2));
        }

        let t_after_100 = t0 + Duration::from_millis(101 * 20);
        ancestor_total += 15_000;
        w1 += 15_000;
        let cur_snap = make_snap(ancestor_total, w1, w2);
        let ring_after_100 = state.select_window_snapshots(t_after_100);
        assert!(
            ring_after_100.len() < SLIDING_RING_MAX_LEN,
            "100 rapid 20ms warm arms must not overflow SLIDING_RING_MAX_LEN, got {}",
            ring_after_100.len()
        );
        let (base_100_ts, _, _) = state.select_baseline(t_after_100).expect("baseline at 2s");
        assert_eq!(base_100_ts, t0);
        let ancestors = BTreeSet::from([app_slice.clone()]);
        let (excess, _) = state
            .select_window(t_after_100)
            .expect("window after 100 arms")
            .ancestor_excess_pct(&ancestors, &cur_snap);
        assert!(
            excess.abs() < 1e-6,
            "100 sequential 20ms warm arms must retain full credit (0.0% excess), got {excess}"
        );

        // Continue past SLIDING_RING_RETENTION (12s -> 650 x 20ms = 13.0s), injecting a
        // genuine 250ms external burst on arm #600 (t=12.0s) to prove bursts stay caught
        // while select_baseline retains >=2.5s coverage in [2.5s, 10.0s].
        state.push_checkpoint_snapshot(t_after_100, cur_snap);
        for arm in 102..=650u64 {
            let ts = t0 + Duration::from_millis(arm * 20);
            ancestor_total += 15_000;
            if arm == 600 {
                ancestor_total += 250_000;
            }
            if arm % 2 == 1 {
                w1 += 15_000;
            } else {
                w2 += 15_000;
            }
            state.push_checkpoint_snapshot(ts, make_snap(ancestor_total, w1, w2));
        }
        let t_13s = t0 + Duration::from_secs(13);
        let (_base_ts, _base_snap, base_elapsed) =
            state.select_baseline(t_13s).expect("baseline at 13s");
        assert!(
            (2.5..=10.0).contains(&base_elapsed),
            "after 650 rapid 20ms warm arms (13s), select_baseline must stay inside [2.5s, 10.0s], got {base_elapsed}s"
        );
        let t_probe = t_13s + Duration::from_millis(20);
        ancestor_total += 15_000;
        w1 += 15_000;
        let probe_snap = make_snap(ancestor_total, w1, w2);
        let (burst_excess, _) = state
            .select_window(t_probe)
            .expect("window at 13s")
            .ancestor_excess_pct(&ancestors, &probe_snap);
        assert!(
            (burst_excess - 2.5).abs() < 1e-6,
            "250ms external burst inside 650 rapid 20ms warm arms must still report 2.5% excess, got {burst_excess}"
        );
    }

    fn scope_quiet_app_slice_at(
        cgroup_root: &Path,
        self_pid: u32,
        parents: &[String],
        host_cpu: f64,
        completed: &[CompletedSutScopePsi],
        prev: Option<(&ExternalCgroupPsiSnapshot, f64)>,
        window: Option<&MidBlockPsiWindow>,
    ) -> MidBlockPsiScopeResult {
        let empty = BTreeSet::new();
        scope_mid_block_psi_in_root_with_window(
            &MidBlockPsiScopeRequest {
                cgroup_root,
                self_cgroup: Some("/user.slice/user-1000.slice/session-812.scope"),
                self_pid,
                user_uid: Some(1000),
                host_cpu_psi: Some(host_cpu),
                host_io_psi: Some(0.00),
                recent_sut_parent_cgroups: parents,
                external_userland_cgroups: &empty,
                own_sut_cgroups: &empty,
                own_container_ids: &empty,
                completed_sut_scopes: completed,
                prev_snapshot: prev,
            },
            window,
        )
    }

    #[test]
    fn mid_block_psi_lingering_prior_block_container_unlinking_at_t1_grants_zero_phantom_credit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        std::fs::remove_dir_all(app_slice.join(format!(
            "goodfetch-warm-{self_pid}-1-1700000000000000000.scope"
        )))
        .expect("rm fixture warm scope");
        std::fs::remove_dir_all(app_slice.join(format!(
            "goodfetch-bench-{self_pid}-1700000001000000000.scope"
        )))
        .expect("rm fixture cold scope");
        let cid1 = "9c99a0b09f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041449";
        let c1_dir = app_slice.join(cid1);

        // Block 1: own container C1 stalls 800ms on app.slice, exits, and lingers on disk.
        let t_b1_start = Instant::now();
        let t_b1_end = t_b1_start + Duration::from_secs(2);
        let psi_800 = "some avg10=8.00 avg60=3.00 avg300=1.00 total=800000\n";
        let psi_zero = "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        write_psi_pair(&app_slice, psi_800, psi_zero);
        write_psi_pair(&c1_dir, psi_800, psi_zero);
        let mut state = MidBlockPsiState::default();
        state.anchor_block_start(t_b1_start, ExternalCgroupPsiSnapshot::default());
        state.record_completed_sut_scope(
            t_b1_end,
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()),
            Some(CompletedSutScopePsi {
                cgroup_dir: c1_dir.clone(),
                cpu_total_usec: 800_000,
                io_total_usec: 0,
            }),
        );

        // Block 2 starts at t0 while Block-1 container C1 is still lingering on disk.
        let t0 = t_b1_end + Duration::from_secs(1);
        let parents = state.prune_and_list_parents(t0);
        let b2_start_scoped = scope_quiet_app_slice_at(
            dir.path(),
            self_pid,
            &parents,
            8.00,
            &[],
            None,
            state.select_window(t0).as_ref(),
        );
        assert_eq!(b2_start_scoped.cpu_psi_some_avg10, Some(0.0));
        assert!(
            !b2_start_scoped
                .snapshot
                .cpu_totals_usec
                .contains_key(&c1_dir)
        );
        assert!(b2_start_scoped.snapshot.skipped_children.contains(&c1_dir));
        assert!(
            !b2_start_scoped
                .snapshot
                .own_sut_cpu_totals_usec
                .contains_key(&c1_dir),
            "lingering already-completed Block-1 container must NOT enter active own_sut_cpu_totals_usec"
        );
        state.anchor_block_start(t0, b2_start_scoped.snapshot);

        // Block 2 t1 (+8.0s): lingering Block-1 container C1 finally unlinks from disk.
        let t1 = t0 + Duration::from_secs(8);
        std::fs::remove_dir_all(&c1_dir).expect("unlink lingering Block-1 container");
        state.record_disappeared_own_suts(t1, dir.path(), &BTreeSet::new(), |_| (800_000, 0));
        let b2_t1_base = state.select_baseline(t1).expect("Block-2 t0 baseline");
        let b2_t1_completed = state.completed_scopes_since(Some(b2_t1_base.0));
        assert_eq!(b2_t1_completed, Vec::new());
        let b2_t1_scoped = scope_quiet_app_slice_at(
            dir.path(),
            self_pid,
            &parents,
            0.00,
            &b2_t1_completed,
            Some((&b2_t1_base.1, b2_t1_base.2)),
            state.select_window(t1).as_ref(),
        );
        state.push_checkpoint_snapshot(t1, b2_t1_scoped.snapshot);

        // Block 2 t2 (+11.0s, baseline advances to t1): transient 800ms external CPU burst.
        let t2 = t1 + Duration::from_secs(3);
        write_psi_pair(
            &app_slice,
            "some avg10=8.00 avg60=3.00 avg300=1.00 total=1600000\n",
            psi_zero,
        );
        let baseline = state.select_baseline(t2).expect("Block-2 t1 baseline");
        assert_eq!(baseline.0, t1);
        let completed = state.completed_scopes_since(Some(baseline.0));
        assert_eq!(completed, Vec::new());
        let scoped = scope_quiet_app_slice_at(
            dir.path(),
            self_pid,
            &parents,
            8.00,
            &completed,
            Some((&baseline.1, baseline.2)),
            state.select_window(t2).as_ref(),
        );
        assert!(
            (scoped.cpu_psi_some_avg10.expect("external cpu burst") - 8.0).abs() < 1e-6,
            "800ms external burst in Block-2 [t1, t2] must report 8.0%, got {:?}",
            scoped.cpu_psi_some_avg10
        );
    }

    #[test]
    fn mid_block_psi_record_disappeared_skips_already_completed_prior_block_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let c1_dir = dir
            .path()
            .join("user.slice/user-1000.slice/user@1000.service/app.slice")
            .join("9c99a0b09f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041449");
        let t_b1_end = Instant::now();
        let t0 = t_b1_end + Duration::from_secs(1);
        let t1 = t0 + Duration::from_secs(8);

        let mut state = MidBlockPsiState::default();
        state.record_completed_sut_scope(
            t_b1_end,
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()),
            Some(CompletedSutScopePsi {
                cgroup_dir: c1_dir.clone(),
                cpu_total_usec: 800_000,
                io_total_usec: 0,
            }),
        );
        let mut polluted_snap = ExternalCgroupPsiSnapshot::default();
        polluted_snap
            .own_sut_cpu_totals_usec
            .insert(c1_dir, 800_000);
        state.anchor_block_start(t0, polluted_snap);
        state.record_disappeared_own_suts(t1, dir.path(), &BTreeSet::new(), |_| (800_000, 0));
        assert!(
            state.completed_scopes_since(Some(t0)).is_empty()
                && state.completed_scopes_since(Some(t1)).is_empty(),
            "record_disappeared_own_suts must skip already-completed paths instead of re-stamping them to t1"
        );
    }

    struct LingeringContainerFixture {
        dir: tempfile::TempDir,
        app_slice: PathBuf,
        c1_dir: PathBuf,
        c1_rel: String,
        cid1: String,
        parents: Vec<String>,
        state: MidBlockPsiState,
        t0: Instant,
    }

    fn setup_lingering_block1_container_fixture(self_pid: u32) -> LingeringContainerFixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        std::fs::remove_dir_all(app_slice.join(format!(
            "goodfetch-warm-{self_pid}-1-1700000000000000000.scope"
        )))
        .expect("rm fixture warm scope");
        std::fs::remove_dir_all(app_slice.join(format!(
            "goodfetch-bench-{self_pid}-1700000001000000000.scope"
        )))
        .expect("rm fixture cold scope");

        let cid1 = "ac11b0c09f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041450".to_owned();
        let c1_rel = format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{cid1}");
        let c1_dir = app_slice.join(&cid1);
        let app_slice_rel = "/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned();

        // Block 1: C1 stalls 800ms CPU + 200ms IO on app.slice, exits, and lingers (populated 0).
        let t_b1_start = Instant::now();
        let t_b1_end = t_b1_start + Duration::from_secs(2);
        let psi_800 = "some avg10=8.00 avg60=3.00 avg300=1.00 total=800000\n";
        let psi_200 = "some avg10=2.00 avg60=1.00 avg300=0.50 total=200000\n";
        write_psi_pair(&app_slice, psi_800, psi_200);
        write_psi_pair(&c1_dir, psi_800, psi_200);
        std::fs::write(c1_dir.join("cgroup.events"), "populated 0\nfrozen 0\n").expect("events");

        let mut state = MidBlockPsiState::default();
        state.anchor_block_start(t_b1_start, ExternalCgroupPsiSnapshot::default());
        state.record_completed_sut_scope(
            t_b1_end,
            Some(app_slice_rel),
            Some(CompletedSutScopePsi {
                cgroup_dir: c1_dir.clone(),
                cpu_total_usec: 800_000,
                io_total_usec: 200_000,
            }),
        );

        let t0 = t_b1_end + Duration::from_secs(1);
        let parents = state.prune_and_list_parents(t0);
        let b2_t0 = scope_quiet_app_slice_at(
            dir.path(),
            self_pid,
            &parents,
            8.00,
            &[],
            None,
            state.select_window(t0).as_ref(),
        );
        assert!(
            !b2_t0.snapshot.own_sut_cpu_totals_usec.contains_key(&c1_dir),
            "lingering Block-1 container must stay out of live own_sut totals at Block-2 t0"
        );
        state.anchor_block_start(t0, b2_t0.snapshot);

        LingeringContainerFixture {
            dir,
            app_slice,
            c1_dir,
            c1_rel,
            cid1,
            parents,
            state,
            t0,
        }
    }

    #[test]
    fn mid_block_psi_restarted_lingering_container_tracks_baseline_and_fresh_block2_completion() {
        let self_pid = 4242u32;
        let mut fx = setup_lingering_block1_container_fixture(self_pid);
        let empty = BTreeSet::new();

        // Block 2 t1 (+2.5s): `podman start <cid>` resurrects C1 (`populated 1`). C1 stalls 100ms
        // CPU (800->900ms) + 50ms IO (200->250ms); external job adds 500ms CPU + 300ms IO.
        let t1 = fx.t0 + Duration::from_millis(2_500);
        std::fs::write(fx.c1_dir.join("cgroup.events"), "populated 1\nfrozen 0\n").expect("events");
        write_psi_pair(
            &fx.c1_dir,
            "some avg10=1.00 avg60=1.00 avg300=0.50 total=900000\n",
            "some avg10=0.50 avg60=0.50 avg300=0.20 total=250000\n",
        );
        write_psi_pair(
            &fx.app_slice,
            "some avg10=6.00 avg60=2.00 avg300=0.50 total=1400000\n",
            "some avg10=3.50 avg60=1.50 avg300=0.30 total=550000\n",
        );
        let live_own_rels = BTreeSet::from([fx.c1_rel]);
        let live_own_cids = BTreeSet::from([fx.cid1]);
        let live_own_abs = BTreeSet::from([fx.c1_dir.clone()]);
        fx.state.record_disappeared_own_suts(
            t1,
            fx.dir.path(),
            &live_own_abs,
            read_cgroup_psi_totals,
        );
        let b2_t1_base = fx.state.select_baseline(t1).expect("Block-2 t0 baseline");
        let b2_t1_completed = fx.state.completed_scopes_since(Some(b2_t1_base.0));
        let b2_t1_window = fx.state.select_window(t1).expect("Block-2 t1 window");
        let b2_t1_req = MidBlockPsiScopeRequest {
            cgroup_root: fx.dir.path(),
            self_cgroup: Some("/user.slice/user-1000.slice/session-812.scope"),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(6.00),
            host_io_psi: Some(3.50),
            recent_sut_parent_cgroups: &fx.parents,
            external_userland_cgroups: &empty,
            own_sut_cgroups: &live_own_rels,
            own_container_ids: &live_own_cids,
            completed_sut_scopes: &b2_t1_completed,
            prev_snapshot: Some((&b2_t1_base.1, b2_t1_base.2)),
        };
        let b2_t1_win = scope_mid_block_psi_in_root_with_window(&b2_t1_req, Some(&b2_t1_window));
        let b2_t1_single = scope_mid_block_psi_in_root(&b2_t1_req);
        assert!((b2_t1_win.cpu_psi_some_avg10.expect("win cpu") - 5.0).abs() < 1e-6);
        assert!((b2_t1_win.io_psi_some_avg10.expect("win io") - 3.0).abs() < 1e-6);
        assert!((b2_t1_single.cpu_psi_some_avg10.expect("single cpu") - 5.0).abs() < 1e-6);
        assert!((b2_t1_single.io_psi_some_avg10.expect("single io") - 3.0).abs() < 1e-6);
        fx.state.push_checkpoint_snapshot(t1, b2_t1_win.snapshot);

        // Block 2 t2 (+2.5s): C1 stalls 300ms CPU + 100ms IO, exits, and lingers (0 external PSI).
        let t2 = t1 + Duration::from_millis(2_500);
        std::fs::write(fx.c1_dir.join("cgroup.events"), "populated 0\nfrozen 0\n").expect("events");
        write_psi_pair(
            &fx.c1_dir,
            "some avg10=3.00 avg60=1.00 avg300=0.50 total=1200000\n",
            "some avg10=1.00 avg60=0.50 avg300=0.20 total=350000\n",
        );
        write_psi_pair(
            &fx.app_slice,
            "some avg10=3.00 avg60=1.00 avg300=0.50 total=1700000\n",
            "some avg10=1.00 avg60=0.50 avg300=0.20 total=650000\n",
        );
        fx.state.record_disappeared_own_suts(
            t2,
            fx.dir.path(),
            &BTreeSet::new(),
            read_cgroup_psi_totals,
        );
        let b2_t2_completed = fx.state.completed_scopes_since(Some(t1));
        assert_eq!(
            b2_t2_completed,
            vec![CompletedSutScopePsi {
                cgroup_dir: fx.c1_dir.clone(),
                cpu_total_usec: 1_200_000,
                io_total_usec: 350_000,
            }]
        );
        let b2_t2_window = fx.state.select_window(t2).expect("Block-2 t2 window");
        let b2_t2_scoped = scope_quiet_app_slice_at(
            fx.dir.path(),
            self_pid,
            &fx.parents,
            3.00,
            &b2_t2_completed,
            Some((&b2_t1_base.1, 5.0)),
            Some(&b2_t2_window),
        );
        assert!(
            (b2_t2_scoped.cpu_psi_some_avg10.expect("t2 cpu") - 5.0).abs() < 1e-6,
            "Block-2 exit must get full 300ms credit (total 5.0% from [t0, t1] burst only), got {:?}",
            b2_t2_scoped.cpu_psi_some_avg10
        );
        assert!(
            !b2_t2_scoped
                .snapshot
                .cpu_totals_usec
                .contains_key(&fx.c1_dir)
                && !b2_t2_scoped
                    .snapshot
                    .own_sut_cpu_totals_usec
                    .contains_key(&fx.c1_dir)
        );
    }

    #[test]
    fn mid_block_psi_fast_restart_and_exit_between_checkpoints_credits_only_new_delta() {
        let self_pid = 4242u32;
        let mut fx = setup_lingering_block1_container_fixture(self_pid);

        // C1 lingers at 800ms CPU at t0, restarts and exits at 1000ms CPU before t1 (reported via
        // record_completed_sut_scope), alongside a 500ms external CPU burst (800 -> 1500ms).
        let t1 = fx.t0 + Duration::from_millis(2_500);
        write_psi_pair(
            &fx.c1_dir,
            "some avg10=2.00 avg60=1.00 avg300=0.50 total=1000000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=200000\n",
        );
        write_psi_pair(
            &fx.app_slice,
            "some avg10=7.00 avg60=2.00 avg300=0.50 total=1500000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=200000\n",
        );
        fx.state.record_completed_sut_scope(
            t1,
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()),
            Some(CompletedSutScopePsi {
                cgroup_dir: fx.c1_dir,
                cpu_total_usec: 1_000_000,
                io_total_usec: 200_000,
            }),
        );
        let base = fx.state.select_baseline(t1).expect("Block-2 t0 baseline");
        let completed = fx.state.completed_scopes_since(Some(base.0));
        let window = fx.state.select_window(t1).expect("Block-2 t1 window");
        let scoped = scope_quiet_app_slice_at(
            fx.dir.path(),
            self_pid,
            &fx.parents,
            7.00,
            &completed,
            Some((&base.1, base.2)),
            Some(&window),
        );
        assert!(
            (scoped.cpu_psi_some_avg10.expect("ext cpu") - 5.0).abs() < 1e-6,
            "fast restart-and-exit between checkpoints must credit only 200ms delta and report 5.0% external burst, got {:?}",
            scoped.cpu_psi_some_avg10
        );
    }

    #[test]
    fn mid_block_psi_never_admits_unpopulated_own_scopes_past_60s_retention_or_reinserts_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let warm_dir = app_slice.join(format!(
            "goodfetch-warm-{self_pid}-1-1700000000000000000.scope"
        ));
        let cold_dir = app_slice.join(format!(
            "goodfetch-bench-{self_pid}-1700000001000000000.scope"
        ));
        let app_slice_rel = "/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned();

        let psi_800 = "some avg10=8.00 avg60=3.00 avg300=1.00 total=800000\n";
        let psi_250 = "some avg10=2.50 avg60=1.00 avg300=0.50 total=250000\n";
        write_psi_pair(&app_slice, psi_800, psi_250);
        let t_b1_end = Instant::now() + Duration::from_secs(2);
        let mut state = MidBlockPsiState::default();
        for scope_dir in [&warm_dir, &cold_dir] {
            write_psi_pair(scope_dir, psi_800, psi_250);
            std::fs::write(scope_dir.join("cgroup.events"), "populated 0\nfrozen 0\n")
                .expect("events");
            state.record_completed_sut_scope(
                t_b1_end,
                Some(app_slice_rel.clone()),
                Some(CompletedSutScopePsi {
                    cgroup_dir: scope_dir.clone(),
                    cpu_total_usec: 800_000,
                    io_total_usec: 250_000,
                }),
            );
        }

        // +55s (<= 60s retention): anchor block while both scopes linger unpopulated.
        let t_55s = t_b1_end + Duration::from_secs(55);
        let parents_55 = state.prune_and_list_parents(t_55s);
        let snap_55 = scope_quiet_app_slice_at(
            dir.path(),
            self_pid,
            &parents_55,
            8.00,
            &[],
            None,
            state.select_window(t_55s).as_ref(),
        );
        state.anchor_block_start(t_55s, snap_55.snapshot);

        // +62s (> 60s retention): completed scopes evicted; external job adds 800ms CPU + 250ms IO.
        let t_62s = t_b1_end + Duration::from_secs(62);
        state.record_completed_sut_scope(t_62s, Some(app_slice_rel), None);
        let parents_62 = state.prune_and_list_parents(t_62s);
        write_psi_pair(
            &app_slice,
            "some avg10=8.00 avg60=3.00 avg300=1.00 total=1600000\n",
            "some avg10=2.50 avg60=1.00 avg300=0.50 total=500000\n",
        );
        let base_62 = state.select_baseline(t_62s).expect("+55s baseline");
        let completed_62 = state.completed_scopes_since(Some(base_62.0));
        assert_eq!(completed_62, Vec::new());
        let window_62 = state.select_window(t_62s).expect("+62s window");
        let empty = BTreeSet::new();
        let scoped_62 = scope_mid_block_psi_in_root_with_window(
            &MidBlockPsiScopeRequest {
                cgroup_root: dir.path(),
                self_cgroup: Some("/user.slice/user-1000.slice/session-812.scope"),
                self_pid,
                user_uid: Some(1000),
                host_cpu_psi: Some(8.00),
                host_io_psi: Some(2.50),
                recent_sut_parent_cgroups: &parents_62,
                external_userland_cgroups: &empty,
                own_sut_cgroups: &empty,
                own_container_ids: &empty,
                completed_sut_scopes: &completed_62,
                prev_snapshot: Some((&base_62.1, base_62.2)),
            },
            Some(&window_62),
        );
        for unpop in [&warm_dir, &cold_dir] {
            let snap = &scoped_62.snapshot;
            assert!(
                !snap.own_sut_cpu_totals_usec.contains_key(unpop)
                    && !snap.own_sut_io_totals_usec.contains_key(unpop)
                    && !snap.cpu_totals_usec.contains_key(unpop)
                    && snap.skipped_children.contains(unpop)
            );
        }
        assert!((scoped_62.cpu_psi_some_avg10.expect("ext cpu") - 8.0).abs() < 1e-6);
        assert!((scoped_62.io_psi_some_avg10.expect("ext io") - 2.5).abs() < 1e-6);

        // No repeated 60s re-insertion via record_disappeared_own_suts.
        state.push_checkpoint_snapshot(t_62s, scoped_62.snapshot);
        state.record_disappeared_own_suts(
            t_62s + Duration::from_secs(3),
            dir.path(),
            &BTreeSet::new(),
            read_cgroup_psi_totals,
        );
        assert_eq!(state.completed_scopes_since(Some(t_55s)), Vec::new());
        assert_eq!(state.completed_scopes_since(Some(t_62s)), Vec::new());
    }

    #[test]
    fn mid_block_psi_still_admits_populated_own_scope_into_live_totals() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_pid = 4242u32;
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        let live_scope = app_slice.join(format!("goodfetch-bench-{self_pid}-live.scope"));
        write_psi_pair(
            &live_scope,
            "some avg10=1.00 avg60=0.50 avg300=0.10 total=100000\n",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        std::fs::write(live_scope.join("cgroup.events"), "populated 1\nfrozen 0\n")
            .expect("events");
        let parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
        let with_live =
            scope_quiet_app_slice_at(dir.path(), self_pid, &parents, 1.00, &[], None, None);
        assert_eq!(
            with_live.snapshot.own_sut_cpu_totals_usec.get(&live_scope),
            Some(&100_000)
        );
    }

    struct UnlinkedPodmanScopeFixture {
        dir: tempfile::TempDir,
        app_slice: PathBuf,
        app_slice_rel: String,
        scope_dir: PathBuf,
        parents: Vec<String>,
        self_pid: u32,
        state: MidBlockPsiState,
        t0: Instant,
    }

    impl UnlinkedPodmanScopeFixture {
        fn scope_with_and_without_window(
            &self,
            now: Instant,
            host_cpu: f64,
            host_io: f64,
            completed: &[CompletedSutScopePsi],
        ) -> (MidBlockPsiScopeResult, MidBlockPsiScopeResult) {
            let empty = BTreeSet::new();
            let base = self.state.select_baseline(now).expect("baseline");
            let window = self.state.select_window(now).expect("window");
            let req = MidBlockPsiScopeRequest {
                cgroup_root: self.dir.path(),
                self_cgroup: Some("/user.slice/user-1000.slice/session-812.scope"),
                self_pid: self.self_pid,
                user_uid: Some(1000),
                host_cpu_psi: Some(host_cpu),
                host_io_psi: Some(host_io),
                recent_sut_parent_cgroups: &self.parents,
                external_userland_cgroups: &empty,
                own_sut_cgroups: &empty,
                own_container_ids: &empty,
                completed_sut_scopes: completed,
                prev_snapshot: Some((&base.1, base.2)),
            };
            (
                scope_mid_block_psi_in_root_with_window(&req, Some(&window)),
                scope_mid_block_psi_in_root(&req),
            )
        }

        fn record_scope_completion(
            &mut self,
            now: Instant,
            cpu_total_usec: u64,
            io_total_usec: u64,
        ) -> CompletedSutScopePsi {
            let scope = CompletedSutScopePsi {
                cgroup_dir: self.scope_dir.clone(),
                cpu_total_usec,
                io_total_usec,
            };
            self.state.record_completed_sut_scope(
                now,
                Some(self.app_slice_rel.clone()),
                Some(scope.clone()),
            );
            scope
        }

        fn push_lingering_reset_checkpoint(
            &mut self,
            now: Instant,
            cpu_total_usec: u64,
            io_total_usec: u64,
        ) {
            write_psi_pair(
                &self.scope_dir,
                &format!("some avg10=0.00 avg60=0.00 avg300=0.00 total={cpu_total_usec}\n"),
                &format!("some avg10=0.00 avg60=0.00 avg300=0.00 total={io_total_usec}\n"),
            );
            std::fs::write(
                self.scope_dir.join("cgroup.events"),
                "populated 0\nfrozen 0\n",
            )
            .expect("events");
            let (win, _) = self.scope_with_and_without_window(now, 0.0, 0.0, &[]);
            assert_eq!(
                win.snapshot
                    .lingering_sut_cpu_totals_usec
                    .get(&self.scope_dir),
                Some(&cpu_total_usec)
            );
            assert_eq!(
                win.snapshot
                    .lingering_sut_io_totals_usec
                    .get(&self.scope_dir),
                Some(&io_total_usec)
            );
            self.state.push_checkpoint_snapshot(now, win.snapshot);
        }
    }

    fn setup_block1_podman_scope_fixture(
        self_pid: u32,
        lingering_reset_totals: Option<(u64, u64)>,
    ) -> UnlinkedPodmanScopeFixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_slice = setup_quiet_cgroup_tree(dir.path(), self_pid);
        std::fs::remove_dir_all(app_slice.join(format!(
            "goodfetch-warm-{self_pid}-1-1700000000000000000.scope"
        )))
        .expect("rm fixture warm scope");
        std::fs::remove_dir_all(app_slice.join(format!(
            "goodfetch-bench-{self_pid}-1700000001000000000.scope"
        )))
        .expect("rm fixture cold scope");

        let cid = "bd22c0d09f3a19f015ce5ec4fefc173344382b192f2544dc9afbf8364a041451";
        let scope_dir = app_slice.join(format!("libpod-{cid}.scope"));
        let app_slice_rel = "/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned();

        // Block 1: Podman scope stalls 800ms CPU + 200ms IO, exits, and unlinks before Block 2.
        let t_b1_start = Instant::now();
        let t_b1_end = t_b1_start + Duration::from_secs(2);
        let psi_800 = "some avg10=8.00 avg60=3.00 avg300=1.00 total=800000\n";
        let psi_200 = "some avg10=2.00 avg60=1.00 avg300=0.50 total=200000\n";
        write_psi_pair(&app_slice, psi_800, psi_200);
        write_psi_pair(&scope_dir, psi_800, psi_200);

        let mut state = MidBlockPsiState::default();
        state.anchor_block_start(t_b1_start, ExternalCgroupPsiSnapshot::default());
        state.record_completed_sut_scope(
            t_b1_end,
            Some(app_slice_rel.clone()),
            Some(CompletedSutScopePsi {
                cgroup_dir: scope_dir.clone(),
                cpu_total_usec: 800_000,
                io_total_usec: 200_000,
            }),
        );
        std::fs::remove_dir_all(&scope_dir).expect("unlink Block-1 libpod scope");

        let host_cpu_t0 = if let Some((reset_cpu, reset_io)) = lingering_reset_totals {
            write_psi_pair(
                &scope_dir,
                &format!("some avg10=0.00 avg60=0.00 avg300=0.00 total={reset_cpu}\n"),
                &format!("some avg10=0.00 avg60=0.00 avg300=0.00 total={reset_io}\n"),
            );
            std::fs::write(scope_dir.join("cgroup.events"), "populated 0\nfrozen 0\n")
                .expect("events");
            write_psi_pair(
                &app_slice,
                &format!(
                    "some avg10=0.00 avg60=0.00 avg300=0.00 total={}\n",
                    800_000 + reset_cpu
                ),
                &format!(
                    "some avg10=0.00 avg60=0.00 avg300=0.00 total={}\n",
                    200_000 + reset_io
                ),
            );
            0.00
        } else {
            8.00
        };

        let t0 = t_b1_end + Duration::from_secs(1);
        let parents = state.prune_and_list_parents(t0);
        let b2_t0 = scope_quiet_app_slice_at(
            dir.path(),
            self_pid,
            &parents,
            host_cpu_t0,
            &[],
            None,
            state.select_window(t0).as_ref(),
        );
        if let Some((reset_cpu, reset_io)) = lingering_reset_totals {
            assert_eq!(
                b2_t0.snapshot.lingering_sut_cpu_totals_usec.get(&scope_dir),
                Some(&reset_cpu)
            );
            assert_eq!(
                b2_t0.snapshot.lingering_sut_io_totals_usec.get(&scope_dir),
                Some(&reset_io)
            );
        } else {
            assert_eq!(b2_t0.snapshot.prev_sut_cpu_total(&scope_dir), 0);
            assert_eq!(b2_t0.snapshot.prev_sut_io_total(&scope_dir), 0);
        }
        state.anchor_block_start(t0, b2_t0.snapshot);

        UnlinkedPodmanScopeFixture {
            dir,
            app_slice,
            app_slice_rel,
            scope_dir,
            parents,
            self_pid,
            state,
            t0,
        }
    }

    fn setup_unlinked_block1_podman_scope_fixture(self_pid: u32) -> UnlinkedPodmanScopeFixture {
        setup_block1_podman_scope_fixture(self_pid, None)
    }

    #[test]
    fn mid_block_psi_unlinked_podman_scope_recreated_smaller_preserves_block2_credit() {
        let mut fx = setup_unlinked_block1_podman_scope_fixture(4242);

        // Block 2 [t0, t1]: same `libpod-<cid>.scope` recreated with kernel PSI reset to 0,
        // stalls (300ms CPU, 100ms IO) < Block 1 (800ms, 200ms), exits, and unlinks (0 external PSI).
        let t1 = fx.t0 + Duration::from_millis(2_500);
        write_psi_pair(
            &fx.app_slice,
            "some avg10=3.00 avg60=1.50 avg300=0.50 total=1100000\n",
            "some avg10=1.00 avg60=0.50 avg300=0.20 total=300000\n",
        );
        fx.state.record_completed_sut_scope(
            t1,
            Some(fx.app_slice_rel.clone()),
            Some(CompletedSutScopePsi {
                cgroup_dir: fx.scope_dir.clone(),
                cpu_total_usec: 300_000,
                io_total_usec: 100_000,
            }),
        );
        let completed_t1 = fx.state.completed_scopes_since(Some(fx.t0));
        assert_eq!(
            completed_t1,
            vec![CompletedSutScopePsi {
                cgroup_dir: fx.scope_dir.clone(),
                cpu_total_usec: 300_000,
                io_total_usec: 100_000,
            }],
            "recreated libpod scope with smaller (300ms, 100ms) stall must receive Block-2 credit"
        );
        let (win_t1, single_t1) = fx.scope_with_and_without_window(t1, 3.00, 1.00, &completed_t1);
        assert!(win_t1.cpu_psi_some_avg10.expect("win t1 cpu").abs() < 1e-6);
        assert!(win_t1.io_psi_some_avg10.expect("win t1 io").abs() < 1e-6);
        assert!(single_t1.cpu_psi_some_avg10.expect("single t1 cpu").abs() < 1e-6);
        assert!(single_t1.io_psi_some_avg10.expect("single t1 io").abs() < 1e-6);

        // Advance checkpoint at t1 (scope unlinked at t1): in-window t0 credit stays preserved
        // while t0 remains in the ring, and a second recreate in [t1, t2] with even smaller
        // (150ms, 40ms) replaces the prior-checkpoint record rather than dropping credit.
        fx.state.push_checkpoint_snapshot(t1, win_t1.snapshot);
        assert_eq!(fx.state.completed_scopes_since(Some(fx.t0)).len(), 1);
        assert_eq!(fx.state.completed_scopes_since(Some(t1)), Vec::new());

        let t2 = t1 + Duration::from_millis(2_500);
        write_psi_pair(
            &fx.app_slice,
            "some avg10=1.50 avg60=1.00 avg300=0.40 total=1250000\n",
            "some avg10=0.40 avg60=0.30 avg300=0.10 total=340000\n",
        );
        fx.state.record_completed_sut_scope(
            t2,
            Some(fx.app_slice_rel.clone()),
            Some(CompletedSutScopePsi {
                cgroup_dir: fx.scope_dir.clone(),
                cpu_total_usec: 150_000,
                io_total_usec: 40_000,
            }),
        );
        let completed_t2 = fx.state.completed_scopes_since(Some(t1));
        assert_eq!(
            completed_t2,
            vec![CompletedSutScopePsi {
                cgroup_dir: fx.scope_dir.clone(),
                cpu_total_usec: 150_000,
                io_total_usec: 40_000,
            }]
        );
        let (win_t2, _) = fx.scope_with_and_without_window(t2, 1.50, 0.40, &completed_t2);
        assert!(win_t2.cpu_psi_some_avg10.expect("win t2 cpu").abs() < 1e-6);
        assert!(win_t2.io_psi_some_avg10.expect("win t2 io").abs() < 1e-6);
    }

    #[test]
    fn mid_block_psi_unlinked_podman_scope_asymmetric_reset_grants_zero_phantom_credit() {
        let mut fx = setup_unlinked_block1_podman_scope_fixture(4242);

        // Block 2 [t0, t1]: recreated `libpod-<cid>.scope` stalls (900ms CPU > B1, 50ms IO < B1)
        // alongside a genuine 150ms external IO burst on app.slice (total delta: +900ms CPU, +200ms IO).
        let t1 = fx.t0 + Duration::from_millis(2_500);
        write_psi_pair(
            &fx.app_slice,
            "some avg10=9.00 avg60=3.00 avg300=1.00 total=1700000\n",
            "some avg10=2.00 avg60=1.00 avg300=0.50 total=400000\n",
        );
        fx.state.record_completed_sut_scope(
            t1,
            Some(fx.app_slice_rel.clone()),
            Some(CompletedSutScopePsi {
                cgroup_dir: fx.scope_dir.clone(),
                cpu_total_usec: 900_000,
                io_total_usec: 50_000,
            }),
        );
        let completed_t1 = fx.state.completed_scopes_since(Some(fx.t0));
        assert_eq!(
            completed_t1,
            vec![CompletedSutScopePsi {
                cgroup_dir: fx.scope_dir.clone(),
                cpu_total_usec: 900_000,
                io_total_usec: 50_000,
            }],
            "asymmetric reset (CPU>B1, IO<B1) must NOT merge stale Block-1 200ms IO via max()"
        );
        let (win_t1, single_t1) = fx.scope_with_and_without_window(t1, 9.00, 2.00, &completed_t1);
        assert!(win_t1.cpu_psi_some_avg10.expect("win t1 cpu").abs() < 1e-6);
        assert!(
            (win_t1.io_psi_some_avg10.expect("win t1 io") - 1.5).abs() < 1e-6,
            "150ms external IO burst must report 1.5% without phantom Block-1 IO credit, got {:?}",
            win_t1.io_psi_some_avg10
        );
        assert!(
            (single_t1.io_psi_some_avg10.expect("single t1 io") - 1.5).abs() < 1e-6,
            "single-interval 150ms external IO burst must report 1.5%, got {:?}",
            single_t1.io_psi_some_avg10
        );

        // Mid-block checkpoint t1 (scope unlinked at t1), then symmetric asymmetric reset in
        // [t1, t2]: recreated scope stalls (100ms CPU < t1, 250ms IO > t1) alongside a 400ms
        // external CPU burst on app.slice (delta: +500ms CPU, +250ms IO).
        fx.state.push_checkpoint_snapshot(t1, win_t1.snapshot);
        let t2 = t1 + Duration::from_millis(2_500);
        write_psi_pair(
            &fx.app_slice,
            "some avg10=5.00 avg60=2.00 avg300=0.80 total=2200000\n",
            "some avg10=2.50 avg60=1.20 avg300=0.50 total=650000\n",
        );
        fx.state.record_completed_sut_scope(
            t2,
            Some(fx.app_slice_rel.clone()),
            Some(CompletedSutScopePsi {
                cgroup_dir: fx.scope_dir.clone(),
                cpu_total_usec: 100_000,
                io_total_usec: 250_000,
            }),
        );
        let completed_t2 = fx.state.completed_scopes_since(Some(t1));
        assert_eq!(
            completed_t2,
            vec![CompletedSutScopePsi {
                cgroup_dir: fx.scope_dir.clone(),
                cpu_total_usec: 100_000,
                io_total_usec: 250_000,
            }],
            "mid-block asymmetric reset (CPU<t1, IO>t1) must replace rather than max() stale 900ms CPU"
        );
        let (win_t2, _) = fx.scope_with_and_without_window(t2, 5.00, 2.50, &completed_t2);
        assert!(
            (win_t2.cpu_psi_some_avg10.expect("win t2 cpu") - 4.0).abs() < 1e-6,
            "400ms external CPU burst must report 4.0% without phantom CPU credit, got {:?}",
            win_t2.cpu_psi_some_avg10
        );
        assert!(
            (win_t2.io_psi_some_avg10.expect("win t2 io") - 1.5).abs() < 1e-6,
            "windowed IO excess must remain 1.5% (150ms from [t0, t1] + 0ms from [t1, t2]), got {:?}",
            win_t2.io_psi_some_avg10
        );
    }

    fn setup_lingering_recreated_block1_podman_scope_fixture(
        self_pid: u32,
    ) -> UnlinkedPodmanScopeFixture {
        setup_block1_podman_scope_fixture(self_pid, Some((100_000, 10_000)))
    }

    #[test]
    fn mid_block_psi_lingering_recreated_scope_with_lower_totals_never_grants_phantom_credit() {
        let mut fx = setup_lingering_recreated_block1_podman_scope_fixture(4242);

        // Block 2 [t0, t1]: lingering recreated scope (100ms CPU, 10ms IO at t0) restarts and
        // finishes at (1000ms CPU, 60ms IO) -> true delta (+900ms CPU, +50ms IO), alongside a
        // genuine 140ms external IO burst (app.slice delta: +900ms CPU, +190ms IO).
        let t1 = fx.t0 + Duration::from_millis(2_500);
        write_psi_pair(
            &fx.scope_dir,
            "some avg10=9.00 avg60=3.00 avg300=1.00 total=1000000\n",
            "some avg10=0.50 avg60=0.20 avg300=0.10 total=60000\n",
        );
        write_psi_pair(
            &fx.app_slice,
            "some avg10=9.00 avg60=3.00 avg300=1.00 total=1800000\n",
            "some avg10=1.90 avg60=0.80 avg300=0.30 total=400000\n",
        );
        let expected_t1 = fx.record_scope_completion(t1, 1_000_000, 60_000);
        let completed_t1 = fx.state.completed_scopes_since(Some(fx.t0));
        assert_eq!(
            completed_t1,
            vec![expected_t1],
            "lingering recreated scope at t0 must NOT retain Block-1 200ms IO via max()"
        );
        let (win_t1, single_t1) = fx.scope_with_and_without_window(t1, 9.00, 1.90, &completed_t1);
        assert!(win_t1.cpu_psi_some_avg10.expect("win t1 cpu").abs() < 1e-6);
        assert!(
            (win_t1.io_psi_some_avg10.expect("win t1 io") - 1.4).abs() < 1e-6,
            "140ms external IO burst must report 1.4% (not 0.0% phantom credit), got {:?}",
            win_t1.io_psi_some_avg10
        );
        assert!(
            (single_t1.io_psi_some_avg10.expect("single t1 io") - 1.4).abs() < 1e-6,
            "single-interval 140ms external IO burst must report 1.4%, got {:?}",
            single_t1.io_psi_some_avg10
        );
        fx.state.push_checkpoint_snapshot(t1, win_t1.snapshot);

        // Mid-block checkpoint t1_reset (+600ms, t0 still in ring): scope unlinks and is recreated
        // with lower lingering totals (50ms CPU, 10ms IO), then restarts in [t1_reset, t2] to
        // (150ms CPU, 110ms IO) alongside a 250ms external CPU burst (app.slice +350ms CPU, +100ms IO).
        let t1_reset = t1 + Duration::from_millis(600);
        fx.push_lingering_reset_checkpoint(t1_reset, 50_000, 10_000);

        let t2 = t1_reset + Duration::from_millis(2_500);
        write_psi_pair(
            &fx.scope_dir,
            "some avg10=1.00 avg60=0.50 avg300=0.20 total=150000\n",
            "some avg10=1.00 avg60=0.50 avg300=0.20 total=110000\n",
        );
        write_psi_pair(
            &fx.app_slice,
            "some avg10=3.50 avg60=1.50 avg300=0.50 total=2150000\n",
            "some avg10=1.00 avg60=0.50 avg300=0.20 total=500000\n",
        );
        let expected_t2 = fx.record_scope_completion(t2, 150_000, 110_000);
        let completed_t2 = fx.state.completed_scopes_since(Some(t1_reset));
        assert_eq!(
            completed_t2,
            vec![expected_t2],
            "mid-block lingering reset must replace stale 1000ms CPU rather than max()-merging"
        );
        let (win_t2, _) = fx.scope_with_and_without_window(t2, 3.50, 1.00, &completed_t2);
        assert!(
            (win_t2.cpu_psi_some_avg10.expect("win t2 cpu") - 2.5).abs() < 1e-6,
            "250ms external CPU burst must report 2.5% without phantom CPU credit, got {:?}",
            win_t2.cpu_psi_some_avg10
        );
        assert!(
            (win_t2.io_psi_some_avg10.expect("win t2 io") - 1.4).abs() < 1e-6,
            "windowed IO excess must remain 1.4% (140ms from [t0, t1] + 0ms from [t1_reset, t2]), got {:?}",
            win_t2.io_psi_some_avg10
        );
    }

    #[test]
    fn mid_block_psi_lingering_recreated_scope_with_lower_totals_preserves_smaller_restart_credit()
    {
        let mut fx = setup_lingering_recreated_block1_podman_scope_fixture(4242);

        // Block 2 [t0, t1]: lingering recreated scope (100ms CPU, 10ms IO at t0) restarts and
        // finishes at (300ms CPU, 50ms IO) < Block-1 (800ms, 200ms) -> true delta (+200ms CPU,
        // +40ms IO) with zero external PSI (app.slice delta: +200ms CPU, +40ms IO).
        let t1 = fx.t0 + Duration::from_millis(2_500);
        write_psi_pair(
            &fx.scope_dir,
            "some avg10=2.00 avg60=1.00 avg300=0.50 total=300000\n",
            "some avg10=0.40 avg60=0.20 avg300=0.10 total=50000\n",
        );
        write_psi_pair(
            &fx.app_slice,
            "some avg10=2.00 avg60=1.00 avg300=0.50 total=1100000\n",
            "some avg10=0.40 avg60=0.20 avg300=0.10 total=250000\n",
        );
        let expected_t1 = fx.record_scope_completion(t1, 300_000, 50_000);
        let completed_t1 = fx.state.completed_scopes_since(Some(fx.t0));
        assert_eq!(
            completed_t1,
            vec![expected_t1],
            "smaller quiet-host restart after lingering t0 reset must receive credit (not dropped)"
        );
        let (win_t1, single_t1) = fx.scope_with_and_without_window(t1, 2.00, 0.40, &completed_t1);
        assert!(win_t1.cpu_psi_some_avg10.expect("win t1 cpu").abs() < 1e-6);
        assert!(win_t1.io_psi_some_avg10.expect("win t1 io").abs() < 1e-6);
        assert!(single_t1.cpu_psi_some_avg10.expect("single t1 cpu").abs() < 1e-6);
        assert!(single_t1.io_psi_some_avg10.expect("single t1 io").abs() < 1e-6);
        fx.state.push_checkpoint_snapshot(t1, win_t1.snapshot);

        // Mid-block checkpoint t1_reset (+600ms, t0 still in ring): scope unlinks and is recreated
        // with lower lingering totals (40ms CPU, 10ms IO), then restarts in [t1_reset, t2] and
        // finishes at (140ms CPU, 30ms IO) < (300ms, 50ms) with zero external PSI.
        let t1_reset = t1 + Duration::from_millis(600);
        fx.push_lingering_reset_checkpoint(t1_reset, 40_000, 10_000);

        let t2 = t1_reset + Duration::from_millis(2_500);
        write_psi_pair(
            &fx.scope_dir,
            "some avg10=1.00 avg60=0.50 avg300=0.20 total=140000\n",
            "some avg10=0.20 avg60=0.10 avg300=0.05 total=30000\n",
        );
        write_psi_pair(
            &fx.app_slice,
            "some avg10=1.00 avg60=0.50 avg300=0.20 total=1200000\n",
            "some avg10=0.20 avg60=0.10 avg300=0.05 total=270000\n",
        );
        let expected_t2 = fx.record_scope_completion(t2, 140_000, 30_000);
        let completed_t2 = fx.state.completed_scopes_since(Some(t1_reset));
        assert_eq!(
            completed_t2,
            vec![expected_t2],
            "mid-block smaller restart after lingering reset must refresh seq and receive credit"
        );
        let (win_t2, _) = fx.scope_with_and_without_window(t2, 1.00, 0.20, &completed_t2);
        assert!(win_t2.cpu_psi_some_avg10.expect("win t2 cpu").abs() < 1e-6);
        assert!(win_t2.io_psi_some_avg10.expect("win t2 io").abs() < 1e-6);
        fx.state.push_checkpoint_snapshot(t2, win_t2.snapshot);

        // Once the ring ages past SLIDING_RING_RETENTION and the scope lingers at lower reset
        // totals (10ms CPU, 5ms IO), pre-window eviction drops the stale (140ms, 30ms) record.
        let t3 = t2 + Duration::from_secs(13);
        fx.push_lingering_reset_checkpoint(t3, 10_000, 5_000);
        assert!(
            fx.state
                .select_window(t3)
                .expect("t3 window")
                .lingering_completed_dirs
                .is_empty(),
            "stale pre-window completion record must be evicted once lingering baseline resets lower"
        );
    }
}
