//! The crate's lock carrying the interrupted-state rule (ADRs 0060 and 0148):
//! state that a panic interrupted mid-change is never read or changed again.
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

    /// Takes the lock, panicking if an earlier panic interrupted it.
    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        self.0
            .lock()
            .expect("invariant: state interrupted by an earlier panic")
    }
}
