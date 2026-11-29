//! Async locks carrying the interrupted-state rule across `.await` (ADRs 0060
//! and 0148): a panic while holding a lock marks its state interrupted so no
//! later caller reads past it.
#![expect(
    clippy::disallowed_types,
    reason = "the crate's sync module, the one place its async locks and flag are named (ADRs 0060 and 0148)"
)]

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};

/// An async mutual-exclusion lock that refuses reads after a panic while held.
#[derive(Debug)]
pub(crate) struct AsyncMutex<T> {
    inner: tokio::sync::Mutex<T>,
    interrupted: AtomicBool,
}

/// Guard for [`AsyncMutex`].
pub(crate) struct AsyncMutexGuard<'a, T> {
    guard: Option<tokio::sync::MutexGuard<'a, T>>,
    interrupted: &'a AtomicBool,
    was_panicking: bool,
}

impl<T> AsyncMutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(value),
            interrupted: AtomicBool::new(false),
        }
    }

    pub(crate) async fn lock(&self) -> AsyncMutexGuard<'_, T> {
        let guard = self.inner.lock().await;
        assert!(
            !self.interrupted.load(Ordering::Acquire),
            "state interrupted by an earlier panic"
        );
        AsyncMutexGuard {
            guard: Some(guard),
            interrupted: &self.interrupted,
            was_panicking: std::thread::panicking(),
        }
    }
}

impl<T> Drop for AsyncMutexGuard<'_, T> {
    fn drop(&mut self) {
        let panicking = !self.was_panicking && std::thread::panicking();
        if panicking {
            self.interrupted.store(true, Ordering::Release);
        }
        drop(self.guard.take());
    }
}

impl<T> Deref for AsyncMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_ref().expect("invariant: live guard")
    }
}

impl<T> DerefMut for AsyncMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().expect("invariant: live guard")
    }
}

/// An async read-write lock that refuses reads after a writer panic.
#[derive(Debug)]
pub(crate) struct AsyncRwLock<T> {
    inner: tokio::sync::RwLock<T>,
    interrupted: AtomicBool,
}

/// Write guard for [`AsyncRwLock`].
pub(crate) struct AsyncRwLockWriteGuard<'a, T> {
    guard: Option<tokio::sync::RwLockWriteGuard<'a, T>>,
    interrupted: &'a AtomicBool,
    was_panicking: bool,
}

impl<T> AsyncRwLock<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            inner: tokio::sync::RwLock::new(value),
            interrupted: AtomicBool::new(false),
        }
    }

    pub(crate) async fn read(&self) -> tokio::sync::RwLockReadGuard<'_, T> {
        let guard = self.inner.read().await;
        assert!(
            !self.interrupted.load(Ordering::Acquire),
            "state interrupted by an earlier panic"
        );
        guard
    }

    pub(crate) async fn write(&self) -> AsyncRwLockWriteGuard<'_, T> {
        let guard = self.inner.write().await;
        assert!(
            !self.interrupted.load(Ordering::Acquire),
            "state interrupted by an earlier panic"
        );
        AsyncRwLockWriteGuard {
            guard: Some(guard),
            interrupted: &self.interrupted,
            was_panicking: std::thread::panicking(),
        }
    }
}

impl<T> Drop for AsyncRwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        let panicking = !self.was_panicking && std::thread::panicking();
        if panicking {
            self.interrupted.store(true, Ordering::Release);
        }
        drop(self.guard.take());
    }
}

impl<T> Deref for AsyncRwLockWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_ref().expect("invariant: live guard")
    }
}

impl<T> DerefMut for AsyncRwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().expect("invariant: live guard")
    }
}
