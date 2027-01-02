//! The Proving ground's locks and atomics carrying the interrupted-state rule
//! (ADRs 0060 and 0148): re-exported from [`goodfetch_sync`].

pub(crate) use goodfetch_sync::{AsyncMutex, AtomicBool, AtomicU64, Mutex, MutexGuard, Ordering};
