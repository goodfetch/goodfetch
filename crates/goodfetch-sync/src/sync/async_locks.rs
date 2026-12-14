//! Async locks carrying the interrupted-state rule across `.await` (ADRs 0060
//! and 0148): a task unwinding while holding a write/exclusive guard marks the
//! state interrupted and tells its [`StateOwner`], and no later caller reads
//! past it. Normal cancellation (dropping without panicking) leaves the state
//! intact.
#![expect(
    clippy::disallowed_types,
    reason = "the shared sync leaf module, the one place raw async locks are named (ADRs 0060 and 0148)"
)]

use std::fmt;
use std::ops::{Deref, DerefMut};

use super::{INTERRUPTED, StateOwner};

#[derive(Debug)]
struct AsyncState<T> {
    interrupted: bool,
    value: T,
}

impl<T: Default> Default for AsyncState<T> {
    fn default() -> Self {
        Self {
            interrupted: false,
            value: T::default(),
        }
    }
}

/// An async mutual-exclusion lock (`tokio::sync::Mutex`) that carries the
/// interrupted-state rule even when held across an `.await` (ADR 0148): a task
/// unwinding while holding a guard marks the state interrupted and tells its
/// [`StateOwner`], and no later caller reads past it. Normal cancellation
/// (dropping without panicking) leaves the state intact.
pub struct AsyncMutex<T> {
    inner: tokio::sync::Mutex<AsyncState<T>>,
    owner: Option<StateOwner>,
}

impl<T> AsyncMutex<T> {
    /// An async lock guarding `value` with no separate owner binding.
    pub fn new(value: T) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(AsyncState {
                interrupted: false,
                value,
            }),
            owner: None,
        }
    }

    /// An async lock guarding `value` owned by `owner`.
    pub fn owned(value: T, owner: StateOwner) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(AsyncState {
                interrupted: false,
                value,
            }),
            owner: Some(owner),
        }
    }

    /// Takes the lock asynchronously, panicking and telling the owner if an
    /// earlier panic interrupted a holder.
    ///
    /// # Cancel safety
    ///
    /// Dropping the wait future before acquiring the lock loses nothing.
    pub async fn lock(&self) -> AsyncMutexGuard<'_, T> {
        let guard = self.inner.lock().await;
        if guard.interrupted {
            drop(guard);
            self.interrupted();
        }
        AsyncMutexGuard {
            guard: Some(guard),
            owner: self.owner.as_ref(),
            was_panicking: std::thread::panicking(),
        }
    }

    /// Tries to take the lock without waiting: `None` if currently held;
    /// panics and tells the owner if an earlier panic interrupted a holder.
    pub fn try_lock(&self) -> Option<AsyncMutexGuard<'_, T>> {
        let guard = self.inner.try_lock().ok()?;
        if guard.interrupted {
            drop(guard);
            self.interrupted();
        }
        Some(AsyncMutexGuard {
            guard: Some(guard),
            owner: self.owner.as_ref(),
            was_panicking: std::thread::panicking(),
        })
    }

    /// Mutable access when uniquely borrowed; panics if interrupted.
    pub fn get_mut(&mut self) -> &mut T {
        let state = self.inner.get_mut();
        if state.interrupted {
            if let Some(owner) = &self.owner {
                owner.interrupted();
            }
            panic!("{INTERRUPTED}");
        }
        &mut state.value
    }

    /// Consumes the lock and returns the guarded value; panics if interrupted.
    pub fn into_inner(self) -> T {
        let state = self.inner.into_inner();
        if state.interrupted {
            if let Some(owner) = &self.owner {
                owner.interrupted();
            }
            panic!("{INTERRUPTED}");
        }
        state.value
    }

    #[cold]
    fn interrupted(&self) -> ! {
        if let Some(owner) = &self.owner {
            owner.interrupted();
        }
        panic!("{INTERRUPTED}")
    }
}

impl<T: Default> Default for AsyncMutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for AsyncMutex<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: fmt::Debug> fmt::Debug for AsyncMutex<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AsyncMutex")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

/// A held [`AsyncMutex`]: dropping while unwinding marks the state interrupted,
/// releases the lock, and tells its [`StateOwner`] if bound.
pub struct AsyncMutexGuard<'a, T> {
    guard: Option<tokio::sync::MutexGuard<'a, AsyncState<T>>>,
    owner: Option<&'a StateOwner>,
    was_panicking: bool,
}

impl<T> Deref for AsyncMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self
            .guard
            .as_ref()
            .expect("invariant: AsyncMutexGuard holds its inner guard until drop")
            .value
    }
}

impl<T> DerefMut for AsyncMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self
            .guard
            .as_mut()
            .expect("invariant: AsyncMutexGuard holds its inner guard until drop")
            .value
    }
}

impl<T: fmt::Debug> fmt::Debug for AsyncMutexGuard<'_, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, formatter)
    }
}

impl<T> Drop for AsyncMutexGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(mut guard) = self.guard.take()
            && !self.was_panicking
            && std::thread::panicking()
        {
            guard.interrupted = true;
            drop(guard);
            if let Some(owner) = self.owner {
                owner.interrupted();
            }
        }
    }
}

/// An async reader-writer lock (`tokio::sync::RwLock`) that carries the
/// interrupted-state rule across `.await` (ADR 0148): a writer unwinding while
/// holding a write guard marks the state interrupted and tells its
/// [`StateOwner`], and no later reader or writer reads past it.
pub struct AsyncRwLock<T> {
    inner: tokio::sync::RwLock<AsyncState<T>>,
    owner: Option<StateOwner>,
}

impl<T> AsyncRwLock<T> {
    /// An async reader-writer lock guarding `value` with no separate owner
    /// binding.
    pub fn new(value: T) -> Self {
        Self {
            inner: tokio::sync::RwLock::new(AsyncState {
                interrupted: false,
                value,
            }),
            owner: None,
        }
    }

    /// An async reader-writer lock guarding `value` owned by `owner`.
    pub fn owned(value: T, owner: StateOwner) -> Self {
        Self {
            inner: tokio::sync::RwLock::new(AsyncState {
                interrupted: false,
                value,
            }),
            owner: Some(owner),
        }
    }

    /// Takes a shared read guard asynchronously, panicking and telling the
    /// owner if an earlier writer panicked while holding the lock.
    ///
    /// # Cancel safety
    ///
    /// Dropping the wait future before acquiring the lock loses nothing.
    pub async fn read(&self) -> AsyncRwLockReadGuard<'_, T> {
        let guard = self.inner.read().await;
        if guard.interrupted {
            drop(guard);
            self.interrupted();
        }
        AsyncRwLockReadGuard(guard)
    }

    /// Takes an exclusive write guard asynchronously, panicking and telling the
    /// owner if an earlier writer panicked while holding the lock.
    ///
    /// # Cancel safety
    ///
    /// Dropping the wait future before acquiring the lock loses nothing.
    pub async fn write(&self) -> AsyncRwLockWriteGuard<'_, T> {
        let guard = self.inner.write().await;
        if guard.interrupted {
            drop(guard);
            self.interrupted();
        }
        AsyncRwLockWriteGuard {
            guard: Some(guard),
            owner: self.owner.as_ref(),
            was_panicking: std::thread::panicking(),
        }
    }

    #[cold]
    fn interrupted(&self) -> ! {
        if let Some(owner) = &self.owner {
            owner.interrupted();
        }
        panic!("{INTERRUPTED}")
    }
}

impl<T: Default> Default for AsyncRwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for AsyncRwLock<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: fmt::Debug> fmt::Debug for AsyncRwLock<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AsyncRwLock")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

/// A shared read guard of [`AsyncRwLock`].
pub struct AsyncRwLockReadGuard<'a, T>(tokio::sync::RwLockReadGuard<'a, AsyncState<T>>);

impl<T> Deref for AsyncRwLockReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0.value
    }
}

impl<T: fmt::Debug> fmt::Debug for AsyncRwLockReadGuard<'_, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, formatter)
    }
}

/// An exclusive write guard of [`AsyncRwLock`]: dropping while unwinding marks
/// the state interrupted, releases the lock, and tells its [`StateOwner`] if
/// bound.
pub struct AsyncRwLockWriteGuard<'a, T> {
    guard: Option<tokio::sync::RwLockWriteGuard<'a, AsyncState<T>>>,
    owner: Option<&'a StateOwner>,
    was_panicking: bool,
}

impl<T> Deref for AsyncRwLockWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self
            .guard
            .as_ref()
            .expect("invariant: AsyncRwLockWriteGuard holds its inner guard until drop")
            .value
    }
}

impl<T> DerefMut for AsyncRwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self
            .guard
            .as_mut()
            .expect("invariant: AsyncRwLockWriteGuard holds its inner guard until drop")
            .value
    }
}

impl<T: fmt::Debug> fmt::Debug for AsyncRwLockWriteGuard<'_, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, formatter)
    }
}

impl<T> Drop for AsyncRwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(mut guard) = self.guard.take()
            && !self.was_panicking
            && std::thread::panicking()
        {
            guard.interrupted = true;
            drop(guard);
            if let Some(owner) = self.owner {
                owner.interrupted();
            }
        }
    }
}
