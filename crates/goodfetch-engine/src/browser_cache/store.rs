//! The Browser cache's folder on disk (ADR 0098), read and written only on
//! the tasks module's blocking policy:
//!
//! ```text
//! <root>/<kind>/<name>/<build>/   one entry: entry.json, lock, files/
//! <root>/.partial/<unique>/       an install in progress
//! <root>/.deleting/<unique>/      a deletion in progress, finished by the next clean-up
//! <root>/.clean-up                when the automatic clean-up last ran
//! ```
//!
//! A launched browser holds a shared lock on its entry's `lock` file; a
//! deletion takes it exclusively without waiting, renames the entry into
//! `.deleting/`, then deletes it.
#![expect(
    clippy::disallowed_methods,
    reason = "the cache's files are read and written on the tasks module's blocking policy, never on an async worker"
)]

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind, BrowserCacheEntry};
use goodfetch_protocol::formats::{BROWSER_CACHE, Compatibility};
use goodfetch_saved_file::{PartialSave, sync_folder};

const ENTRY: &str = "entry.json";
const LOCK: &str = "lock";
const FILES: &str = "files";
const PARTIAL: &str = ".partial";
const DELETING: &str = ".deleting";
const CLEAN_UP_MARKER: &str = ".clean-up";

/// Every kind this engine knows, whose folders it reads.
pub(super) const KINDS: [ArtifactKind; 8] = [
    ArtifactKind::Browser,
    ArtifactKind::Driver,
    ArtifactKind::ExecutableCopy,
    ArtifactKind::EngineExecutable,
    ArtifactKind::CleanUpRules,
    ArtifactKind::MouseMovements,
    ArtifactKind::PluginRuntime,
    ArtifactKind::ProvingGround,
];

/// Whether `segment` may name a folder of the cache: a name or a build.
pub(super) fn is_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('.')
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+'))
}

/// Writes `files`, each a relative path with its bytes, under `folder`.
///
/// # Errors
///
/// When a path leaves `folder`, or a file cannot be written.
pub(super) fn write_files(folder: &Path, files: &[(String, Vec<u8>)]) -> io::Result<()> {
    for (path, bytes) in files {
        if !path.split('/').all(is_segment) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{path}` is no path inside an artifact"),
            ));
        }
        let file = folder.join(path);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(file, bytes)?;
    }
    Ok(())
}

/// The folder of `id`'s entry.
pub(super) fn entry_folder(root: &Path, id: &ArtifactId) -> PathBuf {
    root.join(id.kind.as_str()).join(&id.name).join(&id.build)
}

/// The folder of an entry's files.
pub(super) fn files(folder: &Path) -> PathBuf {
    folder.join(FILES)
}

/// What an entry's folder holds, as this engine reads it.
pub(super) enum Read {
    /// An entry it can read, of the artifact its path names.
    Entry(BrowserCacheEntry),
    /// Nothing at that path.
    Absent,
    /// An entry it cannot read: in a newer format, malformed, or naming
    /// another artifact than its path. It is never deleted.
    Unreadable,
}

/// The entry in `folder`, which should hold `id`.
pub(super) fn read_entry(folder: &Path, id: &ArtifactId) -> Read {
    let bytes = match fs::read(folder.join(ENTRY)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !folder.exists() => {
            return Read::Absent;
        }
        Err(_) => return Read::Unreadable,
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Read::Unreadable;
    };
    // The version decides first, so an entry of a newer minor with fields
    // this engine does not know is unreadable, not malformed.
    let readable = value
        .get("format_version")
        .and_then(|version| serde_json::from_value(version.clone()).ok())
        .is_some_and(|found| {
            BROWSER_CACHE
                .rule
                .compatibility(BROWSER_CACHE.version, found)
                == Compatibility::Compatible
        });
    if !readable {
        return Read::Unreadable;
    }
    match serde_json::from_value::<BrowserCacheEntry>(value) {
        Ok(entry) if entry.artifact == *id => Read::Entry(entry),
        _ => Read::Unreadable,
    }
}

/// Writes `entry` into `folder`, replacing what was there in one rename that
/// survives a power cut. Launches of one build write it at the same time, so
/// each writes a temporary file of its own.
pub(super) fn write_entry(folder: &Path, entry: &BrowserCacheEntry) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(entry).map_err(io::Error::other)?;
    bytes.push(b'\n');
    let mut saving = PartialSave::create(folder, OsStr::new(ENTRY))?;
    saving.write(&bytes)?;
    saving.install(|error, _| error)?;
    sync_folder(folder)
}

/// A lock on an entry, released when it drops.
pub(super) struct Lock(
    #[expect(dead_code, reason = "held for its lock, which drops with it")] File,
);

/// How taking a lock went.
pub(super) enum Locking {
    /// Taken.
    Taken(Lock),
    /// Another process holds it in a way that excludes this one.
    Held,
    /// The entry has no lock file, such as when it is gone.
    Missing,
}

fn try_lock(folder: &Path, exclusive: bool) -> io::Result<Locking> {
    // Windows `LockFileEx` requires write access to take an exclusive lock
    // (opening read-only returns `ERROR_ACCESS_DENIED`, os error 5).
    let mut options = OpenOptions::new();
    options.read(true);
    if exclusive {
        options.write(true);
    }
    let file = match options.open(folder.join(LOCK)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Locking::Missing),
        Err(error) => return Err(error),
    };
    let taken = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match taken {
        Ok(()) => Ok(Locking::Taken(Lock(file))),
        Err(TryLockError::WouldBlock) => Ok(Locking::Held),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// A shared lock on the entry in `folder`, which a launched browser holds.
pub(super) fn lock_shared(folder: &Path) -> io::Result<Locking> {
    try_lock(folder, false)
}

/// The exclusive lock a deletion takes, without waiting.
pub(super) fn lock_exclusive(folder: &Path) -> io::Result<Locking> {
    try_lock(folder, true)
}

/// Whether this engine can write the cache at `root`, which it creates if
/// it can.
pub(super) fn writable(root: &Path) -> bool {
    fs::create_dir_all(root).is_ok()
        && tempfile::Builder::new()
            .prefix(".write-check")
            .tempfile_in(root)
            .is_ok()
}

/// A folder for an install in progress, removed when it drops unless it
/// was moved into place.
pub(super) fn partial(root: &Path) -> io::Result<tempfile::TempDir> {
    let folder = root.join(PARTIAL);
    fs::create_dir_all(&folder)?;
    tempfile::Builder::new()
        .prefix("install")
        .tempdir_in(folder)
}

/// Puts the install in `partial`, whose `files/` holds the artifact's files,
/// in place as `id`'s entry, with its lock file and `entry`. `Ok(false)` when
/// another process put the same entry in place first.
pub(super) fn install(
    root: &Path,
    partial: tempfile::TempDir,
    id: &ArtifactId,
    entry: &BrowserCacheEntry,
) -> io::Result<bool> {
    File::create(partial.path().join(LOCK))?.sync_all()?;
    write_entry(partial.path(), entry)?;
    let folder = entry_folder(root, id);
    if let Some(parent) = folder.parent() {
        fs::create_dir_all(parent)?;
    }
    let staged = partial.keep();
    match fs::rename(&staged, &folder) {
        Ok(()) => Ok(true),
        Err(_) if folder.join(ENTRY).exists() => {
            fs::remove_dir_all(staged)?;
            Ok(false)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(staged);
            Err(error)
        }
    }
}

/// The bytes the files under `folder` take, its subfolders' included;
/// links are counted as themselves, never followed.
pub(super) fn bytes(folder: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        total += if metadata.is_dir() {
            bytes(&entry.path())?
        } else {
            metadata.len()
        };
    }
    Ok(total)
}

/// Moves `folder` out of the cache into `.deleting/`, lets `lock` go, then
/// deletes it. A deletion cut off after the rename is finished by
/// [`finish_deletions`].
///
/// Outside Windows, the lock is held across the move, so a launch never
/// takes the shared lock of an entry that is about to leave the cache. Once
/// moved, the entry is no longer in the cache, so its lock guards nothing
/// more; and its lock file, open while locked, would keep the folder from
/// being deleted where a deleted file stays in its folder until its last
/// handle closes: Windows on a volume without POSIX delete semantics, such
/// as FAT32 or exFAT, and Wine (os error 145).
///
/// On Windows, the lock goes before the move instead, because an open
/// handle to `folder\lock` makes the move fail (`ERROR_ACCESS_DENIED`, os
/// error 5, or `ERROR_SHARING_VIOLATION`, os error 32). A launch that holds
/// the shared lock, taken in between or held all along when `lock` is
/// `None`, makes the move fail the same way: the move is all or nothing, so
/// the entry stays whole in place and the deletion reports
/// [`Deleted::InUse`].
pub(super) fn delete(root: &Path, folder: &Path, lock: Option<Lock>) -> io::Result<Deleted> {
    let deleting = root.join(DELETING);
    fs::create_dir_all(&deleting)?;
    let target = tempfile::Builder::new()
        .prefix("entry")
        .tempdir_in(&deleting)?
        .keep();
    fs::remove_dir(&target)?;
    #[cfg(windows)]
    {
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        drop(lock);
        if let Err(error) = fs::rename(folder, &target) {
            return match error.raw_os_error() {
                Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION) => {
                    // A launch's open handle and a real permission fault
                    // both refuse with os error 5: the log keeps the second
                    // visible.
                    tracing::warn!(
                        entry = %folder.display(),
                        %error,
                        "a Browser cache entry stays in place: Windows refused its move, as for an entry a launch holds",
                    );
                    Ok(Deleted::InUse)
                }
                _ => Err(error),
            };
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(folder, &target)?;
        drop(lock);
    }
    fs::remove_dir_all(target)?;
    Ok(Deleted::Gone)
}

/// How a [`delete`] went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(super) enum Deleted {
    /// The entry left the cache.
    Gone,
    /// A launch holds the entry open, so it stays whole in place. Only Windows
    /// reports it: elsewhere the held exclusive lock keeps launches out.
    InUse,
}

impl Deleted {
    /// `Ok` once the entry at `folder` is gone; an error when a launch holds
    /// it, for a caller that would otherwise install over it.
    pub(super) fn gone(self, folder: &Path) -> io::Result<()> {
        match self {
            Self::Gone => Ok(()),
            Self::InUse => Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                format!("{} is in use by another process", folder.display()),
            )),
        }
    }
}

/// Finishes every deletion an earlier clean-up was cut off in.
pub(super) fn finish_deletions(root: &Path) -> io::Result<()> {
    let deleting = root.join(DELETING);
    let entries = match fs::read_dir(&deleting) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Every entry folder of the kinds this engine knows: `(kind, name, build,
/// folder)`. Folders of other kinds are never listed, so never deleted.
pub(super) fn entry_folders(root: &Path) -> io::Result<Vec<(ArtifactId, PathBuf)>> {
    let mut found = Vec::new();
    for kind in KINDS {
        let kind_folder = root.join(kind.as_str());
        for name in subfolders(&kind_folder)? {
            for build in subfolders(&kind_folder.join(&name))? {
                let folder = kind_folder.join(&name).join(&build);
                found.push((
                    ArtifactId {
                        kind,
                        name: name.clone(),
                        build,
                    },
                    folder,
                ));
            }
        }
    }
    found.sort();
    Ok(found)
}

fn subfolders(folder: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(name) = entry.file_name().to_str()
            && is_segment(name)
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// When the automatic clean-up last ran, if this engine can read it.
pub(super) fn last_clean_up(root: &Path) -> Option<jiff::Timestamp> {
    fs::read_to_string(root.join(CLEAN_UP_MARKER))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Records that the automatic clean-up ran at `now`.
pub(super) fn record_clean_up(root: &Path, now: jiff::Timestamp) -> io::Result<()> {
    fs::write(root.join(CLEAN_UP_MARKER), format!("{now}\n"))
}
