//! The crate's locks carrying the interrupted-state rule (ADRs 0060 and 0148):
//! re-exported from [`goodfetch_sync`] so no call site reads past a lock a
//! panic interrupted.

pub(crate) use goodfetch_sync::{AsyncMutex, Mutex, MutexGuard};
