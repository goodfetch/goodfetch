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

pub(crate) use goodfetch_sync::{AtomicBool, AtomicUsize, Mutex, MutexGuard, StaticMutex};
