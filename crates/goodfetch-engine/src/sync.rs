//! Locks and atomics carrying the interrupted-state rule (ADRs 0060 and 0148):
//! re-exported from [`goodfetch_sync`].

pub(crate) use goodfetch_sync::{Arc, Condvar};
pub use goodfetch_sync::{
    AsyncMutex, AsyncMutexGuard, AtomicBool, AtomicU64, AtomicUsize, Mutex, MutexGuard, Ordering,
    OwnerSlot, RwLock, RwLockReadGuard, RwLockWriteGuard, StateOwner, StaticAtomicBool,
    StaticAtomicU64, StaticMutex,
};
