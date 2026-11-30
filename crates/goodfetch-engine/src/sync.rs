//! Locks and atomics carrying the interrupted-state rule (ADRs 0060 and 0148):
//! state that a panic interrupted mid-change is never read or changed again,
//! and its [`StateOwner`] (when bound) is told at once so it ends by its panic
//! rule.
//!
//! This is the one module of the crate that `disallowed-types` lets name
//! `std::sync` and `tokio::sync` locks. Under `--cfg goodfetch_loom`, `Mutex`,
//! `Condvar`, `Arc` and `AtomicU64` map to loom's so the CPU pool's loom tests
//! explore every interleaving of its threads (#2200).
#![expect(
    clippy::disallowed_types,
    reason = "the crate's sync module, the one place its locks and atomics are named (ADRs 0060 and 0148)"
)]

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::time::Duration;

#[cfg(all(test, goodfetch_loom))]
pub(crate) use loom::sync::Arc;
#[cfg(not(all(test, goodfetch_loom)))]
pub(crate) use std::sync::Arc;

/// An atomic `bool`, loom's under `goodfetch_loom`.
#[cfg(all(test, goodfetch_loom))]
pub(crate) type AtomicBool = loom::sync::atomic::AtomicBool;
/// An atomic `bool`, loom's under `goodfetch_loom`.
#[cfg(not(all(test, goodfetch_loom)))]
pub(crate) type AtomicBool = std::sync::atomic::AtomicBool;

/// An atomic `u64`, loom's under `goodfetch_loom`.
#[cfg(all(test, goodfetch_loom))]
pub type AtomicU64 = loom::sync::atomic::AtomicU64;
/// An atomic `u64`, loom's under `goodfetch_loom`.
#[cfg(not(all(test, goodfetch_loom)))]
pub type AtomicU64 = std::sync::atomic::AtomicU64;

#[cfg(all(test, goodfetch_loom))]
pub use loom::sync::atomic::Ordering;
#[cfg(not(all(test, goodfetch_loom)))]
pub use std::sync::atomic::Ordering;

#[cfg(all(test, goodfetch_loom))]
type InnerMutex<T> = loom::sync::Mutex<T>;
#[cfg(not(all(test, goodfetch_loom)))]
type InnerMutex<T> = std::sync::Mutex<T>;

#[cfg(all(test, goodfetch_loom))]
type InnerMutexGuard<'a, T> = loom::sync::MutexGuard<'a, T>;
#[cfg(not(all(test, goodfetch_loom)))]
type InnerMutexGuard<'a, T> = std::sync::MutexGuard<'a, T>;

#[cfg(all(test, goodfetch_loom))]
type InnerCondvar = loom::sync::Condvar;
#[cfg(not(all(test, goodfetch_loom)))]
type InnerCondvar = std::sync::Condvar;

#[cfg(all(test, goodfetch_loom))]
type InnerWaitTimeoutResult = loom::sync::WaitTimeoutResult;
#[cfg(not(all(test, goodfetch_loom)))]
type InnerWaitTimeoutResult = std::sync::WaitTimeoutResult;

const INTERRUPTED: &str = "state interrupted by an earlier panic";

/// Tells the owner of lock-guarded state that a panic interrupted a change to
/// that state, so the owner ends by its panic rule (ADR 0148).
#[derive(Clone)]
pub struct StateOwner(std::sync::Arc<dyn Fn() + Send + Sync>);

impl StateOwner {
    /// An owner told by `tell`, which must be idempotent and never panic.
    pub fn new(tell: impl Fn() + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(tell))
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

struct WallOffsets {
    next_id: u64,
    offsets: std::collections::BTreeMap<u64, i64>,
}

fn wall_offsets() -> &'static std::sync::Mutex<WallOffsets> {
    static TABLE: std::sync::OnceLock<std::sync::Mutex<WallOffsets>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        std::sync::Mutex::new(WallOffsets {
            next_id: 1,
            offsets: std::collections::BTreeMap::new(),
        })
    })
}

/// Allocates a wall-clock jump offset slot for a paused test [`crate::clock::Clock`]
/// (ADR 0060).
pub(crate) fn wall_offset_alloc() -> u64 {
    let mut table = wall_offsets()
        .lock()
        .expect("invariant: wall-clock offset table lock is never poisoned");
    let id = table.next_id;
    table.next_id = table.next_id.saturating_add(1);
    table.offsets.insert(id, 0);
    id
}

/// Adds `delta_millis` (forward or backward) to a jumpable test clock's wall offset.
pub(crate) fn wall_offset_add(id: u64, delta_millis: i64) {
    let mut table = wall_offsets()
        .lock()
        .expect("invariant: wall-clock offset table lock is never poisoned");
    if let Some(offset) = table.offsets.get_mut(&id) {
        *offset = offset.saturating_add(delta_millis);
    }
}

/// Reads the current signed millisecond offset for a jumpable test clock.
pub(crate) fn wall_offset_get(id: u64) -> i64 {
    let table = wall_offsets()
        .lock()
        .expect("invariant: wall-clock offset table lock is never poisoned");
    table.offsets.get(&id).copied().unwrap_or(0)
}

/// Releases a jumpable test clock's wall-offset slot when its controller drops.
pub(crate) fn wall_offset_free(id: u64) {
    if let Ok(mut table) = wall_offsets().lock() {
        table.offsets.remove(&id);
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
    #[cfg(not(all(test, goodfetch_loom)))]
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
pub(crate) struct Condvar(InnerCondvar);

impl Condvar {
    pub(crate) fn new() -> Self {
        Self(InnerCondvar::new())
    }

    pub(crate) fn notify_one(&self) {
        self.0.notify_one();
    }

    pub(crate) fn notify_all(&self) {
        self.0.notify_all();
    }

    pub(crate) fn wait_timeout<'a, T>(
        &self,
        mut guard: MutexGuard<'a, T>,
        duration: Duration,
    ) -> (MutexGuard<'a, T>, InnerWaitTimeoutResult) {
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

/// An atomic counter, loom's under `goodfetch_loom`.
#[cfg(all(test, goodfetch_loom))]
pub(crate) type AtomicUsize = loom::sync::atomic::AtomicUsize;
/// An atomic counter, loom's under `goodfetch_loom`.
#[cfg(all(test, not(goodfetch_loom)))]
pub(crate) type AtomicUsize = std::sync::atomic::AtomicUsize;

/// In-memory count of declared Effect bodies currently running for one Run,
/// read with a single atomic load and no I/O on the Response cache hot path
/// (ADRs 0046, 0106 and 0140).
#[derive(Clone, Debug, Default)]
pub struct ActiveEffects(std::sync::Arc<AtomicU64>);

impl ActiveEffects {
    /// Whether at least one declared Effect body is currently running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.0.load(Ordering::Acquire) > 0
    }

    /// Updates the running body count.
    pub(crate) fn set(&self, count: usize) {
        self.0
            .store(u64::try_from(count).unwrap_or(u64::MAX), Ordering::Release);
    }

    /// Downgrades to a weak handle so `Effects` drops entries once no Run or
    /// Shelf holds them.
    pub(crate) fn downgrade(&self) -> std::sync::Weak<AtomicU64> {
        std::sync::Arc::downgrade(&self.0)
    }

    /// Upgrades a weak handle back into an [`ActiveEffects`] handle.
    pub(crate) fn upgrade(weak: &std::sync::Weak<AtomicU64>) -> Option<Self> {
        weak.upgrade().map(Self)
    }

    #[cfg(test)]
    pub(crate) fn count(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

#[cfg(all(test, not(goodfetch_loom)))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering as StdOrdering};

    use super::*;

    fn counter_owner() -> (StateOwner, std::sync::Arc<AtomicUsize>) {
        let told = std::sync::Arc::new(AtomicUsize::new(0));
        let telling = std::sync::Arc::clone(&told);
        (
            StateOwner::new(move || {
                telling.fetch_add(1, StdOrdering::SeqCst);
            }),
            told,
        )
    }

    #[test]
    fn mutex_tells_owner_on_unwind_and_refuses_later_readers() {
        let (owner, told) = counter_owner();
        let mutex = Mutex::owned(1_u32, owner);

        let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut value = mutex.lock();
            *value = 2;
            panic!("interrupted");
        }));
        assert!(first.is_err());
        assert_eq!(told.load(StdOrdering::SeqCst), 1);

        let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = mutex.lock();
        }));
        assert!(second.is_err());
        assert!(mutex.lock_if_live().is_none());
    }

    #[test]
    fn async_mutex_held_across_await_marks_interrupted_on_panic_and_not_on_cancel() {
        goodfetch_test_support::runtime().block_on(async {
            let (owner, told) = counter_owner();
            let mutex = std::sync::Arc::new(AsyncMutex::owned(1_u32, owner));

            // Normal cancellation while holding the guard leaves state intact.
            let cancelled = {
                let holding = std::sync::Arc::clone(&mutex);
                let mut fut = Box::pin(async move {
                    let mut guard = holding.lock().await;
                    *guard = 2;
                    std::future::pending::<()>().await;
                });
                let waker = futures_util::task::noop_waker();
                let mut cx = std::task::Context::from_waker(&waker);
                let _ = fut.as_mut().poll(&mut cx);
                drop(fut);
                *mutex.lock().await
            };
            assert_eq!(cancelled, 2);
            assert_eq!(told.load(StdOrdering::SeqCst), 0);

            // A panic while holding the guard across an `.await` marks it
            // interrupted, tells the owner, and refuses later readers.
            let panicked = {
                let mutex = std::sync::Arc::clone(&mutex);
                let future = async move {
                    let mut guard = mutex.lock().await;
                    *guard = 3;
                    tokio::task::yield_now().await;
                    panic!("interrupted across await");
                };
                futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(future)).await
            };
            assert!(panicked.is_err());
            assert_eq!(told.load(StdOrdering::SeqCst), 1);

            let after =
                futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
                    let _ = mutex.lock().await;
                }))
                .await;
            assert!(after.is_err());
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "spawning a waiter OS thread directly exercises Condvar::wait_timeout poison notification"
    )]
    fn condvar_wait_timeout_tells_owner_once_when_poisoned_during_wait() {
        let (owner, told) = counter_owner();
        let pair = std::sync::Arc::new((Mutex::owned(false, owner), Condvar::new()));
        let worker_pair = std::sync::Arc::clone(&pair);
        let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
        let worker_ready = std::sync::Arc::clone(&ready);

        let waiter = std::thread::spawn(move || {
            let guard = worker_pair.0.lock();
            worker_ready.wait();
            let _ = worker_pair.1.wait_timeout(guard, Duration::from_secs(5));
        });

        ready.wait();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut flag = pair.0.lock();
            *flag = true;
            pair.1.notify_all();
            panic!("interrupted while notifying");
        }));
        assert!(poisoned.is_err());
        assert!(waiter.join().is_err());
        // Once when the panicking holder dropped its guard, and once when
        // `wait_timeout` saw the poisoned lock (not twice from `wait_timeout`).
        assert_eq!(told.load(StdOrdering::SeqCst), 2);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "spawning a reader OS thread directly exercises RwLock::read_if_live blocking under writer contention"
    )]
    fn rwlock_read_if_live_blocks_on_writer_and_returns_none_when_interrupted() {
        let lock = std::sync::Arc::new(RwLock::new(1_u32));
        let writer = lock.write();
        let reader_lock = std::sync::Arc::clone(&lock);
        let reader = std::thread::spawn(move || reader_lock.read_if_live().map(|guard| *guard));
        std::thread::yield_now();
        drop(writer);
        assert_eq!(reader.join().unwrap(), Some(1));
        assert!(!lock.is_interrupted());

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut value = lock.write();
            *value = 2;
            panic!("interrupted writer");
        }));
        assert!(lock.is_interrupted());
        assert!(lock.read_if_live().is_none());
    }

    #[test]
    fn lock_on_drop_does_not_abort_when_unwinding_past_an_interrupted_lock() {
        struct Guard {
            lock: std::sync::Arc<Mutex<u32>>,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                if let Some(mut value) = self.lock.lock_on_drop() {
                    *value = 0;
                }
            }
        }

        let (owner, told) = counter_owner();
        let lock = std::sync::Arc::new(Mutex::owned(1_u32, owner));
        let guard_lock = std::sync::Arc::clone(&lock);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _cleanup = Guard { lock: guard_lock };
            let mut value = lock.lock();
            *value = 2;
            panic!("interrupted while guard is in scope");
        }));
        assert!(caught.is_err());
        // Owner told when `MutexGuard` unwound (and when `Guard::drop` saw the
        // interrupted lock via `lock_on_drop`), without aborting the process.
        assert!(told.load(StdOrdering::SeqCst) >= 1);
    }
}
