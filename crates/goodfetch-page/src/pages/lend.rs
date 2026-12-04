//! Page lending handlers (`page.lend`, `cdp_endpoint.close`; ADRs 0017, 0067,
//! 0089 and 0099; ticket #749).

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;

use goodfetch_engine::governor::PageHold;
use goodfetch_engine::runs::ExternalDriverGuard;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::audit::LENT_PAGE_ATTACHED;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::lend::{
    CDP_ENDPOINT_CLOSE, CdpEndpointCloseParams, CdpEndpointClosed, CdpEndpointId,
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
                    Ok(pages.close_lend(&params.cdp_endpoint_id, "closed").await)
                })
            },
        ))
}

impl Pages {
    /// Opens a scoped WebSocket CDP endpoint for `params.page_id` (ADR 0089).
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

        // Effect window counts bodies as sent from the start of page.lend and
        // for any Effect opened while lent (ADR 0106, #749).
        let external_driver = page
            .run
            .send_window
            .begin_external_driver(PAGE_LEND.name)
            .await?;

        // Transition Session Open -> Lent (checks stealth.allow_runtime and
        // refuses second lend with `session_reserved`).
        self.sessions.begin_lend(&page.session)?;

        let cdp_endpoint_id = self.lends.next_id(&params.page_id);
        let resolved_settings = page
            .run
            .identity
            .settings()
            .map(goodfetch_engine::settings::RunSettings::resolved);
        let shared_host =
            exposed || goodfetch_engine::accounts::enabled(resolved_settings, exposed);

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
        let target_closed_page_id = params.page_id.clone();
        let on_lent_target_closed: Arc<
            dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync,
        > = Arc::new(move || {
            let sessions = target_closed_sessions.clone();
            let page_id = target_closed_page_id.clone();
            Box::pin(async move {
                sessions.mark_lent_page_closed(&page_id).await;
            })
        });

        let endpoint = match lending::start(LendStart {
            endpoint_id: cdp_endpoint_id.0.clone(),
            page_id: params.page_id.clone(),
            page: page.clone(),
            shared_host,
            on_end,
            on_lent_target_closed,
        })
        .await
        {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.sessions
                    .end_lend(&page.session, &params.page_id, &page.driver)
                    .await;
                return Err(error);
            }
        };

        let url = endpoint.url.clone();
        let headers = endpoint.headers.clone();
        let lend_shutdown = endpoint.cancelled();
        let open = Arc::new(OpenLend {
            id: cdp_endpoint_id.clone(),
            page_id: params.page_id.clone(),
            page: page.clone(),
            endpoint,
            _other_code: page.driver.attach_other_code(),
            _pool_hold: page.hold(PageHold::Held),
            _external_driver: external_driver,
        });
        self.lends.insert(Arc::clone(&open));

        record_lend_audit(context, &page, &params.page_id, &cdp_endpoint_id).await;
        trace::provenance(
            &page.run.trace,
            json!({
                "action": "lent_page_attached",
                "unguarded": true,
                "page_id": params.page_id,
                "session_id": page.session,
                "cdp_endpoint_id": cdp_endpoint_id,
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

    fn spawn_lend_watcher(
        &self,
        page: &OpenPage,
        cdp_endpoint_id: CdpEndpointId,
        lend_shutdown: tokio_util::sync::CancellationToken,
    ) {
        let watch_pages = self.clone();
        let mut events = page.driver.events();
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
            watch_pages
                .close_lend(&cdp_endpoint_id, "page_closed")
                .await;
        });
    }

    /// Ends an active lend, revokes its token, waits for CDP teardown,
    /// re-applies Session state, releases external-reader/pool guards, and
    /// returns the Session to `Open`. Teardown runs on the page's tracked task
    /// owner so cancelling `cdp_endpoint.close` cannot abort teardown
    /// mid-flight; both the initiator and concurrent callers wait for teardown
    /// to finish before returning.
    async fn close_lend(&self, id: &CdpEndpointId, reason: &str) -> CdpEndpointClosed {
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
                let reason = reason.to_owned();
                open.endpoint.shutdown();
                let tasks = open.page.owner.tasks().clone();
                tasks.spawn(async move {
                    open.endpoint.wait_cleanup_done().await;
                    sessions
                        .end_lend(&open.page.session, &open.page_id, &open.page.driver)
                        .await;
                    trace::provenance(
                        &open.page.run.trace,
                        json!({
                            "action": "lent_page_ended",
                            "page_id": open.page_id,
                            "session_id": open.page.session,
                            "cdp_endpoint_id": open.id,
                            "reason": reason,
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

async fn record_lend_audit(
    context: &CallContext,
    page: &OpenPage,
    page_id: &PageId,
    cdp_endpoint_id: &CdpEndpointId,
) {
    let details = json!({
        "page_id": page_id,
        "session_id": page.session,
        "cdp_endpoint_id": cdp_endpoint_id,
    });
    record_login_audit(
        context,
        Some(page.run.identity.id().clone()),
        None,
        &LENT_PAGE_ATTACHED,
        details,
    )
    .await;
}
