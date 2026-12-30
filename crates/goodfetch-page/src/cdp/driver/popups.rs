//! The popups a browser's pages open (ADR 0085; pitfall B15): per-context
//! handler registration, own-attach tracking, and attach classification so
//! every new page target is either handed to its Session before its first
//! request leaves, left alone when the engine attached it itself, or let run
//! and detached when no Session owns it (ADR 0056, ADR 0089).

use std::collections::{BTreeMap, BTreeSet};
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

/// How a newly attached page target should be handled by the browser driver.
pub(super) enum AttachDisposition<H> {
    /// Attached by the engine itself (not waiting for debugger): keep the
    /// session untouched.
    OwnTarget,
    /// Not owned by any followed Session: let it run and detach.
    LetGo,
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
    /// A tab created by an abandoned or cancelled `Target.createTarget` on a
    /// Lent page: close the exact `targetId` instead of letting it run or
    /// adopting it (ADR 0056, ADR 0089; #775).
    CloseLentTab,
}

/// Each browser context's handlers of its popups, and the page targets the
/// engine attaches to itself.
pub(super) struct Popups<H> {
    contexts: Mutex<BTreeMap<browser::BrowserContextID, BTreeMap<SessionKey, H>>>,
    own: Mutex<Own>,
    /// Per-target correlation state for library-initiated `Target.createTarget`
    /// calls on active Lent pages (ADR 0056, ADR 0089).
    lent: Arc<LentState<H>>,
}

impl<H> Default for Popups<H> {
    fn default() -> Self {
        Self {
            contexts: Mutex::new(BTreeMap::new()),
            own: Mutex::new(Own::default()),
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
                active_lends: BTreeSet::new(),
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
    /// Active `lend_id`s whose [`LentTargetsGuard`] has not yet dropped.
    active_lends: BTreeSet<u64>,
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
    disposition: LentDisposition<H>,
}

enum LentDisposition<H> {
    Adopt {
        opener: TargetId,
        handler: Option<H>,
        adopted: oneshot::Sender<Option<TargetSession>>,
    },
    Close,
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

impl<H: Clone> LentTargetsGuard<H> {
    /// Marks a library-initiated `Target.createTarget` as in flight until
    /// [`LentCreateGuard::finish`] or [`LentCreateGuard::abandon`] records the
    /// returned `targetId`, or the guard drops as a failsafe.
    pub(super) fn begin_create(&self) -> LentCreateGuard<H> {
        *lock(&self.lent.inner)
            .in_flight_creates
            .entry(self.context.clone())
            .or_default() += 1;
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

impl<H> Drop for LentTargetsGuard<H> {
    fn drop(&mut self) {
        if let Some(mut inner) = self.lent.inner.lock_on_drop() {
            inner.active_lends.remove(&self.lend_id);
            inner
                .targets
                .retain(|_, entry| entry.lend_id != self.lend_id);
        }
    }
}

/// Owned guard for one in-flight library-initiated `Target.createTarget` RPC so
/// browser auto-attaches arriving before the JSON-RPC reply wait until the
/// exact `targetId` is known, and concurrent tabs opened by other owners are
/// released (ADR 0056, ADR 0089; #775).
pub(super) struct LentCreateGuard<H> {
    lent: Arc<LentState<H>>,
    lend_id: u64,
    context: browser::BrowserContextID,
    opener: TargetId,
    handler: Option<H>,
    active: bool,
}

impl<H: Clone> LentCreateGuard<H> {
    /// Atomically records `target_id` (if creation succeeded), decrements the
    /// in-flight create count, and wakes parked attach classifiers. Returns a
    /// oneshot receiver notified once `handle_popup_attach` finishes adopting
    /// `target_id` (with its adopted engine CDP session on success), or `None`
    /// if the lend scope already ended (marking `target_id` for immediate
    /// close).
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
            let rx = if let Some(target_id) = target_id {
                if inner.active_lends.contains(&self.lend_id) {
                    let (adopted, rx) = oneshot::channel();
                    inner.targets.insert(
                        target_id,
                        LentTarget {
                            lend_id: self.lend_id,
                            context: self.context.clone(),
                            disposition: LentDisposition::Adopt {
                                opener: self.opener.clone(),
                                handler: self.handler.clone(),
                                adopted,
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
                            disposition: LentDisposition::Close,
                        },
                    );
                    None
                }
            } else {
                None
            };
            decrement_in_flight(&mut inner, &self.context);
            rx
        };
        self.lent.notify();
        adopted_rx
    }

    /// Marks an abandoned `Target.createTarget` (whose reply arrived during
    /// teardown) so any parked attach classifier for `target_id` closes that
    /// exact tab (`CloseLentTab`) while waking concurrent other-owner tabs with
    /// `LetGo` (ADR 0056, ADR 0089; #775).
    pub(super) fn abandon(mut self, target_id: Option<target::TargetID>) {
        if !self.active {
            return;
        }
        self.active = false;
        {
            let mut inner = lock(&self.lent.inner);
            if let Some(target_id) = target_id {
                inner.targets.insert(
                    target_id,
                    LentTarget {
                        lend_id: self.lend_id,
                        context: self.context.clone(),
                        disposition: LentDisposition::Close,
                    },
                );
            }
            decrement_in_flight(&mut inner, &self.context);
        }
        self.lent.notify();
    }
}

impl<H> Drop for LentCreateGuard<H> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(mut inner) = self.lent.inner.lock_on_drop() {
            decrement_in_flight(&mut inner, &self.context);
        }
        self.lent.notify();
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
            let lend_id = inner.next_lend_id;
            inner.active_lends.insert(lend_id);
            lend_id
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
                if let Some(entry) = take_lent_target(&mut inner, target_id, context) {
                    Ok(entry)
                } else {
                    Err(inner.in_flight_creates.get(context).copied().unwrap_or(0) > 0)
                }
            };
            match claimed {
                Ok(entry) => match entry.disposition {
                    LentDisposition::Close => return AttachDisposition::CloseLentTab,
                    LentDisposition::Adopt {
                        opener,
                        handler,
                        adopted,
                    } => {
                        if adopted.is_closed() {
                            return AttachDisposition::CloseLentTab;
                        }
                        let Some(handler) = handler.or_else(|| self.fallback_handler(context))
                        else {
                            return AttachDisposition::LetGo;
                        };
                        return AttachDisposition::LentTab {
                            opener,
                            handler,
                            context: context.clone(),
                            adopted,
                        };
                    }
                },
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

            assert!(matches!(disposition, AttachDisposition::LetGo));
        });
    }

    async fn resolve_pair_after_create_settlement<F>(
        popups: &Popups<&'static str>,
        settle: F,
    ) -> (
        AttachDisposition<&'static str>,
        AttachDisposition<&'static str>,
    )
    where
        F: FnOnce(super::LentCreateGuard<&'static str>),
    {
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

        settle(create);

        (loan_fut.await, other_fut.await)
    }

    #[test]
    fn concurrent_attach_before_reply_correlates_loan_tab_and_lets_go_other_owner_tab() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let mut adopted_rx = None;
            let (loan_disp, other_disp) = resolve_pair_after_create_settlement(&popups, |create| {
                adopted_rx = create.finish(Some("loan-tab".to_owned()));
            })
            .await;

            assert!(matches!(
                loan_disp,
                AttachDisposition::LentTab { opener, .. } if opener == TargetId("lent-1".into())
            ));
            assert!(matches!(other_disp, AttachDisposition::LetGo));
            drop(adopted_rx);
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

            let _adopted1 = create1.finish(Some("loan-1".to_owned()));
            assert!(matches!(
                loan1_fut.await,
                AttachDisposition::LentTab { opener, .. } if opener == TargetId("lent-1".into())
            ));
            assert!(loan2_fut.as_mut().now_or_never().is_none());
            assert!(other_fut.as_mut().now_or_never().is_none());

            let _adopted2 = create2.finish(Some("loan-2".to_owned()));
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

            let _adopted1 = scope1.begin_create().finish(Some("loan-1".to_owned()));
            let _adopted2 = scope2.begin_create().finish(Some("loan-2".to_owned()));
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
    fn abandon_closes_exact_loan_tab_while_letting_go_other_owner_tab() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let (loan_disp, other_disp) = resolve_pair_after_create_settlement(&popups, |create| {
                create.abandon(Some("loan-tab".to_owned()));
            })
            .await;

            assert!(matches!(loan_disp, AttachDisposition::CloseLentTab));
            assert!(matches!(other_disp, AttachDisposition::LetGo));

            let scope = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler"),
            );
            // Late attach arriving after abandon(Some(tid)) while scope is still live also closes.
            let create_late = scope.begin_create();
            create_late.abandon(Some("late-loan-tab".to_owned()));
            let late_disp = popups
                .resolve_attach(
                    &page_target("late-loan-tab", "default-ctx"),
                    &TargetSession("sess-late".into()),
                    true,
                )
                .await;
            assert!(matches!(late_disp, AttachDisposition::CloseLentTab));

            // Abandoning with None wakes parked other-owner tabs with LetGo.
            let create_none = scope.begin_create();
            let other_info = page_target("other-owner-tab", "default-ctx");
            let other_session = TargetSession("sess-other".into());
            let other_fut2 = popups.resolve_attach(&other_info, &other_session, true);
            tokio::pin!(other_fut2);
            assert!(other_fut2.as_mut().now_or_never().is_none());
            create_none.abandon(None);
            assert!(matches!(other_fut2.await, AttachDisposition::LetGo));
        });
    }

    #[test]
    fn dropped_adopted_receiver_or_ended_scope_returns_close_lent_tab() {
        runtime().block_on(async {
            let popups = followed_popups("default-ctx");
            let scope = popups.begin_lent(
                &"default-ctx".to_owned(),
                TargetId("lent-1".into()),
                Some("handler"),
            );
            let adopted_rx = scope
                .begin_create()
                .finish(Some("cancelled-adopt-tab".to_owned()))
                .expect("adopted channel");
            drop(adopted_rx);

            let disp = popups
                .resolve_attach(
                    &page_target("cancelled-adopt-tab", "default-ctx"),
                    &TargetSession("sess-cancel".into()),
                    true,
                )
                .await;
            assert!(matches!(disp, AttachDisposition::CloseLentTab));

            // Dropping the lend scope before `finish` marks the tab CloseLentTab instead of Adopt.
            let create = scope.begin_create();
            let post_info = page_target("post-scope-tab", "default-ctx");
            let post_session = TargetSession("sess-post".into());
            let post_fut = popups.resolve_attach(&post_info, &post_session, true);
            tokio::pin!(post_fut);
            assert!(post_fut.as_mut().now_or_never().is_none());

            drop(scope);
            assert!(create.finish(Some("post-scope-tab".to_owned())).is_none());
            assert!(matches!(post_fut.await, AttachDisposition::CloseLentTab));
        });
    }
}
