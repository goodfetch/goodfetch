//! Locks and atomics carrying the interrupted-state rule (ADRs 0060 and 0148):
//! re-exported from [`goodfetch_sync`].

pub(crate) use goodfetch_sync::{Arc, Condvar};
pub use goodfetch_sync::{
    AsyncMutex, AsyncMutexGuard, AtomicBool, AtomicU64, AtomicUsize, Mutex, MutexGuard, Ordering,
    OwnerSlot, RwLock, RwLockReadGuard, RwLockWriteGuard, StateOwner, StaticAtomicBool,
    StaticAtomicI64, StaticAtomicU8, StaticAtomicU16, StaticAtomicU32, StaticAtomicU64,
    StaticAtomicUsize, StaticMutex,
};
