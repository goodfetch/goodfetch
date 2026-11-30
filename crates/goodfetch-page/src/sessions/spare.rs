//! Spare browser pages held by a Session between crawl requests (ADR 0143;
//! #2182): a crawl handler's browser page that finished cleanly in a healthy
//! state stays open in its Session so the Session's next request reuses the
//! same target, CDP session, interception, live hiding and Consent prompt
//! runner with zero set-up commands.
//!
//! Under `live` (default), the Spare page stays on its last document and a
//! [`SpareNavigationGate`] refuses any self-started main-frame navigation and
//! closes the page. Under `blank`, release navigates the page to
//! `about:blank` (counted in `C7.release_commands`). Release work (removing
//! armed init scripts, disabling `Runtime` if `page.on` enabled it, and
//! optional `about:blank`) runs off the attempt's return path as a child task
//! of the Page's owner.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use goodfetch_engine::CallError;
use goodfetch_protocol::connection::ClosedValue;
use goodfetch_protocol::governor::{GovernorLevel, PressureSource, WorkKind};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use serde_json::json;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use super::life::Ending;
use super::lifecycle::PageEffect;
use super::{OpenPage, Session, Sessions};
use crate::browser_run::BrowserRun;
use crate::cdp::TargetId;
use crate::cdp::driver::counted_as_releasing;
use crate::page_value::{
    Admission, DocumentJudgment, DocumentResponse, Navigation, NavigationGate, Observer, PageValue,
    Reader, Refusal, ReleaseOptions, Sending, SparePageMode,
};
use crate::pool::Pool;
use crate::trace;

/// Why a Spare page closed (ADR 0143; #2182), logged at `debug` and recorded
/// in the Run trace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpareCloseReason {
    /// Its Session retired or closed.
    SessionRetired,
    /// Its browser was recycled or shed.
    BrowserRecycled,
    /// Its `crawl.browser.spare_page_idle` timeout elapsed with no request.
    IdleTimeout,
    /// Under `live`, its document tried to navigate on its own.
    SelfNavigation,
    /// A Resource governor sample found memory at `pressure` or `critical`.
    MemoryPressure,
    /// Another Session of the same Run waited for a `browser_page` admission.
    SessionWaited,
    /// Another Run needed `browser_page` admissions from this Run's share.
    OtherRun,
    /// The Resource governor lowered its `browser_page` target below in-use.
    LoweredCount,
}

impl SpareCloseReason {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::SessionRetired => "session_retired",
            Self::BrowserRecycled => "browser_recycled",
            Self::IdleTimeout => "idle_timeout",
            Self::SelfNavigation => "self_navigation",
            Self::MemoryPressure => "memory_pressure",
            Self::SessionWaited => "session_waited",
            Self::OtherRun => "other_run",
            Self::LoweredCount => "lowered_count",
        }
    }
}

/// Logs and records a Spare page's close reason in the Run trace (ADR 0143).
pub(super) fn record_spare_close(
    run: &BrowserRun,
    session: &SessionId,
    page_id: &PageId,
    reason: SpareCloseReason,
) {
    tracing::debug!(
        session_id = %session.0,
        page_id = %page_id.0,
        reason = reason.as_str(),
        "closing a Spare page"
    );
    let trace = run.trace.clone();
    let entry = json!({
        "action": "spare_page_closed",
        "session_id": session,
        "page_id": page_id,
        "reason": reason.as_str(),
    });
    run.identity.spawn(async move {
        trace::provenance(&trace, entry).await;
    });
}

/// Monotonic release-order sequence for Spare pages across the engine so
/// reuse takes the newest Spare page (LIFO) and eviction closes the oldest
/// Spare page across the Run (FIFO).
#[expect(
    clippy::disallowed_types,
    reason = "single monotonic counter for Spare page release order, never paired with any lock (ADR 0060)"
)]
static NEXT_SPARE_ORDER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_spare_order() -> u64 {
    NEXT_SPARE_ORDER.fetch_add(1, Ordering::Relaxed)
}

/// Shared counter tracking how many Spare-page evictions of a Run are
/// currently closing asynchronously before their governor `Permit` drops.
#[derive(Clone, Default)]
pub(super) struct EvictingSpares(
    #[expect(
        clippy::disallowed_types,
        reason = "single per-Run atomic in-flight eviction count, never locked or held across `.await` (ADR 0060)"
    )]
    Arc<std::sync::atomic::AtomicU32>,
);

impl EvictingSpares {
    pub(super) fn count(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }

    pub(super) fn begin(&self) -> EvictingGuard {
        self.0.fetch_add(1, Ordering::AcqRel);
        EvictingGuard(self.clone())
    }
}

/// Decrements [`EvictingSpares`] once the evicted Spare page's `Permit` drops.
pub(super) struct EvictingGuard(EvictingSpares);

impl Drop for EvictingGuard {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Installed as the [`NavigationGate`] on a `live` Spare page (ADR 0143):
/// refuses every main-frame navigation the idle document starts on its own
/// and wakes the Spare watcher so the page closes with `self_navigation`.
#[derive(Debug)]
struct SpareNavigationGate {
    notify: Arc<Notify>,
    #[expect(
        clippy::disallowed_types,
        reason = "single atomic trip flag paired with Notify, never locked (ADR 0060)"
    )]
    tripped: Arc<std::sync::atomic::AtomicBool>,
}

impl SpareNavigationGate {
    #[expect(
        clippy::disallowed_types,
        reason = "single atomic trip flag paired with Notify, never locked (ADR 0060)"
    )]
    fn new(notify: Arc<Notify>, tripped: Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self { notify, tripped }
    }
}

impl NavigationGate for SpareNavigationGate {
    fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
        self.tripped.store(true, Ordering::Release);
        self.notify.notify_one();
        Box::pin(async move {
            Err(Refusal::Aborted {
                message: "a Spare page cannot navigate on its own".to_owned(),
            })
        })
    }

    fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
        Box::pin(std::future::ready(()))
    }

    fn judge_document<'a>(&'a self, _response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn reads_document_body(&self) -> bool {
        false
    }
}

/// One Spare page held by its Session until its next request reuses it or an
/// eviction, idle timeout, self-navigation, recycle, or retirement closes it.
pub(super) struct SparePage {
    pub(super) order: u64,
    pub(super) last_page_id: PageId,
    pub(super) page: OpenPage,
    pub(super) cancel: CancellationToken,
    pub(super) ready: watch::Receiver<Option<bool>>,
}

/// The Spare pages a Session holds, newest at the back (LIFO reuse, FIFO
/// eviction).
#[derive(Default)]
pub(super) struct SessionSpares {
    inner: crate::sync::Mutex<SparesInner>,
}

#[derive(Default)]
struct SparesInner {
    pages: Vec<SparePage>,
    ended: bool,
}

impl SessionSpares {
    pub(super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            inner: crate::sync::Mutex::owned(SparesInner::default(), owner),
        }
    }

    /// Pushes `spare` unless the Session already ended; returns `Err(spare)`
    /// when ended so the caller closes it immediately outside the lock.
    pub(super) fn push(&self, spare: SparePage) -> Result<(), Box<SparePage>> {
        let mut inner = self.inner.lock();
        if inner.ended {
            return Err(Box::new(spare));
        }
        inner.pages.push(spare);
        Ok(())
    }

    /// Pops the newest Spare page (LIFO) for reuse by its Session's next
    /// request (ADR 0143).
    pub(super) fn take_newest(&self) -> Option<SparePage> {
        self.inner.lock().pages.pop()
    }

    /// Returns the release order of the oldest Spare page held by this Session,
    /// if any, without removing it.
    pub(super) fn oldest_order(&self) -> Option<u64> {
        self.inner.lock().pages.first().map(|spare| spare.order)
    }

    /// Removes and returns the Spare page with release order `order`, if still
    /// present.
    pub(super) fn take_by_order(&self, order: u64) -> Option<SparePage> {
        let mut inner = self.inner.lock();
        let position = inner.pages.iter().position(|spare| spare.order == order)?;
        Some(inner.pages.remove(position))
    }

    /// Removes and returns the Spare page driving `target`, if still present
    /// (used when a Spare page's target crashes or is destroyed in the browser).
    pub(super) fn take_by_target(&self, target: &TargetId) -> Option<SparePage> {
        let mut inner = self.inner.lock();
        let position = inner
            .pages
            .iter()
            .position(|spare| spare.page.driver.target() == *target)?;
        Some(inner.pages.remove(position))
    }

    /// Drains all Spare pages sitting in browsers that are no longer `Serving`.
    pub(super) fn take_recycled(&self) -> Vec<SparePage> {
        let mut inner = self.inner.lock();
        let mut recycled = Vec::new();
        let mut keep = Vec::with_capacity(inner.pages.len());
        for spare in inner.pages.drain(..) {
            if spare.page.in_browser.is_recycled() {
                recycled.push(spare);
            } else {
                keep.push(spare);
            }
        }
        inner.pages = keep;
        recycled
    }

    /// Drains all Spare pages without marking the Session ended (used on
    /// memory pressure).
    pub(super) fn take_all(&self) -> Vec<SparePage> {
        std::mem::take(&mut self.inner.lock().pages)
    }

    /// Marks the Session ended so no future Spare page is accepted and drains
    /// all held Spare pages.
    pub(super) fn end(&self) -> Vec<SparePage> {
        let mut inner = self.inner.lock();
        inner.ended = true;
        std::mem::take(&mut inner.pages)
    }
}

/// Closes a Spare page's owner parts synchronously (without touching the open
/// `PageOwners` table, which already dropped its old ID at release).
pub(super) fn close_spare_parts(spare: &SparePage) {
    spare.cancel.cancel();
    let owner = &spare.page.owner;
    owner.consent_walls().new_document();
    owner.events().close();
    owner.dialogs().close();
    owner.interception().close();
}

impl Sessions {
    /// Releases a crawl handler's browser page `page_id` back to its Session
    /// as a Spare page when `options` and the page's health allow it,
    /// otherwise closes it off the caller's path (ADR 0143; #2182).
    pub(crate) fn release_pool_page(&self, page_id: &PageId, options: ReleaseOptions) {
        let Some(page) = self.index.page(page_id) else {
            return;
        };
        let Some(open) = self.index.session(&page.session) else {
            return;
        };
        let healthy = options.reuse
            && options.healthy
            && page.life.open()
            && !page.driver.is_lost()
            && !page.in_browser.is_held()
            && !page.owner.dialogs().has_open_dialog()
            && !page.has_open_popup()
            && open.life.serves()
            && !page.in_browser.is_recycled()
            && !page.owner.events().started_download();
        if !healthy {
            if options.reuse && options.healthy && page.in_browser.is_recycled() {
                record_spare_close(
                    &open.run,
                    &page.session,
                    page_id,
                    SpareCloseReason::BrowserRecycled,
                );
            }
            self.close_page_detached(page_id);
            return;
        }
        // Check governor demand right now: if memory is under pressure, the
        // Run owes browser pages, or another Session of this Run is waiting,
        // close immediately instead of holding a Spare page.
        if let Some(reason) = Self::release_demand_reason(&open) {
            record_spare_close(&open.run, &page.session, page_id, reason);
            let guard = open.evicting_spares.begin();
            self.close_page_detached_with_guard(page_id, guard);
            return;
        }
        if page.life.release_to_spare().is_err() {
            self.close_page_detached(page_id);
            return;
        }
        // Remove the released Page ID from the open-page tables synchronously
        // so any subsequent call on the old Page ID immediately raises `closed`.
        let _ = self.index.remove_page(page_id);
        let _ = self.page_owners.take(page_id);
        page.admission().set_spare(true);
        page.life.renamed(page_id.clone(), None);
        page.driver.replace_reader(None);
        let self_nav = Arc::new(Notify::new());
        #[expect(
            clippy::disallowed_types,
            reason = "single atomic trip flag paired with Notify, never locked (ADR 0060)"
        )]
        let self_nav_tripped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        match options.spare_page {
            SparePageMode::Live => {
                page.driver
                    .replace_value(PageValue::gate_only(SpareNavigationGate::new(
                        Arc::clone(&self_nav),
                        Arc::clone(&self_nav_tripped),
                    )));
            }
            SparePageMode::Blank => {
                page.driver.replace_value(PageValue::empty());
            }
        }
        page.owner.clear_for_release();
        let order = next_spare_order();
        let cancel = CancellationToken::new();
        let (ready_tx, ready_rx) = watch::channel(None);
        let spare = SparePage {
            order,
            last_page_id: page_id.clone(),
            page: page.clone(),
            cancel: cancel.clone(),
            ready: ready_rx,
        };
        if let Err(spare) = open.spares.push(spare) {
            Self::close_spare_page(&open, *spare, Some(SpareCloseReason::SessionRetired), None);
            return;
        }
        spawn_spare_release_task(
            Arc::clone(&open),
            &page,
            options,
            order,
            cancel,
            ready_tx,
            self_nav,
            self_nav_tripped,
        );
    }

    /// Checks whether governor demand requires closing a releasing page
    /// immediately rather than keeping it as a Spare page.
    fn release_demand_reason(open: &Session) -> Option<SpareCloseReason> {
        let share = open.run.governor.share();
        let (level, source) = *share.sample_pressure().borrow();
        if is_memory_pressure(level, source) {
            return Some(SpareCloseReason::MemoryPressure);
        }
        let (owed_for_target, owed_to_runs) = share.owes_detail();
        let evicting = open.evicting_spares.count();
        let total_owed = owed_for_target.saturating_add(owed_to_runs);
        if total_owed > evicting {
            return Some(if owed_for_target > evicting {
                SpareCloseReason::LoweredCount
            } else {
                SpareCloseReason::OtherRun
            });
        }
        if share.waits(WorkKind::BrowserPage) {
            return Some(SpareCloseReason::SessionWaited);
        }
        None
    }

    /// Tries to take the newest healthy Spare page from `open` (`session`) for
    /// its next request carrying `value`, `reader`, and `observer` (ADR 0143).
    /// Returns `Some(new_page_id)` on reuse, or `None` when no usable Spare
    /// page is available so the caller opens a fresh page target.
    pub(super) async fn try_take_spare_page(
        &self,
        session: &SessionId,
        open: &Arc<Session>,
        value: &PageValue,
        reader: Option<Reader>,
        observer: Option<Observer>,
    ) -> Result<Option<PageId>, CallError> {
        let page_check = open.checking(value.page_check())?;
        while let Some(spare) = open.spares.take_newest() {
            spare.cancel.cancel();
            spare.page.admission().set_spare(false);
            let ready = {
                let mut rx = spare.ready.clone();
                rx.wait_for(Option::is_some).await.ok().and_then(|v| *v)
            };
            if ready != Some(true)
                || spare.page.driver.is_lost()
                || spare.page.in_browser.is_recycled()
                || !open.life.serves()
            {
                let reason = spare
                    .page
                    .in_browser
                    .is_recycled()
                    .then_some(SpareCloseReason::BrowserRecycled);
                Self::close_spare_page(open, spare, reason, None);
                continue;
            }
            if spare.page.life.reuse_from_spare().is_err() {
                Self::close_spare_page(open, spare, None, None);
                continue;
            }
            let next = {
                let mut state = self.state.lock().await;
                super::session_pages::next_page_id(&mut state)
            };
            let owner = spare.page.owner.for_request(&next);
            let renamed = OpenPage {
                owner: owner.clone(),
                page_check: Arc::clone(&page_check),
                ..spare.page.clone()
            };
            owner.request_part().replace_request(next.clone());
            owner.events().replace_observer(observer.clone());
            spare
                .page
                .life
                .renamed(next.clone(), value.lease().cloned());
            open.interception.replace_worker_value(value.clone());
            spare.page.driver.replace_value(value.clone());
            spare.page.driver.replace_reader(reader.clone());
            self.page_owners.kept(next.clone(), owner);
            if !open.pages.hold(next.clone(), renamed) {
                self.page_owners.close(std::slice::from_ref(&next));
                Self::close_spare_page(open, spare, Some(SpareCloseReason::SessionRetired), None);
                return Ok(None);
            }
            if !self.index.kept(&next, (session, open)) {
                self.page_owners.close(std::slice::from_ref(&next));
                let _ = self.index.remove_page(&next);
                Self::close_spare_page(open, spare, Some(SpareCloseReason::SessionRetired), None);
                return Ok(None);
            }
            spare.page.in_browser.record_request_served();
            return Ok(Some(next));
        }
        Ok(None)
    }

    /// Closes a Spare page that was already removed from its Session's
    /// `spares`, on a task of its Session's owner (waited for by retirement
    /// and Run end).
    pub(super) fn close_spare_page(
        open: &Arc<Session>,
        spare: SparePage,
        reason: Option<SpareCloseReason>,
        evicting: Option<EvictingGuard>,
    ) {
        if let Some(reason) = reason {
            record_spare_close(&open.run, &spare.page.session, &spare.last_page_id, reason);
        }
        close_spare_parts(&spare);
        let effect = spare.page.life.end(&Ending::Closed(ClosedValue::Page));
        let span = open.run.identity.span().clone();
        open.owner.spawn(
            async move {
                if matches!(effect, Ok(PageEffect::Close)) {
                    spare.page.driver.close().await;
                    let _ = spare.page.life.end(&Ending::Destroyed);
                }
                // Drop the SparePage (releasing its governor Permit and
                // InBrowser) BEFORE dropping the EvictingGuard so the
                // governor sees the returned permit before evicting_spares
                // decrements.
                drop(spare);
                drop(evicting);
            }
            .instrument(span),
        );
    }

    /// Closes an open page detached (like `close_page_detached`) while holding
    /// an [`EvictingGuard`] until the page's governor permit drops.
    fn close_page_detached_with_guard(&self, page_id: &PageId, evicting: EvictingGuard) {
        let Some(page) = self.index.page(page_id) else {
            drop(evicting);
            return;
        };
        let Some(open) = self.index.session(&page.session) else {
            drop(evicting);
            return;
        };
        let Ok(effect) = page.life.end(&Ending::Closed(ClosedValue::Page)) else {
            drop(evicting);
            return;
        };
        let sessions = self.clone();
        let span = page.run.identity.span().clone();
        open.owner.spawn(
            async move {
                match effect {
                    PageEffect::Close => {
                        page.driver.close().await;
                        if let Ok(destroyed) = page.life.end(&Ending::Destroyed) {
                            sessions.page_ended(&page.run, &page.life, destroyed).await;
                        }
                    }
                    other => sessions.page_ended(&page.run, &page.life, other).await,
                }
                drop(page);
                drop(evicting);
            }
            .instrument(span),
        );
    }

    /// Evicts the oldest Spare page across all Sessions of `run_id` with
    /// `reason`, returning `true` if one was evicted.
    pub(super) fn evict_oldest_spare(
        &self,
        run_id: &RunId,
        reason: SpareCloseReason,
        evicting: &EvictingSpares,
    ) -> bool {
        let sessions = self.index.sessions_of(run_id);
        let oldest = sessions
            .into_iter()
            .filter_map(|(_, open)| {
                let order = open.spares.oldest_order()?;
                Some((order, open))
            })
            .min_by_key(|(order, _)| *order);
        let Some((order, open)) = oldest else {
            return false;
        };
        let Some(spare) = open.spares.take_by_order(order) else {
            return false;
        };
        let guard = evicting.begin();
        Self::close_spare_page(&open, spare, Some(reason), Some(guard));
        true
    }

    /// Watches the Run's governor pressure, owed browser-page count, and
    /// browser pool recycling so Spare pages close promptly under memory
    /// pressure, governor demand, or browser recycling (ADR 0143; #2182).
    pub(super) fn watch_spares(
        &self,
        run: &Arc<BrowserRun>,
        pool: &Pool,
        evicting: EvictingSpares,
    ) {
        let sessions = self.clone();
        let run_owned = Arc::clone(run);
        let mut pressure = run.governor.share().sample_pressure();
        let mut recycled = pool.recycled();
        let stopping = run.identity.owner().child_token();
        let run_id = run.identity.id().clone();
        let span = run.identity.span().clone();
        run.identity.spawn(
            async move {
                let share = run_owned.governor.share();
                loop {
                    tokio::select! {
                        biased;
                        () = stopping.cancelled() => return,
                        changed = pressure.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            let (level, source) = *pressure.borrow_and_update();
                            if is_memory_pressure(level, source) {
                                for (_, open) in sessions.index.sessions_of(&run_id) {
                                    for spare in open.spares.take_all() {
                                        let guard = evicting.begin();
                                        Self::close_spare_page(
                                            &open,
                                            spare,
                                            Some(SpareCloseReason::MemoryPressure),
                                            Some(guard),
                                        );
                                    }
                                    for kept in open.hop_pages.take_all() {
                                        Self::close_kept_hop_page(&open, kept);
                                    }
                                }
                            }
                        }
                        () = share.owes_more() => {
                            let (owed_for_target, owed_to_runs) = share.owes_detail();
                            let mut already = evicting.count();
                            let total = owed_for_target.saturating_add(owed_to_runs);
                            while already < total {
                                let reason = if already < owed_for_target {
                                    SpareCloseReason::LoweredCount
                                } else {
                                    SpareCloseReason::OtherRun
                                };
                                if !sessions.evict_oldest_spare(&run_id, reason, &evicting) {
                                    break;
                                }
                                already += 1;
                            }
                        }
                        changed = recycled.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            let _ = *recycled.borrow_and_update();
                            for (_, open) in sessions.index.sessions_of(&run_id) {
                                for spare in open.spares.take_recycled() {
                                    Self::close_spare_page(
                                        &open,
                                        spare,
                                        Some(SpareCloseReason::BrowserRecycled),
                                        None,
                                    );
                                }
                                for kept in open.hop_pages.take_recycled() {
                                    Self::close_kept_hop_page(&open, kept);
                                }
                            }
                        }
                    }
                }
            }
            .instrument(span),
        );
    }

    /// Drains and closes any Spare page of `open` matching `target` (used when
    /// a Spare page's target crashes or is destroyed in the browser).
    pub(super) fn drop_dead_spare(open: &Session, target: &TargetId) {
        if let Some(spare) = open.spares.take_by_target(target) {
            close_spare_parts(&spare);
            drop(spare);
        }
    }
}

/// Runs a Spare page's detached release cleanup (`remove_for_release`,
/// `disable_runtime_for_release`, optional `about:blank`) and watches for
/// idle timeout or self-started navigations until reuse or eviction.
#[expect(
    clippy::disallowed_types,
    clippy::too_many_arguments,
    reason = "single atomic self-navigation trip flag paired with Notify (ADR 0060)"
)]
fn spawn_spare_release_task(
    open_session: Arc<Session>,
    page: &OpenPage,
    options: ReleaseOptions,
    order: u64,
    cancel: CancellationToken,
    ready_tx: watch::Sender<Option<bool>>,
    self_nav: Arc<Notify>,
    self_nav_tripped: Arc<std::sync::atomic::AtomicBool>,
) {
    let release_owner = page.owner.clone();
    let release_driver = page.driver.clone();
    let release_clock = page.clock;
    let release_in_browser = Arc::clone(&page.in_browser);
    page.owner.tasks().spawn(async move {
        let cleaned = counted_as_releasing(async {
            if !release_owner.init_scripts().remove_for_release().await {
                return false;
            }
            if !release_owner.events().disable_runtime_for_release().await {
                return false;
            }
            if options.spare_page == SparePageMode::Blank
                && release_driver.navigate_blank().await.is_err()
            {
                return false;
            }
            true
        })
        .await;
        let self_navigated = self_nav_tripped.load(Ordering::Acquire);
        let recycled = release_in_browser.is_recycled();
        if !cleaned || self_navigated || recycled || release_driver.is_lost() {
            let _ = ready_tx.send_replace(Some(false));
            if let Some(spare) = open_session.spares.take_by_order(order) {
                let reason = if self_navigated {
                    Some(SpareCloseReason::SelfNavigation)
                } else if recycled {
                    Some(SpareCloseReason::BrowserRecycled)
                } else {
                    None
                };
                Sessions::close_spare_page(&open_session, spare, reason, None);
            }
            return;
        }
        let _ = ready_tx.send_replace(Some(true));
        let idle = async {
            match options.idle_timeout {
                Some(timeout) => release_clock.sleep(timeout).await,
                None => std::future::pending().await,
            }
        };
        let live_self_nav = async {
            if options.spare_page != SparePageMode::Live {
                std::future::pending::<()>().await;
            }
            tokio::select! {
                () = self_nav.notified() => {}
                () = release_owner.events().wait_for_document_change() => {}
            }
        };
        let reason = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            () = live_self_nav => SpareCloseReason::SelfNavigation,
            () = idle => SpareCloseReason::IdleTimeout,
        };
        if let Some(spare) = open_session.spares.take_by_order(order) {
            Sessions::close_spare_page(&open_session, spare, Some(reason), None);
        }
    });
}

/// Whether a governor sample's `(level, source)` represents memory pressure
/// (`Memory` or `HostMemory` at `Pressure` or `Critical`, ADR 0143).
pub(super) fn is_memory_pressure(level: GovernorLevel, source: Option<PressureSource>) -> bool {
    matches!(level, GovernorLevel::Pressure | GovernorLevel::Critical)
        && matches!(
            source,
            Some(PressureSource::Memory | PressureSource::HostMemory)
        )
}
