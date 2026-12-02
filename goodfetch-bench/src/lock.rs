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
    reason = "goodfetch-bench is a synchronous host harness using blocking std::fs file locks (STYLE.md)"
)]

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::types::HostError;

/// Default filename for the exclusive host benchmark lock.
pub const DEFAULT_LOCK_FILE: &str = "goodfetch-bench-host.lock";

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

    /// Acquires an OS-backed non-blocking exclusive host lock at `path`,
    /// failing closed with [`HostError::HostLockHeld`] if another benchmark,
    /// build, gate, or agent already holds it.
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
    use crate::lock::HostLockManager;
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
}
