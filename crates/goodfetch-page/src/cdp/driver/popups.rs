//! The popups a browser's pages open (ADR 0085; pitfall B15): per-context
//! handler registration, own-attach tracking, and attach classification so
//! every new page target is either handed to its Session before its first
//! request leaves, left alone when the engine attached it itself, or let run
//! and detached when no Session owns it (ADR 0056, ADR 0089).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::generated::{browser, target};
use tokio::sync::{oneshot, watch};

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

/// Maximum number of unconsumed engine-internal `Target.createTarget` IDs
/// retained in `Own::created_targets` so failed/missed attaches stay bounded.
const MAX_OWN_CREATED: usize = 256;

/// How a newly attached page target should be handled by the browser driver.
pub(super) enum AttachDisposition<H> {
    /// Attached by the engine itself (not waiting for debugger): keep the
    /// session untouched.
    OwnTarget,
    /// Created by an engine-internal `Target.createTarget` call (hidden
    /// browser-fetch / `robots.txt` / relay-priming / storage / identity
    /// target): let it run and detach with zero `note_page_attach()` bump
    /// (ADR 0033; #4400).
    OwnCreated,
    /// Not owned by any followed Session as a popup or lent tab: let it run
    /// and detach, carrying any Session handlers following the target's
    /// browser context so they can record the non-`OwnTarget` page attach
    /// (ADR 0033; #4400).
    LetGo { handlers: Vec<H> },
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
    },
}

/// Each browser context's handlers of its popups, and the page targets the
/// engine attaches to itself.
pub(super) struct Popups<H> {
    contexts: Mutex<BTreeMap<browser::BrowserContextID, BTreeMap<SessionKey, H>>>,
    own: Mutex<Own>,
    /// Monotonic generation bumped whenever an engine-internal
    /// `Target.createTarget` finishes or cancels, waking parked attach
    /// classifiers with no missed wakeups (ADR 0033; #4400).
    own_changed: watch::Sender<u64>,
    /// Per-target correlation state for library-initiated `Target.createTarget`
    /// calls on active Lent pages (ADR 0056, ADR 0089).
    lent: Arc<LentState<H>>,
}

impl<H> Default for Popups<H> {
    fn default() -> Self {
        let (own_changed, _) = watch::channel(0);
        Self {
            contexts: Mutex::new(BTreeMap::new()),
            own: Mutex::new(Own::default()),
            own_changed,
            lent: Arc::new(LentState::new()),
        }
    }
}

struct LentState<H> {
    inner: Mutex<LentInner<H>>,
    /// Monotonic generation bumped whenever an in-flight lent creation finishes
    /// or cancels, waking parked attach classifiers with no missed wakeups.
    changed: watch::Sender<u64>,
}

impl<H> LentState<H> {
    fn new() -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            inner: Mutex::new(LentInner {
                next_lend_id: 0,
                in_flight_creates: BTreeMap::new(),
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

struct LentInner<H> {
    next_lend_id: u64,
    /// Per-context count of in-flight `lending.rs` `Target.createTarget` RPCs
    /// whose returned `targetId` is not yet known.
    in_flight_creates: BTreeMap<browser::BrowserContextID, usize>,
    /// Confirmed `targetId`s created by active Lent pages, each claimed once
    /// by `resolve_attach` and cleared when its lend ends.
    targets: BTreeMap<target::TargetID, LentTarget<H>>,
}

struct LentTarget<H> {
    lend_id: u64,
    context: browser::BrowserContextID,
    opener: TargetId,
    handler: Option<H>,
    adopted: oneshot::Sender<Option<TargetSession>>,
}

/// Scopes per-target correlation for one active Lent page connection and clears
/// any unconsumed `targetId` entries when the lend ends.
pub(crate) struct LentTargetsGuard<H> {
    lent: Arc<LentState<H>>,
    lend_id: u64,
    context: browser::BrowserContextID,
    opener: TargetId,
    handler: Option<H>,
}

impl<H> LentTargetsGuard<H> {
    /// Marks a library-initiated `Target.createTarget` as in flight until
    /// [`LentCreateGuard::finish`] records the returned `targetId` or the guard
    /// drops on error/cancellation.
    pub(super) fn begin_create(&self) -> LentCreateGuard<'_, H> {
        *lock(&self.lent.inner)
            .in_flight_creates
            .entry(self.context.clone())
            .or_default() += 1;
        LentCreateGuard {
            scope: self,
            active: true,
        }
    }
}

impl<H> Drop for LentTargetsGuard<H> {
    fn drop(&mut self) {
        if let Some(mut inner) = self.lent.inner.lock_on_drop() {
            inner
                .targets
                .retain(|_, entry| entry.lend_id != self.lend_id);
        }
    }
}

/// Guards one in-flight library-initiated `Target.createTarget` RPC so browser
/// auto-attaches arriving before the JSON-RPC reply wait until the exact
/// `targetId` is known, and concurrent tabs opened by other owners are released.
///
/// Borrowed from [`LentTargetsGuard`] so a create guard can never outlive the
/// lend scope that cleans up unconsumed entries.
pub(super) struct LentCreateGuard<'a, H> {
    scope: &'a LentTargetsGuard<H>,
    active: bool,
}

impl<H: Clone> LentCreateGuard<'_, H> {
    /// Atomically records `target_id` (if creation succeeded), decrements the
    /// in-flight create count, and wakes parked attach classifiers. Returns a
    /// oneshot receiver notified once `handle_popup_attach` finishes adopting
    /// `target_id` (with its adopted engine CDP session on success).
    pub(super) fn finish(
        mut self,
        target_id: Option<target::TargetID>,
    ) -> Option<oneshot::Receiver<Option<TargetSession>>> {
        if !self.active {
            return None;
        }
        self.active = false;
        let adopted_rx = {
            let mut inner = lock(&self.scope.lent.inner);
            let rx = if let Some(target_id) = target_id {
                let (adopted, rx) = oneshot::channel();
                inner.targets.insert(
                    target_id,
                    LentTarget {
                        lend_id: self.scope.lend_id,
                        context: self.scope.context.clone(),
                        opener: self.scope.opener.clone(),
                        handler: self.scope.handler.clone(),
                        adopted,
                    },
                );
                Some(rx)
            } else {
                None
            };
            decrement_in_flight(&mut inner, &self.scope.context);
            rx
        };
        self.scope.lent.notify();
        adopted_rx
    }
}

impl<H> Drop for LentCreateGuard<'_, H> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(mut inner) = self.scope.lent.inner.lock_on_drop() {
            decrement_in_flight(&mut inner, &self.scope.context);
        }
        self.scope.lent.notify();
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

fn take_lent_target<H>(
    inner: &mut LentInner<H>,
    target_id: &target::TargetID,
    context: &browser::BrowserContextID,
) -> Option<LentTarget<H>> {
    if inner
        .targets
        .get(target_id)
        .is_some_and(|entry| entry.context == *context)
    {
        inner.targets.remove(target_id)
    } else {
        None
    }
}

/// The page targets the engine is attaching to itself, and the sessions it
/// attached so, which the browser also reports as attached: the engine
/// drives such a page through that session, so none is let go of.
#[derive(Default)]
struct Own {
    /// By target, how many attaches are on their way.
    attaching: BTreeMap<target::TargetID, usize>,
    sessions: BTreeSet<String>,
    /// How many engine-internal `Target.createTarget` calls are in flight
    /// whose returned `targetId` is not yet recorded in `created_targets`.
    in_flight_creates: usize,
    /// Bounded queue of confirmed engine-internal `targetId`s awaiting
    /// browser auto-attach classification (cap [`MAX_OWN_CREATED`]).
    created_targets: VecDeque<target::TargetID>,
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

    /// Begins tracking an engine-internal `Target.createTarget` call so its
    /// browser auto-attach resolves as [`AttachDisposition::OwnCreated`]
    /// without bumping `pages_opened` (ADR 0033; #4400).
    pub(super) fn begin_own_create(&self) -> OwnCreateGuard<'_> {
        lock(&self.own).in_flight_creates += 1;
        OwnCreateGuard {
            own: &self.own,
            changed: &self.own_changed,
            active: true,
        }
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
            inner.next_lend_id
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
    pub(super) fn handlers_of(&self, context: &browser::BrowserContextID) -> Vec<H> {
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
        if waiting && info.opener_id.is_none() && self.claim_own_created(&info.target_id).await {
            return AttachDisposition::OwnCreated;
        }
        let Some(context) = info.browser_context_id.as_ref() else {
            return AttachDisposition::LetGo {
                handlers: Vec::new(),
            };
        };
        if let Some(opener) = info.opener_id.as_ref() {
            let handlers = self.handlers_of(context);
            if handlers.is_empty() {
                return AttachDisposition::LetGo { handlers };
            }
            return AttachDisposition::Popup {
                opener: TargetId(opener.clone()),
                handlers,
                context: context.clone(),
            };
        }
        self.resolve_lent_attach(&info.target_id, context).await
    }

    /// Waits while any engine-internal `Target.createTarget` is in flight and
    /// claims `target_id` if it matches one of `Own::created_targets`.
    async fn claim_own_created(&self, target_id: &target::TargetID) -> bool {
        let mut rx = self.own_changed.subscribe();
        loop {
            let _ = *rx.borrow_and_update();
            let outcome = {
                let mut own = lock(&self.own);
                if let Some(pos) = own.created_targets.iter().position(|id| id == target_id) {
                    own.created_targets.remove(pos);
                    Some(true)
                } else if own.in_flight_creates == 0 {
                    Some(false)
                } else {
                    None
                }
            };
            match outcome {
                Some(claimed) => return claimed,
                None => {
                    if rx.changed().await.is_err() {
                        return false;
                    }
                }
            }
        }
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
                if let Some(entry) = take_lent_target(&mut inner, target_id, context) {
                    Ok(entry)
                } else {
                    Err(inner.in_flight_creates.get(context).copied().unwrap_or(0) > 0)
                }
            };
            match claimed {
                Ok(entry) => {
                    let Some(handler) = entry.handler.or_else(|| self.fallback_handler(context))
                    else {
                        return AttachDisposition::LetGo {
                            handlers: self.handlers_of(context),
                        };
                    };
                    return AttachDisposition::LentTab {
                        opener: entry.opener,
                        handler,
                        context: context.clone(),
                        adopted: entry.adopted,
                    };
                }
                Err(true) => {
                    if rx.changed().await.is_err() {
                        return AttachDisposition::LetGo {
                            handlers: self.handlers_of(context),
                        };
                    }
                }
                Err(false) => {
                    return AttachDisposition::LetGo {
                        handlers: self.handlers_of(context),
                    };
                }
            }
        }
    }
}

/// Guards one in-flight engine-internal `Target.createTarget` RPC so browser
/// auto-attaches arriving before the JSON-RPC reply wait until the exact
/// `targetId` is recorded, and cancellation/failure still decrements and wakes
/// parked classifiers (ADR 0033; #4400).
pub(super) struct OwnCreateGuard<'a> {
    own: &'a Mutex<Own>,
    changed: &'a watch::Sender<u64>,
    active: bool,
}

impl OwnCreateGuard<'_> {
    pub(super) fn finish(mut self, target_id: Option<target::TargetID>) {
        if !self.active {
            return;
        }
        self.active = false;
        {
            let mut own = lock(self.own);
            if let Some(target_id) = target_id {
                if own.created_targets.len() >= MAX_OWN_CREATED {
                    own.created_targets.pop_front();
                }
                own.created_targets.push_back(target_id);
            }
            own.in_flight_creates = own.in_flight_creates.saturating_sub(1);
        }
        self.changed
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }
}

impl Drop for OwnCreateGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(mut own) = self.own.lock_on_drop() {
            own.in_flight_creates = own.in_flight_creates.saturating_sub(1);
        }
        self.changed
            .send_modify(|generation| *generation = generation.wrapping_add(1));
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
        *lock(own).attaching.entry(target_id.clone()).or_default() += 1;
        Self {
            own,
            target_id: Some(target_id.clone()),
        }
    }

    pub(super) fn finish(mut self, session_id: Option<&str>) {
        let Some(target_id) = self.target_id.take() else {
            return;
        };
        let mut own = lock(self.own);
        if let Some(session_id) = session_id {
            own.sessions.insert(session_id.to_owned());
        }
        decrement_attaching(&mut own, &target_id);
    }
}

impl Drop for OwnAttachingGuard<'_> {
    fn drop(&mut self) {
        let Some(target_id) = self.target_id.take() else {
            return;
        };
        if let Some(mut own) = self.own.lock_on_drop() {
            decrement_attaching(&mut own, &target_id);
        }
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

            assert!(matches!(disposition, AttachDisposition::LetGo { .. }));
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
            assert!(matches!(other_fut.await, AttachDisposition::LetGo { .. }));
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
            assert!(matches!(second, AttachDisposition::LetGo { .. }));

            let other_info = page_target("other-owner-tab", "default-ctx");
            let other = popups
                .resolve_attach(&other_info, &TargetSession("sess-3".into()), true)
                .await;
            assert!(matches!(other, AttachDisposition::LetGo { .. }));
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
            assert!(matches!(fut.await, AttachDisposition::LetGo { .. }));

            let create_none = scope.begin_create();
            let fut_none = popups.resolve_attach(&info, &session, true);
            tokio::pin!(fut_none);
            assert!(fut_none.as_mut().now_or_never().is_none());
            let _ = create_none.finish(None);
            assert!(matches!(fut_none.await, AttachDisposition::LetGo { .. }));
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
            assert!(matches!(other_fut.await, AttachDisposition::LetGo { .. }));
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
            assert!(matches!(gone, AttachDisposition::LetGo { .. }));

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
    fn openerless_attach_in_followed_context_carries_handlers_while_unfollowed_and_own_do_not() {
        runtime().block_on(async {
            let popups = Popups::<&'static str>::default();
            let ctx = "followed-ctx".to_owned();
            popups.follow(&ctx, SessionKey(1), "session-1");
            popups.follow(&ctx, SessionKey(2), "session-2");

            // Openerless attach (e.g. middle-click) in a followed context returns all handlers.
            let middle_click = page_target("middle-tab", "followed-ctx");
            let disp = popups
                .resolve_attach(&middle_click, &TargetSession("sess-mid".into()), true)
                .await;
            assert!(matches!(
                disp,
                AttachDisposition::LetGo { handlers } if handlers == vec!["session-1", "session-2"]
            ));

            // Openerless attach in an unfollowed context carries no handlers.
            let other_ctx = page_target("other-tab", "unfollowed-ctx");
            let other_disp = popups
                .resolve_attach(&other_ctx, &TargetSession("sess-other".into()), true)
                .await;
            assert!(matches!(
                other_disp,
                AttachDisposition::LetGo { handlers } if handlers.is_empty()
            ));

            // Engine-initiated OwnTarget attach is classified as OwnTarget (not counted).
            let own_target = page_target("own-tab", "followed-ctx");
            let guard = popups.begin_attaching(&own_target.target_id);
            guard.finish(Some("sess-own"));
            let own_disp = popups
                .resolve_attach(&own_target, &TargetSession("sess-own".into()), false)
                .await;
            assert!(matches!(own_disp, AttachDisposition::OwnTarget));
        });
    }

    #[test]
    fn own_created_target_resolves_own_created_before_and_after_reply_while_middle_click_lets_go() {
        runtime().block_on(async {
            let popups = followed_popups("followed-ctx");

            // 1. Attach arrives BEFORE `Target.createTarget` reply: both engine
            //    target and concurrent middle-click wait until `finish()`.
            let create = popups.begin_own_create();
            let engine_info = page_target("eng-tab-1", "followed-ctx");
            let middle_info = page_target("mid-tab-1", "followed-ctx");
            let s_eng_1 = TargetSession("s-eng-1".into());
            let s_mid_1 = TargetSession("s-mid-1".into());
            let eng_fut = popups.resolve_attach(&engine_info, &s_eng_1, true);
            let mid_fut = popups.resolve_attach(&middle_info, &s_mid_1, true);
            tokio::pin!(eng_fut);
            tokio::pin!(mid_fut);
            assert!(eng_fut.as_mut().now_or_never().is_none());
            assert!(mid_fut.as_mut().now_or_never().is_none());

            create.finish(Some("eng-tab-1".to_owned()));
            assert!(matches!(eng_fut.await, AttachDisposition::OwnCreated));
            assert!(matches!(
                mid_fut.await,
                AttachDisposition::LetGo { handlers } if handlers == vec!["handler"]
            ));

            // 2. Reply arrives BEFORE attach: matched once as `OwnCreated`, second attach is `LetGo`.
            let create2 = popups.begin_own_create();
            create2.finish(Some("eng-tab-2".to_owned()));
            let engine2 = page_target("eng-tab-2", "followed-ctx");
            assert!(matches!(
                popups
                    .resolve_attach(&engine2, &TargetSession("s-eng-2".into()), true)
                    .await,
                AttachDisposition::OwnCreated
            ));
            assert!(matches!(
                popups
                    .resolve_attach(&engine2, &TargetSession("s-eng-2b".into()), true)
                    .await,
                AttachDisposition::LetGo { .. }
            ));

            // 3. Dropped or failed create wakes parked middle-click with `LetGo`.
            let create_drop = popups.begin_own_create();
            let s_mid_2 = TargetSession("s-mid-2".into());
            let parked = popups.resolve_attach(&middle_info, &s_mid_2, true);
            tokio::pin!(parked);
            assert!(parked.as_mut().now_or_never().is_none());
            drop(create_drop);
            assert!(matches!(
                parked.await,
                AttachDisposition::LetGo { handlers } if handlers == vec!["handler"]
            ));
        });
    }
}
