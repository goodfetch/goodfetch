//! The crate's locks and atomics carrying the interrupted-state rule (ADRs 0060
//! and 0148): re-exported from [`goodfetch_sync`], using
//! [`goodfetch_sync::StaticMutex`] and [`goodfetch_sync::StaticAtomicBool`] so
//! Windows service statics stay `const`-constructible.

#[cfg(windows)]
pub(crate) use goodfetch_sync::AtomicUsize;
pub(crate) use goodfetch_sync::{Ordering, StaticAtomicBool as AtomicBool, StaticMutex as Mutex};
