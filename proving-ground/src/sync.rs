//! The Proving ground's lock, the one module that names std's (ADR 0060).
#![expect(
    clippy::disallowed_types,
    reason = "the sync module is the one place that names std's locks (ADR 0060)"
)]

pub(crate) use std::sync::MutexGuard;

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
