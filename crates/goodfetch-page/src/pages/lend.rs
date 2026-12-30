//! Page lending handlers (`page.lend`, `cdp_endpoint.close`; ADRs 0003, 0017,
//! 0067, 0089 and 0099; tickets #254 and #749).

mod recording;

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::governor::PageHold;
use goodfetch_engine::lease::{AttachCutNotice, AttachReservation};
use goodfetch_engine::runs::ExternalDriverGuard;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::page::lend::{
    AttachCutReason, CDP_ENDPOINT_CLOSE, CdpEndpointCloseParams, CdpEndpointClosed, CdpEndpointId,
    CdpEndpointOpened, PAGE_LEND, PageLendParams,
};
use goodfetch_protocol::page::{PageId, SessionId};
use recording::{
    record_cut_in_run_state, record_lend_audit, record_lend_end_audit, record_lent_page_timeline,
    record_open_in_run_state,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{Pages, check_chromium_family, in_call};
use crate::cdp::driver::OtherCodeGuard;
use crate::lending::{self, AsyncCallback, DetachedCallback, LendEndpoint, LendHandle, LendStart};
use crate::page_events::FetchExpectedGuard;
use crate::pool::Hold;
use crate::sessions::{LendRestorationOutcome, OpenPage};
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

struct NeedsRestore {
    session_id: SessionId,
    page_id: PageId,
    last_outcome: LendRestorationOutcome,
    restore_cancel: CancellationToken,
    restoring: bool,
}

enum LendSlot<T> {
    /// `lend_page` inserted the endpoint and its guards; `finalizing` becomes
    /// `true` once `finish_lend` starts teardown while keeping the handle
    /// visible to concurrent `close_lend` calls until teardown completes.
    Active {
        open: T,
        finalizing: bool,
        restore_cancel: CancellationToken,
    },
    /// `finish_lend` started before `lend_page` could insert `OpenLend`; the
    /// late `insert_unless_finalized` removes this tombstone (promoting any
    /// failed restoration to `NeedsRestore`) and drops its `OpenLend` instead
    /// of leaking guards.
    FinalizedBeforeInsert {
        pending_restore: Option<NeedsRestore>,
    },
    /// The endpoint is revoked and its guards are dropped, but restoration
    /// failed or was cancelled; calling `cdp_endpoint.close` again retries
    /// restoration until it succeeds or the Session closes (#4786).
    NeedsRestore(NeedsRestore),
}

enum CloseAction {
    Active {
        handle: LendHandle,
        restore_cancel: CancellationToken,
    },
    NeedsRestore,
    AlreadyClosed,
}

enum RetryClaim {
    Claimed {
        session_id: SessionId,
        page_id: PageId,
        restore_cancel: CancellationToken,
    },
    InProgress {
        session_id: SessionId,
        page_id: PageId,
        restore_cancel: CancellationToken,
    },
    NotNeeded,
}

impl<T> LendRegistry<T> {
    fn next_id(&mut self, page_id: &PageId) -> CdpEndpointId {
        self.next_id += 1;
        CdpEndpointId(format!("{}.lend-{}", page_id.0, self.next_id))
    }

    fn insert_unless_finalized(
        &mut self,
        id: CdpEndpointId,
        open: T,
        restore_cancel: CancellationToken,
    ) -> bool {
        if let Some(LendSlot::FinalizedBeforeInsert {
            pending_restore, ..
        }) = self.lends.get(&id)
        {
            let promote = pending_restore.is_some();
            if let Some(LendSlot::FinalizedBeforeInsert {
                pending_restore: Some(pending),
                ..
            }) = self.lends.remove(&id)
            {
                self.lends.insert(id, LendSlot::NeedsRestore(pending));
            } else if !promote {
                // Already removed above.
            }
            return false;
        }
        self.lends.insert(
            id,
            LendSlot::Active {
                open,
                finalizing: false,
                restore_cancel,
            },
        );
        true
    }

    fn begin_finalize(&mut self, id: &CdpEndpointId) -> Option<CancellationToken> {
        match self.lends.get_mut(id) {
            Some(LendSlot::Active {
                finalizing,
                restore_cancel,
                ..
            }) => {
                if *finalizing {
                    return None;
                }
                *finalizing = true;
                Some(restore_cancel.clone())
            }
            Some(LendSlot::FinalizedBeforeInsert { .. } | LendSlot::NeedsRestore(_)) => None,
            None => {
                let restore_cancel = CancellationToken::new();
                self.lends.insert(
                    id.clone(),
                    LendSlot::FinalizedBeforeInsert {
                        pending_restore: None,
                    },
                );
                Some(restore_cancel)
            }
        }
    }

    fn finish_remove(
        &mut self,
        id: &CdpEndpointId,
        session_id: SessionId,
        page_id: PageId,
        outcome: LendRestorationOutcome,
    ) -> Option<T> {
        let pending = (!outcome.reapplied()).then(|| NeedsRestore {
            session_id,
            page_id,
            last_outcome: outcome,
            restore_cancel: CancellationToken::new(),
            restoring: false,
        });
        match self.lends.get_mut(id) {
            Some(LendSlot::Active { .. }) => {
                let Some(LendSlot::Active { open, .. }) = self.lends.remove(id) else {
                    return None;
                };
                if let Some(pending) = pending {
                    self.lends
                        .insert(id.clone(), LendSlot::NeedsRestore(pending));
                }
                Some(open)
            }
            Some(LendSlot::FinalizedBeforeInsert {
                pending_restore, ..
            }) => {
                *pending_restore = pending;
                None
            }
            Some(LendSlot::NeedsRestore(_)) | None => {
                if let Some(pending) = pending {
                    self.lends
                        .insert(id.clone(), LendSlot::NeedsRestore(pending));
                }
                None
            }
        }
    }

    fn abort_uninserted(&mut self, id: &CdpEndpointId) {
        if matches!(
            self.lends.get(id),
            Some(LendSlot::FinalizedBeforeInsert { .. })
        ) {
            self.lends.remove(id);
        }
    }

    fn outcome_after_close(
        &self,
        id: &CdpEndpointId,
    ) -> Option<(SessionId, PageId, LendRestorationOutcome)> {
        match self.lends.get(id) {
            Some(LendSlot::NeedsRestore(pending)) => Some((
                pending.session_id.clone(),
                pending.page_id.clone(),
                pending.last_outcome.clone(),
            )),
            Some(LendSlot::Active { .. } | LendSlot::FinalizedBeforeInsert { .. }) | None => None,
        }
    }

    fn claim_retry(&mut self, id: &CdpEndpointId) -> RetryClaim {
        let Some(LendSlot::NeedsRestore(pending)) = self.lends.get_mut(id) else {
            return RetryClaim::NotNeeded;
        };
        if pending.restoring {
            return RetryClaim::InProgress {
                session_id: pending.session_id.clone(),
                page_id: pending.page_id.clone(),
                restore_cancel: pending.restore_cancel.clone(),
            };
        }
        pending.restoring = true;
        pending.restore_cancel = CancellationToken::new();
        RetryClaim::Claimed {
            session_id: pending.session_id.clone(),
            page_id: pending.page_id.clone(),
            restore_cancel: pending.restore_cancel.clone(),
        }
    }

    fn finish_retry(&mut self, id: &CdpEndpointId, outcome: Option<LendRestorationOutcome>) {
        match outcome {
            None => {
                self.lends.remove(id);
            }
            Some(outcome) if outcome.reapplied() => {
                self.lends.remove(id);
            }
            Some(outcome) => {
                if let Some(LendSlot::NeedsRestore(pending)) = self.lends.get_mut(id) {
                    pending.last_outcome = outcome;
                    pending.restoring = false;
                }
            }
        }
    }
}

struct OpenLend {
    id: CdpEndpointId,
    page_id: PageId,
    run_id: goodfetch_protocol::run::RunId,
    endpoint: LendEndpoint,
    /// Holds the Session reservation in Foxhound's Session pool (or the
    /// Browser host's active lease entry) until the attach ends (ADR 0003).
    _reservation: Option<AttachReservation>,
    /// Marks the page as readable by external code while lent so Secrets are
    /// refused and results are marked unguarded (ADRs 0089, 0092).
    _other_code: OtherCodeGuard,
    /// Refcounts ungated-request detection while this lent endpoint is open,
    /// clearing on drop so subsequent Collie requests never leak `ungated: true`
    /// (ADR 0089).
    _fetch_expected: FetchExpectedGuard,
    /// Holds the page's browser for area 3's pool while lent.
    _pool_hold: Hold,
    /// Keeps the Run's Effect window aware that external code may drive the
    /// browser so both already-open and newly-opened Effects count as sent
    /// while lent (ADRs 0089, 0106).
    _external_driver: ExternalDriverGuard,
}

impl ActiveLends {
    /// Resolves the owning `(RunId, Option<page_id>)` for an active or
    /// pending-restore `cdp_endpoint_id`, if tracked.
    pub(super) fn run_of(
        &self,
        id: &str,
    ) -> Option<(goodfetch_protocol::run::RunId, Option<String>)> {
        let key = CdpEndpointId(id.to_owned());
        let guard = self.inner.lock();
        match guard.lends.get(&key) {
            Some(LendSlot::Active { open, .. }) => {
                Some((open.run_id.clone(), Some(open.page_id.0.clone())))
            }
            _ => None,
        }
    }

    /// Returns the `session_id` and `page_id` of an endpoint awaiting
    /// restoration retry, if tracked.
    pub(super) fn pending_restore_target(&self, id: &str) -> Option<(SessionId, PageId)> {
        let key = CdpEndpointId(id.to_owned());
        match self.inner.lock().lends.get(&key) {
            Some(LendSlot::NeedsRestore(pending)) => {
                Some((pending.session_id.clone(), pending.page_id.clone()))
            }
            _ => None,
        }
    }
    fn next_id(&self, page_id: &PageId) -> CdpEndpointId {
        self.inner.lock().next_id(page_id)
    }

    fn insert_unless_finalized(
        &self,
        open: Arc<OpenLend>,
        restore_cancel: CancellationToken,
    ) -> bool {
        self.inner
            .lock()
            .insert_unless_finalized(open.id.clone(), open, restore_cancel)
    }

    fn close_action(&self, id: &CdpEndpointId) -> CloseAction {
        match self.inner.lock().lends.get(id) {
            Some(LendSlot::Active {
                open,
                restore_cancel,
                ..
            }) => CloseAction::Active {
                handle: open.endpoint.handle(),
                restore_cancel: restore_cancel.clone(),
            },
            Some(LendSlot::NeedsRestore(_)) => CloseAction::NeedsRestore,
            Some(LendSlot::FinalizedBeforeInsert { .. }) | None => CloseAction::AlreadyClosed,
        }
    }

    fn begin_finalize(&self, id: &CdpEndpointId) -> Option<CancellationToken> {
        self.inner.lock().begin_finalize(id)
    }

    fn finish_remove(
        &self,
        id: &CdpEndpointId,
        session_id: SessionId,
        page_id: PageId,
        outcome: LendRestorationOutcome,
    ) -> Option<Arc<OpenLend>> {
        self.inner
            .lock()
            .finish_remove(id, session_id, page_id, outcome)
    }

    fn abort_uninserted(&self, id: &CdpEndpointId) {
        self.inner.lock().abort_uninserted(id);
    }

    fn outcome_after_close(
        &self,
        id: &CdpEndpointId,
    ) -> Option<(SessionId, PageId, LendRestorationOutcome)> {
        self.inner.lock().outcome_after_close(id)
    }

    fn claim_retry(&self, id: &CdpEndpointId) -> RetryClaim {
        self.inner.lock().claim_retry(id)
    }

    fn finish_retry(&self, id: &CdpEndpointId, outcome: Option<LendRestorationOutcome>) {
        self.inner.lock().finish_retry(id, outcome);
    }
}

/// Cancels an in-flight restoration if the calling `cdp_endpoint.close` RPC is
/// cancelled (`$/cancel`) while waiting for restoration to complete (#4786).
struct CancelRestoreOnCallCancel {
    call_cancel: Option<CancellationToken>,
    restore_cancel: CancellationToken,
    armed: bool,
}

impl CancelRestoreOnCallCancel {
    fn new(call_cancel: Option<CancellationToken>, restore_cancel: CancellationToken) -> Self {
        Self {
            call_cancel,
            restore_cancel,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelRestoreOnCallCancel {
    fn drop(&mut self) {
        if self.armed
            && self
                .call_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            self.restore_cancel.cancel();
        }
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
                    pages
                        .close_lend(
                            &params.cdp_endpoint_id,
                            AttachCutReason::Closed,
                            Some(context.child_cancellation()),
                        )
                        .await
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
        let page = self.sessions.page(&params.page_id).await?;
        check_chromium_family(
            &page,
            PAGE_LEND.name,
            "lending a page (`page.lend()`) is only available on Chromium, not Firefox or WebKit (ADR 0089)",
            "use a Chromium browser to lend a page",
        )?;
        tokio::select! {
            biased;
            () = context.cancelled() => Err(crate::browser_host::cancelled_by_client()),
            ended = page.life.wait_ended() => Err(ended),
            opened = self.open_lend(params, &page, context) => opened,
        }
    }

    async fn open_lend(
        &self,
        params: PageLendParams,
        page: &OpenPage,
        context: &CallContext,
    ) -> Result<CdpEndpointOpened, CallError> {
        let value = page.driver.value();
        self.sessions.check_lend(&params.page_id, page, &value)?;
        let pool_hold = page.hold(PageHold::Held);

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
        let pre_reserved = reservation
            .as_ref()
            .and_then(AttachReservation::take_commit);
        let mut starting = self
            .sessions
            .begin_lend(&params.page_id, page, &value, pre_reserved)
            .await?;
        self.sessions.check_lend(&params.page_id, page, &value)?;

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

        let (work_item_id, lease_signal) = reservation_metadata(reservation.as_ref());
        let shared_host = !context.navigator(&page.run.identity).reads_files();

        let endpoint = self
            .start_lend_endpoint(
                page,
                &params.page_id,
                &cdp_endpoint_id,
                shared_host,
                work_item_id.clone(),
                lease_signal,
            )
            .await?;

        let handle = endpoint.handle();
        starting.bound(async move { handle.close_and_wait(AttachCutReason::LeaseReleased).await });
        let url = endpoint.url.clone();
        let headers = endpoint.headers.clone();
        let lend_shutdown = endpoint.cancelled();
        // The listener's existing tracked owner handles teardown even if a
        // caller disappears during the write or the audit, before publication.
        let unpublished = lend_shutdown.clone().drop_guard();
        let open = Arc::new(OpenLend {
            id: cdp_endpoint_id.clone(),
            page_id: params.page_id.clone(),
            run_id: page.run.identity.id().clone(),
            endpoint,
            _reservation: reservation,
            _other_code: page.driver.attach_other_code(),
            _fetch_expected: page.owner.expect_fetch_guard(),
            _pool_hold: pool_hold,
            _external_driver: external_driver,
        });
        if !self
            .lends
            .insert_unless_finalized(Arc::clone(&open), CancellationToken::new())
        {
            drop(open);
            return Err(crate::errors::page_closed(&params.page_id));
        }

        self.sessions.check_lend(&params.page_id, page, &value)?;
        if let Err(error) = starting.commit(context).await {
            open.endpoint
                .handle()
                .close_and_wait(AttachCutReason::Closed)
                .await;
            self.sessions.check_lend(&params.page_id, page, &value)?;
            return Err(error);
        }
        self.sessions.update_recorded_source(&page.session).await;
        // Record the open attach in Run state (for crash recovery / read-only
        // `unconfirmed` display, ADR 0003), Audit log, and Provenance.
        record_lend_opened(
            context,
            page,
            &params.page_id,
            &cdp_endpoint_id,
            work_item_id.as_deref(),
            true,
        )
        .await;

        // End the lend automatically if its page closes or detaches, exiting
        // promptly when the lend ends first so no watcher task leaks.
        self.sessions.check_lend(&params.page_id, page, &value)?;
        if lend_shutdown.is_cancelled() {
            return Err(crate::errors::page_closed(&params.page_id));
        }
        self.spawn_lend_watcher(page, cdp_endpoint_id.clone(), lend_shutdown);
        unpublished.disarm();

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
                let _ = sessions
                    .reapply_lent_page(&page.session, &page_id, &page, None)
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
        page.owner.spawn_task(async move {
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
            let _ = watch_pages.close_lend(&cdp_endpoint_id, reason, None).await;
        });
    }

    /// Stops an active lend (or retries restoration for a previously
    /// quarantined handback) and waits until its client CDP sessions have
    /// detached, Session state and Fingerprint overrides have been restored,
    /// Run state / Audit / Browser-host cut notice have been recorded, and
    /// Provenance has recorded the truthful outcome (ADRs 0003, 0089; #921,
    /// #4786).
    async fn close_lend(
        &self,
        id: &CdpEndpointId,
        reason: AttachCutReason,
        call_cancel: Option<CancellationToken>,
    ) -> Result<CdpEndpointClosed, CallError> {
        match self.lends.close_action(id) {
            CloseAction::Active {
                handle,
                restore_cancel,
            } => {
                let mut cancel_guard = CancelRestoreOnCallCancel::new(call_cancel, restore_cancel);
                handle.close_and_wait(reason).await;
                cancel_guard.disarm();
                if let Some((session_id, page_id, outcome)) = self.lends.outcome_after_close(id)
                    && let Some(error) = outcome.to_call_error(&session_id, &page_id)
                {
                    return Err(error);
                }
                Ok(CdpEndpointClosed {})
            }
            CloseAction::NeedsRestore => match self.lends.claim_retry(id) {
                RetryClaim::Claimed {
                    session_id,
                    page_id,
                    restore_cancel,
                } => {
                    let mut cancel_guard =
                        CancelRestoreOnCallCancel::new(call_cancel, restore_cancel.clone());
                    let retry = self
                        .sessions
                        .retry_lend_restore(&session_id, &page_id, Some(&restore_cancel))
                        .await;
                    cancel_guard.disarm();
                    match retry {
                        None => {
                            self.lends.finish_retry(id, None);
                            Ok(CdpEndpointClosed {})
                        }
                        Some((run, outcome)) => {
                            record_lent_page_ended(
                                &run.trace,
                                &page_id,
                                &session_id,
                                id,
                                None,
                                reason,
                                &outcome,
                            )
                            .await;
                            let error = outcome.to_call_error(&session_id, &page_id);
                            self.lends.finish_retry(id, Some(outcome));
                            match error {
                                Some(error) => Err(error),
                                None => Ok(CdpEndpointClosed {}),
                            }
                        }
                    }
                }
                RetryClaim::InProgress {
                    session_id,
                    page_id,
                    restore_cancel,
                } => {
                    let mut cancel_guard =
                        CancelRestoreOnCallCancel::new(call_cancel, restore_cancel);
                    if let Some(page) = self.sessions.page_raw(&page_id) {
                        page.lend_teardown.wait().await;
                    }
                    cancel_guard.disarm();
                    if let Some((_, _, outcome)) = self.lends.outcome_after_close(id)
                        && let Some(error) = outcome.to_call_error(&session_id, &page_id)
                    {
                        return Err(error);
                    }
                    Ok(CdpEndpointClosed {})
                }
                RetryClaim::NotNeeded => Ok(CdpEndpointClosed {}),
            },
            CloseAction::AlreadyClosed => Ok(CdpEndpointClosed {}),
        }
    }

    /// Runs once after the lending connection has detached every client CDP
    /// session and revoked the listener: re-applies shared Session state then
    /// Page-local overrides, records the cut in Run state, Audit log,
    /// Browser-host `$/attach_cut`, and Provenance with the truthful
    /// `lent_page_ended` outcome, releases external-reader/pool/reservation
    /// guards, and retains retry state if restoration failed or was cancelled
    /// (ADRs 0003, 0089; #921, #4786).
    async fn finish_lend(
        &self,
        id: &CdpEndpointId,
        page: &OpenPage,
        page_id: &PageId,
        work_item_id: Option<&str>,
        reason: AttachCutReason,
    ) {
        let Some(restore_cancel) = self.lends.begin_finalize(id) else {
            return;
        };
        let outcome = self
            .sessions
            .end_lend(&page.session, page_id, page, Some(&restore_cancel))
            .await;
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
        record_lent_page_ended(
            &page.run.trace,
            page_id,
            &page.session,
            id,
            work_item_id,
            reason,
            &outcome,
        )
        .await;
        let open = self
            .lends
            .finish_remove(id, page.session.clone(), page_id.clone(), outcome);
        drop(open);
    }
}

async fn record_lent_page_ended(
    run_trace: &goodfetch_engine::run_trace::RunTrace,
    page_id: &PageId,
    session_id: &SessionId,
    cdp_endpoint_id: &CdpEndpointId,
    work_item_id: Option<&str>,
    reason: AttachCutReason,
    outcome: &LendRestorationOutcome,
) {
    let entry = match outcome {
        LendRestorationOutcome::Restored => json!({
            "action": "lent_page_ended",
            "page_id": page_id,
            "session_id": session_id,
            "cdp_endpoint_id": cdp_endpoint_id,
            "work_item_id": work_item_id,
            "reason": reason.as_str(),
            "reapplied": true,
            "restoration": "succeeded",
            "quarantined": false,
        }),
        LendRestorationOutcome::Failed { scope, error } => json!({
            "action": "lent_page_ended",
            "page_id": page_id,
            "session_id": session_id,
            "cdp_endpoint_id": cdp_endpoint_id,
            "work_item_id": work_item_id,
            "reason": reason.as_str(),
            "reapplied": false,
            "restoration": "failed",
            "restoration_scope": scope.as_str(),
            "quarantined": outcome.session_quarantined(),
            "page_quarantined": outcome.page_quarantined(),
            "error": error,
        }),
        LendRestorationOutcome::Cancelled { scope } => json!({
            "action": "lent_page_ended",
            "page_id": page_id,
            "session_id": session_id,
            "cdp_endpoint_id": cdp_endpoint_id,
            "work_item_id": work_item_id,
            "reason": reason.as_str(),
            "reapplied": false,
            "restoration": "cancelled",
            "restoration_scope": scope.as_str(),
            "quarantined": outcome.session_quarantined(),
            "page_quarantined": outcome.page_quarantined(),
        }),
    };
    trace::provenance(run_trace, entry).await;
    record_lent_page_timeline(
        run_trace,
        page_id,
        session_id,
        cdp_endpoint_id,
        Some(reason),
    )
    .await;
}

type LeaseSignalRx = tokio::sync::watch::Receiver<goodfetch_engine::lease::AttachLeaseSignal>;

fn reservation_metadata(
    reservation: Option<&AttachReservation>,
) -> (Option<String>, Option<LeaseSignalRx>) {
    let work_item_id = reservation
        .map(|r| r.work_item_id.clone())
        .filter(|id| !id.is_empty());
    let lease_signal = reservation.map(|r| r.signal.clone());
    (work_item_id, lease_signal)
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
    record_lent_page_timeline(
        &page.run.trace,
        page_id,
        &page.session,
        cdp_endpoint_id,
        None,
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

    fn has_active<T>(registry: &LendRegistry<T>, id: &CdpEndpointId) -> bool {
        matches!(registry.lends.get(id), Some(LendSlot::Active { .. }))
    }

    #[test]
    fn lend_registry_keeps_handle_visible_during_teardown_until_finish_remove() {
        let mut registry = LendRegistry::default();
        let page_id = PageId("page-1".to_owned());
        let session_id = SessionId("run-1.s1".to_owned());
        let id = registry.next_id(&page_id);
        let dropped = Arc::new(Mutex::new(false));
        assert!(registry.insert_unless_finalized(
            id.clone(),
            DropFlag(Arc::clone(&dropped)),
            CancellationToken::new(),
        ));

        // First `begin_finalize` claims teardown; second is a no-op.
        assert!(registry.begin_finalize(&id).is_some());
        assert!(registry.begin_finalize(&id).is_none());

        // While teardown (`end_lend` + Provenance) is still running, the active
        // entry stays in place so concurrent `close_lend` calls await
        // `close_and_wait` instead of returning early.
        assert!(has_active(&registry, &id));
        assert!(!*dropped.lock());

        // Once teardown succeeds, `finish_remove` takes the entry and drops it.
        let open =
            registry.finish_remove(&id, session_id, page_id, LendRestorationOutcome::Restored);
        assert!(open.is_some());
        assert!(!has_active(&registry, &id));
        drop(open);
        assert!(*dropped.lock());
        assert!(registry.lends.is_empty());
    }

    #[test]
    fn lend_registry_does_not_leak_open_lend_when_finalize_races_before_insert() {
        let mut registry = LendRegistry::default();
        let page_id = PageId("page-1".to_owned());
        let session_id = SessionId("run-1.s1".to_owned());
        let id = registry.next_id(&page_id);
        let dropped = Arc::new(Mutex::new(false));

        // Listener exits and runs `finish_lend` before `lend_page` calls insert.
        assert!(registry.begin_finalize(&id).is_some());
        assert!(registry.begin_finalize(&id).is_none());
        assert!(
            registry
                .finish_remove(&id, session_id, page_id, LendRestorationOutcome::Restored)
                .is_none()
        );

        // Late `insert_unless_finalized` sees the tombstone, clears it, and
        // drops `OpenLend` rather than leaking its guards in the registry.
        assert!(!registry.insert_unless_finalized(
            id.clone(),
            DropFlag(Arc::clone(&dropped)),
            CancellationToken::new(),
        ));
        assert!(*dropped.lock());
        assert!(!has_active(&registry, &id));
        assert!(registry.lends.is_empty());
    }

    #[test]
    fn lend_registry_retains_retry_state_on_failed_restoration_and_clears_on_retry_success() {
        let mut registry = LendRegistry::default();
        let page_id = PageId("page-1".to_owned());
        let session_id = SessionId("run-1.s1".to_owned());
        let id = registry.next_id(&page_id);
        let dropped = Arc::new(Mutex::new(false));
        assert!(registry.insert_unless_finalized(
            id.clone(),
            DropFlag(Arc::clone(&dropped)),
            CancellationToken::new(),
        ));
        assert!(registry.begin_finalize(&id).is_some());

        let failed = LendRestorationOutcome::Failed {
            scope: crate::sessions::LendRestorationScope::Shared,
            error: "resetPermissions failed".to_owned(),
        };
        let open = registry.finish_remove(&id, session_id.clone(), page_id.clone(), failed.clone());
        assert!(open.is_some());
        drop(open);
        assert!(
            *dropped.lock(),
            "guards must still drop even when restoration fails"
        );
        assert_eq!(
            registry.outcome_after_close(&id),
            Some((session_id, page_id, failed))
        );

        assert!(matches!(
            registry.claim_retry(&id),
            RetryClaim::Claimed { .. }
        ));
        assert!(matches!(
            registry.claim_retry(&id),
            RetryClaim::InProgress { .. }
        ));
        registry.finish_retry(&id, Some(LendRestorationOutcome::Restored));
        assert!(registry.outcome_after_close(&id).is_none());
        assert!(registry.lends.is_empty());
    }
}
