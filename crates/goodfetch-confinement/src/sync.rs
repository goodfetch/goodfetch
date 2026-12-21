//! The crate's locks and atomics carrying the interrupted-state rule (ADRs 0060
//! and 0148): re-exported from [`goodfetch_sync`].

#[cfg(windows)]
pub(crate) use goodfetch_sync::StaticMutex;
#[cfg(target_os = "linux")]
pub(crate) use goodfetch_sync::{AtomicUsize, Mutex, Ordering};
