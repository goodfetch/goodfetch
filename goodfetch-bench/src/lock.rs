//! Cross-platform OS-backed exclusive host lock for `strict-exclusive`
//! benchmark runs (#4152).
//!
//! Uses `flock(LOCK_EX | LOCK_NB)` on Unix (Linux, macOS) and `LockFileEx`
//! (`LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY`) on Windows so locks
//! are enforced by the OS kernel and automatically released on normal exit,
//! error, drop, or process crash.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness using blocking std::fs file locks (STYLE.md)"
)]
#![expect(
    unsafe_code,
    reason = "OS-backed advisory/mandatory file locking requires libc::flock on Unix and LockFileEx on Windows (STYLE.md)"
)]

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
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
}

impl HostLockGuard {
    /// Path of the lock file held by this guard.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for HostLockGuard {
    fn drop(&mut self) {
        let _ = unlock_file(&self.file);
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

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|source| HostError::Io {
                context: format!("opening host lock file `{}`", path.display()),
                source,
            })?;

        if !try_lock_exclusive(&file).map_err(|source| HostError::Io {
            context: format!("acquiring exclusive host lock `{}`", path.display()),
            source,
        })? {
            let holder = read_holder_info(path);
            return Err(HostError::HostLockHeld {
                lock_path: path.to_path_buf(),
                holder,
            });
        }

        // Write current holder diagnostic after acquiring the OS lock.
        let metadata = format!("pid={} owner={owner_label}\n", std::process::id());
        let write_result = file
            .set_len(0)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
            .and_then(|_| file.write_all(metadata.as_bytes()))
            .and_then(|()| file.sync_data());
        if let Err(source) = write_result {
            let _ = unlock_file(&file);
            return Err(HostError::Io {
                context: format!("recording lock holder metadata in `{}`", path.display()),
                source,
            });
        }

        Ok(HostLockGuard {
            file,
            path: path.to_path_buf(),
        })
    }
}

fn read_holder_info(path: &Path) -> String {
    let Ok(mut file) = File::open(path) else {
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

#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd as _;

    // SAFETY: `file` is an open file descriptor owned by the caller for the
    // duration of the `flock` syscall.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock
        || error.raw_os_error() == Some(libc::EWOULDBLOCK)
        || error.raw_os_error() == Some(libc::EAGAIN)
    {
        return Ok(false);
    }
    Err(error)
}

#[cfg(unix)]
fn unlock_file(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;

    // SAFETY: `file` is an open file descriptor owned by the caller.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn try_lock_exclusive(file: &File) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, FALSE};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: an all-zero OVERLAPPED starts at offset 0 with no event handle.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    // SAFETY: `file` owns a valid Win32 file handle and `overlapped` is writable.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &raw mut overlapped,
        )
    };
    if ok != FALSE {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION.cast_signed()) {
        return Ok(false);
    }
    Err(error)
}

#[cfg(windows)]
fn unlock_file(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Foundation::FALSE;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: an all-zero OVERLAPPED matches the offset used in `LockFileEx`.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    // SAFETY: `file` owns a valid Win32 file handle and `overlapped` is writable.
    let ok = unsafe {
        UnlockFileEx(
            file.as_raw_handle(),
            0,
            u32::MAX,
            u32::MAX,
            &raw mut overlapped,
        )
    };
    if ok != FALSE {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use crate::lock::HostLockManager;
    use crate::types::HostError;

    #[test]
    fn exclusive_lock_rejects_concurrent_holder_and_releases_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = HostLockManager::lock_path_in(dir.path());

        let first = HostLockManager::acquire(&lock_path, "layer3-campaign")
            .expect("first acquire succeeds");
        assert_eq!(first.path(), lock_path.as_path());

        let second = HostLockManager::acquire(&lock_path, "merge-gate");
        match second {
            Err(HostError::HostLockHeld {
                lock_path: reported,
                holder,
            }) => {
                assert_eq!(reported, lock_path);
                assert!(
                    holder.contains("layer3-campaign"),
                    "holder diagnostic should name current owner, got `{holder}`"
                );
            }
            other => panic!("expected HostLockHeld, got {other:?}"),
        }

        drop(first);

        let third = HostLockManager::acquire(&lock_path, "after-drop")
            .expect("lock must be released cleanly on drop");
        assert_eq!(third.path(), lock_path.as_path());
    }
}
