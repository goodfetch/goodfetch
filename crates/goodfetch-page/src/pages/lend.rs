//! Page lending handlers (`page.lend`, `cdp_endpoint.close`; ADRs 0003, 0017,
//! 0067, 0089 and 0099; tickets #254 and #749).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::audit::Origin;
use goodfetch_engine::governor::PageHold;
use goodfetch_engine::lease::{AttachCutNotice, AttachReservation};
use goodfetch_engine::runs::ExternalDriverGuard;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::audit::{Actor, LENT_PAGE_ATTACHED, LENT_PAGE_ENDED};
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::lend::{
    AttachCutReason, CDP_ENDPOINT_CLOSE, CdpEndpointCloseParams, CdpEndpointClosed, CdpEndpointId,
    CdpEndpointOpened, PAGE_LEND, PageLendParams,
};
use serde_json::json;

use super::{Pages, check_chromium_family, check_lease, in_call};
use crate::approvals::record_login_audit;
use crate::cdp::driver::OtherCodeGuard;
use crate::lending::{self, AsyncCallback, DetachedCallback, LendEndpoint, LendHandle, LendStart};
use crate::pool::Hold;
use crate::sessions::OpenPage;
use crate::sync::Mutex;
use crate::trace;

/// Active lending endpoints across open pages.
#[derive(Clone, Default)]
pub(super) struct ActiveLends {
    inner: Arc<Mutex<LendRegistry<Arc<OpenLend>>>>,
}

struct LendRegistry<T> {
    next_id: u64,
    lends: BTreeMap<CdpEndpointId, LendSlot<T>>,
}

impl<T> Default for LendRegistry<T> {
    fn default() -> Self {
        Self {
            next_id: 0,
            lends: BTreeMap::new(),
        }
    }
}

enum LendSlot<T> {
    /// `lend_page` inserted the endpoint and its guards; `finalizing` becomes
    /// `true` once `finish_lend` starts teardown while keeping the handle
    /// visible to concurrent `close_lend` calls until teardown completes.
    Active { open: T, finalizing: bool },
    /// `finish_lend` started before `lend_page` could insert `OpenLend`; the
    /// late `insert_unless_finalized` removes this tombstone and drops its
    /// `OpenLend` instead of leaking guards.
    FinalizedBeforeInsert,
}

impl<T> LendRegistry<T> {
    fn next_id(&mut self, page_id: &PageId) -> CdpEndpointId {
        self.next_id += 1;
        CdpEndpointId(format!("{}.lend-{}", page_id.0, self.next_id))
    }

    fn insert_unless_finalized(&mut self, id: CdpEndpointId, open: T) -> bool {
        if matches!(self.lends.get(&id), Some(LendSlot::FinalizedBeforeInsert)) {
            self.lends.remove(&id);
            return false;
        }
        self.lends.insert(
            id,
            LendSlot::Active {
                open,
                finalizing: false,
            },
        );
        true
    }

    fn get(&self, id: &CdpEndpointId) -> Option<&T> {
        match self.lends.get(id) {
            Some(LendSlot::Active { open, .. }) => Some(open),
            Some(LendSlot::FinalizedBeforeInsert) | None => None,
        }
    }

    fn begin_finalize(&mut self, id: &CdpEndpointId) -> bool {
        match self.lends.get_mut(id) {
            Some(LendSlot::Active { finalizing, .. }) => {
                if *finalizing {
                    return false;
                }
                *finalizing = true;
                true
            }
            Some(LendSlot::FinalizedBeforeInsert) => false,
            None => {
                self.lends
                    .insert(id.clone(), LendSlot::FinalizedBeforeInsert);
                true
            }
        }
    }

    fn finish_remove(&mut self, id: &CdpEndpointId) -> Option<T> {
        if matches!(self.lends.get(id), Some(LendSlot::Active { .. }))
            && let Some(LendSlot::Active { open, .. }) = self.lends.remove(id)
        {
            return Some(open);
        }
        None
    }

    fn abort_uninserted(&mut self, id: &CdpEndpointId) {
        if matches!(self.lends.get(id), Some(LendSlot::FinalizedBeforeInsert)) {
            self.lends.remove(id);
        }
    }
}

struct OpenLend {
    id: CdpEndpointId,
    endpoint: LendEndpoint,
    /// Holds the Session reservation in Foxhound's Session pool (or the
    /// Browser host's active lease entry) until the attach ends (ADR 0003).
    _reservation: Option<AttachReservation>,
    /// Marks the page as readable by external code while lent so Secrets are
    /// refused and results are marked unguarded (ADRs 0089, 0092).
    _other_code: OtherCodeGuard,
    /// Holds the page's browser for area 3's pool while lent.
    _pool_hold: Hold,
    /// Keeps the Run's Effect window aware that external code may drive the
    /// browser so both already-open and newly-opened Effects count as sent
    /// while lent (ADRs 0089, 0106).
    _external_driver: ExternalDriverGuard,
}

impl ActiveLends {
    fn next_id(&self, page_id: &PageId) -> CdpEndpointId {
        self.inner.lock().next_id(page_id)
    }

    fn insert_unless_finalized(&self, open: Arc<OpenLend>) -> bool {
        self.inner
            .lock()
            .insert_unless_finalized(open.id.clone(), open)
    }

    fn handle(&self, id: &CdpEndpointId) -> Option<LendHandle> {
        self.inner.lock().get(id).map(|open| open.endpoint.handle())
    }

    fn begin_finalize(&self, id: &CdpEndpointId) -> bool {
        self.inner.lock().begin_finalize(id)
    }

    fn finish_remove(&self, id: &CdpEndpointId) -> Option<Arc<OpenLend>> {
        self.inner.lock().finish_remove(id)
    }

    fn abort_uninserted(&self, id: &CdpEndpointId) {
        self.inner.lock().abort_uninserted(id);
    }
}

/// Adds the handlers of `page.lend` and `cdp_endpoint.close`.
pub(super) fn with_lend_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (lending, closing) = (pages.clone(), pages.clone());
    contribution
        .with_handler(Handler::new(
            &PAGE_LEND,
            move |params: PageLendParams, context: CallContext| {
                let pages = lending.clone();
                in_call((PAGE_LEND.name, context.form()), async move {
                    pages.lend_page(params, &context).await
                })
            },
        ))
        .with_handler(Handler::new(
            &CDP_ENDPOINT_CLOSE,
            move |params: CdpEndpointCloseParams, context: CallContext| {
                let pages = closing.clone();
                in_call((CDP_ENDPOINT_CLOSE.name, context.form()), async move {
                    Ok(pages
                        .close_lend(&params.cdp_endpoint_id, AttachCutReason::Closed)
                        .await)
                })
            },
        ))
}

impl Pages {
    /// Opens a scoped WebSocket CDP endpoint for `params.page_id` (ADRs 0003, 0089).
    async fn lend_page(
        &self,
        params: PageLendParams,
        context: &CallContext,
    ) -> Result<CdpEndpointOpened, CallError> {
        let exposed = context.exposed();
        let page = self.sessions.page(&params.page_id).await?;
        check_chromium_family(
            &page,
            PAGE_LEND.name,
            "lending a page (`page.lend()`) is only available on Chromium, not Firefox or WebKit (ADR 0089)",
            "use a Chromium browser to lend a page",
        )?;
        check_lease(&page, PAGE_LEND.name)?;

        // In a crawl handler, reserve the Session at once, wait for any other
        // work items on the Session (counting against the requesting lease),
        // refuse a second attach with `session_reserved`, and fail with
        // `attach_ended` if the lease ends first (ADR 0003).
        let mut reservation = if let Some(lease) = page.lease() {
            lease.reserve_session_for_attach(&page.session.0).await?
        } else {
            None
        };

        // Effect window counts bodies as sent from the start of page.lend and
        // for any Effect opened while lent (ADR 0106, #749).
        let external_driver = page
            .run
            .send_window
            .begin_external_driver(PAGE_LEND.name)
            .await?;

        // Transition Session Open -> Lent (checks stealth.allow_runtime and
        // refuses second lend with `session_reserved` outside handlers too).
        self.sessions.begin_lend(&page.session)?;

        let cdp_endpoint_id = self.lends.next_id(&params.page_id);
        if reservation.is_none() {
            // On a Browser host, bind any lease grant delivered via
            // `$/attach_lease` before `page.lend` arrived (ADR 0003).
            reservation = page
                .run
                .engine
                .attach_leases()
                .take_grant(&params.page_id.0, &cdp_endpoint_id.0);
        }

        let work_item_id = reservation
            .as_ref()
            .map(|r| r.work_item_id.clone())
            .filter(|id| !id.is_empty());
        let lease_signal = reservation.as_ref().map(|r| r.signal.clone());

        let resolved_settings = page
            .run
            .identity
            .settings()
            .map(goodfetch_engine::settings::RunSettings::resolved);
        let shared_host =
            exposed || goodfetch_engine::accounts::enabled(resolved_settings, exposed);

        let endpoint = self
            .start_lend_endpoint(
                &page,
                &params.page_id,
                &cdp_endpoint_id,
                shared_host,
                work_item_id.clone(),
                lease_signal,
            )
            .await?;

        let url = endpoint.url.clone();
        let headers = endpoint.headers.clone();
        let lend_shutdown = endpoint.cancelled();
        let open = Arc::new(OpenLend {
            id: cdp_endpoint_id.clone(),
            endpoint,
            _reservation: reservation,
            _other_code: page.driver.attach_other_code(),
            _pool_hold: page.hold(PageHold::Held),
            _external_driver: external_driver,
        });
        let inserted = self.lends.insert_unless_finalized(Arc::clone(&open));
        if !inserted {
            drop(open);
        }

        // Record the open attach in Run state (for crash recovery / read-only
        // `unconfirmed` display, ADR 0003), Audit log, and Provenance.
        record_lend_opened(
            context,
            &page,
            &params.page_id,
            &cdp_endpoint_id,
            work_item_id.as_deref(),
            inserted,
        )
        .await;

        // End the lend automatically if its page closes or detaches, exiting
        // promptly when the lend ends first so no watcher task leaks.
        self.spawn_lend_watcher(&page, cdp_endpoint_id.clone(), lend_shutdown);

        Ok(CdpEndpointOpened {
            cdp_endpoint_id,
            url,
            headers,
        })
    }

    async fn start_lend_endpoint(
        &self,
        page: &OpenPage,
        page_id: &PageId,
        cdp_endpoint_id: &CdpEndpointId,
        shared_host: bool,
        work_item_id: Option<String>,
        lease_signal: Option<
            tokio::sync::watch::Receiver<goodfetch_engine::lease::AttachLeaseSignal>,
        >,
    ) -> Result<LendEndpoint, CallError> {
        let (on_detached, on_target_detached, on_lent_target_closed) =
            self.lend_callbacks(cdp_endpoint_id, page, page_id, work_item_id.clone());

        match lending::start(LendStart {
            endpoint_id: cdp_endpoint_id.0.clone(),
            page_id: page_id.clone(),
            page: page.clone(),
            shared_host,
            work_item_id,
            lease_signal,
            on_detached,
            on_target_detached,
            on_lent_target_closed,
        })
        .await
        {
            Ok(endpoint) => Ok(endpoint),
            Err(error) => {
                self.lends.abort_uninserted(cdp_endpoint_id);
                self.sessions.end_lend(&page.session, page_id, page).await;
                Err(error)
            }
        }
    }

    fn lend_callbacks(
        &self,
        cdp_endpoint_id: &CdpEndpointId,
        page: &OpenPage,
        page_id: &PageId,
        work_item_id: Option<String>,
    ) -> (DetachedCallback, AsyncCallback, AsyncCallback) {
        let cleanup_pages = self.clone();
        let cleanup_id = cdp_endpoint_id.clone();
        let cleanup_page = page.clone();
        let cleanup_page_id = page_id.clone();
        let on_detached: DetachedCallback = Arc::new(move |reason| {
            let pages = cleanup_pages.clone();
            let id = cleanup_id.clone();
            let page = cleanup_page.clone();
            let page_id = cleanup_page_id.clone();
            let work_item_id = work_item_id.clone();
            Box::pin(async move {
                pages
                    .finish_lend(&id, &page, &page_id, work_item_id.as_deref(), reason)
                    .await;
            })
        });

        let reapply_sessions = self.sessions.clone();
        let reapply_page = page.clone();
        let reapply_page_id = page_id.clone();
        let on_target_detached: AsyncCallback = Arc::new(move || {
            let sessions = reapply_sessions.clone();
            let page = reapply_page.clone();
            let page_id = reapply_page_id.clone();
            Box::pin(async move {
                sessions
                    .reapply_lent_page(&page.session, &page_id, &page)
                    .await;
            })
        });

        let target_closed_sessions = self.sessions.clone();
        let target_closed_page_id = page_id.clone();
        let on_lent_target_closed: AsyncCallback = Arc::new(move || {
            let sessions = target_closed_sessions.clone();
            let page_id = target_closed_page_id.clone();
            Box::pin(async move {
                sessions.mark_lent_page_closed(&page_id).await;
            })
        });

        (on_detached, on_target_detached, on_lent_target_closed)
    }

    fn spawn_lend_watcher(
        &self,
        page: &OpenPage,
        cdp_endpoint_id: CdpEndpointId,
        lend_shutdown: tokio_util::sync::CancellationToken,
    ) {
        let watch_pages = self.clone();
        let mut events = page.driver.events();
        let lease = page.lease();
        page.owner.tasks().spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = lend_shutdown.cancelled() => return,
                    next = events.next() => {
                        if next.is_none() {
                            break;
                        }
                    }
                }
            }
            // If the handler's lease already ended (e.g. attempt released its
            // lease and closed the page together), record the lease's cut
            // reason rather than `page_closed` (ADR 0003).
            let reason = lease
                .as_ref()
                .and_then(|l| l.check().err())
                .map_or(AttachCutReason::PageClosed, |ended| {
                    AttachCutReason::from(ended.as_attach_reason())
                });
            watch_pages.close_lend(&cdp_endpoint_id, reason).await;
        });
    }

    /// Stops an active lend and waits until its client CDP sessions have
    /// detached, Session state and Fingerprint overrides have been re-applied,
    /// Run state / Audit / Browser-host cut notice have been recorded, and
    /// Provenance has recorded the end (ADRs 0003, 0089; #921).
    async fn close_lend(&self, id: &CdpEndpointId, reason: AttachCutReason) -> CdpEndpointClosed {
        if let Some(handle) = self.lends.handle(id) {
            handle.close_and_wait(reason).await;
        }
        CdpEndpointClosed {}
    }

    /// Runs once after the lending connection has detached every client CDP
    /// session: re-applies Session state and Fingerprint overrides, records
    /// the cut in Run state, Audit log, Browser-host `$/attach_cut`, and
    /// Provenance, releases external-reader/pool/reservation guards, and
    /// returns the Session to `Open` (ADRs 0003, 0089; #921).
    async fn finish_lend(
        &self,
        id: &CdpEndpointId,
        page: &OpenPage,
        page_id: &PageId,
        work_item_id: Option<&str>,
        reason: AttachCutReason,
    ) {
        if !self.lends.begin_finalize(id) {
            return;
        }
        self.sessions.end_lend(&page.session, page_id, page).await;
        record_cut_in_run_state(page, id, reason).await;
        record_lend_end_audit(page, page_id, id, work_item_id, reason).await;
        page.run
            .engine
            .attach_leases()
            .report_cut(&AttachCutNotice {
                cdp_endpoint_id: id.0.clone(),
                page_id: page_id.0.clone(),
                session_id: page.session.0.clone(),
                work_item_id: work_item_id.map(str::to_owned),
                reason,
            })
            .await;
        trace::provenance(
            &page.run.trace,
            json!({
                "action": "lent_page_ended",
                "page_id": page_id,
                "session_id": page.session,
                "cdp_endpoint_id": id,
                "work_item_id": work_item_id,
                "reason": reason.as_str(),
                "reapplied": true,
            }),
        )
        .await;
        let open = self.lends.finish_remove(id);
        drop(open);
    }
}

async fn record_lend_opened(
    context: &CallContext,
    page: &OpenPage,
    page_id: &PageId,
    cdp_endpoint_id: &CdpEndpointId,
    work_item_id: Option<&str>,
    record_open_row: bool,
) {
    if record_open_row {
        record_open_in_run_state(page, cdp_endpoint_id, page_id, work_item_id).await;
    }
    record_lend_audit(context, page, page_id, cdp_endpoint_id, work_item_id).await;
    trace::provenance(
        &page.run.trace,
        json!({
            "action": "lent_page_attached",
            "unguarded": true,
            "page_id": page_id,
            "session_id": page.session,
            "cdp_endpoint_id": cdp_endpoint_id,
            "work_item_id": work_item_id,
        }),
    )
    .await;
}

async fn record_open_in_run_state(
    page: &OpenPage,
    cdp_endpoint_id: &CdpEndpointId,
    page_id: &PageId,
    work_item_id: Option<&str>,
) {
    let attach_id = cdp_endpoint_id.0.clone();
    let pid = page_id.0.clone();
    let sid = page.session.0.clone();
    let wid = work_item_id.map(str::to_owned);
    let opened_at = page.clock.wall();
    let _ = page
        .run
        .state
        .write(move |conn| {
            goodfetch_engine::run_state::raw_cdp_attaches::record_open(
                conn,
                &attach_id,
                &pid,
                &sid,
                wid.as_deref(),
                opened_at,
            )
        })
        .await;
}

async fn record_cut_in_run_state(
    page: &OpenPage,
    cdp_endpoint_id: &CdpEndpointId,
    reason: AttachCutReason,
) {
    let attach_id = cdp_endpoint_id.0.clone();
    let cut_at = page.clock.wall();
    let _ = page
        .run
        .state
        .write(move |conn| {
            goodfetch_engine::run_state::raw_cdp_attaches::record_cut(
                conn, &attach_id, reason, cut_at,
            )
        })
        .await;
}

async fn record_lend_audit(
    context: &CallContext,
    page: &OpenPage,
    page_id: &PageId,
    cdp_endpoint_id: &CdpEndpointId,
    work_item_id: Option<&str>,
) {
    let mut details = json!({
        "page_id": page_id,
        "session_id": page.session,
        "cdp_endpoint_id": cdp_endpoint_id,
    });
    if let Some(wid) = work_item_id
        && let Some(obj) = details.as_object_mut()
    {
        obj.insert("work_item_id".to_owned(), json!(wid));
    }
    record_login_audit(
        context,
        Some(page.run.identity.id().clone()),
        None,
        &LENT_PAGE_ATTACHED,
        details,
    )
    .await;
}

async fn record_lend_end_audit(
    page: &OpenPage,
    page_id: &PageId,
    cdp_endpoint_id: &CdpEndpointId,
    work_item_id: Option<&str>,
    reason: AttachCutReason,
) {
    let mut details = json!({
        "page_id": page_id,
        "session_id": page.session,
        "cdp_endpoint_id": cdp_endpoint_id,
        "reason": reason.as_str(),
    });
    if let Some(wid) = work_item_id
        && let Some(obj) = details.as_object_mut()
    {
        obj.insert("work_item_id".to_owned(), json!(wid));
    }
    let origin = Origin {
        actor: Actor::Engine,
        surface: None,
        layer: None,
        run_id: Some(page.run.identity.id().clone()),
    };
    let _ = page
        .run
        .engine
        .audit()
        .record(&origin, &LENT_PAGE_ENDED, details, page.clock.timestamp())
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DropFlag(Arc<Mutex<bool>>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            *self.0.lock() = true;
        }
    }

    #[test]
    fn lend_registry_keeps_handle_visible_during_teardown_until_finish_remove() {
        let mut registry = LendRegistry::default();
        let id = registry.next_id(&PageId("page-1".to_owned()));
        let dropped = Arc::new(Mutex::new(false));
        assert!(registry.insert_unless_finalized(id.clone(), DropFlag(Arc::clone(&dropped))));

        // First `begin_finalize` claims teardown; second is a no-op.
        assert!(registry.begin_finalize(&id));
        assert!(!registry.begin_finalize(&id));

        // While teardown (`end_lend` + Provenance) is still running, `get`
        // keeps returning the entry so concurrent `close_lend` calls await
        // `close_and_wait` instead of returning early.
        assert!(registry.get(&id).is_some());
        assert!(!*dropped.lock());

        // Once teardown finishes, `finish_remove` takes the entry and drops it.
        let open = registry.finish_remove(&id);
        assert!(open.is_some());
        assert!(registry.get(&id).is_none());
        drop(open);
        assert!(*dropped.lock());
        assert!(registry.lends.is_empty());
    }

    #[test]
    fn lend_registry_does_not_leak_open_lend_when_finalize_races_before_insert() {
        let mut registry = LendRegistry::default();
        let id = registry.next_id(&PageId("page-1".to_owned()));
        let dropped = Arc::new(Mutex::new(false));

        // Listener exits and runs `finish_lend` before `lend_page` calls insert.
        assert!(registry.begin_finalize(&id));
        assert!(!registry.begin_finalize(&id));
        assert!(registry.finish_remove(&id).is_none());

        // Late `insert_unless_finalized` sees the tombstone, clears it, and
        // drops `OpenLend` rather than leaking its guards in the registry.
        assert!(!registry.insert_unless_finalized(id.clone(), DropFlag(Arc::clone(&dropped))));
        assert!(*dropped.lock());
        assert!(registry.get(&id).is_none());
        assert!(registry.lends.is_empty());
    }
}
