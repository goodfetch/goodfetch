//! Consent walls (ADR 0048): who approved accepting one, the wall the
//! Consent prompt runner left in a page's main document, which the page's
//! next call raises as `blocked` with `consent_required`, and where the
//! runner's first detection pass on that document stands, which a call
//! waits on once it found a prompt. Each page's owner holds its own (ADR
//! 0146), so they sit apart from the runner, which acts on the page through
//! the guard and its owner. A domain's approval and the waits are tested
//! without a browser.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use crate::cdp::{ConsentAcceptedItems, FrameId, TargetSession};
use crate::sync::{Mutex, MutexGuard};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::needs_you::consent::ConsentDomains;
use goodfetch_protocol::settings::SettingsLayer;
use serde_json::Value;
use tokio::sync::Notify;

use crate::interception::domain_key;

/// The approval to accept a consent wall: `consent.domains`, as the Run
/// resolved it, and the layer that set it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Approval {
    /// The registrable domains, or `*`, written explicitly.
    domains: ConsentDomains,
    /// The layer whose value the Run resolved.
    pub(crate) layer: SettingsLayer,
}

impl Approval {
    /// The approval `value`, `consent.domains` as `layer` set it; none for
    /// an empty list, which approves nothing.
    pub(crate) fn of(value: &Value, layer: SettingsLayer) -> Option<Self> {
        let domains = ConsentDomains::of(value);
        (!domains.is_empty()).then_some(Self { domains, layer })
    }

    /// The domain of the document at `url`, as ADR 0004 keys it, when the
    /// approval covers it.
    pub(crate) fn covers(&self, url: &str) -> Option<String> {
        let domain = domain_key(url)?;
        self.domains.covers(&domain).then_some(domain)
    }
}

/// A consent wall the runner left in a page's main frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Wall {
    /// The browser's ID of the load of the document it is in.
    pub(crate) loader: String,
    /// The wall test's rule that found it.
    pub(crate) rule: &'static str,
}

/// Where the runner's first detection pass on a page's main document
/// stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirstPass {
    /// It found a prompt, and its verdict is still to come.
    Detected,
    /// It ended.
    Settled,
}

/// Outcome of waiting for the Consent prompt runner's first pass verdict on
/// the current main document (ADR 0048, 2026-12-12; #4924).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VerdictWait {
    /// No prompt was pending, or the pending pass settled before the deadline.
    Settled,
    /// The pending document was retired (replaced by a newer navigation,
    /// released into the spare pool, or the page/runner closed) before its
    /// verdict arrived.
    Retired,
    /// The deadline expired while a prompt's verdict was still pending on the
    /// current document; the pending state stays alive for a late verdict on
    /// that same document.
    TimedOut,
}

/// Where the runner's first detection pass on a child frame (same-origin
/// iframe or out-of-process iframe) stands for the current main document
/// (ADR 0048 & ADR 0052; #1071).
#[derive(Clone, Debug, PartialEq, Eq)]
enum ChildPassState {
    /// An OOPIF target was attached and prepared before its first
    /// `Page.frameNavigated` arrived.
    Attached,
    /// The child frame committed `loader` and `consent::begin` is running
    /// `START` in its guard world.
    Starting(String),
    /// `START` returned `"started"` for `loader` and its first detection pass
    /// has not yet emitted `Message::Settled`.
    Running(String),
    /// The child frame's first pass for `loader` finished (or could not start,
    /// had no bundle, or was cancelled).
    Settled(String),
}

/// How many superseded main-frame loaders [`Page`] remembers so late events
/// or `wait_started` calls for a document that already navigated away never
/// stall or clobber a newer document.
const PAST_LOADERS_LIMIT: usize = 64;

/// What the page's runner left for its next call: its main document's
/// wall, its `loaderId`, whether `consent::begin` completed `START` for that
/// document, where its first pass there stands, and in-memory tracking of
/// child-frame first passes for Wall refetch consent checks.
#[derive(Default)]
struct Page {
    /// Whether the main-session Consent prompt runner listener is active on
    /// this page. Preserved across [`Walls::new_document`] (spare-page
    /// release), cleared by [`Walls::close`].
    runner_active: bool,
    /// Whether this browser page is currently parked in the Session's Spare
    /// pool between requests (`SparePageMode::Live` keeps the old document
    /// loaded, so `consent::listen` ignores binding messages while parked).
    parked_spare: bool,
    /// Browser `loaderId` of the main-frame document this state describes.
    loader: Option<String>,
    /// Whether `consent::begin` has finished its `START` attempt for `loader`.
    started: bool,
    /// Superseded main-frame loaders, oldest first, capped at
    /// [`PAST_LOADERS_LIMIT`].
    past_loaders: VecDeque<String>,
    wall: Option<Wall>,
    ask_domain: Option<String>,
    pass: Option<FirstPass>,
    /// Pure in-memory tracking of child-frame/OOPIF first-pass state scoped to
    /// the current main document (ignored by ordinary [`Walls::verdict_until`]
    /// so C4/ordinary navigations incur zero extra waits; awaited only by
    /// [`Walls::await_refetch_consent_verdict_until`]).
    pending_children: BTreeMap<(TargetSession, FrameId), ChildPassState>,
}

impl Page {
    fn remember_past(&mut self, previous: String) {
        self.past_loaders.retain(|seen| seen != &previous);
        if self.past_loaders.len() == PAST_LOADERS_LIMIT {
            self.past_loaders.pop_front();
        }
        self.past_loaders.push_back(previous);
    }

    fn is_past(&self, loader: &str) -> bool {
        self.past_loaders.iter().any(|seen| seen == loader)
    }

    fn accepts_wall(&self, loader: &str) -> bool {
        !self.is_past(loader)
            && self
                .loader
                .as_deref()
                .is_none_or(|current| current == loader)
    }

    fn clear_document(&mut self) {
        if let Some(previous) = self.loader.take() {
            self.remember_past(previous);
        }
        self.started = false;
        self.wall = None;
        self.ask_domain = None;
        self.pass = None;
        self.pending_children.clear();
    }

    fn advance_to(&mut self, loader: &str, pass: Option<FirstPass>) {
        if let Some(previous) = self.loader.replace(loader.to_owned()) {
            self.remember_past(previous);
        }
        self.past_loaders.retain(|seen| seen != loader);
        self.started = false;
        self.wall = None;
        self.ask_domain = None;
        self.pass = pass;
        // Clear child-frame passes from prior loaders while keeping live
        // `Attached` OOPIF entries in case `consent::attach` raced ahead of
        // `Walls::navigated(L2)` (#1071).
        self.pending_children
            .retain(|_, state| matches!(state, ChildPassState::Attached));
    }

    fn has_unsettled_children(&self) -> bool {
        self.pending_children
            .values()
            .any(|state| !matches!(state, ChildPassState::Settled(_)))
    }

    fn is_start_settled(&self, loader: &str) -> bool {
        !self.runner_active
            || (self.loader.as_deref() == Some(loader) && self.started)
            || self.is_past(loader)
    }
}

/// The wall a page's runner left for its next call, and the first pass
/// calls wait on. Clones share them.
#[derive(Clone, Default)]
pub(crate) struct Walls(Arc<Shared>);

#[derive(Default)]
struct Shared {
    page: Mutex<Page>,
    /// Woken whenever a first pass ends, `START` completes, a document goes,
    /// or the runner detaches.
    changed: Notify,
}

impl Walls {
    /// Marks that a live main-session Consent prompt runner listener is active
    /// on this page, so [`Self::wait_started`] waits for `START` before a
    /// navigation's composed detection read runs.
    pub(crate) fn attach_runner(&self) {
        self.lock().runner_active = true;
    }

    /// The page or its runner listener ended permanently: clears all pending
    /// state, detaches the runner, and wakes every waiter. Uses
    /// `lock_on_drop` so teardown or `Drop` guards unwinding past an
    /// interrupted lock never double-panic (ADR 0148).
    pub(crate) fn close(&self) {
        if let Some(mut page) = self.0.page.lock_on_drop() {
            page.runner_active = false;
            page.clear_document();
        }
        self.0.changed.notify_waiters();
    }

    /// The page shows `wall`, unless `wall.loader` was already superseded or
    /// released. Wakes refetch waiters immediately on any recorded wall.
    pub(crate) fn put(&self, wall: Wall) {
        let mut page = self.lock();
        let stored = page.accepts_wall(&wall.loader);
        if stored {
            page.wall = Some(wall);
        }
        drop(page);
        if stored {
            self.0.changed.notify_waiters();
        }
    }

    /// The page shows `wall` under `consent.on_wall: ask` on `domain`: raises
    /// a Human pause naming `domain` (ADR 0048; ticket #2380), unless
    /// `wall.loader` was already superseded or released. Wakes refetch waiters
    /// immediately on any recorded wall.
    pub(crate) fn put_ask(&self, wall: Wall, domain: String) {
        let mut page = self.lock();
        let stored = page.accepts_wall(&wall.loader);
        if stored {
            page.wall = Some(wall);
            page.ask_domain = Some(domain);
        }
        drop(page);
        if stored {
            self.0.changed.notify_waiters();
        }
    }

    /// Takes the domain and wall pending a `consent.on_wall: ask` Human pause,
    /// if any, clearing the pending wall so it is not also raised as `blocked`
    /// while the pause runs; callers put `wall` back when the pause times out
    /// or is declined so `blocked` (`consent_required`) is raised.
    pub(crate) fn take_ask(&self) -> Option<(String, Option<Wall>)> {
        let mut page = self.lock();
        let domain = page.ask_domain.take()?;
        let wall = page.wall.take();
        Some((domain, wall))
    }

    /// Whether a live main-session Consent prompt runner listener is active on
    /// this page.
    pub(crate) fn has_runner(&self) -> bool {
        self.lock().runner_active
    }

    /// Takes any pending Consent wall left for `loader` (also clearing any
    /// `consent.on_wall: ask` state for that wall), leaving walls for other
    /// loaders untouched.
    pub(crate) fn take_for_loader(&self, loader: &str) -> Option<Wall> {
        let mut page = self.lock();
        if page.wall.as_ref().is_some_and(|wall| wall.loader == loader) {
            page.ask_domain = None;
            return page.wall.take();
        }
        None
    }

    /// The wall the page showed, taken, so it is raised once.
    pub(crate) fn take(&self) -> Option<Wall> {
        self.lock().wall.take()
    }

    /// The browser `loaderId` of the page's current main-frame document, if
    /// known.
    pub(crate) fn current_loader(&self) -> Option<String> {
        self.lock().loader.clone()
    }

    /// Clears per-document wall and first-pass state (e.g. when releasing a
    /// reused page into the spare pool) while keeping runner attachment so the
    /// next request still orders its detection read after `START`. Moves any
    /// active loader into `past_loaders` so in-flight `wait_started` calls
    /// unblock immediately and late events for the released document are
    /// rejected, and marks the page parked until [`Self::resume_from_spare`]
    /// hands it to the next request.
    pub(crate) fn new_document(&self) {
        let mut page = self.lock();
        page.parked_spare = true;
        page.clear_document();
        drop(page);
        self.0.changed.notify_waiters();
    }

    /// Resumes a Spare page for its next request (ADR 0143), leaving prior
    /// loaders in `past_loaders` so stale events from the earlier request's
    /// document remain rejected.
    pub(crate) fn resume_from_spare(&self) {
        self.lock().parked_spare = false;
    }

    /// Whether `consent::listen` may accept binding messages for `loader`:
    /// only while the runner is attached, the page is not parked in the Spare
    /// pool, and `loader` has not been superseded or released.
    pub(crate) fn accepts_navigation_loader(&self, loader: &str) -> bool {
        let page = self.lock();
        page.runner_active && !page.parked_spare && !page.is_past(loader)
    }

    /// The page's main frame committed `loader`: clears the previous
    /// document's wall and first pass when `loader` differs from the current
    /// one, and leaves state intact when a late or duplicate event names the
    /// same `loader` (#4553).
    pub(crate) fn navigated(&self, loader: &str) {
        let mut page = self.lock();
        if page.loader.as_deref() == Some(loader) {
            return;
        }
        page.advance_to(loader, None);
        drop(page);
        self.0.changed.notify_waiters();
    }

    /// Records that `consent::begin` finished its `START` attempt for `loader`
    /// (whether it started, found no bundle, failed, or was cancelled), waking
    /// any caller awaiting [`Self::wait_started`] for `loader`. Uses
    /// `lock_on_drop` so `StartedGuard::drop` unwinding past an interrupted
    /// lock never double-panics (ADR 0148) and still wakes waiters.
    pub(crate) fn runner_started(&self, loader: &str) {
        let should_notify = match self.0.page.lock_on_drop() {
            Some(mut page) => {
                if page.loader.as_deref() == Some(loader) {
                    page.started = true;
                    true
                } else {
                    false
                }
            }
            None => true,
        };
        if should_notify {
            self.0.changed.notify_waiters();
        }
    }

    /// Waits, at most `limit` on `clock`, until `consent::begin` has completed
    /// its `START` attempt for `loader`, `loader` was superseded by a newer
    /// navigation, or no runner is active on this page (#4553).
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: it only waits.
    pub(crate) async fn wait_started(&self, loader: &str, limit: Duration, clock: Clock) -> bool {
        self.wait_started_until(loader, clock.now() + limit, clock)
            .await
    }

    /// Waits until `end` on `clock` for `consent::begin` to complete `START`
    /// for `loader`, `loader` to be superseded, or no runner to be active
    /// (#4553, #4924).
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: it only waits.
    pub(crate) async fn wait_started_until(
        &self,
        loader: &str,
        end: tokio::time::Instant,
        clock: Clock,
    ) -> bool {
        if self.lock().is_start_settled(loader) {
            return true;
        }
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.lock().is_start_settled(loader) {
                return true;
            }
            tokio::select! {
                () = changed => {}
                () = clock.sleep_until(end) => return self.lock().is_start_settled(loader),
            }
        }
    }

    /// Records that the runner's first pass found a prompt (optionally pinned
    /// to `loader`), returning `true` when that document is now pending its
    /// verdict (not already settled and not superseded). Duplicate
    /// notifications preserve the outstanding check (#4553, #4924).
    pub(crate) fn mark_detected(&self, loader: Option<&str>) -> bool {
        let Some(loader) = loader else {
            let mut page = self.lock();
            page.pass.get_or_insert(FirstPass::Detected);
            return page.pass == Some(FirstPass::Detected);
        };
        let mut page = self.lock();
        if page.loader.as_deref() == Some(loader) {
            page.pass.get_or_insert(FirstPass::Detected);
            return page.pass == Some(FirstPass::Detected);
        }
        if page.is_past(loader) {
            return false;
        }
        page.advance_to(loader, Some(FirstPass::Detected));
        drop(page);
        self.0.changed.notify_waiters();
        true
    }

    /// The runner's first pass on the page's main document found a prompt,
    /// unless it ended already (used only when no committed loader ID is
    /// known).
    pub(crate) fn detected(&self) {
        let _ = self.mark_detected(None);
    }

    /// The runner's first pass on `loader` found a prompt, unless that loader
    /// already settled or was superseded by a newer main-frame navigation. If
    /// `loader` has not yet been reported via [`Self::navigated`], advances
    /// current state to `loader` so a late [`Self::navigated`] for the same
    /// document does not wipe `pass` (#4553).
    pub(crate) fn detected_for(&self, loader: &str) {
        let _ = self.mark_detected(Some(loader));
    }

    /// The runner's first pass on `loader` ended; ignored if `loader` is no
    /// longer the main frame's current document.
    pub(crate) fn settled_for(&self, loader: &str) {
        let mut page = self.lock();
        if page.loader.as_deref() != Some(loader) {
            return;
        }
        page.pass = Some(FirstPass::Settled);
        drop(page);
        self.0.changed.notify_waiters();
    }

    /// Records that an out-of-process iframe target `(session, frame)` was
    /// attached before it is resumed by `page_children::follow` (#1071).
    pub(crate) fn child_attached(&self, session: TargetSession, frame: FrameId) {
        let mut page = self.lock();
        if page.runner_active && !page.parked_spare {
            page.pending_children
                .entry((session, frame))
                .or_insert(ChildPassState::Attached);
        }
    }

    /// Records that child frame `(session, frame)` committed `child_loader`
    /// under `main_loader` and `consent::begin` is starting its runner (#1071).
    pub(crate) fn child_starting(
        &self,
        main_loader: &str,
        session: TargetSession,
        frame: FrameId,
        child_loader: String,
    ) {
        let mut page = self.lock();
        if !page.runner_active || page.parked_spare || !page.accepts_wall(main_loader) {
            return;
        }
        page.pending_children
            .insert((session, frame), ChildPassState::Starting(child_loader));
    }

    /// Transitions a child frame from `Starting(child_loader)` to
    /// `Running(child_loader)` once `START` returns `"started"`, preserving a
    /// `Settled` transition if `Message::Settled` already arrived synchronously
    /// during `START` (#1071).
    pub(crate) fn child_running(
        &self,
        session: &TargetSession,
        frame: &FrameId,
        child_loader: &str,
    ) {
        let mut page = self.lock();
        if let Some(state) = page
            .pending_children
            .get_mut(&(session.clone(), frame.clone()))
            && matches!(state, ChildPassState::Starting(loader) if loader == child_loader)
        {
            *state = ChildPassState::Running(child_loader.to_owned());
        }
    }

    /// Transitions a child frame from `Starting` or `Running` to `Settled`
    /// when `Message::Settled` arrives for `child_loader`, waking waiters.
    pub(crate) fn child_settled(
        &self,
        session: &TargetSession,
        frame: &FrameId,
        child_loader: &str,
    ) {
        let mut page = self.lock();
        let changed = if let Some(state) = page
            .pending_children
            .get_mut(&(session.clone(), frame.clone()))
            && matches!(
                state,
                ChildPassState::Starting(loader) | ChildPassState::Running(loader)
                    if loader == child_loader
            ) {
            *state = ChildPassState::Settled(child_loader.to_owned());
            true
        } else {
            false
        };
        drop(page);
        if changed {
            self.0.changed.notify_waiters();
        }
    }

    /// Settles a `Starting(child_loader)` child frame when `ChildBeginGuard`
    /// drops without `START == "started"` (error, `"absent"`, or cancellation).
    /// Uses `lock_on_drop` so unwinding never double-panics (ADR 0148).
    pub(crate) fn child_settled_on_drop(
        &self,
        session: &TargetSession,
        frame: &FrameId,
        child_loader: &str,
    ) {
        let should_notify = match self.0.page.lock_on_drop() {
            Some(mut page) => {
                if let Some(state) = page
                    .pending_children
                    .get_mut(&(session.clone(), frame.clone()))
                    && matches!(state, ChildPassState::Starting(loader) if loader == child_loader)
                {
                    *state = ChildPassState::Settled(child_loader.to_owned());
                    true
                } else {
                    false
                }
            }
            None => true,
        };
        if should_notify {
            self.0.changed.notify_waiters();
        }
    }

    /// Removes a detached child frame (all sessions holding `frame` when
    /// `removed_from_dom` is `true`, or only `(session, frame)` on a
    /// cross-process swap), waking waiters if any entry was removed.
    pub(crate) fn child_frame_detached(
        &self,
        session: &TargetSession,
        frame: &FrameId,
        removed_from_dom: bool,
    ) {
        let mut page = self.lock();
        let before = page.pending_children.len();
        if removed_from_dom {
            page.pending_children.retain(|(_, id), _| id != frame);
        } else {
            page.pending_children
                .remove(&(session.clone(), frame.clone()));
        }
        let changed = page.pending_children.len() != before;
        drop(page);
        if changed {
            self.0.changed.notify_waiters();
        }
    }

    /// Removes all tracked child-frame entries owned by `session` when the
    /// OOPIF target detaches or its listener exits. Uses `lock_on_drop` so
    /// `ChildSessionGuard::drop` never double-panics (ADR 0148).
    pub(crate) fn child_session_ended(&self, session: &TargetSession) {
        let should_notify = match self.0.page.lock_on_drop() {
            Some(mut page) => {
                let before = page.pending_children.len();
                page.pending_children
                    .retain(|(owner, _), _| owner != session);
                page.pending_children.len() != before
            }
            None => true,
        };
        if should_notify {
            self.0.changed.notify_waiters();
        }
    }

    /// Waits during a Wall refetch until either a Consent wall is recorded for
    /// `expected_loader` (immediate early wake), `expected_loader` is retired,
    /// or BOTH the main frame's first pass (if `Detected`) and every tracked
    /// child frame's first pass have settled (ADR 0048 & ADR 0052; #1071).
    ///
    /// Bounds main-frame detection waits by `main_end` and child-frame waits by
    /// `child_end`. Ordinary navigations keep [`Self::verdict_until`] unchanged.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: it only waits.
    pub(crate) async fn await_refetch_consent_verdict_until(
        &self,
        expected_loader: &str,
        main_end: tokio::time::Instant,
        child_end: tokio::time::Instant,
        clock: Clock,
    ) -> VerdictWait {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let next_end = {
                let page = self.lock();
                if page
                    .wall
                    .as_ref()
                    .is_some_and(|wall| wall.loader == expected_loader)
                {
                    return VerdictWait::Settled;
                }
                if page.parked_spare
                    || !page.runner_active
                    || page.is_past(expected_loader)
                    || page
                        .loader
                        .as_deref()
                        .is_some_and(|current| current != expected_loader)
                {
                    return VerdictWait::Retired;
                }
                let main_pending = page.pass == Some(FirstPass::Detected);
                let has_unsettled_children = page.has_unsettled_children();
                if !main_pending && !has_unsettled_children {
                    return VerdictWait::Settled;
                }
                let now = clock.now();
                if main_pending {
                    if now >= main_end {
                        return VerdictWait::TimedOut;
                    }
                    main_end
                } else {
                    if now >= child_end {
                        return VerdictWait::TimedOut;
                    }
                    child_end
                }
            };
            tokio::select! {
                () = changed => {}
                () = clock.sleep_until(next_end) => {}
            }
        }
    }

    /// Whether the runner's first pass on the page's main document found a
    /// prompt whose verdict is still to come.
    pub(crate) fn pending(&self) -> bool {
        self.lock().pass == Some(FirstPass::Detected)
    }

    /// Waits until `end` on `clock` while the runner's first pass on the
    /// page's main document found a prompt and has not ended, distinguishing
    /// settlement, document retirement (replacement, spare release, closure),
    /// and deadline expiry (#4924). When `expected_loader` is `Some`, if that
    /// loader was already superseded (`past_loaders`), differs from the
    /// current document's loader, or the page is parked in the spare pool,
    /// returns [`VerdictWait::Retired`] immediately without waiting on a
    /// replacement document. Incurs zero wait when no check is pending.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: it only waits.
    pub(crate) async fn verdict_until(
        &self,
        expected_loader: Option<&str>,
        end: tokio::time::Instant,
        clock: Clock,
    ) -> VerdictWait {
        let waited_loader = {
            let page = self.lock();
            if let Some(expected) = expected_loader
                && (page.parked_spare
                    || page.is_past(expected)
                    || page
                        .loader
                        .as_deref()
                        .is_some_and(|current| current != expected))
            {
                return VerdictWait::Retired;
            }
            if page.pass != Some(FirstPass::Detected) {
                return VerdictWait::Settled;
            }
            expected_loader
                .map(str::to_owned)
                .or_else(|| page.loader.clone())
        };
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(outcome) = self.verdict_state(waited_loader.as_deref()) {
                return outcome;
            }
            tokio::select! {
                () = changed => {}
                () = clock.sleep_until(end) => {
                    return self
                        .verdict_state(waited_loader.as_deref())
                        .unwrap_or(VerdictWait::TimedOut);
                }
            }
        }
    }

    fn verdict_state(&self, waited_loader: Option<&str>) -> Option<VerdictWait> {
        let page = self.lock();
        if page.parked_spare {
            return Some(VerdictWait::Retired);
        }
        if waited_loader.is_some() && page.loader.as_deref() != waited_loader {
            return Some(VerdictWait::Retired);
        }
        match page.pass {
            Some(FirstPass::Detected) => None,
            Some(FirstPass::Settled) => Some(VerdictWait::Settled),
            None => Some(VerdictWait::Retired),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Page> {
        self.0.page.lock()
    }
}

/// Per-Session record of consent-set cookies and `localStorage` entries, keyed
/// by registrable domain, together with consent-scope confirmation state
/// (ADR 0048; tickets #2380, #4785).
#[derive(Clone, Debug, Default)]
pub(crate) struct ConsentAcceptedState {
    by_domain: BTreeMap<String, ConsentAcceptedItems>,
    /// Registrable domains where a consent-wall acceptance diff was captured
    /// and verified (even if the diff was empty).
    verified_domains: BTreeSet<String>,
    /// Registrable domains where consent-scope capture timed out/failed or
    /// consent-scope evidence was lost across restart, so saving is unsafe.
    unconfirmed_domains: BTreeSet<String>,
}

impl ConsentAcceptedState {
    /// Records `items` set by a consent acceptance on registrable `domain`,
    /// marking `domain`'s consent scope verified unless an earlier wall on
    /// `domain` already left its scope unconfirmed.
    pub(crate) fn record(&mut self, domain: &str, items: ConsentAcceptedItems) {
        let key = domain.to_ascii_lowercase();
        if !self.unconfirmed_domains.contains(&key) {
            self.verified_domains.insert(key.clone());
        }
        if items.is_empty() {
            return;
        }
        self.by_domain.entry(key).or_default().extend(items);
    }

    /// Marks `domain` as having verified consent-scope evidence (used when
    /// restoring verified metadata from `page_sessions.source`).
    pub(crate) fn mark_verified(&mut self, domain: &str) {
        let key = domain.to_ascii_lowercase();
        if !self.unconfirmed_domains.contains(&key) {
            self.verified_domains.insert(key);
        }
    }

    /// Marks `domain`'s consent scope as unconfirmed (capture timed out/failed
    /// or restart lost consent-scope evidence), clearing any stale verified
    /// entry so a subsequent restart cannot treat a later unconfirmed wall as
    /// verified (#4785).
    pub(crate) fn mark_scope_unconfirmed(&mut self, domain: &str) {
        let key = domain.to_ascii_lowercase();
        self.verified_domains.remove(&key);
        self.unconfirmed_domains.insert(key);
    }

    /// Whether `domain` has verified consent-scope evidence.
    pub(crate) fn is_verified(&self, domain: &str) -> bool {
        self.verified_domains.contains(&domain.to_ascii_lowercase())
    }

    /// Whether any accepted consent wall in this Session lacks confirmed
    /// consent-scope evidence (#4785).
    pub(crate) fn has_unconfirmed_scope(&self) -> bool {
        !self.unconfirmed_domains.is_empty()
    }

    /// Registrable domains with verified consent-scope evidence.
    pub(crate) fn verified_domains(&self) -> &BTreeSet<String> {
        &self.verified_domains
    }

    /// Registrable domains whose consent-scope evidence is unconfirmed.
    pub(crate) fn unconfirmed_domains(&self) -> &BTreeSet<String> {
        &self.unconfirmed_domains
    }

    /// Whether no domain has recorded consent-set items.
    pub(crate) fn is_empty(&self) -> bool {
        self.by_domain.is_empty()
    }

    /// Iterates `(registrable_domain, items)` pairs.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &ConsentAcceptedItems)> {
        self.by_domain
            .iter()
            .map(|(domain, items)| (domain.as_str(), items))
    }
}

#[cfg(test)]
mod tests;
