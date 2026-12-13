//! Page lending handlers (`page.lend`, `cdp_endpoint.close`; ADRs 0017, 0067,
//! 0089 and 0099; ticket #749).

use std::collections::BTreeMap;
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
        self.sessions.update_recorded_source(&page.session).await;

        let cdp_endpoint_id = self.lends.next_id(&params.page_id);
        let resolved_settings = page
            .run
            .identity
            .settings()
            .map(goodfetch_engine::settings::RunSettings::resolved);
        let shared_host =
            exposed || goodfetch_engine::accounts::enabled(resolved_settings, exposed);

        let (on_detached, on_target_detached, on_lent_target_closed) =
            self.lend_callbacks(&cdp_endpoint_id, &page, &params.page_id);

        let endpoint = match lending::start(LendStart {
            endpoint_id: cdp_endpoint_id.0.clone(),
            page_id: params.page_id.clone(),
            page: page.clone(),
            shared_host,
            on_detached,
            on_target_detached,
            on_lent_target_closed,
        })
        .await
        {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.lends.abort_uninserted(&cdp_endpoint_id);
                self.sessions
                    .end_lend(&page.session, &params.page_id, &page)
                    .await;
                return Err(error);
            }
        };

        let url = endpoint.url.clone();
        let headers = endpoint.headers.clone();
        let lend_shutdown = endpoint.cancelled();
        let open = Arc::new(OpenLend {
            id: cdp_endpoint_id.clone(),
            endpoint,
            _other_code: page.driver.attach_other_code(),
            _pool_hold: page.hold(PageHold::Held),
            _external_driver: external_driver,
        });
        if !self.lends.insert_unless_finalized(Arc::clone(&open)) {
            drop(open);
        }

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

    fn lend_callbacks(
        &self,
        cdp_endpoint_id: &CdpEndpointId,
        page: &OpenPage,
        page_id: &PageId,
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
            Box::pin(async move {
                pages.finish_lend(&id, &page, &page_id, reason).await;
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

    /// Stops an active lend and waits until its client CDP sessions have
    /// detached, Session state and Fingerprint overrides have been re-applied,
    /// and Provenance has recorded the end (ADR 0089; #921).
    async fn close_lend(&self, id: &CdpEndpointId, reason: &'static str) -> CdpEndpointClosed {
        if let Some(handle) = self.lends.handle(id) {
            handle.close_and_wait(reason).await;
        }
        CdpEndpointClosed {}
    }

    /// Runs once after the lending connection has detached every client CDP
    /// session: re-applies Session state and Fingerprint overrides, records
    /// `lent_page_ended` in Provenance, releases external-reader/pool guards,
    /// and returns the Session to `Open` (ADR 0089; #921).
    async fn finish_lend(
        &self,
        id: &CdpEndpointId,
        page: &OpenPage,
        page_id: &PageId,
        reason: &str,
    ) {
        if !self.lends.begin_finalize(id) {
            return;
        }
        self.sessions.end_lend(&page.session, page_id, page).await;
        trace::provenance(
            &page.run.trace,
            json!({
                "action": "lent_page_ended",
                "page_id": page_id,
                "session_id": page.session,
                "cdp_endpoint_id": id,
                "reason": reason,
                "reapplied": true,
            }),
        )
        .await;
        let open = self.lends.finish_remove(id);
        drop(open);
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
