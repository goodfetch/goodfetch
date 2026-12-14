//! The crate's lock and atomics carrying the interrupted-state rule (ADRs 0060
//! and 0148): re-exported from [`goodfetch_sync`].

/// Callback invoked when a panic interrupts a lock holder (ADR 0148).
pub type OwnerHook = std::sync::Arc<dyn Fn() + Send + Sync>;

pub(crate) use goodfetch_sync::{AtomicU64, AtomicUsize, Mutex, MutexGuard, Ordering, StateOwner};
