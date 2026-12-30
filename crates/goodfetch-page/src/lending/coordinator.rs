//! Single coordinator for Lent-page lifecycle, slot reservation, teardown,
//! post-lend restoration retries, and Provenance (`page.lend`,
//! `cdp_endpoint.close`; ADRs 0017, 0067, 0089, 0099, 0146; #749, #921, #4786,
//! #5212).
//!
//! Reserves each lend slot before binding and starting the loopback WebSocket
//! listener, and activates the slot before spawning the accept loop so
//! teardown (`finish_lend`) can never race ahead of insertion and no
//! `FinalizedBeforeInsert` tombstone is needed.

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::governor::PageHold;
use goodfetch_engine::lease::{AttachCutNotice, AttachReservation};
use goodfetch_engine::runs::ExternalDriverGuard;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::page::lend::{
    AttachCutReason, CdpEndpointClosed, CdpEndpointId, CdpEndpointOpened, PAGE_LEND, PageLendParams,
};
use goodfetch_protocol::page::{PageId, SessionId};
use tokio_util::sync::CancellationToken;

use super::recording::{
    record_cut_in_run_state, record_lend_end_audit, record_lend_opened, record_lent_page_ended,
};
use super::{
    AsyncCallback, BoundLend, DetachedCallback, DownloadBehaviorClaim, DownloadBehaviorLease,
    DownloadBehaviorRegistry, LendEndpoint, LendHandle, LendStart, LentDownloads, bind,
};
use crate::cdp::driver::OtherCodeGuard;
use crate::errors::page_closed;
use crate::pool::Hold;
use crate::sessions::{LendRestorationOutcome, OpenPage, Sessions};
use crate::sync::Mutex;

/// Single coordinator owning all active Lent-page endpoints and pending
/// post-lend restoration retries across the engine (ADR 0089, ADR 0146).
#[derive(Clone)]
pub(crate) struct LendCoordinator {
    sessions: Sessions,
    registry: Arc<Mutex<LendRegistry<Arc<OpenLend>>>>,
    download_behaviors: DownloadBehaviorRegistry,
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
    /// Reserved before binding and starting the WebSocket listener; removed on
    /// bind failure or cancellation, or promoted to `Active` synchronously
    /// before the listener task spawns.
    Reserved { restore_cancel: CancellationToken },
    /// The listener was bound, guards are held, and the slot is active;
    /// `finalizing` becomes `true` once `finish_lend` starts teardown while
    /// keeping the handle visible to concurrent `close_lend` calls until
    /// teardown completes.
    Active {
        open: T,
        finalizing: bool,
        restore_cancel: CancellationToken,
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
    /// Reserves a fresh lend slot before binding and starting the WebSocket
    /// listener so no listener task can ever outrun slot creation (#5212).
    fn reserve(&mut self, page_id: &PageId) -> CdpEndpointId {
        self.next_id += 1;
        let id = CdpEndpointId(format!("{}.lend-{}", page_id.0, self.next_id));
        self.lends.insert(
            id.clone(),
            LendSlot::Reserved {
                restore_cancel: CancellationToken::new(),
            },
        );
        id
    }

    /// Promotes a previously reserved slot to `Active` synchronously before
    /// spawning the WebSocket accept task. Returns `false` if the reservation
    /// was already cancelled.
    fn activate(&mut self, id: &CdpEndpointId, open: T) -> bool {
        let Some(LendSlot::Reserved { restore_cancel }) = self.lends.remove(id) else {
            return false;
        };
        self.lends.insert(
            id.clone(),
            LendSlot::Active {
                open,
                finalizing: false,
                restore_cancel,
            },
        );
        true
    }

    /// Drops an unactivated reservation when listener binding fails or the
    /// opening call is cancelled before activation.
    fn cancel_reservation(&mut self, id: &CdpEndpointId) {
        if matches!(self.lends.get(id), Some(LendSlot::Reserved { .. })) {
            self.lends.remove(id);
        }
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
            Some(LendSlot::Reserved { .. } | LendSlot::NeedsRestore(_)) | None => None,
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
        match self.lends.get(id) {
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
            Some(LendSlot::Reserved { .. } | LendSlot::NeedsRestore(_)) | None => {
                if let Some(pending) = pending {
                    self.lends
                        .insert(id.clone(), LendSlot::NeedsRestore(pending));
                }
                None
            }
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
            Some(LendSlot::Reserved { .. } | LendSlot::Active { .. }) | None => None,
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

/// Releases an unactivated [`LendSlot::Reserved`] slot if binding fails or the
/// opening future is dropped before [`LendCoordinator::activate`] runs.
struct ReservationGuard {
    registry: Arc<Mutex<LendRegistry<Arc<OpenLend>>>>,
    id: CdpEndpointId,
    armed: bool,
}

impl ReservationGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if self.armed
            && let Some(mut registry) = self.registry.lock_on_drop()
        {
            registry.cancel_reservation(&self.id);
        }
    }
}

/// Aborts a freshly started download watcher if `open_lend` returns an error
/// or is cancelled before publishing the lending endpoint.
struct AbortDownloadsOnDrop {
    downloads: Option<LentDownloads>,
}

impl AbortDownloadsOnDrop {
    fn new(downloads: LentDownloads) -> Self {
        Self {
            downloads: Some(downloads),
        }
    }

    fn disarm(&mut self) {
        self.downloads = None;
    }
}

impl Drop for AbortDownloadsOnDrop {
    fn drop(&mut self) {
        if let Some(downloads) = self.downloads.take() {
            downloads.abort();
        }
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

impl LendCoordinator {
    /// Creates a new Lent-page coordinator wired to `sessions`.
    pub(crate) fn new(sessions: Sessions) -> Self {
        Self {
            sessions,
            registry: Arc::new(Mutex::new(LendRegistry::default())),
            download_behaviors: DownloadBehaviorRegistry::default(),
        }
    }

    fn register_download_watcher(
        &self,
        page_id: PageId,
        endpoint_id: CdpEndpointId,
        context_key: (u64, String),
        token: CancellationToken,
    ) -> (DownloadBehaviorLease, DownloadBehaviorClaim) {
        self.download_behaviors
            .register(page_id, endpoint_id, context_key, token)
    }

    fn reserve(&self, page_id: &PageId) -> (CdpEndpointId, ReservationGuard) {
        let id = self.registry.lock().reserve(page_id);
        let guard = ReservationGuard {
            registry: Arc::clone(&self.registry),
            id: id.clone(),
            armed: true,
        };
        (id, guard)
    }

    fn activate(
        &self,
        id: &CdpEndpointId,
        open: Arc<OpenLend>,
        mut guard: ReservationGuard,
    ) -> bool {
        let activated = self.registry.lock().activate(id, open);
        guard.disarm();
        activated
    }

    fn close_action(&self, id: &CdpEndpointId) -> CloseAction {
        match self.registry.lock().lends.get(id) {
            Some(LendSlot::Active {
                open,
                restore_cancel,
                ..
            }) => CloseAction::Active {
                handle: open.endpoint.handle(),
                restore_cancel: restore_cancel.clone(),
            },
            Some(LendSlot::NeedsRestore(_)) => CloseAction::NeedsRestore,
            Some(LendSlot::Reserved { .. }) | None => CloseAction::AlreadyClosed,
        }
    }

    fn begin_finalize(&self, id: &CdpEndpointId) -> Option<CancellationToken> {
        self.registry.lock().begin_finalize(id)
    }

    fn finish_remove(
        &self,
        id: &CdpEndpointId,
        session_id: SessionId,
        page_id: PageId,
        outcome: LendRestorationOutcome,
    ) -> Option<Arc<OpenLend>> {
        self.registry
            .lock()
            .finish_remove(id, session_id, page_id, outcome)
    }

    fn outcome_after_close(
        &self,
        id: &CdpEndpointId,
    ) -> Option<(SessionId, PageId, LendRestorationOutcome)> {
        self.registry.lock().outcome_after_close(id)
    }

    fn claim_retry(&self, id: &CdpEndpointId) -> RetryClaim {
        self.registry.lock().claim_retry(id)
    }

    fn finish_retry(&self, id: &CdpEndpointId, outcome: Option<LendRestorationOutcome>) {
        self.registry.lock().finish_retry(id, outcome);
    }

    /// Opens a scoped WebSocket CDP endpoint for `page`, reserving the lend
    /// slot before binding and activating it synchronously before spawning the
    /// listener task (ADRs 0003, 0089; #254, #5212).
    pub(crate) async fn open_lend(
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
        let mut attach_reservation = if let Some(lease) = page.lease() {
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
        let pre_reserved = attach_reservation
            .as_ref()
            .and_then(AttachReservation::take_commit);
        let mut starting = self
            .sessions
            .begin_lend(&params.page_id, page, &value, pre_reserved)
            .await?;
        self.sessions.check_lend(&params.page_id, page, &value)?;

        // Reserve the slot before binding/starting the WebSocket listener so
        // teardown can never outrun insertion.
        let (cdp_endpoint_id, slot_reservation) = self.reserve(&params.page_id);
        if attach_reservation.is_none() {
            // On a Browser host, bind any lease grant delivered via
            // `$/attach_lease` before `page.lend` arrived (ADR 0003).
            attach_reservation = page
                .run
                .engine
                .attach_leases()
                .take_grant(&params.page_id.0, &cdp_endpoint_id.0);
        }
        let work_item_id = attach_reservation
            .as_ref()
            .map(|r| r.work_item_id.clone())
            .filter(|id| !id.is_empty());
        let (downloads, mut unpublished_downloads) = self
            .start_lent_downloads(&cdp_endpoint_id, &params.page_id, page, context)
            .await?;

        let bound = self
            .bind_lend_endpoint(
                &cdp_endpoint_id,
                &params.page_id,
                page,
                context,
                work_item_id.clone(),
                attach_reservation.as_ref(),
                downloads,
            )
            .await?;

        self.sessions.check_lend(&params.page_id, page, &value)?;

        let (endpoint, runner) = bound.into_parts();
        let handle = endpoint.handle();
        let url = endpoint.url.clone();
        let headers = endpoint.headers.clone();
        let lend_shutdown = endpoint.cancelled();
        let open = Arc::new(OpenLend {
            endpoint,
            _reservation: attach_reservation,
            _other_code: page.driver.attach_other_code(),
            _pool_hold: pool_hold,
            _external_driver: external_driver,
        });

        // Synchronous handoff with zero `.await` between slot activation,
        // `starting.bound`, and spawning the accept loop.
        if !self.activate(&cdp_endpoint_id, Arc::clone(&open), slot_reservation) {
            return Err(page_closed(&params.page_id));
        }
        starting.bound(async move { handle.close_and_wait(AttachCutReason::LeaseReleased).await });
        runner.spawn();

        // The listener's existing tracked owner handles teardown even if a
        // caller disappears during the write or the audit, before publication.
        let unpublished = lend_shutdown.clone().drop_guard();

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
            return Err(page_closed(&params.page_id));
        }
        self.spawn_lend_watcher(page, cdp_endpoint_id.clone(), lend_shutdown);
        unpublished.disarm();
        unpublished_downloads.disarm();

        Ok(CdpEndpointOpened {
            cdp_endpoint_id,
            url,
            headers,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards per-lend wiring parameters into lending::bind"
    )]
    async fn bind_lend_endpoint(
        &self,
        cdp_endpoint_id: &CdpEndpointId,
        page_id: &PageId,
        page: &OpenPage,
        context: &CallContext,
        work_item_id: Option<String>,
        reservation: Option<&AttachReservation>,
        downloads: LentDownloads,
    ) -> Result<BoundLend, CallError> {
        let lease_signal = reservation.map(|r| r.signal.clone());
        let shared_host = !context.navigator(&page.run.identity).reads_files();
        let (on_detached, on_target_detached, on_lent_target_closed) =
            self.lend_callbacks(cdp_endpoint_id, page, page_id, work_item_id.clone());

        bind(LendStart {
            endpoint_id: cdp_endpoint_id.0.clone(),
            page_id: page_id.clone(),
            page: page.clone(),
            shared_host,
            work_item_id,
            lease_signal,
            on_detached,
            on_target_detached,
            on_lent_target_closed,
            downloads,
        })
        .await
    }

    async fn start_lent_downloads(
        &self,
        cdp_endpoint_id: &CdpEndpointId,
        page_id: &PageId,
        page: &OpenPage,
        context: &CallContext,
    ) -> Result<(LentDownloads, AbortDownloadsOnDrop), CallError> {
        let download_superseded = CancellationToken::new();
        let (behavior_lease, behavior_claim) = self.register_download_watcher(
            page_id.clone(),
            cdp_endpoint_id.clone(),
            page.driver.download_behavior_context_key(),
            download_superseded.clone(),
        );
        let (downloads, staging_dir) = LentDownloads::start(
            page_id.clone(),
            &cdp_endpoint_id.0,
            page,
            self.sessions.clone(),
            context.events().clone(),
            download_superseded,
            behavior_lease,
        )
        .await?;
        let unpublished_downloads = AbortDownloadsOnDrop::new(downloads.clone());
        let lend_call = crate::errors::Call::Action {
            operation: PAGE_LEND.name,
        };
        // Advance context behavior ownership right before sending
        // `Browser.setDownloadBehavior(allowAndName)` so cancel-drop still
        // restores behavior if the CDP frame was already queued on the pipe,
        // while earlier failures never advance the context generation (B3b).
        if !behavior_claim.mark_behavior_attempted() {
            return Err(page_closed(page_id));
        }
        page.driver
            .enable_lent_downloads(&staging_dir, &lend_call)
            .await?;
        Ok((downloads, unpublished_downloads))
    }

    fn lend_callbacks(
        &self,
        cdp_endpoint_id: &CdpEndpointId,
        page: &OpenPage,
        page_id: &PageId,
        work_item_id: Option<String>,
    ) -> (DetachedCallback, AsyncCallback, AsyncCallback) {
        let coordinator = self.clone();
        let cleanup_id = cdp_endpoint_id.clone();
        let cleanup_page = page.clone();
        let cleanup_page_id = page_id.clone();
        let on_detached: DetachedCallback = Arc::new(move |reason| {
            let coordinator = coordinator.clone();
            let id = cleanup_id.clone();
            let page = cleanup_page.clone();
            let page_id = cleanup_page_id.clone();
            let work_item_id = work_item_id.clone();
            Box::pin(async move {
                coordinator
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
        lend_shutdown: CancellationToken,
    ) {
        let coordinator = self.clone();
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
            let _ = coordinator.close_lend(&cdp_endpoint_id, reason, None).await;
        });
    }

    /// Stops an active lend (or retries restoration for a previously
    /// quarantined handback) and waits until its client CDP sessions have
    /// detached, Session state and Fingerprint overrides have been restored,
    /// Run state / Audit / Browser-host cut notice have been recorded, and
    /// Provenance has recorded the truthful outcome (ADRs 0003, 0089; #921,
    /// #4786).
    pub(crate) async fn close_lend(
        &self,
        id: &CdpEndpointId,
        reason: AttachCutReason,
        call_cancel: Option<CancellationToken>,
    ) -> Result<CdpEndpointClosed, CallError> {
        match self.close_action(id) {
            CloseAction::Active {
                handle,
                restore_cancel,
            } => {
                let mut cancel_guard = CancelRestoreOnCallCancel::new(call_cancel, restore_cancel);
                handle.close_and_wait(reason).await;
                cancel_guard.disarm();
                if let Some((session_id, page_id, outcome)) = self.outcome_after_close(id)
                    && let Some(error) = outcome.to_call_error(&session_id, &page_id)
                {
                    return Err(error);
                }
                Ok(CdpEndpointClosed {})
            }
            CloseAction::NeedsRestore => match self.claim_retry(id) {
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
                            self.finish_retry(id, None);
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
                            self.finish_retry(id, Some(outcome));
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
                    if let Some((_, _, outcome)) = self.outcome_after_close(id)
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
        let Some(restore_cancel) = self.begin_finalize(id) else {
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
        let open = self.finish_remove(id, page.session.clone(), page_id.clone(), outcome);
        drop(open);
    }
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
        let id = registry.reserve(&page_id);
        let dropped = Arc::new(Mutex::new(false));
        assert!(registry.activate(&id, DropFlag(Arc::clone(&dropped))));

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
        let id = registry.reserve(&page_id);
        let dropped = Arc::new(Mutex::new(false));

        // Slot reservation happens before binding and spawning the listener,
        // so `begin_finalize` before activation never creates a tombstone.
        assert!(registry.begin_finalize(&id).is_none());
        assert!(matches!(
            registry.lends.get(&id),
            Some(LendSlot::Reserved { .. })
        ));

        // Cancelling the reservation removes the slot cleanly, and any late
        // activation drops the unattached handle without leaking guards.
        registry.cancel_reservation(&id);
        assert!(registry.lends.is_empty());
        assert!(!registry.activate(&id, DropFlag(Arc::clone(&dropped))));
        assert!(*dropped.lock());
        assert!(!has_active(&registry, &id));
        assert!(registry.lends.is_empty());
    }

    #[test]
    fn lend_registry_reserves_before_bind_and_cancels_cleanly_on_bind_failure() {
        let mut registry: LendRegistry<DropFlag> = LendRegistry::default();
        let page_id = PageId("page-2".to_owned());
        let id = registry.reserve(&page_id);
        assert!(matches!(
            registry.lends.get(&id),
            Some(LendSlot::Reserved { .. })
        ));

        // Cancelling a reservation leaves the registry empty with no tombstone;
        // a second cancel is a safe no-op and subsequent reservations get new IDs.
        registry.cancel_reservation(&id);
        registry.cancel_reservation(&id);
        assert!(registry.lends.is_empty());

        let next_id = registry.reserve(&page_id);
        assert_ne!(id, next_id);
        let dropped = Arc::new(Mutex::new(false));
        assert!(registry.activate(&next_id, DropFlag(Arc::clone(&dropped))));
        assert!(has_active(&registry, &next_id));
        assert!(!*dropped.lock());
    }

    #[test]
    fn lend_registry_retains_retry_state_on_failed_restoration_and_clears_on_retry_success() {
        let mut registry = LendRegistry::default();
        let page_id = PageId("page-1".to_owned());
        let session_id = SessionId("run-1.s1".to_owned());
        let id = registry.reserve(&page_id);
        let dropped = Arc::new(Mutex::new(false));
        assert!(registry.activate(&id, DropFlag(Arc::clone(&dropped))));
        assert!(registry.begin_finalize(&id).is_some());

        let failed = LendRestorationOutcome::Failed {
            scope: crate::sessions::lend::LendRestorationScope::Shared,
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
