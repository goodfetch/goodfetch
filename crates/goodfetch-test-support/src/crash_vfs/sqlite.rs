//! SQLite `sqlite-plugin` VFS adapter over [`super::Disk`]: maps SQLite file
//! handles, locks, and WAL shared memory onto the in-memory crash disk.
#![expect(
    clippy::disallowed_types,
    reason = "SQLite calls a VFS from any connection's thread: one Mutex guards the whole \
              in-memory disk for the length of one VFS call, with no lock order to test under loom"
)]

use std::collections::BTreeSet;
use std::fmt;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use sqlite_plugin::flags::{AccessFlags, CreateMode, LockLevel, OpenMode, OpenOpts, ShmLockMode};
use sqlite_plugin::vars;
use sqlite_plugin::vfs::{Vfs, VfsHandle, VfsResult};

use super::dir::{DirChange, InodeId, split_parent};
use super::{Change, Disk, File, SHM_LOCKS, lock};

/// A database's shared memory: its regions and its lock slots.
#[derive(Debug, Default)]
pub(super) struct SharedMemory {
    regions: Vec<Region>,
    shared: [BTreeSet<u64>; SHM_LOCKS],
    exclusive: [Option<u64>; SHM_LOCKS],
    mapped_by: BTreeSet<u64>,
}

/// One region of shared memory. SQLite reads and writes it through the
/// address it was given, so the memory is never borrowed again from Rust
/// once that address is taken, `Debug` included.
struct Region {
    _memory: Vec<u8>,
    address: usize,
    size: usize,
}

/// Its address and size, never its bytes.
impl fmt::Debug for Region {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Region")
            .field("address", &format_args!("{:#x}", self.address))
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl Region {
    fn new(size: usize) -> Self {
        let mut memory = vec![0_u8; size];
        let address = memory.as_mut_ptr().expose_provenance();
        Self {
            _memory: memory,
            address,
            size,
        }
    }

    fn pointer(&self) -> Option<NonNull<u8>> {
        NonNull::new(std::ptr::with_exposed_provenance_mut(self.address))
    }
}

/// An open file, as SQLite holds it.
#[derive(Debug)]
pub(super) struct Handle {
    id: u64,
    /// The instance that opened it.
    instance: u64,
    path: String,
    inode: InodeId,
    readonly: bool,
    delete_on_close: bool,
}

impl Handle {
    /// The key of the shared memory this handle maps.
    fn memory_key(&self) -> (u64, String) {
        (self.instance, self.path.clone())
    }
}

impl VfsHandle for Handle {
    fn readonly(&self) -> bool {
        self.readonly
    }

    fn in_memory(&self) -> bool {
        false
    }
}

/// The VFS SQLite calls; it shares its disk with the [`super::CrashVfs`].
pub(super) struct SqliteVfs {
    pub(super) disk: Arc<Mutex<Disk>>,
}

impl Disk {
    /// Fails with `code` when `handle` belongs to a crashed instance, whose
    /// every I/O fails.
    fn refuse_crashed(&self, handle: &Handle, code: i32) -> VfsResult<()> {
        if handle.instance == self.instance {
            Ok(())
        } else {
            Err(code)
        }
    }

    fn file(&mut self, inode: InodeId) -> VfsResult<&mut File> {
        self.inodes.get_mut(&inode).ok_or(vars::SQLITE_IOERR)
    }

    fn other_locks<'a>(&'a self, handle: &'a Handle) -> impl Iterator<Item = LockLevel> + 'a {
        self.locks
            .get(&handle.path)
            .into_iter()
            .flatten()
            .filter(move |(id, _)| **id != handle.id)
            .map(|(_, level)| *level)
    }

    fn set_lock(&mut self, handle: &Handle, level: LockLevel) {
        let locks = self.locks.entry(handle.path.clone()).or_default();
        if level == LockLevel::Unlocked {
            locks.remove(&handle.id);
        } else {
            locks.insert(handle.id, level);
        }
    }

    fn lock_of(&self, handle: &Handle) -> LockLevel {
        self.locks
            .get(&handle.path)
            .and_then(|locks| locks.get(&handle.id))
            .copied()
            .unwrap_or(LockLevel::Unlocked)
    }

    fn open(&mut self, path: Option<&str>, opts: OpenOpts) -> VfsResult<Handle> {
        self.operate(vars::SQLITE_CANTOPEN)?;
        let id = self.next_id;
        self.next_id += 1;
        let path = path.map_or_else(|| format!("temporary-{id}"), str::to_owned);
        let mode = opts.mode();
        let existing = self.lookup_inode(&path);
        match mode {
            OpenMode::ReadOnly
            | OpenMode::ReadWrite {
                create: CreateMode::None,
            } if existing.is_none() => {
                return Err(vars::SQLITE_CANTOPEN);
            }
            OpenMode::ReadWrite {
                create: CreateMode::MustCreate,
            } if existing.is_some() => return Err(vars::SQLITE_CANTOPEN),
            _ => {}
        }
        let inode = if let Some(inode) = existing {
            inode
        } else {
            let inode = self.alloc_inode();
            let (dir, name) = split_parent(&path);
            let directory = self.directories.entry(dir).or_default();
            directory.current.insert(name.clone(), inode);
            if opts.delete_on_close() {
                self.temporary.insert(path.clone());
            } else {
                directory.unsynced.push(DirChange::Create { name, inode });
                self.pending_dir_sync.insert(inode);
            }
            inode
        };
        *self.open_inodes.entry(inode).or_default() += 1;
        Ok(Handle {
            id,
            instance: self.instance,
            path,
            inode,
            readonly: mode.is_readonly(),
            delete_on_close: opts.delete_on_close(),
        })
    }

    fn delete(&mut self, path: &str) -> VfsResult<()> {
        self.operate(vars::SQLITE_IOERR_DELETE)?;
        if self.unlink_file(path) {
            Ok(())
        } else {
            Err(vars::SQLITE_IOERR_DELETE_NOENT)
        }
    }

    fn access(&mut self, path: &str) -> VfsResult<bool> {
        self.operate(vars::SQLITE_IOERR_ACCESS)?;
        Ok(self.lookup_inode(path).is_some())
    }

    fn file_size(&mut self, handle: &Handle) -> VfsResult<usize> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_FSTAT)?;
        self.operate(vars::SQLITE_IOERR_FSTAT)?;
        Ok(self.file(handle.inode)?.current.len())
    }

    fn truncate(&mut self, handle: &Handle, size: usize) -> VfsResult<()> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_TRUNCATE)?;
        self.operate(vars::SQLITE_IOERR_TRUNCATE)?;
        self.refuse_growth(handle.inode, size)?;
        let file = self.file(handle.inode)?;
        let change = Change::Truncate { size };
        change.apply(&mut file.current);
        file.unsynced.push(change);
        Ok(())
    }

    fn write(&mut self, handle: &Handle, offset: usize, data: &[u8]) -> VfsResult<usize> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_WRITE)?;
        self.operate(vars::SQLITE_IOERR_WRITE)?;
        self.refuse_growth(handle.inode, offset + data.len())?;
        let file = self.file(handle.inode)?;
        let change = Change::Write {
            offset,
            data: data.to_vec(),
        };
        change.apply(&mut file.current);
        file.unsynced.push(change);
        Ok(data.len())
    }

    fn read(&mut self, handle: &Handle, offset: usize, data: &mut [u8]) -> VfsResult<usize> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_READ)?;
        self.operate(vars::SQLITE_IOERR_READ)?;
        let current = &self.file(handle.inode)?.current;
        let available = current.get(offset..).unwrap_or_default();
        let count = available.len().min(data.len());
        data[..count].copy_from_slice(&available[..count]);
        Ok(count)
    }

    fn sync(&mut self, handle: &Handle) -> VfsResult<()> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_FSYNC)?;
        self.operate(vars::SQLITE_IOERR_FSYNC)?;
        self.syncs += 1;
        let file = self.file(handle.inode)?;
        file.durable.clone_from(&file.current);
        file.unsynced.clear();
        if self.pending_dir_sync.remove(&handle.inode) {
            let (dir, _) = split_parent(&handle.path);
            self.sync_dir_inner(&dir);
        }
        Ok(())
    }

    fn lock_handle(&mut self, handle: &Handle, level: LockLevel) -> VfsResult<()> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_LOCK)?;
        if self.lock_of(handle) >= level {
            return Ok(());
        }
        let strongest_other = self.other_locks(handle).max();
        let busy = match level {
            LockLevel::Unlocked => false,
            LockLevel::Shared => strongest_other >= Some(LockLevel::Pending),
            LockLevel::Reserved => strongest_other >= Some(LockLevel::Reserved),
            LockLevel::Pending | LockLevel::Exclusive => {
                if strongest_other >= Some(LockLevel::Pending) {
                    return Err(vars::SQLITE_BUSY);
                }
                // A writer waiting for readers holds PENDING, so no new
                // reader starts.
                self.set_lock(handle, LockLevel::Pending);
                level == LockLevel::Exclusive && strongest_other >= Some(LockLevel::Shared)
            }
        };
        if busy {
            return Err(vars::SQLITE_BUSY);
        }
        self.set_lock(handle, level);
        Ok(())
    }

    fn unlock_handle(&mut self, handle: &Handle, level: LockLevel) -> VfsResult<()> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_UNLOCK)?;
        if self.lock_of(handle) > level {
            self.set_lock(handle, level);
        }
        Ok(())
    }

    fn check_reserved_lock(&self, handle: &Handle) -> VfsResult<bool> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_CHECKRESERVEDLOCK)?;
        Ok(self
            .locks
            .get(&handle.path)
            .into_iter()
            .flatten()
            .any(|(_, level)| *level >= LockLevel::Reserved))
    }

    fn close(&mut self, handle: &Handle) {
        self.set_lock(handle, LockLevel::Unlocked);
        if handle.instance == self.instance {
            if let Some(count) = self.open_inodes.get_mut(&handle.inode) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.open_inodes.remove(&handle.inode);
                }
            }
            // A crashed instance's temporary files went with the crash.
            if handle.delete_on_close {
                let (dir, name) = split_parent(&handle.path);
                if let Some(directory) = self.directories.get_mut(&dir) {
                    directory.current.remove(&name);
                    directory.durable.remove(&name);
                }
                self.temporary.remove(&handle.path);
            }
            self.garbage_collect_inodes();
        }
    }

    fn shm_map(
        &mut self,
        handle: &Handle,
        region_idx: usize,
        region_size: usize,
        extend: bool,
    ) -> VfsResult<Option<NonNull<u8>>> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_SHMMAP)?;
        let memory = self.shared_memory.entry(handle.memory_key()).or_default();
        if memory.regions.len() <= region_idx {
            if !extend {
                return Ok(None);
            }
            memory
                .regions
                .resize_with(region_idx + 1, || Region::new(region_size));
        }
        memory.mapped_by.insert(handle.id);
        Ok(memory.regions[region_idx].pointer())
    }

    fn shm_lock(
        &mut self,
        handle: &Handle,
        offset: u32,
        count: u32,
        mode: ShmLockMode,
    ) -> VfsResult<()> {
        self.refuse_crashed(handle, vars::SQLITE_IOERR_SHMLOCK)?;
        let memory = self
            .shared_memory
            .get_mut(&handle.memory_key())
            .ok_or(vars::SQLITE_IOERR_SHMLOCK)?;
        let start = usize::try_from(offset).map_err(|_| vars::SQLITE_IOERR_SHMLOCK)?;
        let end = start + usize::try_from(count).map_err(|_| vars::SQLITE_IOERR_SHMLOCK)?;
        let slots = start..end.min(SHM_LOCKS);
        let id = handle.id;
        match mode {
            ShmLockMode::LockShared => {
                if slots
                    .clone()
                    .any(|slot| memory.exclusive[slot].is_some_and(|owner| owner != id))
                {
                    return Err(vars::SQLITE_BUSY);
                }
                for slot in slots {
                    memory.shared[slot].insert(id);
                }
            }
            ShmLockMode::LockExclusive => {
                if slots.clone().any(|slot| {
                    memory.exclusive[slot].is_some_and(|owner| owner != id)
                        || memory.shared[slot].iter().any(|owner| *owner != id)
                }) {
                    return Err(vars::SQLITE_BUSY);
                }
                for slot in slots {
                    memory.exclusive[slot] = Some(id);
                }
            }
            ShmLockMode::UnlockShared => {
                for slot in slots {
                    memory.shared[slot].remove(&id);
                }
            }
            ShmLockMode::UnlockExclusive => {
                for slot in slots {
                    if memory.exclusive[slot] == Some(id) {
                        memory.exclusive[slot] = None;
                    }
                }
            }
        }
        Ok(())
    }

    fn shm_unmap(&mut self, handle: &Handle) {
        // The memory goes with its last mapper, never before: another
        // connection may still read it through its address.
        let Some(memory) = self.shared_memory.get_mut(&handle.memory_key()) else {
            return;
        };
        memory.mapped_by.remove(&handle.id);
        for slot in 0..SHM_LOCKS {
            memory.shared[slot].remove(&handle.id);
            if memory.exclusive[slot] == Some(handle.id) {
                memory.exclusive[slot] = None;
            }
        }
        if memory.mapped_by.is_empty() {
            self.shared_memory.remove(&handle.memory_key());
        }
    }
}

impl Vfs for SqliteVfs {
    type Handle = Handle;

    fn open(&self, path: Option<&str>, opts: OpenOpts) -> VfsResult<Self::Handle> {
        lock(&self.disk).open(path, opts)
    }

    fn delete(&self, path: &str) -> VfsResult<()> {
        lock(&self.disk).delete(path)
    }

    fn access(&self, path: &str, _flags: AccessFlags) -> VfsResult<bool> {
        lock(&self.disk).access(path)
    }

    fn file_size(&self, handle: &mut Self::Handle) -> VfsResult<usize> {
        lock(&self.disk).file_size(handle)
    }

    fn truncate(&self, handle: &mut Self::Handle, size: usize) -> VfsResult<()> {
        lock(&self.disk).truncate(handle, size)
    }

    fn write(&self, handle: &mut Self::Handle, offset: usize, data: &[u8]) -> VfsResult<usize> {
        lock(&self.disk).write(handle, offset, data)
    }

    fn read(&self, handle: &mut Self::Handle, offset: usize, data: &mut [u8]) -> VfsResult<usize> {
        lock(&self.disk).read(handle, offset, data)
    }

    fn sync(&self, handle: &mut Self::Handle) -> VfsResult<()> {
        lock(&self.disk).sync(handle)
    }

    fn lock(&self, handle: &mut Self::Handle, level: LockLevel) -> VfsResult<()> {
        lock(&self.disk).lock_handle(handle, level)
    }

    fn unlock(&self, handle: &mut Self::Handle, level: LockLevel) -> VfsResult<()> {
        lock(&self.disk).unlock_handle(handle, level)
    }

    fn check_reserved_lock(&self, handle: &mut Self::Handle) -> VfsResult<bool> {
        lock(&self.disk).check_reserved_lock(handle)
    }

    fn close(&self, handle: Self::Handle) -> VfsResult<()> {
        lock(&self.disk).close(&handle);
        Ok(())
    }

    fn device_characteristics(&self, _handle: &mut Self::Handle) -> VfsResult<i32> {
        // None: a sector may be torn, and writes may land out of order.
        Ok(0)
    }

    fn shm_map(
        &self,
        handle: &mut Self::Handle,
        region_idx: usize,
        region_size: usize,
        extend: bool,
    ) -> VfsResult<Option<NonNull<u8>>> {
        lock(&self.disk).shm_map(handle, region_idx, region_size, extend)
    }

    fn shm_lock(
        &self,
        handle: &mut Self::Handle,
        offset: u32,
        count: u32,
        mode: ShmLockMode,
    ) -> VfsResult<()> {
        lock(&self.disk).shm_lock(handle, offset, count, mode)
    }

    fn shm_barrier(&self, _handle: &mut Self::Handle) {
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    }

    fn shm_unmap(&self, handle: &mut Self::Handle, _delete: bool) -> VfsResult<()> {
        lock(&self.disk).shm_unmap(handle);
        Ok(())
    }
}
