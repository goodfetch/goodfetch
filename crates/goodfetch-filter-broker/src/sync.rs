//! The crate's locks (ADRs 0060 and 0148), the one place `disallowed-types`
//! lets them be named.
//!
//! State that a panic interrupted mid-change is never read or changed again:
//! taking an interrupted lock never reads through `PoisonError`.
#![expect(
    clippy::disallowed_types,
    reason = "the crate's sync module, the one place its locks are named (ADRs 0060 and 0148)"
)]

use std::sync::MutexGuard;
pub(crate) use std::sync::atomic::Ordering;

pub(crate) type AtomicBool = std::sync::atomic::AtomicBool;
#[cfg(windows)]
pub(crate) type AtomicUsize = std::sync::atomic::AtomicUsize;

/// A lock carrying the interrupted-state rule.
pub(crate) struct Mutex<T>(std::sync::Mutex<T>);

impl<T> Mutex<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    /// Takes the lock if intact; returns `None` if an earlier panic
    /// interrupted it.
    pub(crate) fn lock_if_live(&self) -> Option<MutexGuard<'_, T>> {
        self.0.lock().ok()
    }
}
