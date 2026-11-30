//! Per-Run atomic counter of bytes waiting for analysis and per-attempt drop
//! accounting (spec #2194; ADRs 0060 and 0148).
//!
//! A crawl Run creates one [`PendingBytes`] owned by its Run state and hands it
//! down in [`RunHandOver`](crate::RunHandOver). Each attempt receives one
//! [`AttemptBytes`] bound to its [`AttemptPages`](crate::AttemptPages) guard:
//!
//! - Under `waiting`, when a page's fetch completes, the page's task charges
//!   its decoded byte length through [`AttemptBytes::body_fetched`], returning
//!   a [`PendingBytesGuard`] that subtracts those bytes when dropped.
//! - Under `all_bodies`, the Run state atomically reserves
//!   `bodies * network.max_body_size` via [`PendingBytes::try_reserve_attempt`]
//!   before issuing a Lease. When each body's fetch completes,
//!   [`AttemptBytes::body_fetched`] replaces its `network.max_body_size`
//!   reservation with the body's decoded byte length; a hedge's second copy
//!   takes room for one more body on the exact same atomic counter via
//!   [`PendingBytes::try_reserve_hedge`].
//! - When [`AttemptPages`](crate::AttemptPages) drops (on normal completion,
//!   error, cancel, Block, lost Lease, panic, or abrupt Run stop),
//!   [`AttemptBytes::release_all`] returns any bytes still held by that attempt
//!   without taking any lock (ADR 0148), and [`AttemptInner`]'s `Drop` does the
//!   same as a last-resort safety net.
//! - All atomics come from [`crate::sync`], which maps to `loom` under
//!   `--cfg goodfetch_loom` so `loom_tests` explores every interleaving.
//!
//! Size: one atomic byte-budget subsystem (Run counter, attempt reservation
//! and settlement guards, wake registration, and the inline unit + `loom`
//! tests that exercise the private `Counter` and `AttemptCounter` state).

use std::fmt;
use std::sync::Arc as StdArc;

use goodfetch_engine::metrics::{Metrics, MonotonicU64Gauge, SharedLevel};
use goodfetch_protocol::entries::ANALYSIS_BUDGET_RULE;
use goodfetch_protocol::foxhound::crawl::{ANALYSIS_PENDING_BYTES, ANALYSIS_PENDING_BYTES_PEAK};
use tokio::sync::Notify;

use crate::sync::{AtomicBool, AtomicU64, Ordering};

/// What `crawl.analysis.max_pending_bytes` counts (spec #2194).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BudgetScope {
    /// Complete fetched pages waiting for analysis and handler completion.
    #[default]
    Waiting,
    /// Every body from the moment the Run commits to fetching it
    /// (`network.max_body_size`), settled to its decoded length once fetched.
    AllBodies,
}

impl BudgetScope {
    /// Parses `crawl.analysis.budget_scope` at a Run boundary, matching the
    /// protocol-declared scope values explicitly.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        if value == ANALYSIS_BUDGET_RULE.waiting {
            Some(Self::Waiting)
        } else if value == ANALYSIS_BUDGET_RULE.all_bodies {
            Some(Self::AllBodies)
        } else {
            None
        }
    }
}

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

    /// Atomically adds `bytes` only if `current + bytes <= limit`.
    /// Returns `Some((new_current, new_peak_if_raised))` on success, `None`
    /// when adding `bytes` would exceed `limit`.
    fn try_add_within(&self, bytes: u64, limit: u64) -> Option<(u64, Option<u64>)> {
        if bytes == 0 {
            return Some((self.read(), None));
        }
        let mut cur = self.current.load(Ordering::SeqCst);
        loop {
            let next = cur.checked_add(bytes)?;
            if next > limit {
                return None;
            }
            match self
                .current
                .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => {
                    let raised = self.raise_peak(next);
                    return Some((next, raised));
                }
                Err(observed) => cur = observed,
            }
        }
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
/// concurrent [`AttemptCounter::release`],
/// [`AttemptCounter::take_reserved_slot`],
/// [`AttemptCounter::release_unused_slots`], and
/// [`AttemptCounter::release_all`] calls never double-subtract or leak bytes.
struct AttemptCounter {
    held: AtomicU64,
    reserved_slots: AtomicU64,
}

impl AttemptCounter {
    fn new() -> Self {
        Self {
            held: AtomicU64::new(0),
            reserved_slots: AtomicU64::new(0),
        }
    }

    fn new_reserved(slots: u64, per_body: u64) -> Self {
        Self {
            held: AtomicU64::new(slots.saturating_mul(per_body)),
            reserved_slots: AtomicU64::new(slots),
        }
    }

    fn held(&self) -> u64 {
        self.held.load(Ordering::Acquire)
    }

    fn has_reserved_slot(&self) -> bool {
        self.reserved_slots.load(Ordering::Acquire) > 0
    }

    fn add_reserved_slot(&self, per_body: u64) {
        self.held.fetch_add(per_body, Ordering::AcqRel);
        self.reserved_slots.fetch_add(1, Ordering::AcqRel);
    }

    /// Lowers `reserved_slots` to `target` when currently higher, releasing
    /// the surplus slots' bytes from both this attempt and `run`.
    fn shrink_reserved_slots(&self, run: &Counter, target: u64, per_body: u64) -> (u64, u64, bool) {
        let mut cur = self.reserved_slots.load(Ordering::Acquire);
        let dropped = loop {
            if cur <= target {
                return (0, run.read(), false);
            }
            match self.reserved_slots.compare_exchange_weak(
                cur,
                target,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break cur - target,
                Err(observed) => cur = observed,
            }
        };
        self.release(run, dropped.saturating_mul(per_body))
    }

    fn take_reserved_slot(&self) -> bool {
        let mut cur = self.reserved_slots.load(Ordering::Acquire);
        loop {
            if cur == 0 {
                return false;
            }
            match self.reserved_slots.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => cur = observed,
            }
        }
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

    /// Releases any remaining reserved slots (for example, a cancelled loser in
    /// a tier race whose download never completed).
    fn release_unused_slots(&self, run: &Counter, per_body: u64) -> (u64, u64, bool) {
        let slots = self.reserved_slots.swap(0, Ordering::AcqRel);
        if slots == 0 {
            return (0, run.read(), false);
        }
        self.release(run, slots.saturating_mul(per_body))
    }

    /// Atomically drains every remaining byte held by this attempt and returns
    /// them to `run`.
    fn release_all(&self, run: &Counter) -> (u64, u64, bool) {
        self.reserved_slots.swap(0, Ordering::AcqRel);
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
    peak: MonotonicU64Gauge,
}

impl PendingMetrics {
    fn of(metrics: &Metrics) -> Self {
        let level = metrics.shared_level(&ANALYSIS_PENDING_BYTES);
        let peak = metrics.monotonic_u64_gauge(&ANALYSIS_PENDING_BYTES_PEAK);
        level.add(0);
        Self { level, peak }
    }

    fn added(&self, bytes: u64, new_peak: Option<u64>) {
        if bytes > 0 {
            self.level.add(i64::try_from(bytes).unwrap_or(i64::MAX));
        }
        if let Some(peak) = new_peak {
            self.peak.raise(peak);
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
    escalation_waiters: AtomicU64,
    escalation_wake: Notify,
    metrics: Option<PendingMetrics>,
    scope: BudgetScope,
    max_pending_bytes: Option<u64>,
    max_body_size: u64,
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
            .field("scope", &self.0.scope)
            .field("max_pending_bytes", &self.0.max_pending_bytes)
            .field("max_body_size", &self.0.max_body_size)
            .field("current", &self.read())
            .field("peak", &self.peak())
            .finish()
    }
}

impl PendingBytes {
    /// Creates a `waiting`-scope counter wired to `metrics` for one crawl Run.
    #[must_use]
    pub fn for_run(metrics: &Metrics) -> Self {
        Self::for_run_with(metrics, BudgetScope::Waiting, None, 0)
    }

    /// Creates a counter wired to `metrics` with the Run's analysis budget
    /// scope, byte budget, and `network.max_body_size`.
    #[must_use]
    pub fn for_run_with(
        metrics: &Metrics,
        scope: BudgetScope,
        max_pending_bytes: Option<u64>,
        max_body_size: u64,
    ) -> Self {
        Self(StdArc::new(Inner {
            counter: Counter::new(),
            wake: Notify::new(),
            escalation_waiters: AtomicU64::new(0),
            escalation_wake: Notify::new(),
            metrics: Some(PendingMetrics::of(metrics)),
            scope,
            max_pending_bytes,
            max_body_size,
        }))
    }

    /// Creates an untracked `waiting`-scope counter with no OpenTelemetry instruments.
    #[must_use]
    pub fn untracked() -> Self {
        Self::untracked_with(BudgetScope::Waiting, None, 0)
    }

    /// Creates an untracked counter with explicit scope, budget, and per-body limit
    /// (used in unit and model tests).
    #[must_use]
    pub fn untracked_with(
        scope: BudgetScope,
        max_pending_bytes: Option<u64>,
        max_body_size: u64,
    ) -> Self {
        Self(StdArc::new(Inner {
            counter: Counter::new(),
            wake: Notify::new(),
            escalation_waiters: AtomicU64::new(0),
            escalation_wake: Notify::new(),
            metrics: None,
            scope,
            max_pending_bytes,
            max_body_size,
        }))
    }

    /// The Run's budget scope (`waiting` or `all_bodies`).
    #[must_use]
    pub fn scope(&self) -> BudgetScope {
        self.0.scope
    }

    /// The Run's configured byte budget, if any.
    #[must_use]
    pub fn max_pending_bytes(&self) -> Option<u64> {
        self.0.max_pending_bytes
    }

    /// The Run's configured `network.max_body_size`.
    #[must_use]
    pub fn max_body_size(&self) -> u64 {
        self.0.max_body_size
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

    /// Creates one per-attempt byte ledger linked to this Run's counter with no
    /// upfront reservation (used under `waiting`).
    #[must_use]
    pub fn attempt(&self) -> AttemptBytes {
        AttemptBytes(StdArc::new(AttemptInner {
            run: self.clone(),
            counter: AttemptCounter::new(),
            scope: self.0.scope,
            max_body_size: self.0.max_body_size,
            keep_reservation: AtomicBool::new(false),
        }))
    }

    /// Atomically reserves `bodies * max_body_size` for one attempt when under
    /// `all_bodies`, returning `None` if adding those bytes would exceed
    /// `max_pending_bytes`. Under `waiting`, always returns an unreserved
    /// [`AttemptBytes`].
    ///
    /// When `keep_reservation` is `true` (sequential multi-tier plans such as a
    /// sample), the reserved `max_body_size` stays held across phases until the
    /// attempt ends so a later phase never exceeds the budget.
    #[must_use]
    pub fn try_reserve_attempt(&self, bodies: u64, keep_reservation: bool) -> Option<AttemptBytes> {
        if self.0.scope != BudgetScope::AllBodies {
            return Some(self.attempt());
        }
        let budget = self.0.max_pending_bytes?;
        let bytes = bodies.checked_mul(self.0.max_body_size)?;
        let (_, new_peak) = self.0.counter.try_add_within(bytes, budget)?;
        self.record_added(bytes, new_peak);
        Some(AttemptBytes(StdArc::new(AttemptInner {
            run: self.clone(),
            counter: AttemptCounter::new_reserved(bodies, self.0.max_body_size),
            scope: BudgetScope::AllBodies,
            max_body_size: self.0.max_body_size,
            keep_reservation: AtomicBool::new(keep_reservation),
        })))
    }

    /// Atomically reserves room for one hedge second copy (`max_body_size`) on
    /// this Run's counter under `all_bodies`, returning `None` when no room
    /// fits. Under `waiting`, always succeeds with a no-op guard.
    #[must_use]
    pub fn try_reserve_hedge(&self) -> Option<HedgeBytesGuard> {
        if self.0.scope != BudgetScope::AllBodies {
            return Some(HedgeBytesGuard {
                run: None,
                bytes: 0,
            });
        }
        let budget = self.0.max_pending_bytes?;
        let bytes = self.0.max_body_size;
        let (_, new_peak) = self.0.counter.try_add_within(bytes, budget)?;
        self.record_added(bytes, new_peak);
        Some(HedgeBytesGuard {
            run: Some(self.clone()),
            bytes,
        })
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
        if self.0.escalation_waiters.load(Ordering::SeqCst) > 0 {
            self.0.escalation_wake.notify_waiters();
        }
    }
}

struct AttemptInner {
    run: PendingBytes,
    counter: AttemptCounter,
    scope: BudgetScope,
    max_body_size: u64,
    keep_reservation: AtomicBool,
}

impl Drop for AttemptInner {
    fn drop(&mut self) {
        let (released, _, wake) = self.counter.release_all(&self.run.0.counter);
        if released > 0 {
            self.run.record_subtracted(released, wake);
        }
    }
}

/// Per-attempt byte ledger owned by [`AttemptPages`](crate::AttemptPages) and
/// shared via [`HandOver`](crate::HandOver).
#[derive(Clone)]
pub struct AttemptBytes(StdArc<AttemptInner>);

impl Default for AttemptBytes {
    fn default() -> Self {
        PendingBytes::untracked().attempt()
    }
}

impl fmt::Debug for AttemptBytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AttemptBytes")
            .field("scope", &self.0.scope)
            .field("held", &self.held())
            .field("run_current", &self.0.run.read())
            .finish()
    }
}

struct EscalationWaiterGuard<'a>(&'a PendingBytes);

impl Drop for EscalationWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.0.escalation_waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AttemptBytes {
    /// Bytes currently held by this attempt.
    #[must_use]
    pub fn held(&self) -> u64 {
        self.0.counter.held()
    }

    /// Charges `bytes` to this attempt and its Run, returning a guard whose
    /// `Drop` releases those exact bytes.
    #[must_use = "the charged bytes are released when this guard drops"]
    pub fn hold(&self, bytes: u64) -> PendingBytesGuard {
        if bytes > 0 {
            let (_, new_peak) = self.0.counter.charge(&self.0.run.0.counter, bytes);
            self.0.run.record_added(bytes, new_peak);
        }
        PendingBytesGuard {
            attempt: Some(self.clone()),
            bytes,
        }
    }

    /// Adjusts a pre-reserved attempt's slot count downward to match the
    /// chosen plan (`bodies <= reserved_slots`) and records whether sequential
    /// phases keep the reservation held. Releases any surplus slots at once.
    pub fn fit_plan(&self, bodies: u64, keep_reservation: bool) {
        if self.0.scope != BudgetScope::AllBodies {
            return;
        }
        self.0
            .keep_reservation
            .store(keep_reservation, Ordering::Release);
        let (released, _, wake) = self.0.counter.shrink_reserved_slots(
            &self.0.run.0.counter,
            bodies,
            self.0.max_body_size,
        );
        if released > 0 {
            self.0.run.record_subtracted(released, wake);
        }
    }

    /// Charges `actual_len` before intermediate hop analysis under `waiting`
    /// only. Under `all_bodies`, returns `None` because the attempt already
    /// holds `max_body_size` reserved across redirect/refresh hops until the
    /// chain ends.
    #[must_use = "the charged bytes are released when this guard drops"]
    pub fn body_waiting(&self, actual_len: u64) -> Option<PendingBytesGuard> {
        if self.0.scope == BudgetScope::Waiting {
            Some(self.hold(actual_len))
        } else {
            None
        }
    }

    /// Records that one body of `actual_len` bytes completed downloading.
    ///
    /// Under `waiting`, adds `actual_len` and returns a guard that subtracts it
    /// on drop. Under `all_bodies`, replaces one `max_body_size` reservation
    /// with `actual_len.min(max_body_size)` (releasing the difference), keeps
    /// the full `max_body_size` reservation when `keep_reservation` is set, or
    /// returns an empty guard if the slot was already released (for example, a
    /// cancelled tier-race loser).
    #[must_use = "the charged bytes are released when this guard drops"]
    pub fn body_fetched(&self, actual_len: u64) -> PendingBytesGuard {
        if self.0.scope != BudgetScope::AllBodies {
            return self.hold(actual_len);
        }
        if self.0.keep_reservation.load(Ordering::Acquire) {
            return PendingBytesGuard::empty();
        }
        if self.0.counter.take_reserved_slot() {
            let settled = actual_len.min(self.0.max_body_size);
            let freed = self.0.max_body_size - settled;
            if freed > 0 {
                let (released, _, wake) = self.0.counter.release(&self.0.run.0.counter, freed);
                if released > 0 {
                    self.0.run.record_subtracted(released, wake);
                }
            }
            return PendingBytesGuard {
                attempt: Some(self.clone()),
                bytes: settled,
            };
        }
        PendingBytesGuard::empty()
    }

    /// Ensures this attempt holds at least one reserved `max_body_size` slot
    /// before fetching an escalated browser document under `all_bodies`,
    /// waiting until room opens on the Run's [`PendingBytes`] counter if
    /// needed. Under `waiting` (or when a slot or multi-phase reservation is
    /// already held), returns immediately.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future unregisters the waiter count cleanly and holds no
    /// extra bytes.
    pub async fn reserve_slot(&self) {
        if self.0.scope != BudgetScope::AllBodies
            || self.0.keep_reservation.load(Ordering::Acquire)
            || self.0.counter.has_reserved_slot()
        {
            return;
        }
        let Some(budget) = self.0.run.0.max_pending_bytes else {
            return;
        };
        self.0
            .run
            .0
            .escalation_waiters
            .fetch_add(1, Ordering::SeqCst);
        let _guard = EscalationWaiterGuard(&self.0.run);
        loop {
            let notified = self.0.run.0.escalation_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.0.counter.has_reserved_slot() {
                return;
            }
            let bytes = self.0.max_body_size;
            if let Some((_, new_peak)) = self.0.run.0.counter.try_add_within(bytes, budget) {
                self.0.counter.add_reserved_slot(bytes);
                self.0.run.record_added(bytes, new_peak);
                return;
            }
            notified.await;
        }
    }

    /// Releases any reserved body slots whose download never completed (for
    /// example, the cancelled loser of a tier race).
    pub fn release_unused_reservation(&self) {
        if self.0.scope != BudgetScope::AllBodies || self.0.keep_reservation.load(Ordering::Acquire)
        {
            return;
        }
        let (released, _, wake) = self
            .0
            .counter
            .release_unused_slots(&self.0.run.0.counter, self.0.max_body_size);
        if released > 0 {
            self.0.run.record_subtracted(released, wake);
        }
    }

    /// Releases up to `bytes` from this attempt and its Run.
    pub fn release(&self, bytes: u64) {
        let (released, _, wake) = self.0.counter.release(&self.0.run.0.counter, bytes);
        if released > 0 {
            self.0.run.record_subtracted(released, wake);
        }
    }

    /// Releases every remaining byte held by this attempt (called on
    /// [`AttemptPages`](crate::AttemptPages) drop without taking any lock).
    pub fn release_all(&self) {
        let (released, _, wake) = self.0.counter.release_all(&self.0.run.0.counter);
        if released > 0 {
            self.0.run.record_subtracted(released, wake);
        }
    }
}

/// RAII guard for one body's pending bytes charged to an attempt.
#[derive(Debug)]
#[must_use = "the charged bytes are released when this guard drops"]
pub struct PendingBytesGuard {
    attempt: Option<AttemptBytes>,
    bytes: u64,
}

impl PendingBytesGuard {
    /// A zero-byte no-op guard.
    pub const fn empty() -> Self {
        Self {
            attempt: None,
            bytes: 0,
        }
    }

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
            if let Some(attempt) = self.attempt.take() {
                attempt.release(bytes);
            }
        }
    }
}

/// RAII guard for one hedge second copy's reserved body bytes under
/// `all_bodies` (spec #2194; #3249).
#[derive(Debug)]
#[must_use = "the reserved hedge bytes are released when this guard drops"]
pub struct HedgeBytesGuard {
    run: Option<PendingBytes>,
    bytes: u64,
}

impl Drop for HedgeBytesGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let bytes = std::mem::replace(&mut self.bytes, 0);
            if let Some(run) = self.run.take() {
                let (_, wake) = run.0.counter.sub(bytes);
                run.record_subtracted(bytes, wake);
            }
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

        attempt.release_all();
        assert_eq!(run.read(), 0);
        assert_eq!(attempt.held(), 0);

        drop(g2);
        assert_eq!(run.read(), 0);
        assert_eq!(run.peak(), 3_072);
    }

    #[test]
    fn all_bodies_reserves_settles_and_returns_on_drop() {
        let run = PendingBytes::untracked_with(BudgetScope::AllBodies, Some(4_096), 1_024);

        let a1 = run
            .try_reserve_attempt(1, false)
            .expect("1st body fits in 4 KiB");
        let a2 = run
            .try_reserve_attempt(2, false)
            .expect("2-body race fits in remaining 3 KiB");
        assert_eq!(run.read(), 3_072);

        // 2 more bodies do not fit in 4 KiB (3 KiB + 2 KiB > 4 KiB).
        assert!(run.try_reserve_attempt(2, false).is_none());

        // Hedge takes the last 1 KiB.
        let hedge = run.try_reserve_hedge().expect("hedge fits in last 1 KiB");
        assert_eq!(run.read(), 4_096);
        assert!(run.try_reserve_attempt(1, false).is_none());
        assert!(run.try_reserve_hedge().is_none());

        // Settling a1's completed download of 256 B frees 768 B.
        let g1 = a1.body_fetched(256);
        assert_eq!(run.read(), 3_328);
        assert_eq!(a1.held(), 256);

        // Dropping the hedge returns 1 KiB immediately.
        drop(hedge);
        assert_eq!(run.read(), 2_304);

        // Dropping a2 without settling (failed/cancelled) returns both slots.
        drop(a2);
        assert_eq!(run.read(), 256);

        // Dropping g1 and a1 returns everything to 0.
        drop(g1);
        drop(a1);
        assert_eq!(run.read(), 0);
        assert_eq!(run.peak(), 4_096);
    }

    #[test]
    fn budget_scope_parse_matches_declared_values_only() {
        assert_eq!(BudgetScope::parse("waiting"), Some(BudgetScope::Waiting));
        assert_eq!(
            BudgetScope::parse("all_bodies"),
            Some(BudgetScope::AllBodies)
        );
        assert_eq!(BudgetScope::parse("other"), None);
    }

    #[test]
    fn all_bodies_fit_plan_and_cancelled_race_loser_never_exceed_budget() {
        let run = PendingBytes::untracked_with(BudgetScope::AllBodies, Some(2_048), 1_024);

        // Pre-reserve 2 slots (for tier_race) and shrink to 1 slot when plan chooses single body.
        let a1 = run.try_reserve_attempt(2, false).expect("2 slots fit");
        assert_eq!(run.read(), 2_048);
        a1.fit_plan(1, false);
        assert_eq!(run.read(), 1_024);

        // Remaining 1 slot fits a second attempt.
        let a2 = run.try_reserve_attempt(1, false).expect("1 slot fits");
        assert_eq!(run.read(), 2_048);

        // Releasing unused reservation on a1 followed by a late body_fetched
        // (e.g. cancelled race loser) must NOT charge past budget.
        a1.release_unused_reservation();
        assert_eq!(run.read(), 1_024);
        let late = a1.body_fetched(1_024);
        assert_eq!(late.bytes(), 0);
        assert_eq!(run.read(), 1_024);

        // Even an oversized body_fetched on a valid slot never charges past max_body_size.
        let g2 = a2.body_fetched(4_096);
        assert_eq!(g2.bytes(), 1_024);
        assert_eq!(run.read(), 1_024);
        assert!(run.peak() <= 2_048);

        drop((g2, late, a2, a1));
        assert_eq!(run.read(), 0);
    }

    #[test]
    fn all_bodies_reserve_slot_waits_until_room_opens_for_escalation() {
        use std::task::{Context, Poll};

        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let run = PendingBytes::untracked_with(BudgetScope::AllBodies, Some(1_024), 1_024);
            let a1 = run.try_reserve_attempt(1, false).expect("1 slot fits");
            // HTTP body settled and dropped, then another attempt grabbed the budget.
            let g1 = a1.body_fetched(512);
            drop(g1);
            assert_eq!(run.read(), 0);
            let a2 = run.try_reserve_attempt(1, false).expect("a2 fills budget");
            assert_eq!(run.read(), 1_024);

            // Escalating a1 must wait while budget is full, then reserve once a2 drops.
            {
                let fut = a1.reserve_slot();
                tokio::pin!(fut);
                let waker = std::task::Waker::noop();
                let mut cx = Context::from_waker(waker);
                assert!(
                    matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
                    "must wait while budget is full"
                );

                drop(a2);
                fut.await;
            }
            assert_eq!(run.read(), 1_024);
            assert!(run.peak() <= 1_024);

            let g_esc = a1.body_fetched(256);
            assert_eq!(run.read(), 256);
            drop((g_esc, a1));
            assert_eq!(run.read(), 0);
        });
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

    /// Under `all_bodies`, a concurrent actor Lease reservation and a hedge
    /// reservation competing for the same remaining room can never both
    /// succeed and exceed `limit`, and releasing returns `current` to 0.
    #[test]
    fn concurrent_try_reserve_never_exceeds_limit() {
        loom::model(|| {
            let run = Arc::new(Counter::new());
            let limit = 1_000;

            let r1 = Arc::clone(&run);
            let r2 = Arc::clone(&run);

            let t1 = thread::spawn(move || {
                let ok = r1.try_add_within(600, limit).is_some();
                if ok {
                    r1.sub(600);
                }
                ok
            });
            let t2 = thread::spawn(move || {
                let ok = r2.try_add_within(600, limit).is_some();
                if ok {
                    r2.sub(600);
                }
                ok
            });

            let _ = t1.join().unwrap();
            let _ = t2.join().unwrap();
            assert_eq!(run.read(), 0);
            assert!(
                run.peak() <= limit,
                "concurrent try_add_within exceeded limit: peak={} > limit={limit}",
                run.peak()
            );
        });
    }
}
