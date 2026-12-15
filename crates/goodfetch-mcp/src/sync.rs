//! Async locks carrying the interrupted-state rule across `.await` (ADRs 0060
//! and 0148): re-exported from [`goodfetch_sync`].

pub(crate) use goodfetch_sync::{AsyncMutex, AsyncRwLock};
