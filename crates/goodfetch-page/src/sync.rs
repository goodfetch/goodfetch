//! The crate's locks and atomics carrying the interrupted-state rule (ADRs 0060
//! and 0148): re-exported from [`goodfetch_sync`] so no call site reads past a
//! lock a panic interrupted.

pub(crate) use goodfetch_sync::{
    AsyncMutex, AtomicU64, Mutex, MutexGuard, Ordering, StaticAtomicU64,
};
#[cfg(test)]
pub(crate) use goodfetch_sync::{AtomicBool, AtomicUsize};
