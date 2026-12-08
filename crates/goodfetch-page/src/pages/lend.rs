//! Page lending handlers (`page.lend`, `cdp_endpoint.close`; ADRs 0003, 0017,
//! 0067, 0089 and 0099; tickets #254 and #749).

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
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
use tokio::sync::watch;

use super::{Pages, check_chromium_family, check_lease, in_call};
use crate::approvals::record_login_audit;
use crate::cdp::driver::OtherCodeGuard;
use crate::lending::{self, LendEndpoint, LendStart, OnLendEnd};
use crate::pool::Hold;
use crate::sessions::OpenPage;
use crate::sync::Mutex;
use crate::trace;

/// Active lending endpoints across open pages.
#[derive(Clone, Default)]
pub(super) struct ActiveLends {
    inner: Arc<Mutex<LendsState>>,
}

#[derive(Default)]
struct LendsState {
    next_id: u64,
    lends: BTreeMap<CdpEndpointId, LendEntry>,
}

enum LendEntry {
    Open(Arc<OpenLend>),
    Closing(watch::Receiver<bool>),
}

enum CloseTransition {
    Owner {
        open: Arc<OpenLend>,
        done_tx: watch::Sender<bool>,
        done_rx: watch::Receiver<bool>,
    },
    Wait(watch::Receiver<bool>),
    Absent,
}

struct CloseGuard {
    lends: ActiveLends,
    id: CdpEndpointId,
    done: watch::Sender<bool>,
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        self.lends.finish_close(&self.id, &self.done);
    }
}

struct OpenLend {
    id: CdpEndpointId,
    page_id: PageId,
    page: OpenPage,
    endpoint: LendEndpoint,
    /// Work item ID when this attach is bound to a crawl work item's lease
    /// (ADR 0003).
    work_item_id: Option<String>,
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
        let mut state = self.inner.lock();
        state.next_id += 1;
        CdpEndpointId(format!("{}.lend-{}", page_id.0, state.next_id))
    }

    fn insert(&self, open: Arc<OpenLend>) {
        let mut state = self.inner.lock();
        state.lends.insert(open.id.clone(), LendEntry::Open(open));
    }

    fn begin_close(&self, id: &CdpEndpointId) -> CloseTransition {
        let mut state = self.inner.lock();
        match state.lends.entry(id.clone()) {
            Entry::Vacant(_) => CloseTransition::Absent,
            Entry::Occupied(mut occupied) => match occupied.get() {
                LendEntry::Closing(done) => CloseTransition::Wait(done.clone()),
                LendEntry::Open(_) => {
                    let (done_tx, done_rx) = watch::channel(false);
                    let LendEntry::Open(open) =
                        occupied.insert(LendEntry::Closing(done_rx.clone()))
                    else {
                        return CloseTransition::Absent;
                    };
                    CloseTransition::Owner {
                        open,
                        done_tx,
                        done_rx,
                    }
                }
            },
        }
    }

    fn finish_close(&self, id: &CdpEndpointId, done: &watch::Sender<bool>) {
        let mut state = self.inner.lock();
        if matches!(state.lends.get(id), Some(LendEntry::Closing(_))) {
            state.lends.remove(id);
        }
        let _ = done.send(true);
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
            page_id: params.page_id.clone(),
            page: page.clone(),
            endpoint,
            work_item_id: work_item_id.clone(),
            _reservation: reservation,
            _other_code: page.driver.attach_other_code(),
            _pool_hold: page.hold(PageHold::Held),
            _external_driver: external_driver,
        });
        self.lends.insert(Arc::clone(&open));

        // Record the open attach in Run state (for crash recovery / read-only
        // `unconfirmed` display, ADR 0003) and in the Audit log.
        record_open_in_run_state(
            &page,
            &cdp_endpoint_id,
            &params.page_id,
            work_item_id.as_deref(),
        )
        .await;
        record_lend_audit(
            context,
            &page,
            &params.page_id,
            &cdp_endpoint_id,
            work_item_id.as_deref(),
        )
        .await;
        trace::provenance(
            &page.run.trace,
            json!({
                "action": "lent_page_attached",
                "unguarded": true,
                "page_id": params.page_id,
                "session_id": page.session,
                "cdp_endpoint_id": cdp_endpoint_id,
                "work_item_id": work_item_id,
            }),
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
        let cleanup_pages = self.clone();
        let cleanup_id = cdp_endpoint_id.clone();
        let on_end: OnLendEnd = Arc::new(move |reason| {
            let pages = cleanup_pages.clone();
            let id = cleanup_id.clone();
            Box::pin(async move {
                pages.close_lend(&id, reason).await;
            })
        });

        let target_closed_sessions = self.sessions.clone();
        let target_closed_page_id = page_id.clone();
        let on_lent_target_closed: Arc<
            dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync,
        > = Arc::new(move || {
            let sessions = target_closed_sessions.clone();
            let page_id = target_closed_page_id.clone();
            Box::pin(async move {
                sessions.mark_lent_page_closed(&page_id).await;
            })
        });

        match lending::start(LendStart {
            endpoint_id: cdp_endpoint_id.0.clone(),
            page_id: page_id.clone(),
            page: page.clone(),
            shared_host,
            work_item_id,
            lease_signal,
            on_end,
            on_lent_target_closed,
        })
        .await
        {
            Ok(endpoint) => Ok(endpoint),
            Err(error) => {
                self.sessions
                    .end_lend(&page.session, page_id, &page.driver)
                    .await;
                Err(error)
            }
        }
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

    /// Ends an active lend, revokes its token, waits for CDP teardown,
    /// re-applies Session state, records the cut in Run state and the Audit
    /// log (and reports back over `$/attach_cut` when running as a Browser
    /// host), releases external-reader/pool/reservation guards, and returns
    /// the Session to `Open`. Teardown runs on the page's tracked task owner
    /// so cancelling `cdp_endpoint.close` cannot abort teardown mid-flight;
    /// both the initiator and concurrent callers wait for teardown to finish
    /// before returning.
    async fn close_lend(&self, id: &CdpEndpointId, reason: AttachCutReason) -> CdpEndpointClosed {
        let mut done_rx = match self.lends.begin_close(id) {
            CloseTransition::Absent => return CdpEndpointClosed {},
            CloseTransition::Wait(done) => done,
            CloseTransition::Owner {
                open,
                done_tx,
                done_rx,
            } => {
                let guard = CloseGuard {
                    lends: self.lends.clone(),
                    id: id.clone(),
                    done: done_tx,
                };
                let sessions = self.sessions.clone();
                open.endpoint.shutdown();
                let tasks = open.page.owner.tasks().clone();
                tasks.spawn(async move {
                    open.endpoint.wait_cleanup_done().await;
                    sessions
                        .end_lend(&open.page.session, &open.page_id, &open.page.driver)
                        .await;
                    record_cut_in_run_state(&open.page, &open.id, reason).await;
                    record_lend_end_audit(
                        &open.page,
                        &open.page_id,
                        &open.id,
                        open.work_item_id.as_deref(),
                        reason,
                    )
                    .await;
                    open.page
                        .run
                        .engine
                        .attach_leases()
                        .report_cut(&AttachCutNotice {
                            cdp_endpoint_id: open.id.0.clone(),
                            page_id: open.page_id.0.clone(),
                            session_id: open.page.session.0.clone(),
                            work_item_id: open.work_item_id.clone(),
                            reason,
                        })
                        .await;
                    trace::provenance(
                        &open.page.run.trace,
                        json!({
                            "action": "lent_page_ended",
                            "page_id": open.page_id,
                            "session_id": open.page.session,
                            "cdp_endpoint_id": open.id,
                            "work_item_id": open.work_item_id,
                            "reason": reason.as_str(),
                        }),
                    )
                    .await;
                    drop(open);
                    drop(guard);
                });
                done_rx
            }
        };
        let _ = done_rx.wait_for(|finished| *finished).await;
        CdpEndpointClosed {}
    }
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
