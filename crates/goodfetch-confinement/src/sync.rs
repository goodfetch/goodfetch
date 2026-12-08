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
use std::sync::atomic::Ordering;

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

/// An atomic counter wrapped here so `disallowed-types` keeps std atomics
/// inside the crate's `sync` module (ADR 0060).
pub(crate) struct AtomicU64(std::sync::atomic::AtomicU64);

impl AtomicU64 {
    pub(crate) const fn new(value: u64) -> Self {
        Self(std::sync::atomic::AtomicU64::new(value))
    }

    pub(crate) fn fetch_add(&self, value: u64, order: Ordering) -> u64 {
        self.0.fetch_add(value, order)
    }

    #[cfg(test)]
    pub(crate) fn load(&self, order: Ordering) -> u64 {
        self.0.load(order)
    }
}
