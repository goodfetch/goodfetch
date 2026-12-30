//! Session-level Lent-page primitives: teardown gating, quarantine tracking,
//! cancellation-safe restoration guards, and shared + Page-local post-detach
//! state re-application (ADR 0089, ADR 0146; #921, #4786, #5212).

use std::future::Future;
use std::sync::Arc;

use goodfetch_engine::CallContext;
use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::settings::RunSettings;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::settings::TIMEOUT_CLOSE;

use super::life::session_closed;
use super::lifecycle::SessionEvent;
use super::{OpenPage, Session, Sessions, page_closed, unavailable_state};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::PageDriver;
use crate::fingerprint_method::FingerprintPlan;
use crate::page_owner::PageOwner;
use crate::page_value::PageValue;

/// Reason a Session or Page is quarantined after incomplete lend restoration
/// (#4786).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LendQuarantine {
    pub(crate) reason: String,
}

/// Scope of an incomplete or failed post-lend restoration (#4786).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LendRestorationScope {
    /// Shared browser-context settings (such as permissions) could not be
    /// confirmed restored, quarantining the whole Session.
    Shared,
    /// Shared browser-context settings were confirmed restored, and only the
    /// lent Page's own overrides (emulation or fingerprint) failed to restore.
    PageLocal,
}

impl LendRestorationScope {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::PageLocal => "page_local",
        }
    }
}

/// Truthful result of restoring Session and Page state when a Lent page's
/// attach ends (#4786).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LendRestorationOutcome {
    /// Shared settings and (when the Page is still open) Page-local overrides
    /// were confirmed restored.
    Restored,
    /// Restoration failed at `scope`.
    Failed {
        scope: LendRestorationScope,
        error: String,
    },
    /// Restoration was cancelled before finishing at `scope`.
    Cancelled { scope: LendRestorationScope },
}

impl LendRestorationOutcome {
    /// Whether restoration fully succeeded.
    pub(crate) const fn reapplied(&self) -> bool {
        matches!(self, Self::Restored)
    }

    /// Whether the shared Session is quarantined as a result of this outcome.
    pub(crate) const fn session_quarantined(&self) -> bool {
        matches!(
            self,
            Self::Failed {
                scope: LendRestorationScope::Shared,
                ..
            } | Self::Cancelled {
                scope: LendRestorationScope::Shared,
            }
        )
    }

    /// Whether only the lent Page is quarantined as a result of this outcome.
    pub(crate) const fn page_quarantined(&self) -> bool {
        matches!(
            self,
            Self::Failed {
                scope: LendRestorationScope::PageLocal,
                ..
            } | Self::Cancelled {
                scope: LendRestorationScope::PageLocal,
            }
        )
    }

    /// Converts a non-restored outcome into the caller-facing [`CallError`].
    pub(crate) fn to_call_error(&self, session: &SessionId, page_id: &PageId) -> Option<CallError> {
        match self {
            Self::Restored => None,
            Self::Failed {
                scope: LendRestorationScope::Shared,
                error,
            } => Some(session_quarantined_error(session, error)),
            Self::Failed {
                scope: LendRestorationScope::PageLocal,
                error,
            } => Some(page_quarantined_error(session, page_id, error)),
            Self::Cancelled {
                scope: LendRestorationScope::Shared,
            } => Some(session_quarantined_error(
                session,
                "restoration was cancelled before shared settings were confirmed",
            )),
            Self::Cancelled {
                scope: LendRestorationScope::PageLocal,
            } => Some(page_quarantined_error(
                session,
                page_id,
                "restoration was cancelled before page-local overrides were confirmed",
            )),
        }
    }
}

pub(super) fn session_quarantined_error(session: &SessionId, reason: &str) -> CallError {
    CallError::new(
        &goodfetch_protocol::page::lend::SESSION_RESERVED,
        format!(
            "session `{}` is quarantined because shared settings could not be confirmed restored after lending ({reason}); retry `cdp_endpoint.close` to restore it or call `session.close`",
            session.0
        ),
        &goodfetch_protocol::page::lend::SessionReservedDetails {
            session_id: session.clone(),
        },
    )
}

pub(super) fn page_quarantined_error(
    session: &SessionId,
    page_id: &PageId,
    reason: &str,
) -> CallError {
    CallError::new(
        &goodfetch_protocol::page::lend::SESSION_RESERVED,
        format!(
            "page `{}` in session `{}` is quarantined because its page-local overrides could not be confirmed restored after lending ({reason}); sibling pages remain usable, or retry `cdp_endpoint.close` / close this page",
            page_id.0, session.0
        ),
        &goodfetch_protocol::page::lend::SessionReservedDetails {
            session_id: session.clone(),
        },
    )
}

/// Ensures that dropping a restoration future mid-await leaves the appropriate
/// scope quarantined so no caller can reuse uncertain state (#4786).
struct RestoreCancelGuard {
    session_quarantine: Arc<crate::sync::Mutex<Option<LendQuarantine>>>,
    page_owner: Option<PageOwner>,
    scope: LendRestorationScope,
    armed: bool,
}

impl RestoreCancelGuard {
    fn new(
        session_quarantine: Arc<crate::sync::Mutex<Option<LendQuarantine>>>,
        page_owner: Option<PageOwner>,
    ) -> Self {
        Self {
            session_quarantine,
            page_owner,
            scope: LendRestorationScope::Shared,
            armed: true,
        }
    }

    fn shared_confirmed(&mut self) {
        self.scope = LendRestorationScope::PageLocal;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RestoreCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match self.scope {
            LendRestorationScope::Shared => {
                if let Some(mut slot) = self.session_quarantine.lock_on_drop() {
                    *slot = Some(LendQuarantine {
                        reason: "restoration cancelled before shared settings were confirmed"
                            .to_owned(),
                    });
                }
            }
            LendRestorationScope::PageLocal => {
                if let Some(page_owner) = &self.page_owner {
                    page_owner.quarantine_after_lend_on_drop(
                        "restoration cancelled before page-local overrides were confirmed"
                            .to_owned(),
                    );
                }
            }
        }
    }
}

/// Coordinates teardown and publication of an active Lent page on a Session
/// (ADR 0089; #921, #4786).
#[derive(Clone)]
pub(crate) struct LendTeardownGate {
    tx: Arc<tokio::sync::watch::Sender<usize>>,
}

/// Releases one hold on [`LendTeardownGate`] when dropped, even on task
/// cancellation.
pub(crate) struct LendTeardownGuard {
    tx: Arc<tokio::sync::watch::Sender<usize>>,
}

/// Roll back the transition if binding fails or is cancelled. Teardown paths
/// (`retire`, `session.close`, and Run end) wait for publication and close any
/// bound lend so loan cleanup finishes before pages and browsers stop.
pub(crate) struct StartingLend {
    session: Arc<Session>,
    _publishing: LendTeardownGuard,
    reservation: Option<crate::page_value::LendCommit>,
    bound: bool,
}

impl StartingLend {
    pub(crate) fn bound(&mut self, close: impl Future<Output = ()> + Send + 'static) {
        *self.session.lend.close_lend.lock() = Some(Box::pin(close));
        self.bound = true;
    }

    pub(crate) async fn commit(&mut self, context: &CallContext) -> Result<(), CallError> {
        if let Some(reservation) = self.reservation.take() {
            reservation
                .await
                .map_err(|error| unavailable_state(&self.session.run, &error, context))?;
        }
        let _ = self.session.lend.was_lent.set(());
        Ok(())
    }
}

impl Drop for StartingLend {
    fn drop(&mut self) {
        if !self.bound {
            let _ = self.session.life.apply(SessionEvent::AttachEnded, None);
        }
    }
}

impl Drop for LendTeardownGuard {
    fn drop(&mut self) {
        self.tx.send_modify(|active| {
            *active = active.saturating_sub(1);
        });
    }
}

impl LendTeardownGate {
    pub(super) fn new() -> Self {
        let (tx, _) = tokio::sync::watch::channel(0);
        Self { tx: Arc::new(tx) }
    }

    pub(crate) fn begin(&self) -> LendTeardownGuard {
        self.tx.send_modify(|active| *active += 1);
        LendTeardownGuard {
            tx: Arc::clone(&self.tx),
        }
    }

    pub(super) fn active(&self) -> bool {
        *self.tx.borrow() != 0
    }

    pub(crate) async fn wait(&self) {
        if !self.active() {
            return;
        }
        let mut rx = self.tx.subscribe();
        if *rx.borrow() == 0 {
            return;
        }
        let _ = rx.wait_for(|active| *active == 0).await;
    }
}

/// Waits for any in-flight lend publication or detach cleanup on `open`,
/// closes an active lend handle if present, and waits until teardown completes
/// (bounded by `timeout.close`).
pub(super) async fn drain_active_lend(open: &Session) -> Result<(), CallError> {
    if !open.lend.lend_teardown.active()
        && open.lend.was_lent.get().is_none()
        && open.lend.close_lend.lock().is_none()
    {
        return Ok(());
    }
    let run = &open.run.identity;
    let deadline = Deadline::of_resolved(run.settings().map(RunSettings::resolved), &TIMEOUT_CLOSE);
    deadline
        .within(
            &run.clock(),
            WaitedFor::ANSWER,
            drain_lend_state(&open.lend.lend_teardown, &open.lend.close_lend),
        )
        .await
}

pub(super) async fn drain_lend_state(
    gate: &LendTeardownGate,
    close_lend: &crate::sync::Mutex<Option<crate::page_value::Opening<'static, ()>>>,
) {
    gate.wait().await;
    let close = close_lend.lock().take();
    if let Some(close) = close {
        close.await;
    }
    gate.wait().await;
}

/// Waits (bounded by `timeout.close`) for live Run-owned lent-page download
/// watchers on `run` to finish restoring `Browser.setDownloadBehavior` and
/// cleaning up staging folders after Run cancellation, before `pool.stop()`
/// disconnects Borrowed browsers (#806).
pub(super) async fn drain_download_watchers(
    run: &goodfetch_engine::run_identity::RunIdentity,
    download_watchers: &LendTeardownGate,
) -> Result<(), CallError> {
    if !download_watchers.active() {
        return Ok(());
    }
    let deadline = Deadline::of_resolved(run.settings().map(RunSettings::resolved), &TIMEOUT_CLOSE);
    deadline
        .within(&run.clock(), WaitedFor::ANSWER, download_watchers.wait())
        .await
}

impl Sessions {
    /// The driver of a Spare page can acquire a different lease. Check the
    /// original value and the Page ID it belonged to across every wait.
    pub(crate) fn check_lend(
        &self,
        id: &PageId,
        page: &OpenPage,
        value: &PageValue,
    ) -> Result<(), CallError> {
        if let Some(lease) = value.lease()
            && let Err(ended) = lease.check()
        {
            let error = lease.attach_ended(ended).unwrap_or_else(|| {
                lease.withheld(ended, goodfetch_protocol::page::lend::PAGE_LEND.name)
            });
            return Err(page.life.withheld(error));
        }
        if !std::ptr::eq(value, page.driver.value().as_ref())
            || !self
                .index
                .page(id)
                .is_some_and(|current| Arc::ptr_eq(&page.0, &current.0))
        {
            return Err(page_closed(id));
        }
        page.check_usable(id)
    }

    /// Transitions `session` from `Open` to `Lent` for `page.lend()` (ADR 0089).
    /// Refuses a quarantined Session with `session_reserved`, a `stealth`
    /// Session without `stealth.allow_runtime` with `capability_unavailable`,
    /// and a second concurrent lend on the same Session with
    /// `session_reserved`.
    pub(crate) async fn begin_lend(
        &self,
        id: &PageId,
        page: &OpenPage,
        value: &PageValue,
        pre_reserved: Option<crate::page_value::LendCommit>,
    ) -> Result<StartingLend, CallError> {
        let session = &page.session;
        let open = self
            .index
            .session(session)
            .ok_or_else(|| session_closed(session))?;
        open.check_usable(session)?;
        if let Some(refusal) = open
            .fingerprint
            .as_ref()
            .and_then(FingerprintPlan::runtime_refusal)
        {
            return Err(refusal);
        }
        let pooled = open.life.pooled();
        // A later attach by this holder is already permanently withdrawn.
        let reservation = if let Some(commit) = pre_reserved {
            Some(commit)
        } else if pooled && open.lend.was_lent.get().is_none() {
            let reserved = match (value.gate(), &open.pool_id) {
                (Some(gate), Some(pool_id)) => gate.reserve_for_lend(pool_id.clone()).await,
                _ => None,
            };
            self.check_lend(id, page, value)?;
            if reserved.is_none() {
                return Err(CallError::new(
                    &goodfetch_protocol::page::lend::SESSION_RESERVED,
                    "The Session is unavailable for an exclusive attach.",
                    &goodfetch_protocol::page::lend::SessionReservedDetails {
                        session_id: session.clone(),
                    },
                ));
            }
            reserved
        } else {
            None
        };
        let publishing = open.lend.lend_teardown.begin();
        open.life.apply(SessionEvent::Lend, None).map(drop)?;
        Ok(StartingLend {
            session: open,
            _publishing: publishing,
            reservation,
            bound: false,
        })
    }

    /// Re-applies `session`'s shared browser-context state (permissions) and
    /// then `page`'s Page-local state (emulation, identity locale, and stealth
    /// Fingerprint method overrides) after a CDP session detaches from a Lent
    /// page (ADR 0089; #921, #4786).
    ///
    /// On shared failure or cancellation, quarantines the shared Session across
    /// all tabs and `session.save_identity`. When shared restoration succeeds
    /// and only Page-local restoration fails or is cancelled, clears Session
    /// quarantine so sibling tabs stay usable and quarantines only `page`.
    pub(crate) async fn reapply_lent_page(
        &self,
        session: &SessionId,
        page_id: &PageId,
        page: &OpenPage,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> LendRestorationOutcome {
        let Some(open) = self.index.session(session) else {
            return LendRestorationOutcome::Restored;
        };
        self.reapply_session_and_page(&open, session, page_id, Some(page), cancel)
            .await
    }

    /// Re-applies shared and Page-local state after a Lent page's attach ends
    /// and transitions `session` from `Lent` to `Open` (keeping `lend_quarantine`
    /// set whenever shared restoration is uncertain; ADR 0089; #921, #4786).
    pub(crate) async fn end_lend(
        &self,
        session: &SessionId,
        page_id: &PageId,
        page: &OpenPage,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> LendRestorationOutcome {
        let outcome = self.reapply_lent_page(session, page_id, page, cancel).await;
        if let Some(open) = self.index.session(session) {
            let _ = open.life.apply(SessionEvent::AttachEnded, None);
        }
        outcome
    }

    /// Retries post-lend restoration for a previously quarantined Session or
    /// Page while holding the Session-wide `lend_teardown` gate (#4786).
    /// Returns `None` when the Session has already closed.
    pub(crate) async fn retry_lend_restore(
        &self,
        session: &SessionId,
        page_id: &PageId,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Option<(Arc<BrowserRun>, LendRestorationOutcome)> {
        let open = self.index.session(session)?;
        let _teardown = open.lend.lend_teardown.begin();
        let page = self.index.page(page_id);
        let outcome = self
            .reapply_session_and_page(&open, session, page_id, page.as_ref(), cancel)
            .await;
        let _ = open.life.apply(SessionEvent::AttachEnded, None);
        Some((Arc::clone(&open.run), outcome))
    }

    async fn reapply_session_and_page(
        &self,
        open: &Session,
        session: &SessionId,
        page_id: &PageId,
        page: Option<&OpenPage>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> LendRestorationOutcome {
        let mut cancel_guard = RestoreCancelGuard::new(
            Arc::clone(&open.lend.lend_quarantine),
            page.map(|p| p.owner.clone()),
        );

        // The Engine owns restoration even after the attempt ends. Give only
        // this cleanup a private request value. Replacing the shared value
        // would also remove the lease check from the borrower's handles.
        let restoration = page.map(|page| {
            let driver = page
                .driver
                .clone()
                .with_value(PageValue::empty(), open.run.identity.clock());
            (page, driver)
        });
        let driver = restoration.as_ref().map(|(_, driver)| driver);
        if let Some(failed) = self
            .reapply_shared_scope(open, session, driver, cancel)
            .await
        {
            cancel_guard.disarm();
            return failed;
        }
        cancel_guard.shared_confirmed();

        // Phase 2: Page-local restoration (emulation, identity locale, and
        // stealth Fingerprint overrides). If the lent page has already closed,
        // no live target remains to restore or reuse.
        let Some((page, driver)) = restoration.filter(|_| self.index.page(page_id).is_some())
        else {
            cancel_guard.disarm();
            return LendRestorationOutcome::Restored;
        };

        let outcome = self
            .reapply_page_local_scope(open, session, page_id, page, &driver, cancel)
            .await;
        cancel_guard.disarm();
        outcome
    }

    async fn reapply_shared_scope(
        &self,
        open: &Session,
        session: &SessionId,
        driver: Option<&PageDriver>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Option<LendRestorationOutcome> {
        let shared_result = {
            let shared_fut = open.seat.reapply_shared_after_attach(driver);
            tokio::select! {
                biased;
                () = open.owner.cancelled() => None,
                () = async {
                    match cancel {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => None,
                result = shared_fut => Some(result),
            }
        };
        match shared_result {
            None => {
                *open.lend.lend_quarantine.lock() = Some(LendQuarantine {
                    reason: "restoration cancelled before shared settings were confirmed"
                        .to_owned(),
                });
                Some(LendRestorationOutcome::Cancelled {
                    scope: LendRestorationScope::Shared,
                })
            }
            Some(Err(error))
                if error.code() == goodfetch_protocol::connection::CALL_CANCELLED.name =>
            {
                *open.lend.lend_quarantine.lock() = Some(LendQuarantine {
                    reason: error.to_string(),
                });
                Some(LendRestorationOutcome::Cancelled {
                    scope: LendRestorationScope::Shared,
                })
            }
            Some(Err(error)) => {
                tracing::debug!(
                    %error,
                    session_id = %session.0,
                    "could not re-apply shared Session state after lend ended; quarantining Session"
                );
                let message = error.to_string();
                *open.lend.lend_quarantine.lock() = Some(LendQuarantine {
                    reason: message.clone(),
                });
                Some(LendRestorationOutcome::Failed {
                    scope: LendRestorationScope::Shared,
                    error: message,
                })
            }
            Some(Ok(())) => {
                *open.lend.lend_quarantine.lock() = None;
                None
            }
        }
    }

    async fn reapply_page_local_scope(
        &self,
        open: &Session,
        session: &SessionId,
        page_id: &PageId,
        page: &OpenPage,
        driver: &PageDriver,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> LendRestorationOutcome {
        let page_local_result = {
            let page_fut = async {
                open.seat.reapply_page_local_after_attach(driver).await?;
                if let Some(fingerprint) = &open.fingerprint {
                    let cdp_page = crate::cdp::CdpPage::of(driver);
                    let previous_script = page.fingerprint_script.lock().clone();
                    let new_script = fingerprint
                        .reapply(
                            &cdp_page,
                            (&open.run, session, page_id),
                            &open.injections,
                            previous_script.as_deref(),
                        )
                        .await?;
                    if let Some(id) = new_script {
                        *page.fingerprint_script.lock() = Some(id);
                    }
                }
                Ok::<(), CallError>(())
            };
            tokio::select! {
                biased;
                () = open.owner.cancelled() => None,
                () = page.owner.cancelled() => None,
                () = async {
                    match cancel {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => None,
                result = page_fut => Some(result),
            }
        };

        match page_local_result {
            None => {
                page.owner.quarantine_after_lend(
                    "restoration cancelled before page-local overrides were confirmed".to_owned(),
                );
                LendRestorationOutcome::Cancelled {
                    scope: LendRestorationScope::PageLocal,
                }
            }
            Some(Err(error))
                if error.code() == goodfetch_protocol::connection::CALL_CANCELLED.name =>
            {
                page.owner.quarantine_after_lend(error.to_string());
                LendRestorationOutcome::Cancelled {
                    scope: LendRestorationScope::PageLocal,
                }
            }
            Some(Err(error)) => {
                tracing::debug!(
                    %error,
                    session_id = %session.0,
                    page_id = %page_id.0,
                    "could not re-apply Page-local overrides after lend ended; quarantining Page only"
                );
                let message = error.to_string();
                page.owner.quarantine_after_lend(message.clone());
                LendRestorationOutcome::Failed {
                    scope: LendRestorationScope::PageLocal,
                    error: message,
                }
            }
            Some(Ok(())) => {
                page.owner.clear_lend_quarantine();
                LendRestorationOutcome::Restored
            }
        }
    }
}
