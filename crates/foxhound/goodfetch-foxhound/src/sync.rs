//! The crate's locks and atomics carrying the interrupted-state rule (ADRs 0060
//! and 0148): locks re-exported from [`goodfetch_engine::sync`].
#![expect(
    clippy::disallowed_types,
    reason = "the crate's sync module, the one place its atomic counter is named (ADR 0060)"
)]

pub(crate) use goodfetch_engine::sync::{Mutex, MutexGuard};

/// A count shared between threads.
pub(crate) type AtomicU64 = std::sync::atomic::AtomicU64;
