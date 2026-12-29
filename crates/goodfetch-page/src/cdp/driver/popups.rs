//! The popups a browser's pages open (ADR 0085; pitfall B15): per-context
//! handler registration, own-attach tracking, and attach classification so
//! every new page target is either handed to its Session before its first
//! request leaves, left alone when the engine attached it itself, or let run
//! and detached when no Session owns it (ADR 0056, ADR 0089).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::generated::{browser, target};
use goodfetch_engine::clock::Clock;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::cdp::TargetId;
use crate::sync::{Mutex, MutexGuard};

/// The target type of a page.
pub(super) const PAGE: &str = "page";

/// Unique identifier of a [`super::SessionDriver`] within this process,
/// allowing multiple Sessions that share a browser's default context
/// (`SessionSource::RunningBrowser`) to register and remove their own popup
/// handlers independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SessionKey(pub(super) u64);

/// How a newly attached page target should be handled by the browser driver.
pub(super) enum AttachDisposition<H> {
    /// Attached by the engine itself (not waiting for debugger): keep the
    /// session untouched.
    OwnTarget,
    /// Not owned by any followed Session: let it run and detach.
    LetGo,
    /// A tab created by a Lent page whose loan is already ending or ended:
    /// close it immediately without adopting or letting it run (ADR 0089).
    CloseRejected,
    /// A popup opened by a page in a followed browser context, with every
    /// live Session handler currently following that context.
    Popup {
        opener: TargetId,
        handlers: Vec<H>,
        context: browser::BrowserContextID,
    },
    /// A tab created by an attached library on a Lent page (`Target.createTarget`
    /// correlated by exact `targetId`, ADR 0089).
    LentTab {
        opener: TargetId,
        handler: H,
        context: browser::BrowserContextID,
        adopted: oneshot::Sender<Option<TargetSession>>,
        adoption: LentAdoptionGuard<H>,
    },
}

/// Each browser context's handlers of its popups, and the page targets the
/// engine attaches to itself.
pub(super) struct Popups<H> {
    contexts: Mutex<BTreeMap<browser::BrowserContextID, BTreeMap<SessionKey, H>>>,
    own: Arc<Mutex<Own>>,
    /// Per-target correlation state for library-initiated `Target.createTarget`
    /// calls on active Lent pages (ADR 0056, ADR 0089).
    lent: Arc<LentState<H>>,
}

impl<H> Default for Popups<H> {
    fn default() -> Self {
        Self {
            contexts: Mutex::new(BTreeMap::new()),
            own: Arc::new(Mutex::new(Own::default())),
            lent: Arc::new(LentState::new()),
        }
    }
}

struct LentState<H> {
    inner: Mutex<LentInner<H>>,
    /// Monotonic generation bumped whenever an in-flight lent creation,
    /// adoption, or teardown transitions, waking parked attach classifiers and
    /// teardown waiters with no missed wakeups.
    changed: watch::Sender<u64>,
}

impl<H> LentState<H> {
    fn new() -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            inner: Mutex::new(LentInner {
                next_lend_id: 0,
                in_flight_creates: BTreeMap::new(),
                loans: BTreeMap::new(),
                targets: BTreeMap::new(),
            }),
            changed,
        }
    }

    fn notify(&self) {
        self.changed
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }
}

struct LentLoan {
    ended: bool,
    ended_token: CancellationToken,
    guard_live: bool,
    in_flight_creates: usize,
    in_flight_adoptions: usize,
    created_targets: BTreeSet<target::TargetID>,
}

struct LentInner<H> {
    next_lend_id: u64,
    /// Per-context count of in-flight `lending.rs` `Target.createTarget` RPCs
    /// whose returned `targetId` is not yet known.
    in_flight_creates: BTreeMap<browser::BrowserContextID, usize>,
    /// Per-loan lifecycle, in-flight counters, and monotonically recorded
    /// created targets, retained until `!guard_live && in_flight_creates == 0
    /// && in_flight_adoptions == 0`.
    loans: BTreeMap<u64, LentLoan>,
    /// Confirmed `targetId`s created by active Lent pages, claimed once by
    /// `resolve_attach` when active or converted to [`LentTargetAction::Reject`]
    /// on teardown until the loan drains.
    targets: BTreeMap<target::TargetID, LentTarget<H>>,
}

struct LentTarget<H> {
    lend_id: u64,
    context: browser::BrowserContextID,
    action: LentTargetAction<H>,
}

enum LentTargetAction<H> {
    Adopt {
        opener: TargetId,
        handler: Option<H>,
        adopted: oneshot::Sender<Option<TargetSession>>,
        ended_token: CancellationToken,
    },
    Reject,
}

/// Guards one in-flight `handle_popup_attach` adoption for a Lent page tab so
/// lend teardown can cancel it and wait until it exits before closing created
/// targets and evicting session pages (ADR 0089).
pub(super) struct LentAdoptionGuard<H> {
    lent: Arc<LentState<H>>,
    lend_id: u64,
    ended_token: CancellationToken,
}

impl<H> LentAdoptionGuard<H> {
    /// Resolves when the owning loan enters teardown.
    pub(super) async fn cancelled(&self) {
        self.ended_token.cancelled().await;
    }

    /// Whether the owning loan has entered teardown.
    pub(super) fn is_ended(&self) -> bool {
        self.ended_token.is_cancelled()
    }
}

impl<H> Drop for LentAdoptionGuard<H> {
    fn drop(&mut self) {
        if let Some(mut inner) = self.lent.inner.lock_on_drop() {
            if let Some(loan) = inner.loans.get_mut(&self.lend_id) {
                loan.in_flight_adoptions = loan.in_flight_adoptions.saturating_sub(1);
            }
            gc_loan(&mut inner, self.lend_id);
        }
        self.lent.notify();
    }
}

/// Scopes per-target correlation for one active Lent page connection, records
/// every created `targetId` monotonically, fences in-flight adoptions on
/// teardown, and cleans up entries once the loan drains.
pub(crate) struct LentTargetsGuard<H> {
    lent: Arc<LentState<H>>,
    lend_id: u64,
    context: browser::BrowserContextID,
    opener: TargetId,
    handler: Option<H>,
}

impl<H: Clone> LentTargetsGuard<H> {
    /// Marks a library-initiated `Target.createTarget` as in flight until
    /// [`LentCreateGuard::finish`] records the returned `targetId` or the guard
    /// drops on error/cancellation. Returns an owned `'static` guard so the
    /// in-flight RPC can live across cancellation in `serve_connection`.
    pub(super) fn begin_create(&self) -> LentCreateGuard<H> {
        {
            let mut inner = lock(&self.lent.inner);
            *inner
                .in_flight_creates
                .entry(self.context.clone())
                .or_default() += 1;
            if let Some(loan) = inner.loans.get_mut(&self.lend_id) {
                loan.in_flight_creates += 1;
            }
        }
        LentCreateGuard {
            lent: Arc::clone(&self.lent),
            lend_id: self.lend_id,
            context: self.context.clone(),
            opener: self.opener.clone(),
            handler: self.handler.clone(),
            active: true,
        }
    }
}

impl<H> LentTargetsGuard<H> {
    /// Marks this loan as ending, cancels any in-flight adoption for this loan,
    /// and converts unclaimed targets to [`LentTargetAction::Reject`] so late
    /// browser auto-attaches are closed rather than adopted or let go.
    pub(crate) fn begin_teardown(&self) {
        {
            let mut inner = lock(&self.lent.inner);
            mark_loan_ended(&mut inner, self.lend_id);
        }
        self.lent.notify();
    }

    /// Waits until every in-flight `handle_popup_attach` adoption for this loan
    /// has exited, bounded by `timeout` on `clock` and `browser_closing`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no state; in-flight adoptions continue to
    /// decrement as their tasks finish.
    pub(crate) async fn wait_for_in_flight_adoptions(
        &self,
        clock: &Clock,
        timeout: Duration,
        browser_closing: &CancellationToken,
    ) {
        let mut rx = self.lent.changed.subscribe();
        let deadline = clock.now() + timeout;
        loop {
            let _ = *rx.borrow_and_update();
            let in_flight = lock(&self.lent.inner)
                .loans
                .get(&self.lend_id)
                .map_or(0, |loan| loan.in_flight_adoptions);
            if in_flight == 0 {
                return;
            }
            tokio::select! {
                biased;
                () = browser_closing.cancelled() => return,
                () = clock.sleep_until(deadline) => {
                    tracing::warn!(
                        lend_id = self.lend_id,
                        in_flight,
                        "timed out waiting for in-flight lent target adoptions to drain"
                    );
                    return;
                }
                changed = rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// Snapshot of every `targetId` created via `Target.createTarget` during
    /// this loan (monotonic — entries remain recorded after adoption).
    pub(crate) fn created_target_ids(&self) -> BTreeSet<String> {
        lock(&self.lent.inner)
            .loans
            .get(&self.lend_id)
            .map(|loan| loan.created_targets.clone())
            .unwrap_or_default()
    }
}

impl<H> Drop for LentTargetsGuard<H> {
    fn drop(&mut self) {
        if let Some(mut inner) = self.lent.inner.lock_on_drop() {
            mark_loan_ended(&mut inner, self.lend_id);
            if let Some(loan) = inner.loans.get_mut(&self.lend_id) {
                loan.guard_live = false;
            }
            gc_loan(&mut inner, self.lend_id);
        }
        self.lent.notify();
    }
}

/// Owned `'static` guard for one in-flight library-initiated
/// `Target.createTarget` RPC so browser auto-attaches arriving before the
/// JSON-RPC reply wait until the exact `targetId` is known, and concurrent tabs
/// opened by other owners are released.
pub(super) struct LentCreateGuard<H> {
    lent: Arc<LentState<H>>,
    lend_id: u64,
    context: browser::BrowserContextID,
    opener: TargetId,
    handler: Option<H>,
    active: bool,
}

impl<H: Clone> LentCreateGuard<H> {
    /// Atomically records `target_id` (if creation succeeded) in
    /// `LentLoan.created_targets`, inserts an `Adopt` or `Reject` entry,
    /// decrements the in-flight create counts, and wakes parked attach
    /// classifiers. Returns a oneshot receiver notified once
    /// `handle_popup_attach` finishes adopting `target_id`, or `None` when the
    /// loan has already entered teardown or creation failed.
    pub(super) fn finish(
        mut self,
        target_id: Option<target::TargetID>,
    ) -> Option<oneshot::Receiver<Option<TargetSession>>> {
        if !self.active {
            return None;
        }
        self.active = false;
        let adopted_rx = {
            let mut inner = lock(&self.lent.inner);
            let ended_info = inner.loans.get_mut(&self.lend_id).map(|loan| {
                if let Some(tid) = &target_id {
                    loan.created_targets.insert(tid.clone());
                }
                loan.in_flight_creates = loan.in_flight_creates.saturating_sub(1);
                (loan.ended, loan.ended_token.clone())
            });
            let rx = if let Some(target_id) = target_id {
                if let Some((false, ended_token)) = ended_info {
                    let (adopted, rx) = oneshot::channel();
                    inner.targets.insert(
                        target_id,
                        LentTarget {
                            lend_id: self.lend_id,
                            context: self.context.clone(),
                            action: LentTargetAction::Adopt {
                                opener: self.opener.clone(),
                                handler: self.handler.clone(),
                                adopted,
                                ended_token,
                            },
                        },
                    );
                    Some(rx)
                } else {
                    inner.targets.insert(
                        target_id,
                        LentTarget {
                            lend_id: self.lend_id,
                            context: self.context.clone(),
                            action: LentTargetAction::Reject,
                        },
                    );
                    None
                }
            } else {
                None
            };
            decrement_in_flight(&mut inner, &self.context);
            gc_loan(&mut inner, self.lend_id);
            rx
        };
        self.lent.notify();
        adopted_rx
    }
}

impl<H> Drop for LentCreateGuard<H> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(mut inner) = self.lent.inner.lock_on_drop() {
            if let Some(loan) = inner.loans.get_mut(&self.lend_id) {
                loan.in_flight_creates = loan.in_flight_creates.saturating_sub(1);
            }
            decrement_in_flight(&mut inner, &self.context);
            gc_loan(&mut inner, self.lend_id);
        }
        self.lent.notify();
    }
}

fn mark_loan_ended<H>(inner: &mut LentInner<H>, lend_id: u64) {
    if let Some(loan) = inner.loans.get_mut(&lend_id) {
        loan.ended = true;
        loan.ended_token.cancel();
    }
    for entry in inner.targets.values_mut() {
        if entry.lend_id == lend_id {
            entry.action = LentTargetAction::Reject;
        }
    }
}

fn gc_loan<H>(inner: &mut LentInner<H>, lend_id: u64) {
    let should_remove = inner.loans.get(&lend_id).is_some_and(|loan| {
        !loan.guard_live && loan.in_flight_creates == 0 && loan.in_flight_adoptions == 0
    });
    if should_remove {
        inner.loans.remove(&lend_id);
        inner.targets.retain(|_, entry| entry.lend_id != lend_id);
    }
}

fn decrement_in_flight<H>(inner: &mut LentInner<H>, context: &browser::BrowserContextID) {
    if let Some(count) = inner.in_flight_creates.get_mut(context) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            inner.in_flight_creates.remove(context);
        }
    }
}

enum ClaimedLentTarget<H> {
    Adopt {
        opener: TargetId,
        handler: Option<H>,
        adopted: oneshot::Sender<Option<TargetSession>>,
        adoption: LentAdoptionGuard<H>,
    },
    Reject,
}

fn claim_lent_target<H>(
    lent: &Arc<LentState<H>>,
    inner: &mut LentInner<H>,
    target_id: &target::TargetID,
    context: &browser::BrowserContextID,
) -> Option<ClaimedLentTarget<H>> {
    let matches_context = inner
        .targets
        .get(target_id)
        .is_some_and(|entry| entry.context == *context);
    if !matches_context {
        return None;
    }
    let lend_id = inner.targets.get(target_id)?.lend_id;
    let loan_ended = inner.loans.get(&lend_id).is_none_or(|loan| loan.ended);
    let is_reject = matches!(
        inner.targets.get(target_id).map(|e| &e.action),
        Some(LentTargetAction::Reject)
    );
    if is_reject || loan_ended {
        if let Some(entry) = inner.targets.get_mut(target_id) {
            // Convert any unclaimed `Adopt` to `Reject` (dropping its
            // `oneshot::Sender`) and keep the tombstone until `gc_loan`.
            entry.action = LentTargetAction::Reject;
        }
        return Some(ClaimedLentTarget::Reject);
    }
    let entry = inner.targets.remove(target_id)?;
    let LentTargetAction::Adopt {
        opener,
        handler,
        adopted,
        ended_token,
    } = entry.action
    else {
        return Some(ClaimedLentTarget::Reject);
    };
    if let Some(loan) = inner.loans.get_mut(&entry.lend_id) {
        loan.in_flight_adoptions += 1;
    }
    Some(ClaimedLentTarget::Adopt {
        opener,
        handler,
        adopted,
        adoption: LentAdoptionGuard {
            lent: Arc::clone(lent),
            lend_id: entry.lend_id,
            ended_token,
        },
    })
}

/// The page targets the engine is attaching to itself, and the sessions it
/// attached so, which the browser also reports as attached: the engine
/// drives such a page through that session, so none is let go of.
#[derive(Default)]
struct Own {
    /// By target, how many attaches are on their way.
    attaching: BTreeMap<target::TargetID, usize>,
    sessions: BTreeSet<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

impl<H> Popups<H> {
    /// Registers `handler` for `session` in `context`. Multiple Sessions that
    /// share a browser's default context (`SessionSource::RunningBrowser`) each
    /// keep their own entry until [`Self::forget_session`] removes it on close.
    pub(super) fn follow(
        &self,
        context: &browser::BrowserContextID,
        session: SessionKey,
        handler: H,
    ) {
        lock(&self.contexts)
            .entry(context.clone())
            .or_default()
            .insert(session, handler);
    }

    /// Removes the popup handler registered for `session` in `context` when
    /// that Session closes so subsequent Sessions reusing a shared browser
    /// context never route through a closed handler.
    pub(super) fn forget_session(&self, context: &browser::BrowserContextID, session: SessionKey) {
        let mut contexts = lock(&self.contexts);
        if let Some(handlers) = contexts.get_mut(context) {
            handlers.remove(&session);
            if handlers.is_empty() {
                contexts.remove(context);
            }
        }
    }

    /// Begins tracking an engine-initiated attach to `target_id`.
    pub(super) fn begin_attaching(&self, target_id: &target::TargetID) -> OwnAttachingGuard<'_> {
        OwnAttachingGuard::begin(&self.own, target_id)
    }

    /// Owned `'static` variant of [`Self::begin_attaching`] for in-flight lent
    /// attaches owned across cancellation in `serve_connection`.
    pub(super) fn begin_attaching_owned(
        &self,
        target_id: &target::TargetID,
    ) -> OwnedAttachingGuard {
        OwnedAttachingGuard::begin(Arc::clone(&self.own), target_id)
    }

    /// Whether the engine attached `session` to `target` itself, or is
    /// attaching to `target`.
    fn owns(&self, target: &target::TargetID, session: &TargetSession) -> bool {
        let own = lock(&self.own);
        own.attaching.contains_key(target) || own.sessions.contains(&session.0)
    }

    /// Forgets `session`, which the browser detached.
    pub(super) fn forget(&self, session: &TargetSession) {
        lock(&self.own).sessions.remove(&session.0);
    }

    /// As [`Self::forget`], for `Drop` clean-up that must not double-panic
    /// while unwinding.
    pub(super) fn forget_on_drop(&self, session: &TargetSession) {
        if let Some(mut own) = self.own.lock_on_drop() {
            own.sessions.remove(&session.0);
        }
    }

    /// How many in-flight own attaches are tracked across all targets.
    #[cfg(test)]
    pub(super) fn attaching_count(&self) -> usize {
        lock(&self.own).attaching.values().sum()
    }

    /// Opens a per-loan correlation scope for library-initiated
    /// `Target.createTarget` calls in `context` on behalf of `opener`, routing
    /// created targets directly to the lending page's own `handler`.
    pub(super) fn begin_lent(
        &self,
        context: &browser::BrowserContextID,
        opener: TargetId,
        handler: Option<H>,
    ) -> LentTargetsGuard<H> {
        let lend_id = {
            let mut inner = lock(&self.lent.inner);
            inner.next_lend_id = inner.next_lend_id.wrapping_add(1);
            let id = inner.next_lend_id;
            inner.loans.insert(
                id,
                LentLoan {
                    ended: false,
                    ended_token: CancellationToken::new(),
                    guard_live: true,
                    in_flight_creates: 0,
                    in_flight_adoptions: 0,
                    created_targets: BTreeSet::new(),
                },
            );
            id
        };
        LentTargetsGuard {
            lent: Arc::clone(&self.lent),
            lend_id,
            context: context.clone(),
            opener,
            handler,
        }
    }
}

impl<H: Clone> Popups<H> {
    /// All registered live popup handlers for `context`.
    fn handlers_of(&self, context: &browser::BrowserContextID) -> Vec<H> {
        lock(&self.contexts)
            .get(context)
            .map(|handlers| handlers.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Fallback handler for `context` when a `LentTargetsGuard` carried none.
    fn fallback_handler(&self, context: &browser::BrowserContextID) -> Option<H> {
        lock(&self.contexts)
            .get(context)
            .and_then(|handlers| handlers.values().next().cloned())
    }

    /// Classifies a newly attached page target according to whether the engine
    /// attached it, whether a followed Session owns its opener, or whether its
    /// exact `targetId` was created by a Lent page's `Target.createTarget`.
    pub(super) async fn resolve_attach(
        &self,
        info: &target::TargetInfo,
        session: &TargetSession,
        waiting: bool,
    ) -> AttachDisposition<H> {
        if !waiting && self.owns(&info.target_id, session) {
            return AttachDisposition::OwnTarget;
        }
        let Some(context) = info.browser_context_id.as_ref() else {
            return AttachDisposition::LetGo;
        };
        if let Some(opener) = info.opener_id.as_ref() {
            let handlers = self.handlers_of(context);
            if handlers.is_empty() {
                return AttachDisposition::LetGo;
            }
            return AttachDisposition::Popup {
                opener: TargetId(opener.clone()),
                handlers,
                context: context.clone(),
            };
        }
        self.resolve_lent_attach(&info.target_id, context).await
    }

    async fn resolve_lent_attach(
        &self,
        target_id: &target::TargetID,
        context: &browser::BrowserContextID,
    ) -> AttachDisposition<H> {
        let mut rx = self.lent.changed.subscribe();
        loop {
            let _ = *rx.borrow_and_update();
            let claimed = {
                let mut inner = lock(&self.lent.inner);
                if let Some(entry) = claim_lent_target(&self.lent, &mut inner, target_id, context) {
                    Ok(entry)
                } else {
                    Err(inner.in_flight_creates.get(context).copied().unwrap_or(0) > 0)
                }
            };
            match claimed {
                Ok(ClaimedLentTarget::Reject) => return AttachDisposition::CloseRejected,
                Ok(ClaimedLentTarget::Adopt {
                    opener,
                    handler,
                    adopted,
                    adoption,
                }) => {
                    let Some(handler) = handler.or_else(|| self.fallback_handler(context)) else {
                        return AttachDisposition::LetGo;
                    };
                    return AttachDisposition::LentTab {
                        opener,
                        handler,
                        context: context.clone(),
                        adopted,
                        adoption,
                    };
                }
                Err(true) => {
                    if rx.changed().await.is_err() {
                        return AttachDisposition::LetGo;
                    }
                }
                Err(false) => return AttachDisposition::LetGo,
            }
        }
    }
}

/// Decrements `own.attaching` for `target_id` if an attach is dropped before
/// completing, so cancelled attaches never leak entries.
pub(super) struct OwnAttachingGuard<'a> {
    own: &'a Mutex<Own>,
    target_id: Option<target::TargetID>,
}

impl<'a> OwnAttachingGuard<'a> {
    fn begin(own: &'a Mutex<Own>, target_id: &target::TargetID) -> Self {
        record_attaching(own, target_id);
        Self {
            own,
            target_id: Some(target_id.clone()),
        }
    }

    pub(super) fn finish(mut self, session_id: Option<&str>) {
        finish_attaching(self.own, &mut self.target_id, session_id);
    }
}

impl Drop for OwnAttachingGuard<'_> {
    fn drop(&mut self) {
        drop_attaching(self.own, &mut self.target_id);
    }
}

/// Owned `'static` counterpart to [`OwnAttachingGuard`] used by
/// `PendingLentAttach` so `serve_connection` can hold an in-flight attach
/// across cancellation and reap its `sessionId` during teardown.
pub(super) struct OwnedAttachingGuard {
    own: Arc<Mutex<Own>>,
    target_id: Option<target::TargetID>,
}

impl OwnedAttachingGuard {
    fn begin(own: Arc<Mutex<Own>>, target_id: &target::TargetID) -> Self {
        record_attaching(&own, target_id);
        Self {
            own,
            target_id: Some(target_id.clone()),
        }
    }

    pub(super) fn finish(mut self, session_id: Option<&str>) {
        finish_attaching(&self.own, &mut self.target_id, session_id);
    }
}

impl Drop for OwnedAttachingGuard {
    fn drop(&mut self) {
        drop_attaching(&self.own, &mut self.target_id);
    }
}

fn record_attaching(own: &Mutex<Own>, target_id: &target::TargetID) {
    *lock(own).attaching.entry(target_id.clone()).or_default() += 1;
}

fn finish_attaching(
    own: &Mutex<Own>,
    target_id: &mut Option<target::TargetID>,
    session_id: Option<&str>,
) {
    let Some(target_id) = target_id.take() else {
        return;
    };
    let mut own = lock(own);
    if let Some(session_id) = session_id {
        own.sessions.insert(session_id.to_owned());
    }
    decrement_attaching(&mut own, &target_id);
}

fn drop_attaching(own: &Mutex<Own>, target_id: &mut Option<target::TargetID>) {
    let Some(target_id) = target_id.take() else {
        return;
    };
    if let Some(mut own) = own.lock_on_drop() {
        decrement_attaching(&mut own, &target_id);
    }
}

fn decrement_attaching(own: &mut Own, target_id: &target::TargetID) {
    if let Some(count) = own.attaching.get_mut(target_id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            own.attaching.remove(target_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;
    use goodfetch_cdp::SessionId as TargetSession;
    use goodfetch_cdp::generated::target;
    use goodfetch_test_support::runtime;

    use super::{AttachDisposition, PAGE, Popups, SessionKey};
    use crate::cdp::TargetId;

    fn page_target(target_id: &str, context: &str) -> target::TargetInfo {
        target::TargetInfo {
            target_id: target_id.to_owned(),
            r#type: PAGE.to_owned(),
            title: String::new(),
            url: "about:blank".to_owned(),
            attached: false,
            opener_id: None,
            can_access_opener: false,
            opener_frame_id: None,
            parent_frame_id: None,
            parent_id: None,
            browser_context_id: Some(context.to_owned()),
            subtype: None,
            embedder_data: None,
        }
    }

    fn followed_popups(context: &str) -> Popups<&'static str> {
        let popups = Popups::default();
        popups.follow(&context.to_owned(), SessionKey(1), "handler");
        popups
    }

    #[test]
    fn other_owner_tab_during_active_lend_is_let_go() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let _scope = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler"),
            );

            let info = page_target("other-owner-tab", "default-ctx");
            let session = TargetSession("sess-other".into());
            let disposition = popups.resolve_attach(&info, &session, true).await;

            assert!(matches!(disposition, AttachDisposition::LetGo));
        });
    }

    #[test]
    fn concurrent_attach_before_reply_correlates_loan_tab_and_lets_go_other_owner_tab() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let scope = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler"),
            );
            let create = scope.begin_create();

            let loan_info = page_target("loan-tab", "default-ctx");
            let loan_session = TargetSession("sess-loan".into());
            let other_info = page_target("other-owner-tab", "default-ctx");
            let other_session = TargetSession("sess-other".into());

            let loan_fut = popups.resolve_attach(&loan_info, &loan_session, true);
            let other_fut = popups.resolve_attach(&other_info, &other_session, true);
            tokio::pin!(loan_fut);
            tokio::pin!(other_fut);

            assert!(loan_fut.as_mut().now_or_never().is_none());
            assert!(other_fut.as_mut().now_or_never().is_none());

            let _adopted = create.finish(Some("loan-tab".to_owned()));

            assert!(matches!(
                loan_fut.await,
                AttachDisposition::LentTab { opener, .. } if opener == TargetId("lent-1".into())
            ));
            assert!(matches!(other_fut.await, AttachDisposition::LetGo));
        });
    }

    #[test]
    fn reply_before_attach_correlates_loan_tab_once_and_lets_go_other_owner_tab() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let scope = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler"),
            );
            let create = scope.begin_create();
            let _adopted = create.finish(Some("loan-tab".to_owned()));

            let loan_info = page_target("loan-tab", "default-ctx");
            let first = popups
                .resolve_attach(&loan_info, &TargetSession("sess-1".into()), true)
                .await;
            assert!(matches!(
                first,
                AttachDisposition::LentTab { opener, .. } if opener == TargetId("lent-1".into())
            ));

            let second = popups
                .resolve_attach(&loan_info, &TargetSession("sess-2".into()), true)
                .await;
            assert!(matches!(second, AttachDisposition::LetGo));

            let other_info = page_target("other-owner-tab", "default-ctx");
            let other = popups
                .resolve_attach(&other_info, &TargetSession("sess-3".into()), true)
                .await;
            assert!(matches!(other, AttachDisposition::LetGo));
        });
    }

    #[test]
    fn dropped_or_failed_create_wakes_parked_other_owner_tab_with_let_go() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let scope = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler"),
            );

            let create_drop = scope.begin_create();
            let info = page_target("other-owner-tab", "default-ctx");
            let session = TargetSession("sess-drop".into());
            let fut = popups.resolve_attach(&info, &session, true);
            tokio::pin!(fut);
            assert!(fut.as_mut().now_or_never().is_none());
            drop(create_drop);
            assert!(matches!(fut.await, AttachDisposition::LetGo));

            let create_none = scope.begin_create();
            let fut_none = popups.resolve_attach(&info, &session, true);
            tokio::pin!(fut_none);
            assert!(fut_none.as_mut().now_or_never().is_none());
            let _ = create_none.finish(None);
            assert!(matches!(fut_none.await, AttachDisposition::LetGo));
        });
    }

    #[test]
    fn overlapping_creates_wake_confirmed_loan_tab_before_second_create_finishes() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let scope = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler"),
            );
            let create1 = scope.begin_create();
            let create2 = scope.begin_create();

            let loan1_info = page_target("loan-1", "default-ctx");
            let loan2_info = page_target("loan-2", "default-ctx");
            let other_info = page_target("other-owner-tab", "default-ctx");
            let s1 = TargetSession("s1".into());
            let s2 = TargetSession("s2".into());
            let s3 = TargetSession("s3".into());

            let loan1_fut = popups.resolve_attach(&loan1_info, &s1, true);
            let loan2_fut = popups.resolve_attach(&loan2_info, &s2, true);
            let other_fut = popups.resolve_attach(&other_info, &s3, true);
            tokio::pin!(loan1_fut);
            tokio::pin!(loan2_fut);
            tokio::pin!(other_fut);

            assert!(loan1_fut.as_mut().now_or_never().is_none());
            assert!(loan2_fut.as_mut().now_or_never().is_none());
            assert!(other_fut.as_mut().now_or_never().is_none());

            let _ = create1.finish(Some("loan-1".to_owned()));
            assert!(matches!(
                loan1_fut.await,
                AttachDisposition::LentTab { opener, .. } if opener == TargetId("lent-1".into())
            ));
            assert!(loan2_fut.as_mut().now_or_never().is_none());
            assert!(other_fut.as_mut().now_or_never().is_none());

            let _ = create2.finish(Some("loan-2".to_owned()));
            assert!(matches!(
                loan2_fut.await,
                AttachDisposition::LentTab { opener, .. } if opener == TargetId("lent-1".into())
            ));
            assert!(matches!(other_fut.await, AttachDisposition::LetGo));
        });
    }

    #[test]
    fn dropping_lent_scope_clears_only_its_unconsumed_targets() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let scope1 = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler-1"),
            );
            let scope2 = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-2".into()),
                Some("handler-2"),
            );

            let _ = scope1.begin_create().finish(Some("loan-1".to_owned()));
            let _ = scope2.begin_create().finish(Some("loan-2".to_owned()));
            drop(scope1);

            let gone = popups
                .resolve_attach(
                    &page_target("loan-1", "default-ctx"),
                    &TargetSession("s1".into()),
                    true,
                )
                .await;
            assert!(matches!(gone, AttachDisposition::LetGo));

            let kept = popups
                .resolve_attach(
                    &page_target("loan-2", "default-ctx"),
                    &TargetSession("s2".into()),
                    true,
                )
                .await;
            assert!(matches!(
                kept,
                AttachDisposition::LentTab {
                    opener,
                    handler: "handler-2",
                    ..
                } if opener == TargetId("lent-2".into())
            ));
        });
    }

    #[test]
    fn multi_session_shared_context_routes_lent_tab_and_popups_to_owning_session() {
        runtime().block_on(async {
            let popups = Popups::<&'static str>::default();
            let ctx = "default-ctx".to_owned();
            popups.follow(&ctx, SessionKey(1), "session-1");
            popups.follow(&ctx, SessionKey(2), "session-2");

            // Concurrent Session 2 LentTab must route to Session 2 even while Session 1 is live.
            let scope2 = popups.begin_lent(&ctx, TargetId("s2-page".into()), Some("session-2"));
            let adopted_rx = scope2
                .begin_create()
                .finish(Some("s2-tab".to_owned()))
                .expect("adopted channel");
            let disp = popups
                .resolve_attach(
                    &page_target("s2-tab", "default-ctx"),
                    &TargetSession("cdp-s2".into()),
                    true,
                )
                .await;
            match disp {
                AttachDisposition::LentTab {
                    opener,
                    handler,
                    adopted,
                    ..
                } => {
                    assert_eq!(opener, TargetId("s2-page".into()));
                    assert_eq!(handler, "session-2");
                    adopted
                        .send(Some(TargetSession("cdp-s2".into())))
                        .expect("receiver live");
                }
                _ => panic!("expected LentTab routed to session-2"),
            }
            assert_eq!(adopted_rx.await.unwrap(), Some(TargetSession("cdp-s2".into())));

            // Popup in shared context receives both live handlers before Session 1 closes.
            let mut popup_info = page_target("s2-popup", "default-ctx");
            popup_info.opener_id = Some("s2-tab".to_owned());
            let popup_disp = popups
                .resolve_attach(&popup_info, &TargetSession("cdp-pop".into()), true)
                .await;
            assert!(matches!(
                popup_disp,
                AttachDisposition::Popup { handlers, .. } if handlers == vec!["session-1", "session-2"]
            ));

            // Closing Session 1 removes only Session 1; Session 2 stays registered.
            popups.forget_session(&ctx, SessionKey(1));
            let after_close = popups
                .resolve_attach(&popup_info, &TargetSession("cdp-pop-2".into()), true)
                .await;
            assert!(matches!(
                after_close,
                AttachDisposition::Popup { handlers, .. } if handlers == vec!["session-2"]
            ));
        });
    }

    #[test]
    fn begin_teardown_converts_unclaimed_and_late_creates_to_close_rejected_and_records_ids() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let scope = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler"),
            );

            // Unclaimed target created before teardown.
            let create1 = scope.begin_create();
            let rx1 = create1
                .finish(Some("loan-unclaimed".to_owned()))
                .expect("active loan returns adopted rx");

            // In-flight create that finishes AFTER begin_teardown (reaped during teardown).
            let create2 = scope.begin_create();
            let parked_info = page_target("loan-late", "default-ctx");
            let parked_session = TargetSession("sess-late".into());
            let parked_fut = popups.resolve_attach(&parked_info, &parked_session, true);
            tokio::pin!(parked_fut);
            assert!(parked_fut.as_mut().now_or_never().is_none());

            scope.begin_teardown();

            // Dropping the unclaimed Adopt sender wakes any waiter with RecvError.
            assert!(rx1.await.is_err());

            // Unclaimed target resolves to CloseRejected while guard is live.
            let disp1 = popups
                .resolve_attach(
                    &page_target("loan-unclaimed", "default-ctx"),
                    &TargetSession("sess-unclaimed".into()),
                    true,
                )
                .await;
            assert!(matches!(disp1, AttachDisposition::CloseRejected));

            // Late create finished after begin_teardown returns None, records
            // its targetId monotonically, and wakes the parked attach with CloseRejected.
            assert!(create2.finish(Some("loan-late".to_owned())).is_none());
            assert!(matches!(parked_fut.await, AttachDisposition::CloseRejected));

            assert_eq!(
                scope.created_target_ids(),
                std::collections::BTreeSet::from([
                    "loan-unclaimed".to_owned(),
                    "loan-late".to_owned(),
                ])
            );
        });
    }

    #[test]
    fn in_flight_adoption_is_cancelled_by_begin_teardown_and_unblocks_wait_on_drop() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("paused runtime");
        rt.block_on(async {
            #[expect(
                clippy::disallowed_methods,
                reason = "unit test runs on Clock::paused() (ADR 0059)"
            )]
            let clock = goodfetch_engine::clock::Clock::paused(std::time::UNIX_EPOCH);
            let browser_closing = tokio_util::sync::CancellationToken::new();
            let popups = followed_popups("default-ctx");
            let scope = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler"),
            );
            let _adopted_rx = scope
                .begin_create()
                .finish(Some("loan-adopting".to_owned()))
                .expect("adopted channel");

            let disp = popups
                .resolve_attach(
                    &page_target("loan-adopting", "default-ctx"),
                    &TargetSession("sess-adopt".into()),
                    true,
                )
                .await;
            let AttachDisposition::LentTab { adoption, .. } = disp else {
                panic!("expected LentTab");
            };
            assert!(!adoption.is_ended());
            // Target remains monotonically recorded even after being claimed.
            assert!(scope.created_target_ids().contains("loan-adopting"));

            scope.begin_teardown();
            assert!(adoption.is_ended());

            let wait = scope.wait_for_in_flight_adoptions(
                &clock,
                std::time::Duration::from_secs(5),
                &browser_closing,
            );
            tokio::pin!(wait);
            assert!(wait.as_mut().now_or_never().is_none());

            drop(adoption);
            wait.await;
        });
    }

    #[test]
    fn owned_attaching_guard_tracks_and_cleans_up_on_finish_and_drop() {
        let popups = Popups::<&'static str>::default();
        let tid = "T-OWN".to_owned();
        let g1 = popups.begin_attaching_owned(&tid);
        assert_eq!(popups.attaching_count(), 1);
        drop(g1);
        assert_eq!(popups.attaching_count(), 0);

        let g2 = popups.begin_attaching_owned(&tid);
        assert_eq!(popups.attaching_count(), 1);
        g2.finish(Some("SID-OWN"));
        assert_eq!(popups.attaching_count(), 0);
        assert!(popups.owns(&tid, &TargetSession("SID-OWN".into())));
    }
}
