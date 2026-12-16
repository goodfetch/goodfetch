//! The crate's locks and atomics carrying the interrupted-state rule (ADRs
//! 0060 and 0148): re-exported from [`goodfetch_sync`], which maps them to
//! `loom` under `--cfg goodfetch_loom`.

#[cfg(all(test, goodfetch_loom))]
pub(crate) use goodfetch_sync::Arc;
pub(crate) use goodfetch_sync::{
    AsyncMutex, AtomicBool, AtomicU64, Mutex, MutexGuard, Ordering, StaticAtomicU64,
};
