//! Linux delegated cgroup v2 resource limits for Plugin instances (ADR 0033,
//! issue 3960).
//!
//! When the engine runs inside a delegated cgroup v2, each process Plugin
//! instance gets a child cgroup of its own with `memory.max`,
//! `memory.swap.max = 0`, `memory.oom.group = 1`, and `pids.max` set from its
//! approved manifest's limits. Detection honours an explicit Operator policy
//! path (`plugin.delegated_cgroup`) first, falling back to automatic
//! `trusted.delegate` / `user.delegate` xattr detection on the engine's own
//! cgroup (or its non-unit parent for `DelegateSubgroup=` / `engine` layouts).
//!
//! Every directory and control-file operation pins an `O_DIRECTORY | O_NOFOLLOW
//! | O_CLOEXEC` descriptor verified via `fstatfs(CGROUP2_SUPER_MAGIC)` and uses
//! `*at` syscalls so symlinks and TOCTOU path retargeting cannot escape
//! `cgroup2`.
//!
//! Joining happens inside the Plugin launcher *after* confinement through a
//! pre-opened `cgroup.procs` descriptor closed before `exec`, so Landlock and
//! mount namespaces never block joining and no waiting namespace parent or
//! proxy relay child is charged against the Plugin's limits.
//!
//! Size: one concern, Linux delegated cgroup v2 detection, dirfd-pinned
//! preparation, per-instance limit management, and stale-cgroup reaping
//! together with its unit tests.
#![expect(
    clippy::disallowed_methods,
    reason = "cgroup v2 control-file I/O runs synchronously in the launcher or under the engine's blocking policy (ADR 0033)"
)]

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_protocol::plugin::Limits;

use crate::sync::{AtomicU64, Mutex};

/// Linux `CGROUP2_SUPER_MAGIC` (`linux/magic.h`).
const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;

/// Directory name prefix for per-instance Plugin cgroups under a delegated
/// root: `goodfetch-plugin-<engine_pid>-<seq>`.
const INSTANCE_PREFIX: &str = "goodfetch-plugin-";

/// Leaf cgroup created when the engine sits directly in the delegated root and
/// must vacate it to satisfy cgroup v2's no-internal-process rule before
/// enabling `cgroup.subtree_control`.
const ENGINE_LEAF: &str = "engine";

/// Controllers required in `cgroup.controllers` and `cgroup.subtree_control`.
const REQUIRED_CONTROLLERS: [&str; 2] = ["memory", "pids"];

/// Extended attributes set by systemd (or an operator) on a delegated cgroup.
const DELEGATE_XATTRS: [&CStr; 2] = [c"trusted.delegate", c"user.delegate"];

/// Maximum xattr size read when handling `ERANGE` from `fgetxattr`.
const MAX_DELEGATE_XATTR_LEN: usize = 4096;

/// Systemd unit directory suffixes; a child directory with one of these names
/// is its own systemd unit rather than a subgroup of its parent's delegation.
const SYSTEMD_UNIT_SUFFIXES: [&str; 11] = [
    ".slice",
    ".scope",
    ".service",
    ".mount",
    ".socket",
    ".swap",
    ".target",
    ".automount",
    ".device",
    ".path",
    ".timer",
];

/// Bounded retries when `rmdir` sees `EBUSY` while the kernel finishes reaping
/// a `SIGKILL`ed or OOM-killed task in an instance cgroup.
const REMOVE_RETRY_ATTEMPTS: usize = 50;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Maximum `mkdirat` attempts when advancing `INSTANCE_SEQ` past an
/// `AlreadyExists` collision (for example after OS PID reuse).
const CREATE_INSTANCE_ATTEMPTS: usize = 1024;

/// Serializes first-time subtree-controller preparation across concurrent
/// Plugin starts in the same engine process.
static PREPARE_LOCK: Mutex<()> = Mutex::new(());

/// Per-process monotonic sequence number for unique instance cgroup names.
static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Why a delegated cgroup v2 cannot be detected, prepared, or used for an
/// instance.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum CgroupError {
    /// Explicit `plugin.delegated_cgroup` is relative, traverses with `..`,
    /// contains NUL or symlinks, or does not name an existing directory.
    #[error("`{}` is not a valid delegated cgroup v2 path", .0.display())]
    InvalidPath(PathBuf),
    /// `self/mountinfo` lists no `cgroup2` mount.
    #[error("no cgroup v2 mount is listed in mountinfo")]
    NoCgroup2Mount,
    /// The resolved path does not reside on a `cgroup2` filesystem.
    #[error("`{}` is not on a cgroup v2 filesystem", .0.display())]
    NotCgroup2(PathBuf),
    /// The current effective UID cannot create child cgroups under `root` or
    /// migrate processes across the lowest common ancestor's `cgroup.procs`.
    #[error("delegated cgroup `{}` is not writable for delegation: {reason}", path.display())]
    PermissionDenied { path: PathBuf, reason: String },
    /// The delegated cgroup lacks `memory` and/or `pids` in
    /// `cgroup.controllers` or `cgroup.subtree_control`.
    #[error("delegated cgroup `{}` lacks required controllers ({missing})", root.display())]
    MissingControllers { root: PathBuf, missing: String },
    /// Another process occupies the delegated root directly, so the engine
    /// cannot migrate it to satisfy cgroup v2's no-internal-process rule.
    #[error(
        "delegated cgroup `{}` holds other processes ({other_pids:?}), so subtree controllers cannot be enabled",
        root.display()
    )]
    Busy { root: PathBuf, other_pids: Vec<u32> },
    /// The preparation lock was interrupted by an earlier panic (ADR 0148).
    #[error("the delegated cgroup preparation lock was interrupted by a panic")]
    LockInterrupted,
    /// A cgroup control-file or directory I/O operation failed.
    #[error("cgroup operation at `{}` failed: {error}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        error: io::Error,
    },
}

/// A prepared delegated cgroup v2 root under which the engine creates one
/// child cgroup per running Plugin instance.
#[derive(Clone, Debug)]
pub struct DelegatedCgroup {
    root: PathBuf,
    dir_fd: Arc<OwnedFd>,
    #[cfg(test)]
    fake_fs: bool,
}

impl DelegatedCgroup {
    /// The mounted directory path of this delegated cgroup root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[cfg(test)]
    fn is_fake_fs(&self) -> bool {
        self.fake_fs
    }

    #[cfg(not(test))]
    #[expect(
        clippy::unused_self,
        reason = "mirrors test-only fake_fs predicate so production never carries a fake-fs flag"
    )]
    const fn is_fake_fs(&self) -> bool {
        false
    }

    /// Creates a child cgroup for one Plugin instance and writes its
    /// manifest's `memory.max`, `memory.swap.max = 0`, `memory.oom.group = 1`,
    /// and `pids.max` limits.
    ///
    /// # Errors
    ///
    /// When the child cgroup cannot be created or a required limit cannot be
    /// applied. On failure, any partially created directory is removed before
    /// returning.
    pub fn create_instance(&self, limits: &Limits) -> Result<InstanceCgroup, CgroupError> {
        let fake_fs = self.is_fake_fs();
        let pid = std::process::id();
        let mut created = None;
        for attempt in 0..CREATE_INSTANCE_ATTEMPTS {
            let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("{INSTANCE_PREFIX}{pid}-{seq}");
            let c_name =
                CString::new(name.as_str()).expect("invariant: instance cgroup name has no NUL");
            match mkdirat_dir(self.dir_fd.as_raw_fd(), &c_name) {
                Ok(()) => {
                    created = Some((name, c_name));
                    break;
                }
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && attempt + 1 < CREATE_INSTANCE_ATTEMPTS => {}
                Err(error) => {
                    return Err(CgroupError::Io {
                        path: self.root.join(&name),
                        error,
                    });
                }
            }
        }
        let (name, c_name) = created.ok_or_else(|| CgroupError::Io {
            path: self.root.clone(),
            error: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "exhausted instance cgroup sequence attempts",
            ),
        })?;
        let path = self.root.join(&name);
        let inst_fd = match open_dir_at_nofollow(self.dir_fd.as_raw_fd(), &c_name) {
            Ok(fd) => fd,
            Err(error) => {
                let _ = unlinkat_dir(self.dir_fd.as_raw_fd(), &c_name);
                return Err(CgroupError::Io { path, error });
            }
        };
        if !fake_fs && !is_fd_on_cgroup2(inst_fd.as_raw_fd()).unwrap_or(false) {
            let _ = unlinkat_dir(self.dir_fd.as_raw_fd(), &c_name);
            return Err(CgroupError::NotCgroup2(path));
        }

        // Wrap immediately so any error below removes the directory on drop.
        let instance = InstanceCgroup {
            parent_fd: Arc::clone(&self.dir_fd),
            name: c_name,
            path: path.clone(),
            dir_fd: Arc::new(inst_fd),
            removed: false,
            #[cfg(test)]
            fake_fs,
        };
        let dir_fd = instance.dir_fd.as_raw_fd();
        write_required_control_at(
            dir_fd,
            &path,
            c"memory.max",
            &limits.memory.to_string(),
            fake_fs,
        )?;
        write_optional_control_at(dir_fd, &path, c"memory.swap.max", "0", fake_fs)?;
        write_optional_control_at(dir_fd, &path, c"memory.oom.group", "1", fake_fs)?;
        let pids_max = limits.processes.max(1);
        write_required_control_at(dir_fd, &path, c"pids.max", &pids_max.to_string(), fake_fs)?;
        Ok(instance)
    }
}

/// A cheap clonable handle to an [`InstanceCgroup`]'s pinned directory
/// descriptor, allowing async callers to offload `oom_killed()` and
/// `kill_all()` onto a blocking thread pool without blocking Tokio workers.
#[derive(Clone, Debug)]
pub struct InstanceCgroupHandle {
    dir_fd: Arc<OwnedFd>,
}

impl InstanceCgroupHandle {
    /// Whether the kernel recorded an OOM kill inside this instance cgroup
    /// (`memory.events` `oom_kill > 0` or `oom_group_kill > 0`).
    #[must_use]
    pub fn oom_killed(&self) -> bool {
        let Ok(text) = read_file_at(self.dir_fd.as_raw_fd(), c"memory.events") else {
            return false;
        };
        read_event_count(&text, "oom_kill") > 0 || read_event_count(&text, "oom_group_kill") > 0
    }

    /// Kills every remaining task in this instance cgroup via `cgroup.kill`.
    pub fn kill_all(&self) {
        let _ = write_file_at(self.dir_fd.as_raw_fd(), c"cgroup.kill", b"1", false);
    }
}

/// One Plugin instance's dedicated cgroup v2 directory, removed when stopped
/// or dropped.
#[derive(Debug)]
pub struct InstanceCgroup {
    parent_fd: Arc<OwnedFd>,
    name: CString,
    path: PathBuf,
    dir_fd: Arc<OwnedFd>,
    removed: bool,
    #[cfg(test)]
    fake_fs: bool,
}

impl InstanceCgroup {
    /// The mounted directory path of this instance cgroup.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A lightweight handle for offloading `oom_killed()` / `kill_all()` onto
    /// a blocking worker thread.
    #[must_use]
    pub fn handle(&self) -> InstanceCgroupHandle {
        InstanceCgroupHandle {
            dir_fd: Arc::clone(&self.dir_fd),
        }
    }

    /// Whether the kernel recorded an OOM kill inside this instance cgroup
    /// (`memory.events` `oom_kill > 0` or `oom_group_kill > 0`).
    #[must_use]
    pub fn oom_killed(&self) -> bool {
        self.handle().oom_killed()
    }

    /// Count of `pids.max` rejections recorded in `pids.events` (`max`).
    #[must_use]
    pub fn pids_max_events(&self) -> u64 {
        let Ok(text) = read_file_at(self.dir_fd.as_raw_fd(), c"pids.events") else {
            return 0;
        };
        read_event_count(&text, "max")
    }

    /// Kills every remaining task in this instance cgroup via `cgroup.kill`.
    pub fn kill_all(&self) {
        self.handle().kill_all();
    }

    /// Kills any remaining tasks and removes this instance cgroup directory
    /// with bounded `EBUSY` retries. Call only on a blocking thread.
    ///
    /// # Errors
    ///
    /// When the cgroup directory cannot be removed after bounded retries.
    pub fn remove(mut self) -> io::Result<()> {
        self.remove_with_retries()
    }

    fn remove_once(&mut self) -> io::Result<()> {
        if self.removed {
            return Ok(());
        }
        self.kill_all();
        #[cfg(test)]
        if self.fake_fs {
            clear_fake_dir_entries(self.dir_fd.as_raw_fd());
        }
        match unlinkat_dir(self.parent_fd.as_raw_fd(), &self.name) {
            Ok(()) => {
                self.removed = true;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.removed = true;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn remove_with_retries(&mut self) -> io::Result<()> {
        if self.removed {
            return Ok(());
        }
        let mut last_error = None;
        for attempt in 0..REMOVE_RETRY_ATTEMPTS {
            match self.remove_once() {
                Ok(()) => return Ok(()),
                Err(error) if error.raw_os_error() == Some(libc::EBUSY) => {
                    last_error = Some(error);
                    if attempt + 1 < REMOVE_RETRY_ATTEMPTS {
                        std::thread::sleep(REMOVE_RETRY_DELAY);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error.unwrap_or_else(|| io::Error::other("instance cgroup remained busy")))
    }
}

impl Drop for InstanceCgroup {
    fn drop(&mut self) {
        // Non-sleeping best-effort cleanup so accidental drops on an async
        // worker never sleep; any transient EBUSY is reaped by `sweep_stale_in`.
        let _ = self.remove_once();
    }
}

/// A pre-opened handle to an instance cgroup's `cgroup.procs`, opened before
/// confinement and written after confinement so the Plugin joins its cgroup
/// without retaining any file descriptor across `exec`.
pub struct CgroupJoin(File);

impl CgroupJoin {
    /// Raw file descriptor of the pre-opened `cgroup.procs`, used to close it
    /// in forked helper processes (`namespaces::relay`, `relay::run_relay_child`).
    pub(crate) fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    /// Moves the calling process into the instance cgroup by writing `"0"` to
    /// `cgroup.procs` and closes the descriptor immediately.
    ///
    /// # Errors
    ///
    /// When the kernel refuses the write.
    pub fn join_self(mut self) -> io::Result<()> {
        self.0.write_all(b"0")?;
        drop(self.0);
        Ok(())
    }
}

/// Detects a delegated cgroup v2 root on the live host (`/proc`).
///
/// # Errors
///
/// When `explicit` is set and invalid or unusable.
pub fn detect(explicit: Option<&Path>) -> Result<Option<PathBuf>, CgroupError> {
    detect_with(Path::new("/proc"), explicit, true).map(|found| found.map(|d| d.root))
}

/// Detects and prepares a delegated cgroup v2 root on the live host (`/proc`).
///
/// # Errors
///
/// When a delegated root is present or explicitly configured but cannot be
/// prepared with `memory` and `pids` subtree controllers or is not writable
/// for delegation.
pub fn prepare(explicit: Option<&Path>) -> Result<Option<DelegatedCgroup>, CgroupError> {
    prepare_with(Path::new("/proc"), explicit, true)
}

#[cfg(test)]
pub(super) fn detect_in_fake(
    proc_root: &Path,
    explicit: Option<&Path>,
) -> Result<Option<PathBuf>, CgroupError> {
    detect_with(proc_root, explicit, false).map(|found| found.map(|d| d.root))
}

#[cfg(test)]
pub(super) fn prepare_in_fake(
    proc_root: &Path,
    explicit: Option<&Path>,
) -> Result<Option<DelegatedCgroup>, CgroupError> {
    prepare_with(proc_root, explicit, false)
}

fn prepare_with(
    proc_root: &Path,
    explicit: Option<&Path>,
    verify_magic: bool,
) -> Result<Option<DelegatedCgroup>, CgroupError> {
    let _guard = PREPARE_LOCK
        .lock_if_live()
        .ok_or(CgroupError::LockInterrupted)?;
    let Some(detected) = detect_with(proc_root, explicit, verify_magic)? else {
        return Ok(None);
    };
    verify_delegation_permissions(
        proc_root,
        &detected.mount,
        &detected.root,
        &detected.dir_fd,
        verify_magic,
    )?;
    ensure_controllers(&detected.root, &detected.dir_fd, verify_magic)?;
    sweep_stale_dirfd(&detected.dir_fd);
    Ok(Some(DelegatedCgroup {
        root: detected.root,
        dir_fd: Arc::new(detected.dir_fd),
        #[cfg(test)]
        fake_fs: !verify_magic,
    }))
}

/// Removes stale `goodfetch-plugin-<dead_pid>-*` child directories under
/// `root` whose owning engine process no longer exists. Verifies `root`
/// resides on `cgroup2` via `O_NOFOLLOW` + `fstatfs` before touching anything,
/// and retries `rmdir` on `EBUSY` after `cgroup.kill`.
pub fn sweep_stale_in(root: &Path) {
    if !is_safe_absolute_path(root) {
        return;
    }
    let Ok(root_fd) = open_dir_nofollow_from_root(root) else {
        return;
    };
    if !is_fd_on_cgroup2(root_fd.as_raw_fd()).unwrap_or(false) {
        return;
    }
    sweep_stale_dirfd(&root_fd);
}

fn sweep_stale_dirfd(root_fd: &OwnedFd) {
    let names = list_stale_instance_names(root_fd);
    for c_name in names {
        for attempt in 0..REMOVE_RETRY_ATTEMPTS {
            match open_dir_at_nofollow(root_fd.as_raw_fd(), &c_name) {
                Ok(child_fd) => {
                    let _ = write_file_at(child_fd.as_raw_fd(), c"cgroup.kill", b"1", false);
                    drop(child_fd);
                }
                Err(error) => {
                    if error.kind() == io::ErrorKind::NotFound
                        || matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
                    {
                        break;
                    }
                    // Other open errors still let `unlinkat_dir` remove an
                    // already-empty stale directory.
                }
            }
            match unlinkat_dir(root_fd.as_raw_fd(), &c_name) {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error)
                    if error.raw_os_error() == Some(libc::EBUSY)
                        && attempt + 1 < REMOVE_RETRY_ATTEMPTS =>
                {
                    std::thread::sleep(REMOVE_RETRY_DELAY);
                }
                Err(_) => break,
            }
        }
    }
}

/// Validates `dir` without following symlinks, verifies it resides on
/// `cgroup2`, and opens its `cgroup.procs` via `openat(..., O_NOFOLLOW)`
/// before confinement.
///
/// # Errors
///
/// When `dir` is invalid, contains a symlink, cannot be opened, or is not on
/// `cgroup2`.
pub fn open_for_join(dir: &Path) -> io::Result<CgroupJoin> {
    if !is_safe_absolute_path(dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid instance cgroup path `{}`", dir.display()),
        ));
    }
    let dir_fd = open_dir_nofollow_from_root(dir)?;
    if !is_fd_on_cgroup2(dir_fd.as_raw_fd())? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not on a cgroup v2 filesystem", dir.display()),
        ));
    }
    let procs_fd = open_file_at(
        dir_fd.as_raw_fd(),
        c"cgroup.procs",
        libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )?;
    if !is_fd_on_cgroup2(procs_fd.as_raw_fd())? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "`{}` is not on a cgroup v2 filesystem",
                dir.join("cgroup.procs").display()
            ),
        ));
    }
    Ok(CgroupJoin(File::from(procs_fd)))
}

struct DetectedRoot {
    root: PathBuf,
    dir_fd: OwnedFd,
    mount: Cgroup2Mount,
}

fn detect_with(
    proc_root: &Path,
    explicit: Option<&Path>,
    verify_magic: bool,
) -> Result<Option<DetectedRoot>, CgroupError> {
    let mounts = find_cgroup2_mounts(proc_root);
    if let Some(path) = explicit {
        if !is_safe_absolute_path(path) {
            return Err(CgroupError::InvalidPath(path.to_path_buf()));
        }
        if mounts.is_empty() {
            return Err(CgroupError::NoCgroup2Mount);
        }
        return resolve_explicit_path(&mounts, path, verify_magic).map(Some);
    }
    if mounts.is_empty() {
        return Ok(None);
    }
    let Ok(cgroups) = std::fs::read_to_string(proc_root.join("self/cgroup")) else {
        return Ok(None);
    };
    let Some(hierarchy_path) = cgroups.lines().find_map(|line| line.strip_prefix("0::")) else {
        return Ok(None);
    };

    // Prefer mounts whose `mount.root` explicitly covers `hierarchy_path`,
    // then fall back to namespace-relative mounts.
    let mut ordered: Vec<&Cgroup2Mount> = mounts
        .iter()
        .filter(|mount| mount.explicit_relative(hierarchy_path).is_some())
        .collect();
    for mount in &mounts {
        if mount.explicit_relative(hierarchy_path).is_none() {
            ordered.push(mount);
        }
    }

    for mount in ordered {
        let rel = mount.relative_of_self(hierarchy_path);
        let self_dir = join_clean(&mount.point, &rel);
        let Ok(self_fd) = open_dir_under_mount(mount, &rel, verify_magic) else {
            continue;
        };
        if verify_magic && !is_fd_on_cgroup2(self_fd.as_raw_fd()).unwrap_or(false) {
            continue;
        }
        let self_name = self_dir.file_name().and_then(|n| n.to_str());
        if !is_systemd_user_manager(self_name) && has_delegate_xattr(&self_fd) {
            return Ok(Some(DetectedRoot {
                root: self_dir,
                dir_fd: self_fd,
                mount: mount.clone(),
            }));
        }
        let Some(parent_rel) = rel.parent() else {
            continue;
        };
        let parent = join_clean(&mount.point, parent_rel);
        if parent == self_dir
            || !parent.starts_with(&mount.point)
            || is_systemd_unit_name(self_name)
            || is_systemd_user_manager(parent.file_name().and_then(|n| n.to_str()))
        {
            continue;
        }
        let Ok(parent_fd) = open_dir_under_mount(mount, parent_rel, verify_magic) else {
            continue;
        };
        if verify_magic && !is_fd_on_cgroup2(parent_fd.as_raw_fd()).unwrap_or(false) {
            continue;
        }
        if has_delegate_xattr(&parent_fd) {
            return Ok(Some(DetectedRoot {
                root: parent,
                dir_fd: parent_fd,
                mount: mount.clone(),
            }));
        }
    }
    Ok(None)
}

fn resolve_explicit_path(
    mounts: &[Cgroup2Mount],
    path: &Path,
    verify_magic: bool,
) -> Result<DetectedRoot, CgroupError> {
    // 1. Mounted filesystem path under one of the `cgroup2` mounts (pick the
    // longest matching mount point).
    let mut matching_mounts: Vec<&Cgroup2Mount> = mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .collect();
    matching_mounts.sort_by(|a, b| b.point.as_os_str().len().cmp(&a.point.as_os_str().len()));
    for mount in matching_mounts {
        let Ok(rel) = path.strip_prefix(&mount.point) else {
            continue;
        };
        match open_dir_under_mount(mount, rel, verify_magic) {
            Ok(dir_fd) => {
                let candidate = join_clean(&mount.point, rel);
                if verify_magic && !is_fd_on_cgroup2(dir_fd.as_raw_fd()).unwrap_or(false) {
                    return Err(CgroupError::NotCgroup2(candidate));
                }
                return Ok(DetectedRoot {
                    root: candidate,
                    dir_fd,
                    mount: mount.clone(),
                });
            }
            Err(error) if is_invalid_path_error(&error) => {
                return Err(CgroupError::InvalidPath(path.to_path_buf()));
            }
            Err(error) => {
                return Err(CgroupError::Io {
                    path: path.to_path_buf(),
                    error,
                });
            }
        }
    }

    // 2. Cgroup hierarchy path mapped strictly through each `cgroup2` mount
    // (never falling back to `mount.point` when `mount.root != "/"`).
    let path_str = path.to_string_lossy();
    for mount in mounts {
        let Some(rel) = mount.explicit_relative(&path_str) else {
            continue;
        };
        match open_dir_under_mount(mount, &rel, verify_magic) {
            Ok(dir_fd) => {
                let candidate = join_clean(&mount.point, &rel);
                if verify_magic && !is_fd_on_cgroup2(dir_fd.as_raw_fd()).unwrap_or(false) {
                    return Err(CgroupError::NotCgroup2(candidate));
                }
                return Ok(DetectedRoot {
                    root: candidate,
                    dir_fd,
                    mount: mount.clone(),
                });
            }
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(CgroupError::InvalidPath(path.to_path_buf()));
            }
            Err(_) => continue,
        }
    }

    // 3. Path lies outside every `cgroup2` mount: reject symlinks as
    // `InvalidPath`, and report real non-cgroup2 directories as `NotCgroup2`.
    if verify_magic {
        match open_dir_nofollow_from_root(path) {
            Ok(fd) => {
                if !is_fd_on_cgroup2(fd.as_raw_fd()).unwrap_or(false) {
                    return Err(CgroupError::NotCgroup2(path.to_path_buf()));
                }
            }
            Err(_) => return Err(CgroupError::InvalidPath(path.to_path_buf())),
        }
    }
    Err(CgroupError::InvalidPath(path.to_path_buf()))
}

fn verify_delegation_permissions(
    proc_root: &Path,
    mount: &Cgroup2Mount,
    root: &Path,
    root_fd: &OwnedFd,
    verify_magic: bool,
) -> Result<(), CgroupError> {
    if let Err(error) = faccessat_eaccess(root_fd.as_raw_fd(), c".", libc::W_OK | libc::X_OK) {
        return Err(CgroupError::PermissionDenied {
            path: root.to_path_buf(),
            reason: format!("directory is not writable by current user: {error}"),
        });
    }
    if let Err(error) = faccessat_eaccess(root_fd.as_raw_fd(), c"cgroup.procs", libc::W_OK) {
        return Err(CgroupError::PermissionDenied {
            path: root.join("cgroup.procs"),
            reason: format!("cgroup.procs is not writable by current user: {error}"),
        });
    }
    // Unprivileged migration from `self/cgroup` into `<root>/<instance>` also
    // requires write permission on the lowest common ancestor's `cgroup.procs`
    // (Linux Documentation/admin-guide/cgroup-v2.rst).
    if current_euid() == 0 {
        return Ok(());
    }
    let Ok(cgroups) = std::fs::read_to_string(proc_root.join("self/cgroup")) else {
        return Ok(());
    };
    let Some(hierarchy_path) = cgroups.lines().find_map(|line| line.strip_prefix("0::")) else {
        return Ok(());
    };
    let self_rel = mount.relative_of_self(hierarchy_path);
    let root_rel = root
        .strip_prefix(&mount.point)
        .unwrap_or_else(|_| Path::new(""));
    let lca_rel = common_relative_prefix(&self_rel, root_rel);
    let lca_path = join_clean(&mount.point, &lca_rel);
    if lca_path == root {
        return Ok(());
    }
    let lca_fd = open_dir_under_mount(mount, &lca_rel, verify_magic).map_err(|error| {
        CgroupError::PermissionDenied {
            path: lca_path.clone(),
            reason: format!("cannot open lowest common ancestor cgroup: {error}"),
        }
    })?;
    if verify_magic && !is_fd_on_cgroup2(lca_fd.as_raw_fd()).unwrap_or(false) {
        return Err(CgroupError::NotCgroup2(lca_path));
    }
    if let Err(error) = faccessat_eaccess(lca_fd.as_raw_fd(), c"cgroup.procs", libc::W_OK) {
        return Err(CgroupError::PermissionDenied {
            path: lca_path.join("cgroup.procs"),
            reason: format!(
                "lowest common ancestor cgroup.procs is not writable for process migration: {error}"
            ),
        });
    }
    Ok(())
}

fn ensure_controllers(
    root: &Path,
    root_fd: &OwnedFd,
    verify_magic: bool,
) -> Result<(), CgroupError> {
    let fake_fs = !verify_magic;
    let controllers_path = root.join("cgroup.controllers");
    let available_text =
        read_file_at(root_fd.as_raw_fd(), c"cgroup.controllers").map_err(|error| {
            CgroupError::Io {
                path: controllers_path,
                error,
            }
        })?;
    let available: Vec<&str> = available_text.split_whitespace().collect();
    let missing_available: Vec<&str> = REQUIRED_CONTROLLERS
        .iter()
        .copied()
        .filter(|controller| !available.contains(controller))
        .collect();
    if !missing_available.is_empty() {
        return Err(CgroupError::MissingControllers {
            root: root.to_path_buf(),
            missing: missing_available.join(", "),
        });
    }

    let subtree_path = root.join("cgroup.subtree_control");
    let subtree_text =
        read_file_at(root_fd.as_raw_fd(), c"cgroup.subtree_control").map_err(|error| {
            CgroupError::Io {
                path: subtree_path.clone(),
                error,
            }
        })?;
    let enabled: Vec<&str> = subtree_text.split_whitespace().collect();
    let to_enable: Vec<&str> = REQUIRED_CONTROLLERS
        .iter()
        .copied()
        .filter(|controller| !enabled.contains(controller))
        .collect();
    if to_enable.is_empty() {
        return Ok(());
    }

    // Satisfy cgroup v2's no-internal-process rule before enabling subtree
    // controllers: move only the engine itself into `<root>/engine`, and
    // refuse rather than moving foreign processes.
    if let Ok(procs_text) = read_file_at(root_fd.as_raw_fd(), c"cgroup.procs") {
        let my_pid = std::process::id();
        let mut has_self = false;
        let mut other_pids = Vec::new();
        for line in procs_text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(pid) = trimmed.parse::<u32>() {
                if pid == my_pid {
                    has_self = true;
                } else {
                    other_pids.push(pid);
                }
            }
        }
        if !other_pids.is_empty() {
            return Err(CgroupError::Busy {
                root: root.to_path_buf(),
                other_pids,
            });
        }
        if has_self {
            let engine_name = CString::new(ENGINE_LEAF).expect("invariant: ENGINE_LEAF has no NUL");
            let engine_dir = root.join(ENGINE_LEAF);
            match mkdirat_dir(root_fd.as_raw_fd(), &engine_name) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(CgroupError::Io {
                        path: engine_dir,
                        error,
                    });
                }
            }
            let engine_fd =
                open_dir_at_nofollow(root_fd.as_raw_fd(), &engine_name).map_err(|error| {
                    CgroupError::Io {
                        path: engine_dir.clone(),
                        error,
                    }
                })?;
            if verify_magic && !is_fd_on_cgroup2(engine_fd.as_raw_fd()).unwrap_or(false) {
                return Err(CgroupError::NotCgroup2(engine_dir));
            }
            write_required_control_at(
                engine_fd.as_raw_fd(),
                &engine_dir,
                c"cgroup.procs",
                "0\n",
                fake_fs,
            )?;
        }
    }

    let enable_spec = to_enable
        .iter()
        .map(|controller| format!("+{controller}"))
        .collect::<Vec<_>>()
        .join(" ");
    write_required_control_at(
        root_fd.as_raw_fd(),
        root,
        c"cgroup.subtree_control",
        &enable_spec,
        fake_fs,
    )?;

    if verify_magic {
        let after =
            read_file_at(root_fd.as_raw_fd(), c"cgroup.subtree_control").map_err(|error| {
                CgroupError::Io {
                    path: subtree_path,
                    error,
                }
            })?;
        let now_enabled: Vec<&str> = after.split_whitespace().collect();
        let still_missing: Vec<&str> = REQUIRED_CONTROLLERS
            .iter()
            .copied()
            .filter(|controller| !now_enabled.contains(controller))
            .collect();
        if !still_missing.is_empty() {
            return Err(CgroupError::MissingControllers {
                root: root.to_path_buf(),
                missing: still_missing.join(", "),
            });
        }
    }
    Ok(())
}

fn write_required_control_at(
    dir_fd: RawFd,
    dir_path: &Path,
    name: &CStr,
    value: &str,
    fake_fs: bool,
) -> Result<(), CgroupError> {
    write_file_at(dir_fd, name, value.as_bytes(), fake_fs).map_err(|error| CgroupError::Io {
        path: dir_path.join(name.to_string_lossy().as_ref()),
        error,
    })
}

fn write_optional_control_at(
    dir_fd: RawFd,
    dir_path: &Path,
    name: &CStr,
    value: &str,
    fake_fs: bool,
) -> Result<(), CgroupError> {
    match write_file_at(dir_fd, name, value.as_bytes(), fake_fs) {
        Ok(()) => Ok(()),
        Err(error) if !fake_fs && error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CgroupError::Io {
            path: dir_path.join(name.to_string_lossy().as_ref()),
            error,
        }),
    }
}

fn read_file_at(dir_fd: RawFd, name: &CStr) -> io::Result<String> {
    let fd = open_file_at(
        dir_fd,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )?;
    let mut file = File::from(fd);
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

fn write_file_at(dir_fd: RawFd, name: &CStr, value: &[u8], fake_fs: bool) -> io::Result<()> {
    #[cfg(test)]
    let (flags, mode) = if fake_fs {
        (
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    } else {
        (libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0)
    };
    #[cfg(not(test))]
    let (flags, mode) = {
        let _ = fake_fs;
        (libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0)
    };
    let fd = open_file_at(dir_fd, name, flags, mode)?;
    let mut file = File::from(fd);
    file.write_all(value)
}

fn open_dir_under_mount(
    mount: &Cgroup2Mount,
    rel: &Path,
    verify_magic: bool,
) -> io::Result<OwnedFd> {
    let mount_fd = if verify_magic {
        let fd = open_dir_nofollow_from_root(&mount.point)?;
        if !is_fd_on_cgroup2(fd.as_raw_fd())? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "mount point is not on cgroup2",
            ));
        }
        fd
    } else {
        open_dir_nofollow_final(&mount.point)?
    };
    open_dir_nofollow_under(&mount_fd, rel)
}

fn open_dir_nofollow_from_root(path: &Path) -> io::Result<OwnedFd> {
    let root_fd = open_file_at(
        libc::AT_FDCWD,
        c"/",
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        0,
    )?;
    open_dir_nofollow_under(&root_fd, path)
}

fn open_dir_nofollow_final(path: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    open_file_at(
        libc::AT_FDCWD,
        &c_path,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )
}

fn open_dir_nofollow_under(base_fd: &OwnedFd, rel: &Path) -> io::Result<OwnedFd> {
    let mut current: Option<OwnedFd> = None;
    for component in rel.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(seg) => {
                let c_seg = CString::new(seg.as_bytes()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")
                })?;
                let dir_fd = current
                    .as_ref()
                    .map_or(base_fd.as_raw_fd(), OwnedFd::as_raw_fd);
                let next = open_dir_at_nofollow(dir_fd, &c_seg)?;
                current = Some(next);
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "disallowed path component",
                ));
            }
        }
    }
    match current {
        Some(fd) => Ok(fd),
        None => dup_cloexec(base_fd.as_raw_fd()),
    }
}

#[expect(
    unsafe_code,
    reason = "opening cgroup2 directories and files with O_NOFOLLOW uses Linux openat"
)]
fn open_file_at(
    dir_fd: RawFd,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<OwnedFd> {
    // SAFETY: `name` is NUL-terminated; `dir_fd` is either `AT_FDCWD` or a live dirfd.
    let fd = unsafe { libc::openat(dir_fd, name.as_ptr(), flags, mode) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly created descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_dir_at_nofollow(dir_fd: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    open_file_at(
        dir_fd,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )
}

#[expect(
    unsafe_code,
    reason = "duplicating a pinned dirfd with FD_CLOEXEC uses fcntl(F_DUPFD_CLOEXEC)"
)]
fn dup_cloexec(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: `fd` is an open descriptor owned by the caller.
    let duped = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duped == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `duped` is a newly created descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

#[expect(
    unsafe_code,
    reason = "creating a child cgroup relative to a pinned dirfd uses mkdirat"
)]
fn mkdirat_dir(dir_fd: RawFd, name: &CStr) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and `dir_fd` is a live directory descriptor.
    let rc = unsafe { libc::mkdirat(dir_fd, name.as_ptr(), 0o755) };
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[expect(
    unsafe_code,
    reason = "removing a child cgroup relative to a pinned dirfd uses unlinkat(AT_REMOVEDIR)"
)]
fn unlinkat_dir(dir_fd: RawFd, name: &CStr) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and `dir_fd` is a live directory descriptor.
    let rc = unsafe { libc::unlinkat(dir_fd, name.as_ptr(), libc::AT_REMOVEDIR) };
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[expect(
    unsafe_code,
    reason = "checking effective-UID delegation write access on a pinned dirfd uses faccessat(AT_EACCESS)"
)]
fn faccessat_eaccess(dir_fd: RawFd, name: &CStr, mode: libc::c_int) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and `dir_fd` is a live directory descriptor.
    let rc = unsafe { libc::faccessat(dir_fd, name.as_ptr(), mode, libc::AT_EACCESS) };
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[expect(unsafe_code, reason = "reading the current effective UID uses geteuid")]
fn current_euid() -> libc::uid_t {
    // SAFETY: `geteuid` takes no pointers and always succeeds.
    unsafe { libc::geteuid() }
}

#[expect(
    unsafe_code,
    reason = "enumerating a pinned dirfd without path re-resolution uses fdopendir/readdir"
)]
fn list_stale_instance_names(root_fd: &OwnedFd) -> Vec<CString> {
    let Ok(duped) = dup_cloexec(root_fd.as_raw_fd()) else {
        return Vec::new();
    };
    let raw = std::os::fd::IntoRawFd::into_raw_fd(duped);
    // SAFETY: `raw` is a fresh directory descriptor owned by this call; `fdopendir` takes ownership on success.
    let dir = unsafe { libc::fdopendir(raw) };
    if dir.is_null() {
        // SAFETY: `fdopendir` failed, so we still own `raw`.
        unsafe {
            libc::close(raw);
        }
        return Vec::new();
    }
    // Rewind in case the shared open file description had a non-zero offset.
    // SAFETY: `dir` is a valid non-null `DIR*`.
    unsafe {
        libc::rewinddir(dir);
    }
    let my_pid = std::process::id();
    let mut stale = Vec::new();
    loop {
        // SAFETY: `dir` is valid; `readdir` returns null at end-of-stream or error.
        let entry = unsafe { libc::readdir(dir) };
        if entry.is_null() {
            break;
        }
        // SAFETY: `d_name` is a NUL-terminated C string inside `*entry`.
        let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let Ok(name) = c_name.to_str() else {
            continue;
        };
        let Some(owner_pid) = parse_instance_owner_pid(name) else {
            continue;
        };
        if owner_pid == my_pid || process_exists(owner_pid) {
            continue;
        }
        stale.push(c_name.to_owned());
    }
    // SAFETY: `dir` is valid and closes the duplicated fd.
    unsafe {
        libc::closedir(dir);
    }
    stale
}

/// Test-only helper removing mock control files created inside a stand-in
/// tempdir before `unlinkat(AT_REMOVEDIR)`; never compiled in production.
#[cfg(test)]
#[expect(
    unsafe_code,
    reason = "test-only fake-fs cleanup unlinks mock control files via unlinkat on the pinned dirfd"
)]
fn clear_fake_dir_entries(dir_fd: RawFd) {
    for name in [
        c"memory.max",
        c"memory.swap.max",
        c"memory.oom.group",
        c"pids.max",
        c"memory.events",
        c"pids.events",
        c"cgroup.kill",
        c"cgroup.procs",
    ] {
        // SAFETY: `name` is NUL-terminated and `dir_fd` is a live test directory descriptor.
        let _ = unsafe { libc::unlinkat(dir_fd, name.as_ptr(), 0) };
    }
}

fn is_invalid_path_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
    ) || matches!(
        error.raw_os_error(),
        Some(libc::ELOOP | libc::ENOTDIR | libc::ENOENT)
    )
}

fn join_clean(base: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(rel)
    }
}

fn common_relative_prefix(a: &Path, b: &Path) -> PathBuf {
    let mut common = PathBuf::new();
    for (ca, cb) in a.components().zip(b.components()) {
        if ca == cb && matches!(ca, Component::Normal(_)) {
            common.push(ca);
        } else {
            break;
        }
    }
    common
}

fn read_event_count(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let name = parts.next()?;
            let value = parts.next()?;
            (name == key).then(|| value.parse::<u64>().ok()).flatten()
        })
        .unwrap_or(0)
}

fn parse_instance_owner_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(INSTANCE_PREFIX)?;
    let (pid_text, seq_text) = rest.split_once('-')?;
    let pid = pid_text.parse::<u32>().ok()?;
    let _seq = seq_text.parse::<u64>().ok()?;
    Some(pid)
}

#[expect(
    unsafe_code,
    reason = "checking whether a previous engine PID still exists uses kill(pid, 0)"
)]
fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn is_safe_absolute_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    if path.as_os_str().as_bytes().contains(&0) {
        return false;
    }
    !path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
}

fn is_systemd_unit_name(name: Option<&str>) -> bool {
    name.is_some_and(|name| {
        SYSTEMD_UNIT_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
    })
}

fn is_systemd_user_manager(name: Option<&str>) -> bool {
    name.and_then(|name| name.strip_prefix("user@"))
        .and_then(|rest| rest.strip_suffix(".service"))
        .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|byte| byte.is_ascii_digit()))
}

#[expect(
    unsafe_code,
    reason = "reading trusted.delegate / user.delegate extended attributes on a pinned dirfd uses fgetxattr"
)]
fn has_delegate_xattr(dir_fd: &OwnedFd) -> bool {
    let fd = dir_fd.as_raw_fd();
    let mut stack_buf = [0_u8; 64];
    for attr in DELEGATE_XATTRS {
        // SAFETY: `fd` is a live dirfd, `attr` is NUL-terminated, and `stack_buf`
        // is valid for `stack_buf.len()` bytes of kernel write.
        let len = unsafe {
            libc::fgetxattr(
                fd,
                attr.as_ptr(),
                stack_buf.as_mut_ptr().cast(),
                stack_buf.len(),
            )
        };
        if len >= 0 {
            let Ok(len) = usize::try_from(len) else {
                continue;
            };
            if is_delegate_xattr_true(&stack_buf[..len.min(stack_buf.len())]) {
                return true;
            }
            continue;
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) {
            continue;
        }
        // Query exact xattr length when it exceeds the 64-byte stack buffer.
        // SAFETY: null buffer with size 0 queries the attribute size.
        let needed = unsafe { libc::fgetxattr(fd, attr.as_ptr(), std::ptr::null_mut(), 0) };
        let Ok(needed) = usize::try_from(needed) else {
            continue;
        };
        if needed == 0 || needed > MAX_DELEGATE_XATTR_LEN {
            continue;
        }
        let mut heap_buf = vec![0_u8; needed];
        // SAFETY: `heap_buf` has `needed` bytes available for kernel write.
        let actual = unsafe {
            libc::fgetxattr(
                fd,
                attr.as_ptr(),
                heap_buf.as_mut_ptr().cast(),
                heap_buf.len(),
            )
        };
        let Ok(actual) = usize::try_from(actual) else {
            continue;
        };
        if is_delegate_xattr_true(&heap_buf[..actual.min(heap_buf.len())]) {
            return true;
        }
    }
    false
}

fn is_delegate_xattr_true(value: &[u8]) -> bool {
    let trimmed = trim_xattr_value(value);
    trimmed == b"1" || trimmed.eq_ignore_ascii_case(b"yes") || trimmed.eq_ignore_ascii_case(b"true")
}

fn trim_xattr_value(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace() && *b != 0)
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace() && *b != 0)
        .map_or(start, |index| index + 1);
    &bytes[start..end]
}

#[expect(
    unsafe_code,
    reason = "verifying CGROUP2_SUPER_MAGIC on an open descriptor uses Linux fstatfs"
)]
fn is_fd_on_cgroup2(fd: RawFd) -> io::Result<bool> {
    // SAFETY: `fstatfs` initializes every field of `libc::statfs` on success.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an open descriptor owned by the caller and `stat` is a valid out-pointer.
    let rc = unsafe { libc::fstatfs(fd, &raw mut stat) };
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::try_from(stat.f_type).ok() == Some(CGROUP2_SUPER_MAGIC))
}

/// One `cgroup2` entry from `self/mountinfo`.
#[derive(Clone, Debug)]
struct Cgroup2Mount {
    root: String,
    point: PathBuf,
}

impl Cgroup2Mount {
    fn parse(line: &str) -> Option<Self> {
        let (before, after) = line.split_once(" - ")?;
        let fields: Vec<&str> = before.split(' ').collect();
        let fstype = after.split(' ').next()?;
        if fstype != "cgroup2" {
            return None;
        }
        Some(Self {
            root: unescape_mountinfo(fields.get(3)?),
            point: PathBuf::from(unescape_mountinfo(fields.get(4)?)),
        })
    }

    /// Maps an operator-supplied explicit hierarchy path to a relative path
    /// beneath `self.point`. Returns `None` when `self.root != "/"` and
    /// `hierarchy_path` does not lie at or beneath `self.root` — never
    /// silently mapping unmatched explicit paths to `self.point`.
    fn explicit_relative(&self, hierarchy_path: &str) -> Option<PathBuf> {
        let relative = if self.root == "/" {
            hierarchy_path
        } else {
            let rest = hierarchy_path.strip_prefix(self.root.as_str())?;
            if !rest.is_empty() && !rest.starts_with('/') {
                return None;
            }
            rest
        };
        let relative = relative.trim_start_matches('/');
        Some(PathBuf::from(relative))
    }

    /// Maps `/proc/self/cgroup`'s hierarchy path to a relative path beneath
    /// `self.point` (falling back to empty relative path inside a cgroup
    /// namespace whose `self.root` differs).
    fn relative_of_self(&self, hierarchy_path: &str) -> PathBuf {
        self.explicit_relative(hierarchy_path).unwrap_or_default()
    }
}

fn find_cgroup2_mounts(proc_root: &Path) -> Vec<Cgroup2Mount> {
    let Ok(text) = std::fs::read_to_string(proc_root.join("self/mountinfo")) else {
        return Vec::new();
    };
    text.lines().filter_map(Cgroup2Mount::parse).collect()
}

/// Undoes `/proc/self/mountinfo`'s octal escapes (`\040` for a space).
#[must_use]
pub fn unescape_mountinfo(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let octal = bytes.get(index + 1..index + 4).and_then(|digits| {
            let text = std::str::from_utf8(digits).ok()?;
            u8::from_str_radix(text, 8).ok()
        });
        match (bytes[index], octal) {
            (b'\\', Some(byte)) => {
                out.push(byte);
                index += 4;
            }
            (byte, _) => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests;
