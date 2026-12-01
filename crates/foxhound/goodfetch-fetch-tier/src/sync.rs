//! The crate's locks and atomics carrying the interrupted-state rule (ADRs
//! 0060 and 0148): locks re-exported from [`goodfetch_engine::sync`], and
//! atomics mapped to `loom` under `--cfg goodfetch_loom` so loom tests in
//! this crate explore every thread interleaving.
#![expect(
    clippy::disallowed_types,
    reason = "the crate's sync module, the one place its atomics are named (ADR 0060)"
)]

pub(crate) use goodfetch_engine::sync::{AsyncMutex, Mutex, MutexGuard};

#[cfg(all(test, goodfetch_loom))]
pub(crate) use loom::sync::Arc;

#[cfg(all(test, goodfetch_loom))]
pub(crate) type AtomicBool = loom::sync::atomic::AtomicBool;
#[cfg(not(all(test, goodfetch_loom)))]
pub(crate) type AtomicBool = std::sync::atomic::AtomicBool;

#[cfg(all(test, goodfetch_loom))]
pub(crate) type AtomicU64 = loom::sync::atomic::AtomicU64;
#[cfg(not(all(test, goodfetch_loom)))]
pub(crate) type AtomicU64 = std::sync::atomic::AtomicU64;

#[cfg(all(test, goodfetch_loom))]
pub(crate) use loom::sync::atomic::Ordering;
#[cfg(not(all(test, goodfetch_loom)))]
pub(crate) use std::sync::atomic::Ordering;
