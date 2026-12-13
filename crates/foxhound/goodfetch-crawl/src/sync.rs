//! The crate's locks carrying the interrupted-state rule (ADRs 0060 and 0148):
//! re-exported from [`goodfetch_engine::sync`].

pub(crate) use goodfetch_engine::sync::{AsyncMutex, AtomicU64, Mutex, MutexGuard, Ordering};
