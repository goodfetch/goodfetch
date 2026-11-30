//! The crash VFS (ADR 0060), modelled on SQLite's own: an in-memory SQLite
//! VFS, built on `sqlite-plugin` and registered by name with the SQLite
//! `rusqlite` bundles, so the code under test opens its database with the
//! VFS name as a value and production passes none. It holds every write and
//! truncation until a sync of its file; a crash then keeps them (a process
//! crash) or drops, tears or reorders them from the seed (a power cut), and
//! refuses every later I/O through a handle the crashed instance opened.
//! Opening, deleting and looking up a file belong to the next instance, as a
//! restarted process's would. It also injects I/O errors and a full disk at
//! chosen operations.
//!
//! Files live in memory under the path SQLite or direct file helpers open them
//! with, so a test touches no real file and behaves alike on every OS. Each
//! parent directory tracks its own unsynced `create`, `rename`, and `unlink`
//! mutations until synced (by [`CrashVfs::sync_dir`] or by SQLite's first
//! `xSync` of a newly created file, matching `os_unix.c`'s `UNIXFILE_DIRSYNC`):
//! a process crash keeps unsynced directory mutations, while a power cut drops
//! or reverts them from the seed. The locks and shared memory serve several
//! connections of one process, so WAL databases work. The VFS claims no device
//! characteristic: SQLite then expects any sector to tear and writes to land
//! out of order.
#![expect(
    clippy::disallowed_types,
    reason = "SQLite calls a VFS from any connection's thread: one Mutex guards the whole \
              in-memory disk for the length of one VFS call, with no lock order to test under loom"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "test-only support fixture: a panicking test leaves in-memory VFS state inspectable for cleanup"
)]

mod dir;
mod sqlite;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chacha20::ChaCha20Rng;
use chacha20::rand_core::Rng as _;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use sqlite_plugin::flags::LockLevel;
use sqlite_plugin::vars;
use sqlite_plugin::vfs::{RegisterOpts, VfsResult, register_static};

use crate::seeded;
use dir::{DirChange, Directory, InodeId, draw_landed_dir, join_path, normalize_dir, split_parent};
use sqlite::{SharedMemory, SqliteVfs};

pub use dir::{CrashedDirectory, LandedDir};

/// A crash VFS registered under its name. Clones share one in-memory disk.
#[derive(Clone)]
pub struct CrashVfs {
    name: String,
    disk: Arc<Mutex<Disk>>,
}

/// The name alone: the disk is behind a lock SQLite may hold, and its
/// shared memory is written through raw addresses, so `Debug` reads
/// neither.
impl fmt::Debug for CrashVfs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CrashVfs")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl CrashVfs {
    /// Registers a crash VFS under `name`, its later draws taken from
    /// `seed`. The VFS stays registered until the process ends.
    ///
    /// # Errors
    ///
    /// [`CrashVfsError::NameTaken`] if this process already registered a
    /// crash VFS under `name`, [`CrashVfsError::NameInvalid`] if `name`
    /// holds a NUL, and [`CrashVfsError::Register`] if SQLite refuses it.
    pub fn register(name: &str, seed: u64) -> Result<Self, CrashVfsError> {
        let c_name = CString::new(name).map_err(|_| CrashVfsError::NameInvalid {
            name: name.to_owned(),
        })?;
        let mut names = registered_names();
        if !names.insert(name.to_owned()) {
            return Err(CrashVfsError::NameTaken {
                name: name.to_owned(),
            });
        }
        let disk = Arc::new(Mutex::new(Disk::new(seed)));
        let vfs = SqliteVfs {
            disk: Arc::clone(&disk),
        };
        register_static(
            c_name,
            vfs,
            RegisterOpts {
                make_default: false,
            },
        )
        .map_err(|code| {
            names.remove(name);
            CrashVfsError::Register { code }
        })?;
        Ok(Self {
            name: name.to_owned(),
            disk,
        })
    }

    /// The name the code under test opens its database with.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// How many I/O operations the VFS has run, which is the index of the
    /// next one.
    ///
    /// The operations counted are opens, deletes, existence checks, reads,
    /// writes, truncations, syncs and size queries; locks and shared memory
    /// are not. One workload runs the same operations in the same order
    /// each time, so an index found once names the same operation again.
    pub fn operations(&self) -> u64 {
        lock(&self.disk).operation_count()
    }

    /// How many syncs the VFS has run, as a counted benchmark reads them
    /// (ADR 0140).
    pub fn syncs(&self) -> u64 {
        lock(&self.disk).sync_count()
    }

    /// Injects `fault` at the I/O operation numbered `index`, from 0 at
    /// registration (see [`CrashVfs::operations`]). A later call for the
    /// same index replaces the fault.
    pub fn fail_at(&self, index: u64, fault: IoFault) {
        lock(&self.disk).fail_at(index, fault);
    }

    /// Frees the disk an [`IoFault::Full`] filled, as a person freeing space
    /// does: writes that grow a file succeed again.
    pub fn free_space(&self) {
        lock(&self.disk).free_space();
    }

    /// Crashes the instance: every file the code under test opened before
    /// now fails each I/O, and a database opened afterwards (the next
    /// process, as [`after_crash`] opens it) sees what the crash left on the
    /// disk. A process crash keeps every unsynced write and directory entry
    /// mutation; a power cut drops, tears or reorders each file's unsynced
    /// writes and drops or reverts each directory's unsynced `create`,
    /// `rename`, and `unlink` mutations as the seed chooses, always losing at
    /// least one of them. Returns what landed.
    pub fn crash(&self, kind: CrashKind) -> Crash {
        lock(&self.disk).crash(kind)
    }

    /// Creates or overwrites `path` with `bytes`. A newly created file records
    /// an unsynced `create` in its parent directory, and `bytes` remain
    /// unsynced until [`CrashVfs::sync_file`] is called.
    pub fn write_file(&self, path: &str, bytes: &[u8]) {
        lock(&self.disk).write_file(path, bytes);
    }

    /// Syncs the file data of `path` without syncing its parent directory.
    /// Returns `false` if `path` does not exist.
    pub fn sync_file(&self, path: &str) -> bool {
        lock(&self.disk).sync_file(path)
    }

    /// Renames `from` to `to`, recording an unsynced `rename` in the shared
    /// parent directory (or an unsynced `unlink` and `create` across different
    /// parent directories). Returns `false` if `from` does not exist.
    pub fn rename_file(&self, from: &str, to: &str) -> bool {
        lock(&self.disk).rename_file(from, to)
    }

    /// Unlinks `path`, recording an unsynced `unlink` in its parent directory.
    /// Returns `false` if `path` does not exist.
    pub fn unlink_file(&self, path: &str) -> bool {
        lock(&self.disk).unlink_file(path)
    }

    /// Syncs parent directory `dir`, making all pending `create`, `rename`,
    /// and `unlink` mutations in `dir` durable across a power cut.
    pub fn sync_dir(&self, dir: &str) {
        lock(&self.disk).sync_dir(dir);
    }

    /// Whether a file currently exists at `path`.
    pub fn exists(&self, path: &str) -> bool {
        lock(&self.disk).lookup_inode(path).is_some()
    }

    /// The current bytes of `path`, if it exists.
    pub fn read_file(&self, path: &str) -> Option<Vec<u8>> {
        lock(&self.disk).read_file(path)
    }
}

/// A fault injected at one I/O operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoFault {
    /// The operation fails with SQLite's I/O error for it
    /// (`SQLITE_IOERR_WRITE` for a write, `SQLITE_IOERR_FSYNC` for a sync,
    /// `SQLITE_CANTOPEN` for an open).
    Error,
    /// The disk is full from this operation on, across crashes, for as long
    /// as the VFS lives: every write or truncation that would grow a file
    /// fails with `SQLITE_FULL`, and the rest still succeed.
    Full,
}

/// How the instance crashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashKind {
    /// The process dies; the OS still writes what it was given.
    Process,
    /// The machine loses power: only what was synced is sure to be there.
    PowerCut,
}

/// What a crash left: for each file with unsynced changes (writes and
/// truncations) and each parent directory with unsynced mutations (`create`,
/// `rename`, `unlink`), in path order, which of them landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crash {
    /// The kind of crash.
    pub kind: CrashKind,
    /// The files that had unsynced changes.
    pub files: Vec<CrashedFile>,
    /// The parent directories that had unsynced entry mutations.
    pub directories: Vec<CrashedDirectory>,
}

/// One file's unsynced changes at a crash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashedFile {
    /// The path SQLite opened it with.
    pub path: String,
    /// How many changes were unsynced.
    pub unsynced: usize,
    /// Which of them landed.
    pub landed: Landed,
}

/// Which unsynced changes of a file landed, numbered from 0 in the order
/// they were made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Landed {
    /// All of them (a process crash).
    All,
    /// None of them.
    None,
    /// The first `whole` landed, then the first `bytes` bytes of the next
    /// (none of a truncation), then nothing.
    Torn {
        /// How many changes landed whole.
        whole: usize,
        /// How many bytes of the torn write landed.
        bytes: usize,
    },
    /// These landed, out of order with the ones that did not.
    Reordered {
        /// The changes that landed.
        changes: Vec<usize>,
    },
}

/// Opens the database at `path` again through `vfs`, as the next process
/// would after a crash, and checks it with `PRAGMA integrity_check`. The
/// connection it returns is the caller's, to check its acknowledged commits
/// against its reference model.
///
/// # Errors
///
/// [`AfterCrashError::Damaged`] with SQLite's findings if the database is
/// damaged: the check reports a problem, or SQLite refuses to read the file
/// as a database (`SQLITE_CORRUPT`, `SQLITE_NOTADB`).
/// [`AfterCrashError::Open`] if it cannot be opened for another reason (a
/// missing file included), and [`AfterCrashError::Check`] if the check
/// cannot run for another reason.
pub fn after_crash(vfs: &CrashVfs, path: &str) -> Result<Connection, AfterCrashError> {
    let connection = Connection::open_with_flags_and_vfs(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        vfs.name(),
    )
    .map_err(|error| damaged(error).unwrap_or_else(AfterCrashError::Open))?;
    let findings = connection
        .prepare("PRAGMA integrity_check")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|error| damaged(error).unwrap_or_else(AfterCrashError::Check))?;
    if findings != ["ok"] {
        return Err(AfterCrashError::Damaged { findings });
    }
    Ok(connection)
}

/// The damage `error` reports, or the error itself when it reports none.
fn damaged(error: rusqlite::Error) -> Result<AfterCrashError, rusqlite::Error> {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
            Ok(AfterCrashError::Damaged {
                findings: vec![error.to_string()],
            })
        }
        _ => Err(error),
    }
}

/// Why a database failed [`after_crash`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AfterCrashError {
    /// The database is damaged.
    #[error("the database is damaged after the crash: {findings:?}")]
    Damaged {
        /// SQLite's findings: the lines `PRAGMA integrity_check` returned,
        /// or the error SQLite refused the file with.
        findings: Vec<String>,
    },
    /// The database could not be opened.
    #[error("the database could not be opened after the crash")]
    Open(#[source] rusqlite::Error),
    /// `PRAGMA integrity_check` could not run.
    #[error("the integrity check could not run after the crash")]
    Check(#[source] rusqlite::Error),
}

/// Why a crash VFS could not be registered.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CrashVfsError {
    /// This process already registered a crash VFS under this name.
    #[error("a crash VFS named {name:?} is already registered")]
    NameTaken {
        /// The name.
        name: String,
    },
    /// The name holds a NUL, which SQLite cannot take.
    #[error("the VFS name {name:?} holds a NUL")]
    NameInvalid {
        /// The name.
        name: String,
    },
    /// SQLite refused the registration.
    #[error("SQLite refused to register the VFS: code {code}")]
    Register {
        /// SQLite's result code.
        code: i32,
    },
}

/// The names this process registered, so a second registration under one
/// fails instead of hiding the first.
fn registered_names() -> MutexGuard<'static, BTreeSet<String>> {
    static NAMES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    NAMES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock(disk: &Mutex<Disk>) -> MutexGuard<'_, Disk> {
    disk.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The number of shared-memory lock slots SQLite uses (`SQLITE_SHM_NLOCK`).
const SHM_LOCKS: usize = 8;

/// The in-memory disk behind one registered VFS.
struct Disk {
    /// File bytes by inode, independent of directory entry names.
    inodes: BTreeMap<InodeId, File>,
    /// Per-parent-directory durable and live entries plus unsynced journals.
    directories: BTreeMap<String, Directory>,
    /// Newly created inodes whose parent directory has not yet been synced
    /// (models SQLite `os_unix.c`'s `UNIXFILE_DIRSYNC`).
    pending_dir_sync: BTreeSet<InodeId>,
    /// Reference counts of live SQLite handles per inode so garbage collection
    /// keeps unlinked-while-open inodes alive until closed.
    open_inodes: BTreeMap<InodeId, usize>,
    /// Next inode identifier to allocate.
    next_inode: u64,
    /// The files deleted when closed, which a crash deletes too.
    temporary: BTreeSet<String>,
    /// The lock each open handle holds on each file.
    locks: BTreeMap<String, BTreeMap<u64, LockLevel>>,
    /// The shared memory of each database, by the instance that mapped it
    /// and the database's path. A crashed instance's stays until its last
    /// mapper lets it go.
    shared_memory: BTreeMap<(u64, String), SharedMemory>,
    /// The id of the next handle, and of the next unnamed temporary file.
    next_id: u64,
    /// The live instance: each crash starts the next one.
    instance: u64,
    /// The seed's stream, from which each power cut draws.
    stream: ChaCha20Rng,
    /// How many I/O operations ran.
    operations: u64,
    /// How many of them were syncs.
    syncs: u64,
    /// The faults still to inject, by the index of their operation.
    faults: BTreeMap<u64, IoFault>,
    /// Whether the disk is full.
    full: bool,
}

/// File names and sizes, never their bytes or the shared memory's.
impl fmt::Debug for Disk {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sizes: BTreeMap<String, usize> = self
            .directories
            .iter()
            .flat_map(|(dir, directory)| {
                directory.current.iter().filter_map(|(name, inode)| {
                    let size = self.inodes.get(inode)?.current.len();
                    Some((join_path(dir, name), size))
                })
            })
            .collect();
        formatter
            .debug_struct("Disk")
            .field("files", &sizes)
            .field("instance", &self.instance)
            .field("operations", &self.operations)
            .finish_non_exhaustive()
    }
}

impl Disk {
    fn new(seed: u64) -> Self {
        Self {
            inodes: BTreeMap::new(),
            directories: BTreeMap::new(),
            pending_dir_sync: BTreeSet::new(),
            open_inodes: BTreeMap::new(),
            next_inode: 0,
            temporary: BTreeSet::new(),
            locks: BTreeMap::new(),
            shared_memory: BTreeMap::new(),
            next_id: 0,
            instance: 0,
            // Its own domain of the seed, apart from a kill's moment.
            stream: seeded::stream(seed, b"crash-vfs"),
            operations: 0,
            syncs: 0,
            faults: BTreeMap::new(),
            full: false,
        }
    }

    fn operation_count(&self) -> u64 {
        self.operations
    }

    fn sync_count(&self) -> u64 {
        self.syncs
    }

    fn fail_at(&mut self, index: u64, fault: IoFault) {
        self.faults.insert(index, fault);
    }

    fn free_space(&mut self) {
        self.full = false;
    }

    fn sync_dir(&mut self, dir: &str) {
        self.syncs += 1;
        self.sync_dir_inner(dir);
    }

    fn read_file(&self, path: &str) -> Option<Vec<u8>> {
        let inode = self.lookup_inode(path)?;
        self.inodes.get(&inode).map(|file| file.current.clone())
    }

    fn alloc_inode(&mut self) -> InodeId {
        let id = InodeId(self.next_inode);
        self.next_inode += 1;
        self.inodes.insert(id, File::default());
        id
    }

    fn lookup_inode(&self, path: &str) -> Option<InodeId> {
        let (dir, name) = split_parent(path);
        self.directories.get(&dir)?.current.get(&name).copied()
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) {
        let inode = if let Some(inode) = self.lookup_inode(path) {
            inode
        } else {
            let inode = self.alloc_inode();
            let (dir, name) = split_parent(path);
            let directory = self.directories.entry(dir).or_default();
            directory.current.insert(name.clone(), inode);
            directory.unsynced.push(DirChange::Create { name, inode });
            self.pending_dir_sync.insert(inode);
            inode
        };
        let file = self
            .inodes
            .get_mut(&inode)
            .expect("invariant: directory entry references an allocated inode");
        if !file.current.is_empty() {
            let truncate = Change::Truncate { size: 0 };
            truncate.apply(&mut file.current);
            file.unsynced.push(truncate);
        }
        if !bytes.is_empty() {
            let write = Change::Write {
                offset: 0,
                data: bytes.to_vec(),
            };
            write.apply(&mut file.current);
            file.unsynced.push(write);
        }
    }

    fn sync_file(&mut self, path: &str) -> bool {
        let Some(inode) = self.lookup_inode(path) else {
            return false;
        };
        let Some(file) = self.inodes.get_mut(&inode) else {
            return false;
        };
        file.durable.clone_from(&file.current);
        file.unsynced.clear();
        self.syncs += 1;
        true
    }

    fn rename_file(&mut self, from: &str, to: &str) -> bool {
        let (from_dir, from_name) = split_parent(from);
        let (to_dir, to_name) = split_parent(to);
        let Some(inode) = self
            .directories
            .get(&from_dir)
            .and_then(|directory| directory.current.get(&from_name).copied())
        else {
            return false;
        };
        if from_dir == to_dir {
            if from_name == to_name {
                return true;
            }
            let directory = self.directories.entry(from_dir).or_default();
            directory.current.remove(&from_name);
            directory.current.insert(to_name.clone(), inode);
            directory.unsynced.push(DirChange::Rename {
                from: from_name,
                to: to_name,
            });
        } else {
            let source = self.directories.entry(from_dir).or_default();
            source.current.remove(&from_name);
            source.unsynced.push(DirChange::Unlink { name: from_name });
            let destination = self.directories.entry(to_dir).or_default();
            destination.current.insert(to_name.clone(), inode);
            destination.unsynced.push(DirChange::Create {
                name: to_name,
                inode,
            });
        }
        true
    }

    fn unlink_file(&mut self, path: &str) -> bool {
        let (dir, name) = split_parent(path);
        let is_temporary = self.temporary.remove(path);
        let Some(directory) = self.directories.get_mut(&dir) else {
            return false;
        };
        if directory.current.remove(&name).is_none() {
            return false;
        }
        if is_temporary {
            directory.durable.remove(&name);
        } else {
            directory.unsynced.push(DirChange::Unlink { name });
        }
        self.garbage_collect_inodes();
        true
    }

    fn sync_dir_inner(&mut self, dir: &str) {
        let normalized = normalize_dir(dir);
        if let Some(directory) = self.directories.get_mut(&normalized) {
            directory.sync();
            for inode in directory.current.values() {
                self.pending_dir_sync.remove(inode);
            }
        }
        self.garbage_collect_inodes();
    }

    fn garbage_collect_inodes(&mut self) {
        let mut live: BTreeSet<InodeId> = self.open_inodes.keys().copied().collect();
        for directory in self.directories.values() {
            live.extend(directory.current.values().copied());
            live.extend(directory.durable.values().copied());
            for change in &directory.unsynced {
                if let DirChange::Create { inode, .. } = change {
                    live.insert(*inode);
                }
            }
        }
        self.inodes.retain(|inode, _| live.contains(inode));
        self.pending_dir_sync.retain(|inode| live.contains(inode));
    }

    /// Counts one I/O operation and injects its fault: an
    /// [`IoFault::Error`] fails it with `code`, an [`IoFault::Full`] fills
    /// the disk.
    fn operate(&mut self, code: i32) -> VfsResult<()> {
        let index = self.operations;
        self.operations += 1;
        match self.faults.remove(&index) {
            Some(IoFault::Error) => Err(code),
            Some(IoFault::Full) => {
                self.full = true;
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Fails with `SQLITE_FULL` when the disk is full and `inode` would
    /// grow to `size` bytes.
    fn refuse_growth(&self, inode: InodeId, size: usize) -> VfsResult<()> {
        let grows = self
            .inodes
            .get(&inode)
            .is_some_and(|file| size > file.current.len());
        if self.full && grows {
            Err(vars::SQLITE_FULL)
        } else {
            Ok(())
        }
    }

    fn crash(&mut self, kind: CrashKind) -> Crash {
        // Land unsynced file bytes in deterministic path order before resolving
        // directory mutations, so existing file seeds remain deterministic.
        // Include inodes referenced only in `directory.unsynced` (`DirChange::Create`)
        // so a resurrected file never survives a power cut with unlanded writes.
        let mut path_for_inode: BTreeMap<InodeId, String> = BTreeMap::new();
        for (dir, directory) in &self.directories {
            for (name, inode) in &directory.current {
                path_for_inode
                    .entry(*inode)
                    .or_insert_with(|| join_path(dir, name));
            }
            for (name, inode) in &directory.durable {
                path_for_inode
                    .entry(*inode)
                    .or_insert_with(|| join_path(dir, name));
            }
            for change in &directory.unsynced {
                if let DirChange::Create { name, inode } = change {
                    path_for_inode
                        .entry(*inode)
                        .or_insert_with(|| join_path(dir, name));
                }
            }
        }
        let mut ordered_inodes: Vec<(String, InodeId)> = path_for_inode
            .into_iter()
            .map(|(inode, path)| (path, inode))
            .collect();
        ordered_inodes.sort();

        let mut files = Vec::new();
        for (path, inode) in ordered_inodes {
            let Some(file) = self.inodes.get_mut(&inode) else {
                continue;
            };
            if file.unsynced.is_empty() {
                continue;
            }
            let landed = match kind {
                CrashKind::Process => Landed::All,
                CrashKind::PowerCut => draw_landed(&mut self.stream, &file.unsynced),
            };
            file.land(&landed);
            files.push(CrashedFile {
                path,
                unsynced: file.unsynced.len(),
                landed,
            });
            file.unsynced.clear();
        }

        let mut directories = Vec::new();
        for (dir_path, directory) in &mut self.directories {
            if directory.unsynced.is_empty() {
                continue;
            }
            let unsynced = directory.unsynced.len();
            let landed = match kind {
                CrashKind::Process => LandedDir::All,
                CrashKind::PowerCut => draw_landed_dir(&mut self.stream, unsynced),
            };
            directory.land(&landed);
            directories.push(CrashedDirectory {
                path: dir_path.clone(),
                unsynced,
                landed,
            });
        }

        for path in std::mem::take(&mut self.temporary) {
            let (dir, name) = split_parent(&path);
            if let Some(directory) = self.directories.get_mut(&dir) {
                directory.current.remove(&name);
                directory.durable.remove(&name);
            }
        }
        self.locks.clear();
        self.open_inodes.clear();
        self.pending_dir_sync.clear();
        self.garbage_collect_inodes();
        self.instance += 1;
        Crash {
            kind,
            files,
            directories,
        }
    }
}

/// Which of a file's unsynced `changes` a power cut lands, drawn from the
/// stream: none, a torn prefix, or a reordered subset, never all of them.
fn draw_landed(stream: &mut ChaCha20Rng, changes: &[Change]) -> Landed {
    let count = changes.len();
    match draw(stream, 3) {
        0 => Landed::None,
        1 => {
            let whole = draw(stream, count);
            let bytes = match &changes[whole] {
                Change::Write { data, .. } => draw(stream, data.len()),
                Change::Truncate { .. } => 0,
            };
            Landed::Torn { whole, bytes }
        }
        _ => {
            let lost = draw(stream, count);
            let changes = (0..count)
                .filter(|change| *change != lost && draw(stream, 2) == 1)
                .collect();
            Landed::Reordered { changes }
        }
    }
}

/// A number below `bound`, from the stream (with a modulo bias far below
/// anything a test notices).
fn draw(stream: &mut ChaCha20Rng, bound: usize) -> usize {
    let bound = u64::try_from(bound).expect("invariant: a usize fits in a u64");
    usize::try_from(stream.next_u64() % bound).expect("invariant: drawn below a usize bound")
}

/// One file: what a sync made durable, what reads see, and the changes
/// since the last sync, in order.
#[derive(Debug, Default)]
struct File {
    durable: Vec<u8>,
    current: Vec<u8>,
    unsynced: Vec<Change>,
}

impl File {
    /// Lands the unsynced changes a crash lets through on the durable
    /// bytes, which become what the next instance reads.
    fn land(&mut self, landed: &Landed) {
        match landed {
            Landed::All => self.durable.clone_from(&self.current),
            Landed::None => {}
            Landed::Torn { whole, bytes } => {
                for change in &self.unsynced[..*whole] {
                    change.apply(&mut self.durable);
                }
                if let Change::Write { offset, data } = &self.unsynced[*whole]
                    && *bytes > 0
                {
                    write_at(&mut self.durable, *offset, &data[..*bytes]);
                }
            }
            Landed::Reordered { changes } => {
                for change in changes {
                    self.unsynced[*change].apply(&mut self.durable);
                }
            }
        }
        self.current.clone_from(&self.durable);
    }
}

/// A change not yet synced.
#[derive(Debug, Clone)]
enum Change {
    Write { offset: usize, data: Vec<u8> },
    Truncate { size: usize },
}

impl Change {
    fn apply(&self, bytes: &mut Vec<u8>) {
        match self {
            Self::Write { offset, data } => write_at(bytes, *offset, data),
            Self::Truncate { size } => bytes.resize(*size, 0),
        }
    }
}

fn write_at(bytes: &mut Vec<u8>, offset: usize, data: &[u8]) {
    let end = offset + data.len();
    if bytes.len() < end {
        bytes.resize(end, 0);
    }
    bytes[offset..end].copy_from_slice(data);
}

#[cfg(test)]
mod tests;
