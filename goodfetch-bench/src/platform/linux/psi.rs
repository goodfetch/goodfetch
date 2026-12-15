//! Attribute pressure stalls to external work during a benchmark block.
//!
//! Size: scope discovery, sliding baselines and completion records all
//! determine which stalls count against the same CPU and I/O window.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::parse::{
    PsiSomeMetrics, effective_external_cgroup_psi_avg10, is_own_goodfetch_scope_path,
    is_own_goodfetch_scope_segment, is_same_or_descendant_cgroup, parse_psi_some_metrics,
    psi_delta_usec_to_pct,
};
#[cfg(target_os = "linux")]
use super::parse::{parse_cgroup_v2_path, parse_psi_some_avg10};
#[cfg(target_os = "linux")]
use super::{ProcConflictScan, read_cgroup_psi_totals, scan_proc_conflicts_and_cgroups_in_root};
use super::{
    canonical_own_sut_cgroup_root, cgroup_matches_own_container_id,
    cgroup_path_matches_own_container_id, is_cgroup_unpopulated, normalize_own_sut_cgroups,
};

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
    pub(super) fn prev_sut_cpu_total(&self, dir: &Path) -> u64 {
        self.own_sut_cpu_totals_usec
            .get(dir)
            .or_else(|| self.lingering_sut_cpu_totals_usec.get(dir))
            .or_else(|| self.cpu_totals_usec.get(dir))
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn prev_sut_io_total(&self, dir: &Path) -> u64 {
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
    /// userland processes (from [`super::scan_proc_conflicts_and_cgroups_in_root`]).
    /// If any ancestor of a SUT scope directly hosts an external userland
    /// process (e.g. a flat container in `"/"`), scoping fails closed to host PSI.
    pub external_userland_cgroups: &'a BTreeSet<String>,
    /// Relative `cgroup v2` paths of live own SUT scopes and rootless container
    /// cgroups (from [`super::ProcConflictScan::own_sut_cgroups`]).
    pub own_sut_cgroups: &'a BTreeSet<String>,
    /// Container IDs of own `goodfetch-{bench,warm}-<self_pid>` `conmon` pods
    /// (from [`super::ProcConflictScan::own_container_ids`]).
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

pub(super) fn cgroup_rel_path(cgroup_root: &Path, path: &Path) -> Option<String> {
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

pub(super) fn cgroup_path_from_rel(cgroup_root: &Path, rel: &str) -> PathBuf {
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

pub(super) fn candidate_scope_parent_dirs(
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
pub(super) fn snapshot_external_cgroups_with_lingering(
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

pub(super) fn lookup_prev_external_total(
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
    pub(super) lingering_completed_dirs: Vec<PathBuf>,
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
pub(super) const SLIDING_RING_MAX_LEN: usize = 64;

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

#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench is a standalone synchronous benchmark harness without a loom sync wrapper (STYLE.md)"
)]
pub(super) type MidBlockPsiStateLock = Arc<std::sync::Mutex<MidBlockPsiState>>;

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
pub(super) fn record_sut_scope_completion(
    state_lock: &MidBlockPsiStateLock,
    cgroup_dir: Option<&Path>,
    use_systemd_scope: bool,
    cpu_total_usec: u64,
    io_total_usec: u64,
) {
    let cgroup_root = Path::new("/sys/fs/cgroup");
    let parent_rel = cgroup_dir
        .and_then(Path::parent)
        .and_then(|parent| cgroup_rel_path(cgroup_root, parent))
        .or_else(|| {
            if !use_systemd_scope {
                return None;
            }
            let uid = read_self_effective_uid()?;
            let rel = format!("/user.slice/user-{uid}.slice/user@{uid}.service/app.slice");
            cgroup_path_from_rel(cgroup_root, &rel)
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

#[cfg(target_os = "linux")]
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

    let (recent_sut_parents, lingering_completed_rels, window, prev_baseline, completed_sut_scopes) =
        psi_state.lock().map_or_else(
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
        latched = state.apply_latched_peaks(scoped.cpu_psi_some_avg10, scoped.io_psi_some_avg10);
        if push_as_checkpoint {
            state.push_checkpoint_snapshot(now, scoped.snapshot);
        } else {
            state.push_sliding_snapshot(now, scoped.snapshot);
        }
    }
    latched
}

#[cfg(target_os = "linux")]
pub(super) fn refresh_sliding_psi_snapshot(psi_state: &MidBlockPsiStateLock) {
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

#[cfg(target_os = "linux")]
pub(super) fn refresh_checkpoint_psi_snapshot(psi_state: &MidBlockPsiStateLock) {
    let self_pid = std::process::id();
    let proc_scan = scan_proc_conflicts_and_cgroups_in_root(Path::new("/proc"), self_pid);
    let now = Instant::now();
    let _ = evaluate_and_latch_scoped_psi(psi_state, self_pid, &proc_scan, now, true);
}

#[cfg(target_os = "linux")]
pub(super) fn read_linux_cpu_and_io_psi(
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
