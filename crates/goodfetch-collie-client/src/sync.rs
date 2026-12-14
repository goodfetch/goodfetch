//! The crate's locks and atomics (ADRs 0060 and 0148), the one place
//! `disallowed-types` lets them be named: a Connection's list of its Runs,
//! its streams of the engine's requests, the log level it told the engine
//! and its Subscription with its readers, a Run's state, the names
//! `markers` has warned of and the callsites `logging` keeps, the call an
//! event stream shares with the values it opens and the wakers of its
//! readers, a Run's progress read in flight, each held only to read or write a few words, or to queue a
//! message, never across an `.await`, whether a value a Run holds is
//! closed, the handles a handle keeps of its answers, such as the Run's
//! default Session, and the calls and bytes a Connection admits.
//! The Subscription takes the Connection lock before its readers' lock,
//! then a reader's queue lock. An opened call takes its own lock before
//! its readers' wakers.
//! Both can submit commands while locked. The command queue never takes
//! either lock or wakes a task under its own lock.
//! Under `--cfg goodfetch_loom` the locks and atomics map to loom's, so the
//! opened call's loom tests explore every interleaving of its readers; the
//! locks in a `static` stay std's, since loom's cannot be built in one.
//!
//! State that a panic interrupted mid-change is never read or changed again:
//! taking an interrupted lock panics rather than reading through `PoisonError`.
#![expect(
    clippy::disallowed_types,
    reason = "the crate's sync module, the one place its locks and atomics are named (ADRs 0060 and 0148)"
)]

use std::fmt;

#[cfg(all(test, goodfetch_loom))]
type RawMutex<T> = loom::sync::Mutex<T>;
#[cfg(not(all(test, goodfetch_loom)))]
type RawMutex<T> = std::sync::Mutex<T>;

/// A held [`Mutex`].
#[cfg(all(test, goodfetch_loom))]
pub(crate) type MutexGuard<'a, T> = loom::sync::MutexGuard<'a, T>;
/// A held [`Mutex`].
#[cfg(not(all(test, goodfetch_loom)))]
pub(crate) type MutexGuard<'a, T> = std::sync::MutexGuard<'a, T>;

/// A lock carrying the interrupted-state rule, loom's under `goodfetch_loom`.
pub(crate) struct Mutex<T>(RawMutex<T>);

impl<T> Mutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(RawMutex::new(value))
    }

    /// Takes the lock, panicking if an earlier panic interrupted it.
    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        self.0
            .lock()
            .expect("invariant: state interrupted by an earlier panic")
    }

    /// Takes the lock if intact; returns `None` if an earlier panic
    /// interrupted it.
    pub(crate) fn lock_if_live(&self) -> Option<MutexGuard<'_, T>> {
        self.0.lock().ok()
    }

    /// For `Drop` clean-up: takes the lock if intact, returning `None` without
    /// double-panicking when unwinding after an earlier panic interrupted it;
    /// panics as [`Self::lock`] when not unwinding.
    pub(crate) fn lock_on_drop(&self) -> Option<MutexGuard<'_, T>> {
        if std::thread::panicking() {
            self.lock_if_live()
        } else {
            Some(self.lock())
        }
    }

    /// Mutable access when uniquely held, panicking if interrupted.
    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.0
            .get_mut()
            .expect("invariant: state interrupted by an earlier panic")
    }

    /// Mutable access inside `Drop`: skips interrupted state without
    /// double-panicking when already unwinding.
    pub(crate) fn get_mut_on_drop(&mut self) -> Option<&mut T> {
        if let Ok(inner) = self.0.get_mut() {
            Some(inner)
        } else if std::thread::panicking() {
            None
        } else {
            panic!("state interrupted by an earlier panic")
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
        fmt::Debug::fmt(&self.0, formatter)
    }
}

/// A lock in a `static`, std's under `goodfetch_loom` too.
#[derive(Debug)]
pub(crate) struct StaticMutex<T>(std::sync::Mutex<T>);

impl<T> StaticMutex<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    /// Takes the lock, panicking if an earlier panic interrupted it.
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, T> {
        self.0
            .lock()
            .expect("invariant: state interrupted by an earlier panic")
    }
}

/// A flag shared between threads, loom's under `goodfetch_loom`.
#[cfg(all(test, goodfetch_loom))]
pub(crate) type AtomicBool = loom::sync::atomic::AtomicBool;
/// A flag shared between threads, loom's under `goodfetch_loom`.
#[cfg(not(all(test, goodfetch_loom)))]
pub(crate) type AtomicBool = std::sync::atomic::AtomicBool;

/// A count shared between threads, loom's under `goodfetch_loom`.
#[cfg(all(test, goodfetch_loom))]
pub(crate) type AtomicUsize = loom::sync::atomic::AtomicUsize;
/// A count shared between threads, loom's under `goodfetch_loom`.
#[cfg(not(all(test, goodfetch_loom)))]
pub(crate) type AtomicUsize = std::sync::atomic::AtomicUsize;
