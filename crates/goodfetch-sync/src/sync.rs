//! Locks and atomics carrying the interrupted-state rule (ADRs 0060 and 0148):
//! state that a panic interrupted mid-change is never read or changed again,
//! and its [`StateOwner`] (when bound) is told at once so it ends by its panic
//! rule.
//!
//! This crate's `sync` module (with `async_locks`) is the shared home that
//! `disallowed-types` and `xtask interrupted-locks` let name `std::sync` and
//! `tokio::sync` locks. Under `--cfg goodfetch_loom`, `Mutex`, `Condvar`,
//! `Arc`, and the non-static atomics map to loom's so loom tests explore every
//! interleaving of their threads (#2200).
#![expect(
    clippy::disallowed_types,
    reason = "the shared sync leaf module, the one place raw locks and atomics are named (ADRs 0060 and 0148)"
)]

mod async_locks;
#[cfg(all(test, not(goodfetch_loom)))]
mod tests;

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::time::Duration;

pub use async_locks::{
    AsyncMutex, AsyncMutexGuard, AsyncRwLock, AsyncRwLockReadGuard, AsyncRwLockWriteGuard,
};

/// Reference-counted pointer, loom's under `goodfetch_loom`.
#[cfg(goodfetch_loom)]
pub use loom::sync::Arc;
/// Reference-counted pointer, loom's under `goodfetch_loom`.
#[cfg(not(goodfetch_loom))]
pub use std::sync::Arc;

/// An atomic `bool`, loom's under `goodfetch_loom`.
#[cfg(goodfetch_loom)]
pub type AtomicBool = loom::sync::atomic::AtomicBool;
/// An atomic `bool`, loom's under `goodfetch_loom`.
#[cfg(not(goodfetch_loom))]
pub type AtomicBool = std::sync::atomic::AtomicBool;

/// An atomic `bool` that stays `std`'s even under `goodfetch_loom`, for
/// `static`s and `const fn` constructors (such as Windows service state).
pub type StaticAtomicBool = std::sync::atomic::AtomicBool;

/// An atomic `u64`, loom's under `goodfetch_loom`.
#[cfg(goodfetch_loom)]
pub type AtomicU64 = loom::sync::atomic::AtomicU64;
/// An atomic `u64`, loom's under `goodfetch_loom`.
#[cfg(not(goodfetch_loom))]
pub type AtomicU64 = std::sync::atomic::AtomicU64;

/// An atomic `u64` that stays `std`'s even under `goodfetch_loom`, for
/// `static`s and relaxed diagnostic counters that never synchronize threads.
pub type StaticAtomicU64 = std::sync::atomic::AtomicU64;

/// An atomic `i64` that stays `std`'s even under `goodfetch_loom`, for
/// `static`s and relaxed counters that never synchronize threads.
pub type StaticAtomicI64 = std::sync::atomic::AtomicI64;

/// An atomic `usize`, loom's under `goodfetch_loom`.
#[cfg(goodfetch_loom)]
pub type AtomicUsize = loom::sync::atomic::AtomicUsize;
/// An atomic `usize`, loom's under `goodfetch_loom`.
#[cfg(not(goodfetch_loom))]
pub type AtomicUsize = std::sync::atomic::AtomicUsize;

/// An atomic `usize` that stays `std`'s even under `goodfetch_loom`, for
/// `static`s and relaxed counters that never synchronize threads.
pub type StaticAtomicUsize = std::sync::atomic::AtomicUsize;

/// An atomic `u32` that stays `std`'s even under `goodfetch_loom`, for
/// `static`s and relaxed counters that never synchronize threads.
pub type StaticAtomicU32 = std::sync::atomic::AtomicU32;

/// An atomic `u16` that stays `std`'s even under `goodfetch_loom`, for
/// `static`s and relaxed counters that never synchronize threads.
pub type StaticAtomicU16 = std::sync::atomic::AtomicU16;

/// An atomic `u8` that stays `std`'s even under `goodfetch_loom`, for
/// `static`s and relaxed counters that never synchronize threads.
pub type StaticAtomicU8 = std::sync::atomic::AtomicU8;

/// Atomic memory ordering, loom's under `goodfetch_loom`.
#[cfg(goodfetch_loom)]
pub use loom::sync::atomic::Ordering;
/// Atomic memory ordering, loom's under `goodfetch_loom`.
#[cfg(not(goodfetch_loom))]
pub use std::sync::atomic::Ordering;

#[cfg(goodfetch_loom)]
type InnerMutex<T> = loom::sync::Mutex<T>;
#[cfg(not(goodfetch_loom))]
type InnerMutex<T> = std::sync::Mutex<T>;

#[cfg(goodfetch_loom)]
type InnerMutexGuard<'a, T> = loom::sync::MutexGuard<'a, T>;
#[cfg(not(goodfetch_loom))]
type InnerMutexGuard<'a, T> = std::sync::MutexGuard<'a, T>;

#[cfg(goodfetch_loom)]
type InnerCondvar = loom::sync::Condvar;
#[cfg(not(goodfetch_loom))]
type InnerCondvar = std::sync::Condvar;

/// Whether a [`Condvar::wait_timeout`] call timed out, loom's under
/// `goodfetch_loom`.
#[cfg(goodfetch_loom)]
pub type WaitTimeoutResult = loom::sync::WaitTimeoutResult;
/// Whether a [`Condvar::wait_timeout`] call timed out, loom's under
/// `goodfetch_loom`.
#[cfg(not(goodfetch_loom))]
pub type WaitTimeoutResult = std::sync::WaitTimeoutResult;

pub(super) const INTERRUPTED: &str = "state interrupted by an earlier panic";

/// Tells the owner of lock-guarded state that a panic interrupted a change to
/// that state, so the owner ends by its panic rule (ADR 0148).
#[derive(Clone)]
pub struct StateOwner(std::sync::Arc<dyn Fn() + Send + Sync>);

impl StateOwner {
    /// An owner told by `tell`, which must be idempotent and never panic.
    pub fn new(tell: impl Fn() + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(tell))
    }

    /// Wraps an already-boxed callback handle as a [`StateOwner`].
    #[must_use]
    pub fn from_arc(tell: std::sync::Arc<dyn Fn() + Send + Sync>) -> Self {
        Self(tell)
    }

    /// Tells the owner that a panic interrupted its state.
    pub fn interrupted(&self) {
        (self.0)();
    }
}

impl fmt::Debug for StateOwner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("StateOwner(..)")
    }
}

/// A late-bound [`StateOwner`] for state created before its owner starts, such
/// as the engine's `Masks`.
#[derive(Clone, Default)]
pub struct OwnerSlot(std::sync::Arc<std::sync::Mutex<Option<StateOwner>>>);

impl OwnerSlot {
    /// An unbound slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Binds `owner` to this slot, replacing any earlier binding.
    pub fn bind(&self, owner: StateOwner) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(owner);
        }
    }

    /// A [`StateOwner`] forwarding to whichever owner is bound when an
    /// interruption occurs.
    #[must_use]
    pub fn state_owner(&self) -> StateOwner {
        let slot = self.clone();
        StateOwner::new(move || {
            let owner = slot.0.lock().ok().and_then(|guard| guard.clone());
            if let Some(owner) = owner {
                owner.interrupted();
            }
        })
    }
}

impl fmt::Debug for OwnerSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OwnerSlot(..)")
    }
}

/// A mutual-exclusion lock that never reads on past an interrupted state
/// (ADR 0148), loom's under `goodfetch_loom`.
pub struct Mutex<T> {
    inner: InnerMutex<T>,
    owner: Option<StateOwner>,
}

impl<T> Mutex<T> {
    /// A lock guarding `value` with no separate owner binding.
    pub fn new(value: T) -> Self {
        Self {
            inner: InnerMutex::new(value),
            owner: None,
        }
    }

    /// A lock guarding `value` owned by `owner`: if a panic unwinds while the
    /// lock is held, `owner` is told immediately and any later acquisition
    /// panics rather than reading interrupted state.
    pub fn owned(value: T, owner: StateOwner) -> Self {
        Self {
            inner: InnerMutex::new(value),
            owner: Some(owner),
        }
    }

    /// The bound [`StateOwner`], if any.
    #[must_use]
    pub fn owner(&self) -> Option<StateOwner> {
        self.owner.clone()
    }

    /// Takes the lock, panicking and telling the owner if an earlier panic
    /// interrupted it.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        match self.inner.lock() {
            Ok(guard) => MutexGuard {
                guard: Some(guard),
                owner: self.owner.as_ref(),
                was_panicking: std::thread::panicking(),
            },
            Err(_) => self.interrupted(),
        }
    }

    /// Takes the lock without waiting: `None` if another holder currently
    /// holds it; panics and tells the owner if an earlier panic interrupted it.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        match self.inner.try_lock() {
            Ok(guard) => Some(MutexGuard {
                guard: Some(guard),
                owner: self.owner.as_ref(),
                was_panicking: std::thread::panicking(),
            }),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(_)) => self.interrupted(),
        }
    }

    /// Takes the lock if intact; returns `None` (telling the owner without
    /// panicking) if an earlier panic interrupted it. For `Drop` clean-up that
    /// must neither read past interrupted state nor double-panic while
    /// unwinding.
    pub fn lock_if_live(&self) -> Option<MutexGuard<'_, T>> {
        if let Ok(guard) = self.inner.lock() {
            Some(MutexGuard {
                guard: Some(guard),
                owner: self.owner.as_ref(),
                was_panicking: std::thread::panicking(),
            })
        } else {
            if let Some(owner) = &self.owner {
                owner.interrupted();
            }
            None
        }
    }

    /// For `Drop` clean-up: takes the lock if intact, returning `None` without
    /// double-panicking when unwinding after an earlier panic interrupted it;
    /// panics as [`Self::lock`] when not unwinding.
    pub fn lock_on_drop(&self) -> Option<MutexGuard<'_, T>> {
        if std::thread::panicking() {
            self.lock_if_live()
        } else {
            Some(self.lock())
        }
    }

    /// Mutable access when uniquely held; panics and tells the owner if
    /// an earlier panic interrupted it.
    pub fn get_mut(&mut self) -> &mut T {
        let Self { inner, owner } = self;
        if let Ok(value) = inner.get_mut() {
            value
        } else {
            if let Some(owner) = owner {
                owner.interrupted();
            }
            panic!("{INTERRUPTED}")
        }
    }

    /// Consumes the lock if intact; returns `None` (telling the owner without
    /// panicking) if an earlier panic interrupted it.
    pub fn into_inner_if_live(self) -> Option<T> {
        let owner = self.owner;
        if let Ok(value) = self.inner.into_inner() {
            Some(value)
        } else {
            if let Some(owner) = owner {
                owner.interrupted();
            }
            None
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

impl<T: Default> Default for Mutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for Mutex<T> {
    fn from(value: T) -> Self {
        Self::new(value)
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
/// then tells its [`StateOwner`] if bound.
pub struct MutexGuard<'a, T> {
    guard: Option<InnerMutexGuard<'a, T>>,
    owner: Option<&'a StateOwner>,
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

impl<T: fmt::Debug> fmt::Debug for MutexGuard<'_, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, formatter)
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        // Release (and poison, if panicking) the inner lock before telling the
        // owner so no listener or log writer can re-enter this lock.
        drop(self.guard.take());
        if let Some(owner) = self.owner
            && !self.was_panicking
            && std::thread::panicking()
        {
            owner.interrupted();
        }
    }
}

/// A lock usable in a `static` (always `std::sync::Mutex`, even under
/// `goodfetch_loom`) that never reads past an interrupted state.
pub struct StaticMutex<T>(std::sync::Mutex<T>);

impl<T> StaticMutex<T> {
    /// A new static lock guarding `value`.
    pub const fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    /// Takes the lock, panicking if an earlier panic interrupted it.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
        self.0.lock().expect(INTERRUPTED)
    }

    /// Takes the lock if intact; returns `None` if an earlier panic
    /// interrupted it.
    pub fn lock_if_live(&self) -> Option<std::sync::MutexGuard<'_, T>> {
        self.0.lock().ok()
    }
}

impl<T: fmt::Debug> fmt::Debug for StaticMutex<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// A reader-writer lock that never reads on past an interrupted state
/// (ADR 0148).
pub struct RwLock<T> {
    inner: std::sync::RwLock<T>,
    owner: Option<StateOwner>,
}

impl<T> RwLock<T> {
    /// A reader-writer lock guarding `value` with no separate owner binding.
    pub fn new(value: T) -> Self {
        Self {
            inner: std::sync::RwLock::new(value),
            owner: None,
        }
    }

    /// A reader-writer lock guarding `value` owned by `owner`.
    pub fn owned(value: T, owner: StateOwner) -> Self {
        Self {
            inner: std::sync::RwLock::new(value),
            owner: Some(owner),
        }
    }

    /// Takes a shared read guard, panicking and telling the owner if an earlier
    /// writer panicked while holding the lock.
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        match self.inner.read() {
            Ok(guard) => RwLockReadGuard(guard),
            Err(_) => self.interrupted(),
        }
    }

    /// Takes an exclusive write guard, panicking and telling the owner if an
    /// earlier writer panicked while holding the lock.
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        match self.inner.write() {
            Ok(guard) => RwLockWriteGuard {
                guard: Some(guard),
                owner: self.owner.as_ref(),
                was_panicking: std::thread::panicking(),
            },
            Err(_) => self.interrupted(),
        }
    }

    /// Takes a shared read guard if intact, waiting for any active writer;
    /// returns `None` without panicking if an earlier writer panicked while
    /// holding the lock (ADR 0148).
    pub fn read_if_live(&self) -> Option<RwLockReadGuard<'_, T>> {
        self.inner.read().ok().map(RwLockReadGuard)
    }

    /// Whether an earlier writer panicked while holding the lock.
    #[must_use]
    pub fn is_interrupted(&self) -> bool {
        self.inner.is_poisoned()
    }

    /// Takes a shared read guard without waiting and without panicking: returns
    /// `None` both while a writer holds the lock and after a panic interrupted
    /// a writer. Used by the crash-report panic hook and masked log writer
    /// while unwinding, which must never deadlock, panic, or end anything twice
    /// (ADR 0148).
    pub fn try_read_if_live(&self) -> Option<RwLockReadGuard<'_, T>> {
        match self.inner.try_read() {
            Ok(guard) => Some(RwLockReadGuard(guard)),
            Err(std::sync::TryLockError::WouldBlock | std::sync::TryLockError::Poisoned(_)) => None,
        }
    }

    /// Takes an exclusive write guard if intact; returns `None` without
    /// panicking if an earlier panic interrupted a writer. For `Drop` clean-up
    /// (such as `RunMask::drop`) that must neither read past interrupted state
    /// nor panic while unwinding.
    pub fn write_if_live(&self) -> Option<RwLockWriteGuard<'_, T>> {
        match self.inner.write() {
            Ok(guard) => Some(RwLockWriteGuard {
                guard: Some(guard),
                owner: self.owner.as_ref(),
                was_panicking: std::thread::panicking(),
            }),
            Err(_) => None,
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

impl<T: Default> Default for RwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for RwLock<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RwLock")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

/// A shared read guard of [`RwLock`].
pub struct RwLockReadGuard<'a, T>(std::sync::RwLockReadGuard<'a, T>);

impl<T> Deref for RwLockReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// An exclusive write guard of [`RwLock`]: dropping while unwinding releases
/// and poisons the lock, then tells its [`StateOwner`] if bound.
pub struct RwLockWriteGuard<'a, T> {
    guard: Option<std::sync::RwLockWriteGuard<'a, T>>,
    owner: Option<&'a StateOwner>,
    was_panicking: bool,
}

impl<T> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.guard
            .as_ref()
            .expect("invariant: RwLockWriteGuard holds its inner guard until drop")
    }
}

impl<T> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard
            .as_mut()
            .expect("invariant: RwLockWriteGuard holds its inner guard until drop")
    }
}

impl<T> Drop for RwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        drop(self.guard.take());
        if let Some(owner) = self.owner
            && !self.was_panicking
            && std::thread::panicking()
        {
            owner.interrupted();
        }
    }
}

/// A condition variable paired with [`Mutex`], loom's under `goodfetch_loom`.
#[derive(Debug, Default)]
pub struct Condvar(InnerCondvar);

impl Condvar {
    /// A new condition variable.
    #[must_use]
    pub fn new() -> Self {
        Self(InnerCondvar::new())
    }

    /// Wakes one blocked waiter.
    pub fn notify_one(&self) {
        self.0.notify_one();
    }

    /// Wakes all blocked waiters.
    pub fn notify_all(&self) {
        self.0.notify_all();
    }

    /// Waits on this condition variable until notified or `duration` elapses,
    /// panicking and telling any bound [`StateOwner`] if the paired [`Mutex`]
    /// was interrupted.
    pub fn wait_timeout<'a, T>(
        &self,
        mut guard: MutexGuard<'a, T>,
        duration: Duration,
    ) -> (MutexGuard<'a, T>, WaitTimeoutResult) {
        let inner = guard
            .guard
            .take()
            .expect("invariant: MutexGuard holds its inner guard until drop");
        let owner = guard.owner;
        // Drop the emptied wrapper before waiting so its `Drop` impl cannot
        // run during unwind and notify `owner` a second time on poison.
        drop(guard);
        if let Ok((woken, waited)) = self.0.wait_timeout(inner, duration) {
            (
                MutexGuard {
                    guard: Some(woken),
                    owner,
                    was_panicking: std::thread::panicking(),
                },
                waited,
            )
        } else {
            if let Some(owner) = owner {
                owner.interrupted();
            }
            panic!("{INTERRUPTED}")
        }
    }
}
