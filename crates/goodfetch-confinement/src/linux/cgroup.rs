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
//! Joining happens inside the Plugin launcher *after* confinement through a
//! pre-opened `cgroup.procs` descriptor closed before `exec`, so Landlock and
//! mount namespaces never block joining and no waiting namespace parent or
//! proxy relay child is charged against the Plugin's limits.
#![expect(
    clippy::disallowed_methods,
    reason = "cgroup v2 control-file I/O runs synchronously in the launcher or under the engine's blocking policy (ADR 0033)"
)]

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};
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
const DELEGATE_XATTRS: [&[u8]; 2] = [b"trusted.delegate\0", b"user.delegate\0"];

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

/// Serializes first-time subtree-controller preparation across concurrent
/// Plugin starts in the same engine process.
static PREPARE_LOCK: Mutex<()> = Mutex::new(());

/// Per-process monotonic sequence number for unique instance cgroup names.
static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Why a delegated cgroup v2 cannot be detected, prepared, or used for an
/// instance.
#[derive(Debug, thiserror::Error)]
pub enum CgroupError {
    /// Explicit `plugin.delegated_cgroup` is relative, traverses with `..`,
    /// contains NUL, or does not name an existing directory.
    #[error("`{}` is not a valid delegated cgroup v2 path", .0.display())]
    InvalidPath(PathBuf),
    /// `self/mountinfo` lists no `cgroup2` mount.
    #[error("no cgroup v2 mount is listed in mountinfo")]
    NoCgroup2Mount,
    /// The resolved path does not reside on a `cgroup2` filesystem.
    #[error("`{}` is not on a cgroup v2 filesystem", .0.display())]
    NotCgroup2(PathBuf),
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegatedCgroup {
    root: PathBuf,
    cgroup2_fs: bool,
}

impl DelegatedCgroup {
    /// The mounted directory path of this delegated cgroup root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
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
        let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("{INSTANCE_PREFIX}{}-{seq}", std::process::id());
        let path = self.root.join(name);
        std::fs::create_dir(&path).map_err(|error| CgroupError::Io {
            path: path.clone(),
            error,
        })?;
        // Wrap immediately so any error below removes the directory on drop.
        let instance = InstanceCgroup {
            path: path.clone(),
            cgroup2_fs: self.cgroup2_fs,
            removed: false,
        };
        write_required_control(
            &path.join("memory.max"),
            &limits.memory.to_string(),
            self.cgroup2_fs,
        )?;
        write_optional_control(&path.join("memory.swap.max"), "0", self.cgroup2_fs)?;
        write_optional_control(&path.join("memory.oom.group"), "1", self.cgroup2_fs)?;
        let pids_max = limits.processes.max(1);
        write_required_control(
            &path.join("pids.max"),
            &pids_max.to_string(),
            self.cgroup2_fs,
        )?;
        Ok(instance)
    }
}

/// One Plugin instance's dedicated cgroup v2 directory, removed when stopped
/// or dropped.
#[derive(Debug)]
pub struct InstanceCgroup {
    path: PathBuf,
    cgroup2_fs: bool,
    removed: bool,
}

impl InstanceCgroup {
    /// The mounted directory path of this instance cgroup.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the kernel recorded an OOM kill inside this instance cgroup
    /// (`memory.events` `oom_kill > 0` or `oom_group_kill > 0`).
    #[must_use]
    pub fn oom_killed(&self) -> bool {
        let Ok(text) = std::fs::read_to_string(self.path.join("memory.events")) else {
            return false;
        };
        read_event_count(&text, "oom_kill") > 0 || read_event_count(&text, "oom_group_kill") > 0
    }

    /// Count of `pids.max` rejections recorded in `pids.events` (`max`).
    #[must_use]
    pub fn pids_max_events(&self) -> u64 {
        let Ok(text) = std::fs::read_to_string(self.path.join("pids.events")) else {
            return 0;
        };
        read_event_count(&text, "max")
    }

    /// Kills every remaining task in this instance cgroup via `cgroup.kill`.
    pub fn kill_all(&self) {
        let kill_file = self.path.join("cgroup.kill");
        if let Ok(mut file) = OpenOptions::new().write(true).open(&kill_file) {
            let _ = file.write_all(b"1");
        }
    }

    /// Kills any remaining tasks and removes this instance cgroup directory.
    ///
    /// # Errors
    ///
    /// When the cgroup directory cannot be removed after bounded retries.
    pub fn remove(mut self) -> io::Result<()> {
        self.remove_inner()
    }

    fn remove_inner(&mut self) -> io::Result<()> {
        if self.removed {
            return Ok(());
        }
        self.kill_all();
        let mut last_error = None;
        for attempt in 0..REMOVE_RETRY_ATTEMPTS {
            let outcome = if self.cgroup2_fs {
                std::fs::remove_dir(&self.path)
            } else {
                std::fs::remove_dir_all(&self.path)
            };
            match outcome {
                Ok(()) => {
                    self.removed = true;
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.removed = true;
                    return Ok(());
                }
                Err(error) if error.raw_os_error() == Some(libc::EBUSY) => {
                    last_error = Some(error);
                    if attempt + 1 < REMOVE_RETRY_ATTEMPTS {
                        self.kill_all();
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
        let _ = self.remove_inner();
    }
}

/// A pre-opened handle to an instance cgroup's `cgroup.procs`, opened before
/// confinement and written after confinement so the Plugin joins its cgroup
/// without retaining any file descriptor across `exec`.
pub struct CgroupJoin(File);

/// Detects a delegated cgroup v2 root on the live host (`/proc`).
///
/// # Errors
///
/// When `explicit` is set and invalid or unusable.
pub fn detect(explicit: Option<&Path>) -> Result<Option<PathBuf>, CgroupError> {
    detect_in(Path::new("/proc"), explicit)
}

/// Detects a delegated cgroup v2 root against a `/proc`-laid-out `proc_root`.
///
/// # Errors
///
/// When `explicit` is set and invalid or unusable.
pub fn detect_in(
    proc_root: &Path,
    explicit: Option<&Path>,
) -> Result<Option<PathBuf>, CgroupError> {
    let verify_magic = proc_root == Path::new("/proc");
    detect_with(proc_root, explicit, verify_magic)
}

/// Detects and prepares a delegated cgroup v2 root on the live host (`/proc`).
///
/// # Errors
///
/// When a delegated root is present or explicitly configured but cannot be
/// prepared with `memory` and `pids` subtree controllers.
pub fn prepare(explicit: Option<&Path>) -> Result<Option<DelegatedCgroup>, CgroupError> {
    prepare_in(Path::new("/proc"), explicit)
}

/// Detects and prepares a delegated cgroup v2 root against `proc_root`.
///
/// # Errors
///
/// When a delegated root is present or explicitly configured but cannot be
/// prepared with `memory` and `pids` subtree controllers.
pub fn prepare_in(
    proc_root: &Path,
    explicit: Option<&Path>,
) -> Result<Option<DelegatedCgroup>, CgroupError> {
    let verify_magic = proc_root == Path::new("/proc");
    let _guard = PREPARE_LOCK
        .lock_if_live()
        .ok_or(CgroupError::LockInterrupted)?;
    let Some(root) = detect_with(proc_root, explicit, verify_magic)? else {
        return Ok(None);
    };
    ensure_controllers(&root, verify_magic)?;
    sweep_stale_in(&root);
    Ok(Some(DelegatedCgroup {
        root,
        cgroup2_fs: verify_magic,
    }))
}

/// Removes stale `goodfetch-plugin-<dead_pid>-*` child directories under
/// `root` whose owning engine process no longer exists.
pub fn sweep_stale_in(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(owner_pid) = parse_instance_owner_pid(name) else {
            continue;
        };
        if owner_pid == std::process::id() || process_exists(owner_pid) {
            continue;
        }
        let path = entry.path();
        let kill_file = path.join("cgroup.kill");
        if let Ok(mut file) = OpenOptions::new().write(true).open(&kill_file) {
            let _ = file.write_all(b"1");
        }
        let _ = std::fs::remove_dir(&path);
    }
}

/// Validates `dir` and opens its `cgroup.procs` for writing before
/// confinement, verifying it resides on `cgroup2`.
///
/// # Errors
///
/// When `dir` is invalid, cannot be opened, or is not on `cgroup2`.
pub fn open_for_join(dir: &Path) -> io::Result<CgroupJoin> {
    if !is_safe_absolute_path(dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid instance cgroup path `{}`", dir.display()),
        ));
    }
    let procs = dir.join("cgroup.procs");
    let file = OpenOptions::new().write(true).open(&procs)?;
    if !is_fd_on_cgroup2(file.as_raw_fd())? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not on a cgroup v2 filesystem", procs.display()),
        ));
    }
    Ok(CgroupJoin(file))
}

impl CgroupJoin {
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

fn detect_with(
    proc_root: &Path,
    explicit: Option<&Path>,
    verify_magic: bool,
) -> Result<Option<PathBuf>, CgroupError> {
    let mount = find_cgroup2_mount(proc_root);
    if let Some(path) = explicit {
        if !is_safe_absolute_path(path) {
            return Err(CgroupError::InvalidPath(path.to_path_buf()));
        }
        let mount = mount.ok_or(CgroupError::NoCgroup2Mount)?;
        let candidate = resolve_explicit_path(&mount, path)?;
        if verify_magic && !is_path_on_cgroup2(&candidate)? {
            return Err(CgroupError::NotCgroup2(candidate));
        }
        return Ok(Some(candidate));
    }
    let Some(mount) = mount else {
        return Ok(None);
    };
    let Ok(cgroups) = std::fs::read_to_string(proc_root.join("self/cgroup")) else {
        return Ok(None);
    };
    let Some(hierarchy_path) = cgroups.lines().find_map(|line| line.strip_prefix("0::")) else {
        return Ok(None);
    };
    let self_dir = mount.folder_of(hierarchy_path);
    if !self_dir.is_dir() {
        return Ok(None);
    }
    if verify_magic && !is_path_on_cgroup2(&self_dir).unwrap_or(false) {
        return Ok(None);
    }
    if has_delegate_xattr(&self_dir) {
        return Ok(Some(self_dir));
    }
    let Some(parent) = self_dir.parent() else {
        return Ok(None);
    };
    if parent != self_dir
        && parent.starts_with(&mount.point)
        && !is_systemd_unit_name(self_dir.file_name().and_then(|n| n.to_str()))
        && !is_systemd_user_manager(parent.file_name().and_then(|n| n.to_str()))
        && has_delegate_xattr(parent)
    {
        return Ok(Some(parent.to_path_buf()));
    }
    Ok(None)
}

fn resolve_explicit_path(mount: &Cgroup2Mount, path: &Path) -> Result<PathBuf, CgroupError> {
    if path.starts_with(&mount.point) {
        return path
            .is_dir()
            .then(|| path.to_path_buf())
            .ok_or_else(|| CgroupError::InvalidPath(path.to_path_buf()));
    }
    let under_mount = mount.folder_of(&path.to_string_lossy());
    if under_mount.is_dir() {
        return Ok(under_mount);
    }
    if path.is_dir() {
        return Ok(path.to_path_buf());
    }
    Err(CgroupError::InvalidPath(path.to_path_buf()))
}

fn ensure_controllers(root: &Path, verify_magic: bool) -> Result<(), CgroupError> {
    let controllers_path = root.join("cgroup.controllers");
    let available_text =
        std::fs::read_to_string(&controllers_path).map_err(|error| CgroupError::Io {
            path: controllers_path.clone(),
            error,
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
    let subtree_text = std::fs::read_to_string(&subtree_path).map_err(|error| CgroupError::Io {
        path: subtree_path.clone(),
        error,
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
    let procs_path = root.join("cgroup.procs");
    if let Ok(procs_text) = std::fs::read_to_string(&procs_path) {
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
            let engine_dir = root.join(ENGINE_LEAF);
            match std::fs::create_dir(&engine_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(CgroupError::Io {
                        path: engine_dir,
                        error,
                    });
                }
            }
            write_required_control(&engine_dir.join("cgroup.procs"), "0\n", verify_magic)?;
        }
    }

    let enable_spec = to_enable
        .iter()
        .map(|controller| format!("+{controller}"))
        .collect::<Vec<_>>()
        .join(" ");
    write_required_control(&subtree_path, &enable_spec, verify_magic)?;

    if verify_magic {
        let after = std::fs::read_to_string(&subtree_path).map_err(|error| CgroupError::Io {
            path: subtree_path,
            error,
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

fn write_required_control(path: &Path, value: &str, cgroup2_fs: bool) -> Result<(), CgroupError> {
    let result = if cgroup2_fs {
        OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|mut file| file.write_all(value.as_bytes()))
    } else {
        std::fs::write(path, value)
    };
    result.map_err(|error| CgroupError::Io {
        path: path.to_path_buf(),
        error,
    })
}

fn write_optional_control(path: &Path, value: &str, cgroup2_fs: bool) -> Result<(), CgroupError> {
    if !cgroup2_fs {
        return std::fs::write(path, value).map_err(|error| CgroupError::Io {
            path: path.to_path_buf(),
            error,
        });
    }
    match OpenOptions::new().write(true).open(path) {
        Ok(mut file) => file
            .write_all(value.as_bytes())
            .map_err(|error| CgroupError::Io {
                path: path.to_path_buf(),
                error,
            }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CgroupError::Io {
            path: path.to_path_buf(),
            error,
        }),
    }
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
    reason = "reading trusted.delegate / user.delegate extended attributes is a raw Linux syscall"
)]
fn has_delegate_xattr(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut buf = [0_u8; 64];
    for attr in DELEGATE_XATTRS {
        // SAFETY: `c_path` and `attr` are NUL-terminated; `buf` is valid for
        // `buf.len()` bytes of kernel write.
        let len = unsafe {
            libc::getxattr(
                c_path.as_ptr(),
                attr.as_ptr().cast(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if len <= 0 {
            continue;
        }
        let Ok(len) = usize::try_from(len) else {
            continue;
        };
        let value = &buf[..len.min(buf.len())];
        let trimmed = trim_xattr_value(value);
        if !trimmed.is_empty() && trimmed != b"0" {
            return true;
        }
    }
    false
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
    reason = "verifying CGROUP2_SUPER_MAGIC uses Linux statfs"
)]
fn is_path_on_cgroup2(path: &Path) -> Result<bool, CgroupError> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| CgroupError::InvalidPath(path.to_path_buf()))?;
    // SAFETY: `statfs` initializes every field of `libc::statfs` on success.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is NUL-terminated and `stat` is a valid out-pointer.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &raw mut stat) };
    if rc == -1 {
        return Err(CgroupError::Io {
            path: path.to_path_buf(),
            error: io::Error::last_os_error(),
        });
    }
    Ok(u64::try_from(stat.f_type).ok() == Some(CGROUP2_SUPER_MAGIC))
}

#[expect(
    unsafe_code,
    reason = "verifying CGROUP2_SUPER_MAGIC on an open descriptor uses Linux fstatfs"
)]
fn is_fd_on_cgroup2(fd: libc::c_int) -> io::Result<bool> {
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

    fn folder_of(&self, hierarchy_path: &str) -> PathBuf {
        let relative = if self.root == "/" {
            hierarchy_path
        } else {
            match hierarchy_path.strip_prefix(self.root.as_str()) {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
                _ => "/",
            }
        };
        let relative = relative.trim_start_matches('/');
        if relative.is_empty() {
            self.point.clone()
        } else {
            self.point.join(relative)
        }
    }
}

fn find_cgroup2_mount(proc_root: &Path) -> Option<Cgroup2Mount> {
    let text = std::fs::read_to_string(proc_root.join("self/mountinfo")).ok()?;
    text.lines().find_map(Cgroup2Mount::parse)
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
