//! Personal Browser host transport-loss, reconnect setup/rollback, and
//! offline/readiness waiting on [`BrowserHostLink`] (ADR 0056; issue 756).

use std::sync::Arc;

use goodfetch_engine::runs::PauseHeld;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::run::{EngineStep, HumanPause, PauseOrigin};

use crate::sessions::lifecycle::SessionState;

use super::super::calls::TransportGeneration;
use super::super::offline::{
    HostBackOutcome, HostKind, OFFLINE_PAUSE_REASON, browser_host_unreachable, browser_quit,
};
use super::super::personal::AcceptedPersonalHost;
use super::super::{RemoteSessions, cancelled_by_client};
use super::BrowserHostLink;

impl BrowserHostLink {
    fn raise_offline_pause(&self, session: String) -> PauseHeld {
        self.progress.pause(HumanPause {
            session,
            page: String::new(),
            reason: Some(OFFLINE_PAUSE_REASON.to_owned()),
            until: Some("browser_host_reconnect".to_owned()),
            raised_by: PauseOrigin::Engine {
                step: EngineStep::BrowserOffline,
            },
            since: std::time::SystemTime::from(self.clock.timestamp()),
            deadline: None,
        })
    }

    /// Handles an unexpected transport drop on this link (`LinkReader` EOF
    /// while `!self.shutdown.is_cancelled()`).
    pub(in crate::browser_host) async fn on_transport_lost(
        self: &Arc<Self>,
        generation: TransportGeneration,
        remote: &RemoteSessions,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        // Ignore late EOF notifications from a superseded transport generation,
        // and atomically clear open lends and mirrored pauses under strict lock
        // order `calls -> {lends, mirrored_pauses}` so a racing
        // `register_remote_lend` or stale `LinkReader` sees the lost generation.
        let (detached, dropped, cleared_pauses) = {
            let mut calls = self.calls.lock();
            if calls.has_newer_generation(generation) {
                return;
            }
            let detached = calls.detach_generation(generation);
            let dropped = self.lends.lock().clear_all_for_lost_generation(generation);
            let cleared_pauses = std::mem::take(&mut *self.mirrored_pauses.lock());
            (detached, dropped, cleared_pauses)
        };
        drop(cleared_pauses);
        if let Some(previous) = detached {
            previous.transport_shutdown.cancel();
        }
        self.transport_ready.notify_waiters();
        remote.drop_lends_for_link_through(self, generation);
        // Record every open remote raw CDP attach on this link as `unconfirmed`
        // in the Audit log and Run state (ADR 0003).
        self.retire_dropped_lends(dropped).await;
        if self.tracker.kind() != HostKind::Personal {
            remote.drop_page_leases_for_link(self);
        }
        let session = self
            .session_id
            .lock()
            .as_ref()
            .map_or_else(|| self.run_id.as_str().to_owned(), |s| s.0.clone());
        if let Ok(Some(effect)) = self
            .tracker
            .on_link_lost_with_pause_if(
                || {
                    !self.shutdown.is_cancelled()
                        && !self.calls.lock().has_newer_generation(generation)
                },
                || Some(self.raise_offline_pause(session)),
            )
            .await
            && matches!(
                effect,
                crate::sessions::lifecycle::SessionEffect::Suspend
                    | crate::sessions::lifecycle::SessionEffect::EndAttachAndSuspend
            )
        {
            self.apply_offline_effect(generation).await;
        }
    }

    pub(in crate::browser_host) async fn apply_offline_effect(
        self: &Arc<Self>,
        _generation: TransportGeneration,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let session = self
            .session_id
            .lock()
            .as_ref()
            .map_or_else(|| self.run_id.as_str().to_owned(), |s| s.0.clone());
        self.tracker
            .hold_pause_if(
                || !self.shutdown.is_cancelled(),
                || self.raise_offline_pause(session),
            )
            .await;
    }

    /// Detaches and tears down a reconnect generation whose setup failed
    /// (non-EOF `run.start` error, failed `events.subscribe`, or lost readiness),
    /// clearing its lends and mirrored pauses under `calls` and transitioning
    /// `Opening`/`Open`/`Lent` to `Offline` with an active `PauseHeld`.
    async fn reject_failed_reconnect(
        self: &Arc<Self>,
        generation: TransportGeneration,
        remote: &RemoteSessions,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let (detached, dropped, cleared_pauses) = {
            let mut calls = self.calls.lock();
            if self.shutdown.is_cancelled() || calls.has_newer_generation(generation) {
                return;
            }
            let detached = calls.detach_generation(generation);
            calls.clear_generation(generation);
            let dropped = self.lends.lock().clear_all_for_lost_generation(generation);
            let cleared_pauses = std::mem::take(&mut *self.mirrored_pauses.lock());
            (detached, dropped, cleared_pauses)
        };
        drop(cleared_pauses);
        if let Some(previous) = detached {
            previous.transport_shutdown.cancel();
        }
        self.transport_ready.notify_waiters();
        remote.drop_lends_for_link_through(self, generation);
        if !dropped.is_empty() {
            self.retire_dropped_lends(dropped).await;
        }
        let session = self
            .session_id
            .lock()
            .as_ref()
            .map_or_else(|| self.run_id.as_str().to_owned(), |s| s.0.clone());
        self.tracker
            .ensure_offline_with_pause_if(
                || {
                    !self.shutdown.is_cancelled()
                        && !self.tracker.is_closed()
                        && !self.calls.lock().has_newer_generation(generation)
                },
                || Some(self.raise_offline_pause(session)),
            )
            .await;
        self.transport_ready.notify_waiters();
    }

    /// Attaches a reconnected personal Browser host transport, retires any
    /// stale lends from the replaced generation, and marks the generation
    /// ready + transitions the tracker back to `Open` (clearing
    /// `"your browser is offline"`) only if every setup step succeeds while
    /// `generation` remains active.
    pub(in crate::browser_host) async fn handle_personal_reconnect(
        self: &Arc<Self>,
        accepted: AcceptedPersonalHost,
        remote: Arc<RemoteSessions>,
    ) {
        if self.shutdown.is_cancelled() || self.tracker.is_closed() {
            return;
        }
        let (generation, dropped) =
            self.attach_connection(accepted.connection, Arc::clone(&remote));
        if !dropped.is_empty() {
            self.retire_dropped_lends(dropped).await;
        }
        let Some(generation) = generation else {
            return;
        };
        if self.tracker.is_closed() || !self.is_generation_active(generation) {
            self.reject_failed_reconnect(generation, &remote).await;
            return;
        }
        self.sync_cert_pins_to_host(generation).await;
        if self.start_remote_run(generation).await.is_err() {
            self.reject_failed_reconnect(generation, &remote).await;
            return;
        }
        self.seed_blocking_off_to_host(generation, &remote).await;
        if !self.start_event_bridge(generation, Arc::clone(&remote)) {
            self.reject_failed_reconnect(generation, &remote).await;
            return;
        }
        self.tracker
            .end_lent_if(|| {
                let calls = self.calls.lock();
                let lends = self.lends.lock();
                !self.shutdown.is_cancelled()
                    && calls.is_generation_active(generation)
                    && !lends.is_generation_lost(generation)
                    && lends.open.is_empty()
            })
            .await;
        if !self.mark_generation_ready(generation) {
            self.reject_failed_reconnect(generation, &remote).await;
            return;
        }
        let _ = self
            .tracker
            .on_host_back_if(true, || {
                !self.shutdown.is_cancelled()
                    && !self.tracker.is_closed()
                    && self.calls.lock().is_generation_ready(generation)
            })
            .await;
        self.transport_ready.notify_waiters();
    }

    /// When this link is a `Personal` Browser host currently `Offline` or
    /// setting up a reconnected transport, waits for an online ready transport
    /// bounded by `offline_wait_bound` and `context`.
    pub(in crate::browser_host) async fn wait_if_offline(
        &self,
        context: &CallContext,
    ) -> Result<(), CallError> {
        if self.tracker.kind() != HostKind::Personal {
            return Ok(());
        }
        let wait = async {
            loop {
                let ready_notified = self.transport_ready.notified();
                tokio::pin!(ready_notified);
                ready_notified.as_mut().enable();
                let state_notified = self.tracker.notified();
                tokio::pin!(state_notified);
                state_notified.as_mut().enable();

                if self.shutdown.is_cancelled() || self.tracker.is_closed() {
                    return Ok(());
                }
                if matches!(self.tracker.state().await, SessionState::Offline(_)) {
                    match self
                        .tracker
                        .wait_for_return(self.offline_wait_bound)
                        .await?
                    {
                        HostBackOutcome::Resumed | HostBackOutcome::Reopen => continue,
                        HostBackOutcome::BrowserQuit => return Err(browser_quit()),
                    }
                }
                if self.active_generation().is_some() {
                    return Ok(());
                }
                tokio::select! {
                    biased;
                    () = self.shutdown.cancelled() => return Ok(()),
                    () = ready_notified => {}
                    () = state_notified => {}
                }
            }
        };
        tokio::select! {
            biased;
            () = context.cancelled() => Err(cancelled_by_client()),
            res = tokio::time::timeout(self.offline_wait_bound, wait) => res.map_err(|_| {
                browser_host_unreachable(
                    "the person's Browser host remained offline past the call's lease bound",
                )
            })?,
        }
    }
}
