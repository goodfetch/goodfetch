//! Locks from [`goodfetch_sync`] enforce the interrupted-state rule (ADRs 0060
//! and 0148).

pub(crate) use goodfetch_sync::{AsyncMutex, AsyncRwLock, AtomicUsize, Mutex, Ordering};
