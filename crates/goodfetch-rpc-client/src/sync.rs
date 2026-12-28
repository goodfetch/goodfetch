//! Atomics from [`goodfetch_sync`] enforce the interrupted-state rule and loom
//! mapping (ADRs 0060 and 0148).

pub(crate) use goodfetch_sync::{AtomicUsize, Ordering};
