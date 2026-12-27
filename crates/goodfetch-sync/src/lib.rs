//! Locks and atomics carrying Goodfetch's interrupted-state rule (ADRs 0060
//! and 0148): state that a panic interrupted mid-change is never read or
//! changed again, and its [`StateOwner`] (when bound) is told immediately so
//! it ends by its panic rule.
//!
//! Under `--cfg goodfetch_loom`, `Mutex`, `Condvar`, `Arc`, and the non-static
//! atomics map to `loom`'s so model-checked modules explore every thread
//! interleaving.

mod sync;

pub use sync::{
    Arc, AsyncMutex, AsyncMutexGuard, AsyncRwLock, AsyncRwLockReadGuard, AsyncRwLockWriteGuard,
    AtomicBool, AtomicU64, AtomicUsize, Condvar, Mutex, MutexGuard, Ordering, OwnerSlot, RwLock,
    RwLockReadGuard, RwLockWriteGuard, StateOwner, StaticAtomicBool, StaticAtomicI64,
    StaticAtomicU8, StaticAtomicU16, StaticAtomicU32, StaticAtomicU64, StaticAtomicUsize,
    StaticMutex, WaitTimeoutResult,
};
