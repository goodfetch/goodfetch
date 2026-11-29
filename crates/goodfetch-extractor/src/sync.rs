//! The crate's lock carrying the interrupted-state rule (ADRs 0060 and 0148):
//! a handler that panicked leaves its streaming pass refused rather than read
//! past an interrupted state.
#![expect(
    clippy::disallowed_types,
    reason = "the crate's sync module, the one place its lock is named (ADRs 0060 and 0148)"
)]

pub(crate) use std::sync::MutexGuard;

/// A mutual-exclusion lock that never reads on past an interrupted state.
#[derive(Debug)]
pub(crate) struct Mutex<T>(std::sync::Mutex<T>);

impl<T> Mutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    /// Takes the lock if intact; returns `None` if an earlier panic
    /// interrupted it.
    pub(crate) fn lock_if_live(&self) -> Option<MutexGuard<'_, T>> {
        self.0.lock().ok()
    }

    /// Consumes the lock if intact; returns `None` if an earlier panic
    /// interrupted it.
    pub(crate) fn into_inner_if_live(self) -> Option<T> {
        self.0.into_inner().ok()
    }
}
