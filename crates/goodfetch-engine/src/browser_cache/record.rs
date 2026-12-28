//! The Browser cache's stat-based digest record (#2180): written beside
//! `entry.json` whenever a build's files digest to their pinned digest (at
//! install, download, or a launch that digests), and checked on later launches
//! so an unchanged held build is verified without reading its file contents.
//!
//! Kept in its own file (`digest-record.json`), never inside `entry.json`,
//! because inodes and change times differ on each write while `entry.json`
//! stays byte-identical for the Compatibility corpus. Deleted automatically
//! when the entry folder is removed.

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::artifact::{FILE, file_digest, tree_digest, walk_tree};
use crate::pinned_download::Digest;

/// The record file inside an entry folder, beside `entry.json`.
pub(super) const DIGEST_RECORD: &str = "digest-record.json";

/// Schema version of [`DigestRecord`]; an unknown version triggers a fresh
/// content digest and rewrites the record when writable.
const RECORD_FORMAT_VERSION: u32 = 1;

/// Saved stat snapshot of every file and symbolic link under an entry's
/// `files/` folder at the last verified digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DigestRecord {
    format_version: u32,
    digest: String,
    entries: Vec<FileStat>,
}

impl DigestRecord {
    /// Whether this record covers `expected_digest` and matches `current`
    /// entry for entry.
    pub(super) fn matches(&self, expected_digest: &str, current: &[FileStat]) -> bool {
        self.format_version == RECORD_FORMAT_VERSION
            && self.digest == expected_digest
            && self.entries == current
    }
}

/// One file or symbolic link's recorded metadata under `files/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FileStat {
    path: String,
    kind: EntryKind,
    size: u64,
    mtime: Timestamp,
    ctime: Timestamp,
    identity: FileIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link_target: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EntryKind {
    File,
    Symlink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Timestamp {
    secs: i64,
    nanos: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "platform", rename_all = "snake_case")]
enum FileIdentity {
    Unix { dev: u64, ino: u64 },
    Windows { volume_serial: u32, file_index: u64 },
}

/// Walks `root` without opening any regular file's contents and returns its
/// sorted [`FileStat`] entries.
///
/// # Errors
///
/// When any directory, entry metadata, or symbolic link cannot be read, or a
/// file name or link target is not UTF-8.
pub(super) fn walk_stats(root: &Path) -> io::Result<Vec<FileStat>> {
    let mut entries = Vec::new();
    walk_tree(root, "", &mut |path, relative, is_symlink| {
        entries.push(stat_entry(path, relative, is_symlink)?);
        Ok(())
    })?;
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(entries)
}

/// Computes the tree content digest of `root` while capturing each entry's
/// [`FileStat`]. Returns `None` for the stats if any entry's metadata changed
/// while its bytes were being read, so a racing write is never recorded as
/// clean.
///
/// # Errors
///
/// When any directory, file, or symbolic link cannot be read, or a file name
/// or link target is not UTF-8.
pub(super) fn digest_with_stats(root: &Path) -> io::Result<(Digest, Option<Vec<FileStat>>)> {
    let mut digested = Vec::new();
    let mut stats = Vec::new();
    let mut stable = true;
    walk_tree(root, "", &mut |path, relative, is_symlink| {
        let before = stat_entry(path, relative.clone(), is_symlink)?;
        let (kind, digest) = if is_symlink {
            let target = before
                .link_target
                .as_deref()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing link target"))?;
            (b'l', Digest::of(target.as_bytes()))
        } else {
            (FILE, file_digest(path)?)
        };
        let after = stat_entry(path, relative.clone(), is_symlink)?;
        if before != after {
            stable = false;
        }
        digested.push((relative, kind, digest));
        stats.push(before);
        Ok(())
    })?;
    stats.sort_by(|left, right| left.path.cmp(&right.path));
    Ok((tree_digest(digested), stable.then_some(stats)))
}

/// Reads `digest-record.json` from `folder`, returning `None` if it is
/// missing, unreadable, malformed, or of an unknown format version.
#[expect(
    clippy::disallowed_methods,
    reason = "reads digest-record.json under the caller's blocking policy"
)]
pub(super) fn read(folder: &Path) -> Option<DigestRecord> {
    let bytes = fs::read(folder.join(DIGEST_RECORD)).ok()?;
    let record: DigestRecord = serde_json::from_slice(&bytes).ok()?;
    (record.format_version == RECORD_FORMAT_VERSION).then_some(record)
}

/// Writes `digest-record.json` into `folder` atomically via a unique temporary
/// file and rename so concurrent shared-lock launches never race on the staging
/// path.
pub(super) fn write(folder: &Path, digest: &str, entries: Vec<FileStat>) -> io::Result<()> {
    let record = DigestRecord {
        format_version: RECORD_FORMAT_VERSION,
        digest: digest.to_owned(),
        entries,
    };
    let mut bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
    bytes.push(b'\n');
    let mut staged = tempfile::Builder::new()
        .prefix(".digest-record-")
        .suffix(".new")
        .tempfile_in(folder)?;
    staged.write_all(&bytes)?;
    staged.as_file().sync_all()?;
    crate::durable::persist(staged, &folder.join(DIGEST_RECORD))?;
    Ok(())
}

/// Reads metadata of `path` following symbolic links, so callers can detect
/// whether a source file changed around a copy even when `path` is a symlink.
pub(super) fn stat_target(path: &Path) -> io::Result<TargetStat> {
    platform::stat(path, true)
}

fn stat_entry(path: &Path, relative: String, is_symlink: bool) -> io::Result<FileStat> {
    let raw = platform::stat(path, false)?;
    let (kind, link_target) = if is_symlink {
        let target = fs::read_link(path)?;
        let target = target.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "a link's target is not UTF-8")
        })?;
        (EntryKind::Symlink, Some(target.to_owned()))
    } else {
        (EntryKind::File, None)
    };
    Ok(FileStat {
        path: relative,
        kind,
        size: raw.size,
        mtime: raw.mtime,
        ctime: raw.ctime,
        identity: raw.identity,
        link_target,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TargetStat {
    pub(super) size: u64,
    mtime: Timestamp,
    ctime: Timestamp,
    identity: FileIdentity,
}

#[cfg(unix)]
mod platform {
    use std::fs;
    use std::io;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    use super::{FileIdentity, TargetStat, Timestamp};

    #[expect(
        clippy::disallowed_methods,
        reason = "reads file metadata under the caller's blocking policy"
    )]
    pub(super) fn stat(path: &Path, follow_symlinks: bool) -> io::Result<TargetStat> {
        let metadata = if follow_symlinks {
            fs::metadata(path)?
        } else {
            fs::symlink_metadata(path)?
        };
        Ok(TargetStat {
            size: metadata.len(),
            mtime: Timestamp {
                secs: metadata.mtime(),
                nanos: metadata.mtime_nsec(),
            },
            ctime: Timestamp {
                secs: metadata.ctime(),
                nanos: metadata.ctime_nsec(),
            },
            identity: FileIdentity::Unix {
                dev: metadata.dev(),
                ino: metadata.ino(),
            },
        })
    }
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "Windows exposes file IDs and change times only through its Win32 file-information calls (#2180)"
)]
mod platform {
    use std::ffi::c_void;
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::ptr::null;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        OPEN_EXISTING,
    };

    use super::{FileIdentity, TargetStat, Timestamp};

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid handle returned by `CreateFileW`.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn windows_timestamp(ticks_100ns: i64) -> Timestamp {
        Timestamp {
            secs: ticks_100ns / 10_000_000,
            nanos: (ticks_100ns % 10_000_000) * 100,
        }
    }

    /// Converts `path` into a NUL-terminated UTF-16 buffer with a `\\?\`
    /// verbatim prefix so raw Win32 `CreateFileW` handles paths longer than
    /// `MAX_PATH` (260 UTF-16 code units) without failing with
    /// `ERROR_PATH_NOT_FOUND` (`os error 3`).
    fn verbatim_wide(path: &Path) -> io::Result<Vec<u16>> {
        const VERBATIM_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
        const DEVICE_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
        let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
        if raw.starts_with(&VERBATIM_PREFIX) || raw.starts_with(&DEVICE_PREFIX) {
            let mut wide = raw;
            wide.push(0);
            return Ok(wide);
        }
        // Resolve relative components lexically without following symbolic
        // links (important because `stat` passes `FILE_FLAG_OPEN_REPARSE_POINT`).
        let abs = std::path::absolute(path)?;
        let mut normalized: Vec<u16> = abs
            .as_os_str()
            .encode_wide()
            .map(|unit| {
                if unit == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    unit
                }
            })
            .collect();
        if normalized.starts_with(&VERBATIM_PREFIX) || normalized.starts_with(&DEVICE_PREFIX) {
            normalized.push(0);
            return Ok(normalized);
        }
        let mut wide = Vec::with_capacity(normalized.len() + 9);
        if normalized.starts_with(&[u16::from(b'\\'), u16::from(b'\\')]) {
            for &byte in br"\\?\UNC\" {
                wide.push(u16::from(byte));
            }
            wide.extend_from_slice(&normalized[2..]);
        } else {
            wide.extend_from_slice(&VERBATIM_PREFIX);
            wide.extend_from_slice(&normalized);
        }
        wide.push(0);
        Ok(wide)
    }

    pub(super) fn stat(path: &Path, follow_symlinks: bool) -> io::Result<TargetStat> {
        let wide = verbatim_wide(path)?;
        let flags = FILE_FLAG_BACKUP_SEMANTICS
            | if follow_symlinks {
                0
            } else {
                FILE_FLAG_OPEN_REPARSE_POINT
            };
        // SAFETY: `wide` is NUL-terminated; `FILE_READ_ATTRIBUTES` reads only
        // metadata without opening file contents.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                flags,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let handle = OwnedHandle(handle);

        // SAFETY: `by_handle` is a plain-old-data Win32 struct filled by the OS.
        let mut by_handle: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        // SAFETY: `handle.0` is valid and `by_handle` is writable.
        let ok = unsafe { GetFileInformationByHandle(handle.0, &raw mut by_handle) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `basic` is a plain-old-data Win32 struct filled by the OS.
        let mut basic: FILE_BASIC_INFO = unsafe { zeroed() };
        let size = u32::try_from(size_of::<FILE_BASIC_INFO>())
            .map_err(|_| io::Error::other("FILE_BASIC_INFO size overflow"))?;
        // SAFETY: `handle.0` is valid and `basic` is writable of `size` bytes.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle.0,
                FileBasicInfo,
                (&raw mut basic).cast::<c_void>(),
                size,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        let file_size =
            (u64::from(by_handle.nFileSizeHigh) << 32) | u64::from(by_handle.nFileSizeLow);
        let file_index =
            (u64::from(by_handle.nFileIndexHigh) << 32) | u64::from(by_handle.nFileIndexLow);
        Ok(TargetStat {
            size: file_size,
            mtime: windows_timestamp(basic.LastWriteTime),
            ctime: windows_timestamp(basic.ChangeTime),
            identity: FileIdentity::Windows {
                volume_serial: by_handle.dwVolumeSerialNumber,
                file_index,
            },
        })
    }
}
