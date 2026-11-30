//! The crate's lock carrying the interrupted-state rule (ADRs 0060 and 0148):
//! state that a panic interrupted mid-change is never read or changed again,
//! and its owner callback (when bound) is told immediately so the browser's
//! owner ends by its panic rule.
#![expect(
    clippy::disallowed_types,
    reason = "the crate's sync module, the one place its lock is named (ADRs 0060 and 0148)"
)]

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

/// Callback invoked when a panic interrupts a lock holder (ADR 0148).
pub type OwnerHook = Arc<dyn Fn() + Send + Sync>;

/// A mutual-exclusion lock that never reads on past an interrupted state.
pub(crate) struct Mutex<T> {
    inner: std::sync::Mutex<T>,
    owner: Option<OwnerHook>,
}

/// An atomic byte count for subscription quotas (ADR 0060).
pub(crate) type AtomicUsize = std::sync::atomic::AtomicUsize;

/// An atomic sequence counter for outgoing CDP command IDs (ADR 0060).
pub(crate) type AtomicU64 = std::sync::atomic::AtomicU64;

pub(crate) use std::sync::atomic::Ordering;

impl<T> Mutex<T> {
    /// A lock with no separate owner callback.
    pub(crate) fn new(value: T) -> Self {
        Self {
            inner: std::sync::Mutex::new(value),
            owner: None,
        }
    }

    /// A lock whose `owner` callback is notified if a panic interrupts a
    /// holder (ADR 0148).
    pub(crate) fn owned(value: T, owner: OwnerHook) -> Self {
        Self {
            inner: std::sync::Mutex::new(value),
            owner: Some(owner),
        }
    }

    /// The bound owner callback, if any.
    pub(crate) fn owner_hook(&self) -> Option<OwnerHook> {
        self.owner.as_ref().map(Arc::clone)
    }

    /// Takes the lock, panicking and telling the owner if an earlier panic
    /// interrupted it.
    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        if let Ok(guard) = self.inner.lock() {
            MutexGuard {
                guard: Some(guard),
                owner: self.owner.as_ref(),
                was_panicking: std::thread::panicking(),
            }
        } else {
            if let Some(owner) = &self.owner {
                owner();
            }
            panic!("state interrupted by an earlier panic")
        }
    }

    /// Takes the lock if intact; returns `None` (telling the owner without
    /// panicking) if an earlier panic interrupted it. Used by `Drop` clean-up
    /// guards so unwinding never double-panics and never reads interrupted
    /// state.
    pub(crate) fn lock_if_live(&self) -> Option<MutexGuard<'_, T>> {
        if let Ok(guard) = self.inner.lock() {
            Some(MutexGuard {
                guard: Some(guard),
                owner: self.owner.as_ref(),
                was_panicking: std::thread::panicking(),
            })
        } else {
            if let Some(owner) = &self.owner {
                owner();
            }
            None
        }
    }
}

impl<T: Default> Default for Mutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for Mutex<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Mutex")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

/// A held [`Mutex`]: dropping while unwinding releases and poisons the lock,
/// then tells its owner callback if bound.
pub(crate) struct MutexGuard<'a, T> {
    guard: Option<std::sync::MutexGuard<'a, T>>,
    owner: Option<&'a OwnerHook>,
    was_panicking: bool,
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.guard
            .as_ref()
            .expect("invariant: MutexGuard holds its inner guard until drop")
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard
            .as_mut()
            .expect("invariant: MutexGuard holds its inner guard until drop")
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        drop(self.guard.take());
        if let Some(owner) = self.owner
            && !self.was_panicking
            && std::thread::panicking()
        {
            owner();
        }
    }
}
