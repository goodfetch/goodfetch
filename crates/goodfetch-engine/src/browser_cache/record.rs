//! The Browser cache's stat-based digest record (#2180): written beside
//! `entry.json` whenever a build's files digest to their pinned digest (at
//! install, download, or a launch that digests), and checked on later launches
//! so an unchanged held build is verified without reading its file contents.
//!
//! Kept in its own file (`digest-record.json`), never inside `entry.json`,
//! because inodes and change times differ on each write while `entry.json`
//! stays byte-identical for the Compatibility corpus. Deleted automatically
//! when the entry folder is removed.
#![expect(
    clippy::disallowed_methods,
    reason = "the digest record walks and writes cache files on the tasks module's blocking policy, never on an async worker"
)]

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::artifact::{FILE, file_digest, tree_digest};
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
    collect_stats(root, "", &mut entries)?;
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
    collect_digest_and_stats(root, "", &mut digested, &mut stats, &mut stable)?;
    stats.sort_by(|left, right| left.path.cmp(&right.path));
    Ok((tree_digest(digested), stable.then_some(stats)))
}

/// Reads `digest-record.json` from `folder`, returning `None` if it is
/// missing, unreadable, malformed, or of an unknown format version.
pub(super) fn read(folder: &Path) -> Option<DigestRecord> {
    let bytes = fs::read(folder.join(DIGEST_RECORD)).ok()?;
    let record: DigestRecord = serde_json::from_slice(&bytes).ok()?;
    (record.format_version == RECORD_FORMAT_VERSION).then_some(record)
}

/// Writes `digest-record.json` into `folder` atomically via rename.
pub(super) fn write(folder: &Path, digest: &str, entries: Vec<FileStat>) -> io::Result<()> {
    let record = DigestRecord {
        format_version: RECORD_FORMAT_VERSION,
        digest: digest.to_owned(),
        entries,
    };
    let mut bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
    bytes.push(b'\n');
    let staged = folder.join(".digest-record.json.new");
    {
        let mut file = File::create(&staged)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(staged, folder.join(DIGEST_RECORD))
}

fn collect_stats(folder: &Path, prefix: &str, out: &mut Vec<FileStat>) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "a file name is not UTF-8")
        })?;
        let relative = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            out.push(stat_entry(&path, relative, true)?);
        } else if file_type.is_dir() {
            collect_stats(&path, &relative, out)?;
        } else {
            out.push(stat_entry(&path, relative, false)?);
        }
    }
    Ok(())
}

fn collect_digest_and_stats(
    folder: &Path,
    prefix: &str,
    digested: &mut Vec<(String, u8, Digest)>,
    stats: &mut Vec<FileStat>,
    stable: &mut bool,
) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "a file name is not UTF-8")
        })?;
        let relative = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            let before = stat_entry(&path, relative.clone(), true)?;
            let target = before
                .link_target
                .as_deref()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing link target"))?;
            let digest = Digest::of(target.as_bytes());
            let after = stat_entry(&path, relative.clone(), true)?;
            if before != after {
                *stable = false;
            }
            digested.push((relative, b'l', digest));
            stats.push(before);
        } else if file_type.is_dir() {
            collect_digest_and_stats(&path, &relative, digested, stats, stable)?;
        } else {
            let before = stat_entry(&path, relative.clone(), false)?;
            let digest = file_digest(&path)?;
            let after = stat_entry(&path, relative.clone(), false)?;
            if before != after {
                *stable = false;
            }
            digested.push((relative, FILE, digest));
            stats.push(before);
        }
    }
    Ok(())
}

fn stat_entry(path: &Path, relative: String, is_symlink: bool) -> io::Result<FileStat> {
    let raw = platform::stat(path)?;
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

struct RawStat {
    size: u64,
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

    use super::{FileIdentity, RawStat, Timestamp};

    pub(super) fn stat(path: &Path) -> io::Result<RawStat> {
        let metadata = fs::symlink_metadata(path)?;
        Ok(RawStat {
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

    use super::{FileIdentity, RawStat, Timestamp};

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

    pub(super) fn stat(path: &Path) -> io::Result<RawStat> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` is NUL-terminated; `FILE_READ_ATTRIBUTES` reads only
        // metadata without opening file contents, and
        // `FILE_FLAG_OPEN_REPARSE_POINT` does not follow symbolic links.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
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
        Ok(RawStat {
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
