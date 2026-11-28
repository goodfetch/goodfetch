//! The crate's lock carrying the interrupted-state rule (ADRs 0060 and 0148):
//! state that a panic interrupted mid-change is never read or changed again.
#![expect(
    clippy::disallowed_types,
    reason = "the crate's sync module, the one place its lock is named (ADRs 0060 and 0148)"
)]

/// A mutual-exclusion lock that never reads on past an interrupted state.
#[derive(Debug, Default)]
pub(crate) struct Mutex<T>(std::sync::Mutex<T>);

/// An atomic byte count for subscription quotas (ADR 0060).
pub(crate) type AtomicUsize = std::sync::atomic::AtomicUsize;

pub(crate) use std::sync::MutexGuard;
pub(crate) use std::sync::atomic::Ordering;

impl<T> Mutex<T> {
    /// Takes the lock, panicking if an earlier panic interrupted it.
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, T> {
        self.0
            .lock()
            .expect("state interrupted by an earlier panic")
    }

    /// Takes the lock if intact; returns `None` without panicking if an
    /// earlier panic interrupted it. Used by `Drop` clean-up guards so
    /// unwinding never double-panics and never reads interrupted state.
    pub(crate) fn lock_if_live(&self) -> Option<std::sync::MutexGuard<'_, T>> {
        self.0.lock().ok()
    }
}
