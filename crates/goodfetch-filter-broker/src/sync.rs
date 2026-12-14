//! The crate's locks carrying the interrupted-state rule (ADRs 0060 and 0148):
//! re-exported from [`goodfetch_sync`], using [`goodfetch_sync::StaticMutex`]
//! so Windows service statics stay `const`-constructible.

pub(crate) use goodfetch_sync::StaticMutex as Mutex;
