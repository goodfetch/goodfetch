//! Cross-platform OS-backed exclusive host lock for `strict-exclusive`
//! benchmark runs (#4152).
//!
//! Uses safe `std::fs::File::try_lock()` (OS-enforced `flock` on Unix and
//! `LockFileEx` on Windows) so locks are released automatically on normal exit,
//! error, drop, or process crash. Holder metadata lives in an unlocked
//! companion `<lock_path>.holder` file so Windows mandatory locks never block
//! contention diagnostics.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness using blocking std::fs file locks, std::env::var_os, and std::process::Command (STYLE.md)"
)]

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::types::HostError;

/// Default filename for the exclusive host benchmark lock.
pub const DEFAULT_LOCK_FILE: &str = "goodfetch-bench-host.lock";

/// Environment variable overriding the shared quiet-share host lock path
/// across `goodfetch-bench`, `xtask`, and `ci/gate-host.sh` (#4452).
pub const QUIET_SHARE_LOCK_ENV: &str = "GOODFETCH_QUIET_SHARE_LOCK";

/// Exclusive host lock manager.
pub struct HostLockManager;

/// RAII guard holding an OS-backed exclusive host lock.
///
/// Releasing or dropping this guard unlocks the file immediately so no stale
/// lock can persist after exit, error, or panic.
#[derive(Debug)]
pub struct HostLockGuard {
    file: File,
    path: PathBuf,
    holder_path: PathBuf,
}

impl HostLockGuard {
    /// Path of the lock file held by this guard.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for HostLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.holder_path);
        let _ = self.file.unlock();
    }
}

impl HostLockManager {
    /// Returns the lock path inside `base_dir` without POSIX `/tmp` assumptions.
    pub fn lock_path_in(base_dir: &Path) -> PathBuf {
        base_dir.join(DEFAULT_LOCK_FILE)
    }

    /// Resolves the unified quiet-share host lock path shared with `xtask` and
    /// `ci/gate-host.sh` (#4452):
    /// 1. `GOODFETCH_QUIET_SHARE_LOCK` if set and non-empty;
    /// 2. `<git-common-dir>/goodfetch-bench-host.lock` when inside a Git repo;
    /// 3. `<temp_dir>/goodfetch-bench-host.lock` fallback.
    pub fn default_lock_path() -> PathBuf {
        let env_override = std::env::var_os(QUIET_SHARE_LOCK_ENV);
        let git_common = git_common_dir();
        let fallback = std::env::temp_dir();
        resolve_default_lock_path(env_override.as_deref(), git_common.as_deref(), &fallback)
    }

    /// Acquires an OS-backed non-blocking exclusive host lock at `path`,
    /// failing closed with [`HostError::HostLockHeld`] if another benchmark,
    /// build, gate, or agent already holds it.
    ///
    /// Only the returned guard grants the host. A gate's environment marker,
    /// such as `GOODFETCH_QUIET_SHARE_LOCK_HELD`, reaches every process the
    /// gate starts, so two of them may carry it at once: it is never read.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::HostLockHeld`] on contention or [`HostError::Io`] on
    /// filesystem errors.
    pub fn acquire(path: &Path, owner_label: &str) -> Result<HostLockGuard, HostError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| HostError::Io {
                context: format!("creating host lock directory `{}`", parent.display()),
                source,
            })?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|source| HostError::Io {
                context: format!("opening host lock file `{}`", path.display()),
                source,
            })?;

        let holder_path = holder_metadata_path(path);
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let holder = read_holder_info(&holder_path);
                return Err(HostError::HostLockHeld {
                    lock_path: path.to_path_buf(),
                    holder,
                });
            }
            Err(TryLockError::Error(source)) => {
                return Err(HostError::Io {
                    context: format!("acquiring exclusive host lock `{}`", path.display()),
                    source,
                });
            }
        }

        // Write current holder diagnostic into an unlocked companion file so
        // Windows mandatory file locks never block contention readers.
        let metadata = format!("pid={} owner={owner_label}\n", std::process::id());
        if let Err(source) = std::fs::write(&holder_path, metadata.as_bytes()) {
            let _ = file.unlock();
            return Err(HostError::Io {
                context: format!(
                    "recording lock holder metadata in `{}`",
                    holder_path.display()
                ),
                source,
            });
        }

        Ok(HostLockGuard {
            file,
            path: path.to_path_buf(),
            holder_path,
        })
    }
}

fn resolve_default_lock_path(
    env_override: Option<&OsStr>,
    git_common_dir: Option<&Path>,
    fallback_dir: &Path,
) -> PathBuf {
    if let Some(raw) = env_override
        && !raw.is_empty()
        && !raw.to_string_lossy().trim().is_empty()
    {
        return PathBuf::from(raw);
    }
    if let Some(common) = git_common_dir
        && !common.as_os_str().is_empty()
    {
        return HostLockManager::lock_path_in(common);
    }
    HostLockManager::lock_path_in(fallback_dir)
}

fn git_common_dir() -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn holder_metadata_path(lock_path: &Path) -> PathBuf {
    let mut raw = OsString::from(lock_path.as_os_str());
    raw.push(".holder");
    PathBuf::from(raw)
}

fn read_holder_info(holder_path: &Path) -> String {
    let Ok(mut file) = File::open(holder_path) else {
        return "unknown holder".to_owned();
    };
    let mut text = String::new();
    if file.read_to_string(&mut text).is_ok() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "unknown holder".to_owned()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use goodfetch_test_support::{TestEnv, run_host_test};

    use crate::lock::{HostLockManager, QUIET_SHARE_LOCK_ENV};
    use crate::types::HostError;

    #[test]
    fn exclusive_lock_rejects_concurrent_holder_and_releases_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = HostLockManager::lock_path_in(dir.path());

        let guard = HostLockManager::acquire(&lock_path, "layer3-campaign")
            .expect("first acquire succeeds");
        assert_eq!(guard.path(), lock_path.as_path());

        let err = HostLockManager::acquire(&lock_path, "competing-build")
            .expect_err("second concurrent acquire must fail closed");
        match err {
            HostError::HostLockHeld {
                lock_path: reported,
                holder,
            } => {
                assert_eq!(reported, lock_path);
                assert!(
                    holder.contains("layer3-campaign"),
                    "expected holder label in `{holder}`"
                );
            }
            other => panic!("expected HostLockHeld, got {other:?}"),
        }

        drop(guard);

        let reacquired = HostLockManager::acquire(&lock_path, "next-campaign")
            .expect("re-acquire succeeds immediately after drop");
        drop(reacquired);
    }

    #[test]
    fn resolve_default_lock_path_follows_env_then_git_common_dir_then_temp_fallback() {
        use std::ffi::OsStr;
        use std::path::Path;

        use super::{DEFAULT_LOCK_FILE, resolve_default_lock_path};

        let common = Path::new("/repo/.git");
        let fallback = Path::new("/var/tmp");

        assert_eq!(
            resolve_default_lock_path(
                Some(OsStr::new("/custom/quiet.lock")),
                Some(common),
                fallback
            ),
            Path::new("/custom/quiet.lock")
        );
        // Empty / whitespace env override falls through to `<git-common-dir>/goodfetch-bench-host.lock`.
        assert_eq!(
            resolve_default_lock_path(Some(OsStr::new("   ")), Some(common), fallback),
            common.join(DEFAULT_LOCK_FILE)
        );
        assert_eq!(
            resolve_default_lock_path(None, Some(common), fallback),
            common.join(DEFAULT_LOCK_FILE)
        );
        // Outside a git repo, falls back to `<temp_dir>/goodfetch-bench-host.lock`.
        assert_eq!(
            resolve_default_lock_path(None, None, fallback),
            fallback.join(DEFAULT_LOCK_FILE)
        );
    }

    /// Hands [`competing_benchmark`] the lock its parent holds.
    const PARENT_LOCK: &str = "GOODFETCH_TEST_PARENT_LOCK";

    #[test]
    fn inherited_gate_marker_does_not_grant_the_benchmark_lock() {
        let env = TestEnv::new();
        let dir = tempfile::tempdir().expect("isolated lock directory");
        let lock = HostLockManager::lock_path_in(dir.path());
        let _guard = HostLockManager::acquire(&lock, "outer-gate").expect("outer lock");

        let competing = run_host_test(
            &env,
            "lock::tests::competing_benchmark",
            &[
                (PARENT_LOCK, lock.as_os_str()),
                (QUIET_SHARE_LOCK_ENV, lock.as_os_str()),
                ("GOODFETCH_QUIET_SHARE_LOCK_HELD", "1".as_ref()),
            ],
        )
        .expect("run a second process under the gate marker");

        assert_eq!(
            (competing.status.success(), competing.stdout.as_str()),
            (true, ""),
            "the second process must report contention: {}",
            competing.stderr
        );
    }

    /// A second benchmark process that inherits its gate's environment.
    #[test]
    #[ignore = "run as a child by lock::tests::inherited_gate_marker_does_not_grant_the_benchmark_lock"]
    fn competing_benchmark() {
        let held = PathBuf::from(std::env::var_os(PARENT_LOCK).expect("run by its parent"));

        let refused =
            HostLockManager::acquire(&HostLockManager::default_lock_path(), "competing-benchmark");

        assert!(
            matches!(
                &refused,
                Err(HostError::HostLockHeld { lock_path, holder })
                    if *lock_path == held && holder.contains("owner=outer-gate")
            ),
            "{refused:?}"
        );
    }
}
