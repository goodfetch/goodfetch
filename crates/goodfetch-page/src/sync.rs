//! The crate's locks and atomics carrying the interrupted-state rule (ADRs 0060
//! and 0148): re-exported from [`goodfetch_sync`] so no call site reads past a
//! lock a panic interrupted.

pub(crate) use goodfetch_sync::{
    AsyncMutex, AtomicBool, AtomicU64, AtomicUsize, Mutex, MutexGuard, Ordering, StaticAtomicU8,
    StaticAtomicU16, StaticAtomicU32, StaticAtomicU64,
};
