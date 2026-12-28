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

use goodfetch_protocol::connection::ClosedValue;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::{PageId, SessionId};
use serde_json::json;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use super::life::Ending;
use super::lifecycle::PageEffect;
use super::spare_store::{SparePage, close_spare_parts};
use super::{EvictingGuard, Mutex, OpenPage, Session, State, is_memory_pressure};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::counted_as_releasing;
use crate::page_value::{
    Admission, DocumentJudgment, DocumentResponse, Navigation, NavigationGate, PageValue, Refusal,
    ReleaseOptions, Sending, SparePageMode,
};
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
    if !run.trace.logs_provenance() {
        return;
    }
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

/// Closes a popped [`SparePage`] if `try_take_spare_page` is cancelled while
/// awaiting its release task or `Sessions.state`, preventing target and
/// `PageOwner` leaks.
struct PendingSpareTake<'a> {
    open: &'a Arc<Session>,
    spare: Option<SparePage>,
}

impl Drop for PendingSpareTake<'_> {
    fn drop(&mut self) {
        if let Some(spare) = self.spare.take() {
            close_spare_page(self.open, spare, None, None);
        }
    }
}

/// Parks a released browser page in `open.spares` and spawns its detached
/// release cleanup and idle/self-navigation watcher (ADR 0143; #2182).
pub(super) fn park_spare_page(
    open: &Arc<Session>,
    page: &OpenPage,
    page_id: &PageId,
    options: ReleaseOptions,
    pruned: crate::recovery::PrunedPageProvenance,
) {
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
    // `Sessions::release_pool_page` already ran `page.owner.clear_for_release()`
    // before draining and pruning navigation Provenance so Consent walls are
    // fenced once in the right order (ADR 0143, ADR 0146).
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
        close_spare_page_with_provenance(
            open,
            *spare,
            Some(SpareCloseReason::SessionRetired),
            None,
            pruned,
        );
        return;
    }
    spawn_spare_release_task(
        Arc::clone(open),
        page,
        options,
        order,
        cancel,
        ready_tx,
        self_nav,
        self_nav_tripped,
        pruned,
    );
}

/// Checks whether governor demand requires closing a releasing page
/// immediately rather than keeping it as a Spare page.
pub(super) fn release_demand_reason(open: &Session) -> Option<SpareCloseReason> {
    let share = open.run.governor.share();
    let (level, source) = *share.sample_pressure().borrow();
    if is_memory_pressure(level, source) {
        return Some(SpareCloseReason::MemoryPressure);
    }
    let owed = share.owes_detail();
    let evicting = open.evicting_spares.count();
    if owed.total() > evicting {
        return Some(if owed.for_lowered_target > evicting {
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

/// Pops the newest healthy Spare page from `open.spares`, awaits its release
/// cleanup and optional `Fetch` enablement, allocates its next [`PageId`] from
/// `state`, and transitions its lifecycle out of `Spare` (ADR 0143).
///
/// # Cancel safety
///
/// Fully cancel-safe: dropping the future at any `.await` closes the popped
/// [`SparePage`] via [`PendingSpareTake`].
pub(super) async fn take_ready_spare(
    open: &Arc<Session>,
    state: &Mutex<State>,
    needs_fetch: bool,
) -> Option<(SparePage, PageId)> {
    while let Some(spare) = open.spares.take_newest() {
        spare.cancel.cancel();
        spare.page.admission().set_spare(false);
        let mut pending = PendingSpareTake {
            open,
            spare: Some(spare),
        };
        let ready = {
            let mut rx = pending
                .spare
                .as_ref()
                .expect("invariant: spare held across wait")
                .ready
                .clone();
            rx.wait_for(Option::is_some).await.ok().and_then(|v| *v)
        };
        let spare_ref = pending
            .spare
            .as_ref()
            .expect("invariant: spare still held after wait");
        if ready != Some(true)
            || spare_ref.page.driver.is_lost()
            || spare_ref.page.in_browser.is_recycled()
            || !open.life.serves()
        {
            let reason = spare_ref
                .page
                .in_browser
                .is_recycled()
                .then_some(SpareCloseReason::BrowserRecycled);
            let spare = pending.spare.take().expect("invariant: spare held");
            close_spare_page(open, spare, reason, None);
            continue;
        }
        if needs_fetch
            && spare_ref
                .page
                .owner
                .interception()
                .ensure_fetch()
                .await
                .is_err()
        {
            let spare = pending.spare.take().expect("invariant: spare held");
            close_spare_page(open, spare, None, None);
            continue;
        }
        let next = {
            let mut state = state.lock().await;
            super::session_pages::next_page_id(&mut state)
        };
        // Past the last `.await`: disarm the cancel-safety drop guard.
        let spare = pending.spare.take().expect("invariant: spare held");
        if spare.page.life.reuse_from_spare().is_err() {
            close_spare_page(open, spare, None, None);
            continue;
        }
        return Some((spare, next));
    }
    None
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
    close_spare_page_with_provenance(
        open,
        spare,
        reason,
        evicting,
        crate::recovery::PrunedPageProvenance::default(),
    );
}

fn close_spare_page_with_provenance(
    open: &Arc<Session>,
    spare: SparePage,
    reason: Option<SpareCloseReason>,
    evicting: Option<EvictingGuard>,
    pruned: crate::recovery::PrunedPageProvenance,
) {
    if let Some(reason) = reason {
        record_spare_close(&open.run, &spare.page.session, &spare.last_page_id, reason);
    }
    close_spare_parts(&spare);
    let effect = spare.page.life.end(&Ending::Closed(ClosedValue::Page));
    let span = open.run.identity.span().clone();
    let run = Arc::clone(&open.run);
    open.owner.spawn(
        async move {
            if !pruned.is_empty() {
                crate::recovery::emit_pruned_page_provenance(&run, pruned).await;
            }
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
    pruned: crate::recovery::PrunedPageProvenance,
) {
    let release_owner = page.owner.clone();
    let release_driver = page.driver.clone();
    let release_clock = page.clock;
    let release_in_browser = Arc::clone(&page.in_browser);
    // Capture the document generation BEFORE spawning and BEFORE
    // `counted_as_releasing` so a non-Fetch main-frame commit during release
    // cleanup is never missed on a `live` Spare page (ADR 0143).
    let doc_baseline = page.owner.events().document_generation();
    page.owner.tasks().spawn(async move {
        if !pruned.is_empty() {
            crate::recovery::emit_pruned_page_provenance(&open_session.run, pruned).await;
        }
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
        let doc_changed = options.spare_page == SparePageMode::Live
            && release_owner.events().document_generation() > doc_baseline;
        let self_navigated = self_nav_tripped.load(Ordering::Acquire) || doc_changed;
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
                close_spare_page(&open_session, spare, reason, None);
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
                () = release_owner.events().wait_for_document_change_since(doc_baseline) => {}
            }
        };
        let reason = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            () = live_self_nav => SpareCloseReason::SelfNavigation,
            () = idle => SpareCloseReason::IdleTimeout,
        };
        if let Some(spare) = open_session.spares.take_by_order(order) {
            close_spare_page(&open_session, spare, Some(reason), None);
        }
    });
}
