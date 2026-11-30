//! Per-Run atomic counter of bytes waiting for analysis and per-attempt drop
//! accounting (spec #2194; ADRs 0060 and 0148).
//!
//! A crawl Run creates one [`PendingBytes`] owned by its Run state and hands it
//! down in [`RunHandOver`](crate::RunHandOver). Each attempt receives one
//! [`AttemptBytes`] bound to its [`AttemptPages`](crate::AttemptPages) guard:
//!
//! - When a page's fetch completes, the page's task charges its decoded byte
//!   length through [`AttemptBytes::hold`], returning a [`PendingBytesGuard`]
//!   that subtracts those bytes when dropped.
//! - When [`AttemptPages`](crate::AttemptPages) drops (on normal completion,
//!   error, cancel, Block, lost Lease, panic, or abrupt Run stop),
//!   [`AttemptBytes::release_all`] returns any bytes still held by that attempt
//!   without taking any lock (ADR 0148).
//! - All atomics come from [`crate::sync`], which maps to `loom` under
//!   `--cfg goodfetch_loom` so `loom_tests` explores every interleaving.

use std::fmt;
use std::sync::Arc as StdArc;

use goodfetch_engine::metrics::{Metrics, SharedLevel, U64Gauge};
use goodfetch_protocol::foxhound::crawl::{ANALYSIS_PENDING_BYTES, ANALYSIS_PENDING_BYTES_PEAK};
use tokio::sync::Notify;

use crate::sync::{AtomicBool, AtomicU64, Ordering};

/// Pure atomic state shared across tasks of one crawl Run, isolated so `loom`
/// can model-check every thread interleaving directly.
struct Counter {
    current: AtomicU64,
    peak: AtomicU64,
    waiting: AtomicBool,
}

impl Counter {
    fn new() -> Self {
        Self {
            current: AtomicU64::new(0),
            peak: AtomicU64::new(0),
            waiting: AtomicBool::new(false),
        }
    }

    fn read(&self) -> u64 {
        self.current.load(Ordering::SeqCst)
    }

    fn peak(&self) -> u64 {
        self.peak.load(Ordering::Acquire)
    }

    /// Adds `bytes` and updates `peak`, returning `(new_current, new_peak_if_raised)`.
    fn add(&self, bytes: u64) -> (u64, Option<u64>) {
        if bytes == 0 {
            return (self.read(), None);
        }
        let prev = self.current.fetch_add(bytes, Ordering::SeqCst);
        let now = prev.saturating_add(bytes);
        let raised = self.raise_peak(now);
        (now, raised)
    }

    /// Subtracts `bytes`, returning `(new_current, should_wake)`.
    fn sub(&self, bytes: u64) -> (u64, bool) {
        if bytes == 0 {
            return (self.read(), false);
        }
        let mut cur = self.current.load(Ordering::SeqCst);
        let now = loop {
            let next = cur.saturating_sub(bytes);
            match self
                .current
                .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break next,
                Err(observed) => cur = observed,
            }
        };
        let should_wake = self.waiting.swap(false, Ordering::SeqCst);
        (now, should_wake)
    }

    /// Arms the wake flag before the actor re-reads [`Self::read`] (Dekker
    /// store-load ordering with [`Self::sub`]).
    fn arm_wake(&self) {
        self.waiting.store(true, Ordering::SeqCst);
    }

    /// Disarms the wake flag when the actor is no longer held by the budget.
    fn disarm_wake(&self) {
        self.waiting.store(false, Ordering::Release);
    }

    fn raise_peak(&self, candidate: u64) -> Option<u64> {
        let mut cur = self.peak.load(Ordering::Acquire);
        while candidate > cur {
            match self.peak.compare_exchange_weak(
                cur,
                candidate,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(candidate),
                Err(observed) => cur = observed,
            }
        }
        None
    }
}

/// Pure atomic per-attempt byte ledger paired with [`Counter`], ensuring that
/// concurrent [`AttemptCounter::release`] and [`AttemptCounter::release_all`]
/// calls never double-subtract or leak bytes.
struct AttemptCounter {
    held: AtomicU64,
}

impl AttemptCounter {
    fn new() -> Self {
        Self {
            held: AtomicU64::new(0),
        }
    }

    fn held(&self) -> u64 {
        self.held.load(Ordering::Acquire)
    }

    fn charge(&self, run: &Counter, bytes: u64) -> (u64, Option<u64>) {
        if bytes == 0 {
            return (run.read(), None);
        }
        self.held.fetch_add(bytes, Ordering::AcqRel);
        run.add(bytes)
    }

    /// Atomically releases up to `bytes` from this attempt's held total and
    /// subtracts the exact amount actually released from `run`.
    fn release(&self, run: &Counter, bytes: u64) -> (u64, u64, bool) {
        if bytes == 0 {
            return (0, run.read(), false);
        }
        let mut cur = self.held.load(Ordering::Acquire);
        let released = loop {
            let take = cur.min(bytes);
            if take == 0 {
                return (0, run.read(), false);
            }
            match self.held.compare_exchange_weak(
                cur,
                cur - take,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break take,
                Err(observed) => cur = observed,
            }
        };
        let (now, wake) = run.sub(released);
        (released, now, wake)
    }

    /// Atomically drains every remaining byte held by this attempt and returns
    /// them to `run`.
    fn release_all(&self, run: &Counter) -> (u64, u64, bool) {
        let rem = self.held.swap(0, Ordering::AcqRel);
        if rem == 0 {
            return (0, run.read(), false);
        }
        let (now, wake) = run.sub(rem);
        (rem, now, wake)
    }
}

#[derive(Clone)]
struct PendingMetrics {
    level: SharedLevel,
    peak: U64Gauge,
}

impl PendingMetrics {
    fn of(metrics: &Metrics) -> Self {
        let level = metrics.shared_level(&ANALYSIS_PENDING_BYTES);
        let peak = metrics.u64_gauge(&ANALYSIS_PENDING_BYTES_PEAK);
        level.add(0);
        peak.record(0);
        Self { level, peak }
    }

    fn added(&self, bytes: u64, new_peak: Option<u64>) {
        if bytes > 0 {
            self.level.add(i64::try_from(bytes).unwrap_or(i64::MAX));
        }
        if let Some(peak) = new_peak {
            self.peak.record(peak);
        }
    }

    fn subtracted(&self, bytes: u64) {
        if bytes > 0 {
            let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
            self.level.add(-delta);
        }
    }
}

struct Inner {
    counter: Counter,
    wake: Notify,
    metrics: Option<PendingMetrics>,
}

/// Per-Run atomic counter of bytes waiting for analysis (spec #2194).
#[derive(Clone)]
pub struct PendingBytes(StdArc<Inner>);

impl Default for PendingBytes {
    fn default() -> Self {
        Self::untracked()
    }
}

impl fmt::Debug for PendingBytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingBytes")
            .field("current", &self.read())
            .field("peak", &self.peak())
            .finish()
    }
}

impl PendingBytes {
    /// Creates a counter wired to `metrics` for one crawl Run.
    #[must_use]
    pub fn for_run(metrics: &Metrics) -> Self {
        Self(StdArc::new(Inner {
            counter: Counter::new(),
            wake: Notify::new(),
            metrics: Some(PendingMetrics::of(metrics)),
        }))
    }

    /// Creates an untracked counter with no OpenTelemetry instruments.
    #[must_use]
    pub fn untracked() -> Self {
        Self(StdArc::new(Inner {
            counter: Counter::new(),
            wake: Notify::new(),
            metrics: None,
        }))
    }

    /// Current pending bytes for this Run.
    #[must_use]
    pub fn read(&self) -> u64 {
        self.0.counter.read()
    }

    /// Highest pending bytes observed for this Run so far.
    #[must_use]
    pub fn peak(&self) -> u64 {
        self.0.counter.peak()
    }

    /// Creates one per-attempt byte ledger linked to this Run's counter.
    #[must_use]
    pub fn attempt(&self) -> AttemptBytes {
        AttemptBytes {
            run: self.clone(),
            counter: StdArc::new(AttemptCounter::new()),
        }
    }

    /// Marks the actor as waiting on pending bytes to fall, before re-checking
    /// [`Self::read`].
    pub fn arm_wake(&self) {
        self.0.counter.arm_wake();
    }

    /// Clears the wake flag when the actor is no longer waiting on the budget.
    pub fn disarm_wake(&self) {
        self.0.counter.disarm_wake();
    }

    /// Future resolving when pending bytes decrease after [`Self::arm_wake`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future before completion leaves any stored permit
    /// intact or allows the next arming pass to observe the decreased count.
    pub async fn notified(&self) {
        self.0.wake.notified().await;
    }

    fn record_added(&self, bytes: u64, new_peak: Option<u64>) {
        if let Some(metrics) = &self.0.metrics {
            metrics.added(bytes, new_peak);
        }
    }

    fn record_subtracted(&self, bytes: u64, should_wake: bool) {
        if let Some(metrics) = &self.0.metrics {
            metrics.subtracted(bytes);
        }
        if should_wake {
            self.0.wake.notify_one();
        }
    }
}

/// Per-attempt byte ledger owned by [`AttemptPages`](crate::AttemptPages) and
/// shared via [`HandOver`](crate::HandOver).
#[derive(Clone)]
pub struct AttemptBytes {
    run: PendingBytes,
    counter: StdArc<AttemptCounter>,
}

impl Default for AttemptBytes {
    fn default() -> Self {
        PendingBytes::untracked().attempt()
    }
}

impl fmt::Debug for AttemptBytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AttemptBytes")
            .field("held", &self.held())
            .field("run_current", &self.run.read())
            .finish()
    }
}

impl AttemptBytes {
    /// Bytes currently held by this attempt.
    #[must_use]
    pub fn held(&self) -> u64 {
        self.counter.held()
    }

    /// Charges `bytes` to this attempt and its Run, returning a guard whose
    /// `Drop` releases those exact bytes.
    #[must_use = "the charged bytes are released when this guard drops"]
    pub fn hold(&self, bytes: u64) -> PendingBytesGuard {
        if bytes > 0 {
            let (_, new_peak) = self.counter.charge(&self.run.0.counter, bytes);
            self.run.record_added(bytes, new_peak);
        }
        PendingBytesGuard {
            attempt: self.clone(),
            bytes,
        }
    }

    /// Releases up to `bytes` from this attempt and its Run.
    pub fn release(&self, bytes: u64) {
        let (released, _, wake) = self.counter.release(&self.run.0.counter, bytes);
        if released > 0 {
            self.run.record_subtracted(released, wake);
        }
    }

    /// Releases every remaining byte held by this attempt (called on
    /// [`AttemptPages`](crate::AttemptPages) drop without taking any lock).
    pub fn release_all(&self) {
        let (released, _, wake) = self.counter.release_all(&self.run.0.counter);
        if released > 0 {
            self.run.record_subtracted(released, wake);
        }
    }
}

/// RAII guard for one body's pending bytes charged to an attempt.
#[derive(Debug)]
#[must_use = "the charged bytes are released when this guard drops"]
pub struct PendingBytesGuard {
    attempt: AttemptBytes,
    bytes: u64,
}

impl PendingBytesGuard {
    /// The number of bytes held by this guard.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for PendingBytesGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let bytes = std::mem::replace(&mut self.bytes, 0);
            self.attempt.release(bytes);
        }
    }
}

#[cfg(all(test, not(goodfetch_loom)))]
mod tests {
    use super::*;

    #[test]
    fn guard_drop_and_attempt_release_all_return_pending_bytes_to_zero() {
        let run = PendingBytes::untracked();
        let attempt = run.attempt();

        let g1 = attempt.hold(1_024);
        let g2 = attempt.hold(2_048);
        assert_eq!(run.read(), 3_072);
        assert_eq!(run.peak(), 3_072);
        assert_eq!(attempt.held(), 3_072);

        drop(g1);
        assert_eq!(run.read(), 2_048);
        assert_eq!(run.peak(), 3_072);

        // Simulates AttemptPages dropping before an inner page guard drops:
        // release_all drains the remaining bytes, and dropping g2 afterward
        // must not double-subtract.
        attempt.release_all();
        assert_eq!(run.read(), 0);
        assert_eq!(attempt.held(), 0);

        drop(g2);
        assert_eq!(run.read(), 0);
        assert_eq!(run.peak(), 3_072);
    }
}

#[cfg(all(test, goodfetch_loom))]
mod loom_tests {
    use super::{AttemptCounter, Counter};
    use crate::sync::Arc;
    use loom::thread;

    /// Concurrent adds, subtracts and reads across two threads always end at 0
    /// with peak >= every individual addition and <= their sum.
    #[test]
    fn concurrent_add_sub_read_and_peak() {
        loom::model(|| {
            let counter = Arc::new(Counter::new());
            let c1 = Arc::clone(&counter);
            let c2 = Arc::clone(&counter);

            let t1 = thread::spawn(move || {
                c1.add(100);
                let _ = c1.read();
                c1.sub(100);
            });
            let t2 = thread::spawn(move || {
                c2.add(250);
                let _ = c2.read();
                c2.sub(250);
            });

            t1.join().unwrap();
            t2.join().unwrap();
            assert_eq!(counter.read(), 0);
            assert!(counter.peak() >= 250 && counter.peak() <= 350);
        });
    }

    /// Concurrent per-page `release` and attempt-drop `release_all` never
    /// double-subtract or leak bytes.
    #[test]
    fn concurrent_release_and_release_all_never_double_subtract() {
        loom::model(|| {
            let run = Arc::new(Counter::new());
            let attempt = Arc::new(AttemptCounter::new());
            attempt.charge(&run, 400);
            attempt.charge(&run, 600);

            let r1 = Arc::clone(&run);
            let a1 = Arc::clone(&attempt);
            let r2 = Arc::clone(&run);
            let a2 = Arc::clone(&attempt);

            let t1 = thread::spawn(move || {
                a1.release(&r1, 400);
            });
            let t2 = thread::spawn(move || {
                a2.release_all(&r2);
            });

            t1.join().unwrap();
            t2.join().unwrap();
            assert_eq!(attempt.held(), 0);
            assert_eq!(run.read(), 0);
            assert_eq!(run.peak(), 1_000);
        });
    }

    /// Dekker wake protocol: either the waiter sees the decreased count after
    /// `arm_wake`, or the releaser observes `should_wake == true`.
    #[test]
    fn arm_wake_and_sub_never_lose_a_wakeup() {
        loom::model(|| {
            let run = Arc::new(Counter::new());
            run.add(500);

            let r1 = Arc::clone(&run);
            let r2 = Arc::clone(&run);

            let releaser = thread::spawn(move || {
                let (_, wake) = r1.sub(500);
                wake
            });
            let waiter = thread::spawn(move || {
                r2.arm_wake();
                r2.read()
            });

            let woke = releaser.join().unwrap();
            let observed = waiter.join().unwrap();
            assert!(
                observed == 0 || woke,
                "lost wakeup: waiter observed {observed} and releaser woke={woke}"
            );
        });
    }
}
