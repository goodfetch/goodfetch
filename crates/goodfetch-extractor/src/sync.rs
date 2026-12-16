//! The crate's lock carrying the interrupted-state rule (ADRs 0060 and 0148):
//! re-exported from [`goodfetch_sync`].

pub(crate) use goodfetch_sync::{Mutex, MutexGuard, Ordering, StaticAtomicU64};
