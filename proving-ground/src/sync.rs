//! The Proving ground's locks and atomics, the one module that names std's (ADR 0060).
#![expect(
    clippy::disallowed_types,
    reason = "the sync module is the one place that names std's locks and atomics (ADR 0060)"
)]

pub(crate) use std::sync::MutexGuard;
pub(crate) use std::sync::atomic::Ordering;

/// A mutual-exclusion lock carrying the interrupted-state rule (ADR 0148):
/// taking an interrupted lock panics rather than reading past a prior panic.
#[derive(Default)]
pub(crate) struct Mutex<T>(std::sync::Mutex<T>);

impl<T> Mutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    /// Takes the lock, panicking if an earlier panic interrupted its state.
    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        self.0
            .lock()
            .expect("state interrupted by an earlier panic")
    }
}

/// An atomic boolean routed through `sync` so `std::sync::atomic` stays
/// centralized (ADR 0060).
#[derive(Default)]
#[repr(transparent)]
pub(crate) struct AtomicBool(std::sync::atomic::AtomicBool);

impl AtomicBool {
    pub(crate) fn load(&self, ordering: Ordering) -> bool {
        self.0.load(ordering)
    }

    pub(crate) fn store(&self, value: bool, ordering: Ordering) {
        self.0.store(value, ordering);
    }
}

/// An atomic 64-bit counter routed through `sync` so `std::sync::atomic` stays
/// centralized (ADR 0060).
#[derive(Default)]
#[repr(transparent)]
pub(crate) struct AtomicU64(std::sync::atomic::AtomicU64);

impl AtomicU64 {
    pub(crate) const fn new(value: u64) -> Self {
        Self(std::sync::atomic::AtomicU64::new(value))
    }

    pub(crate) fn load(&self, ordering: Ordering) -> u64 {
        self.0.load(ordering)
    }

    pub(crate) fn store(&self, value: u64, ordering: Ordering) {
        self.0.store(value, ordering);
    }

    pub(crate) fn fetch_add(&self, value: u64, ordering: Ordering) -> u64 {
        self.0.fetch_add(value, ordering)
    }
}
