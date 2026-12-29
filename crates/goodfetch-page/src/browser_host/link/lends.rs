//! Remote attach-lease and raw CDP lend tracking on a [`BrowserHostLink`] (ADR 0003).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use goodfetch_engine::audit::Origin;
use goodfetch_engine::lease::{
    ATTACH_LEASE_NOTIFICATION, AttachCutNotice, AttachLeaseNotice, AttachLeaseSignal,
    AttachReservation,
};
use goodfetch_engine::wire;
use goodfetch_protocol::audit::{Actor, LENT_PAGE_ATTACHED, LENT_PAGE_ENDED};
use goodfetch_protocol::page::lend::AttachCutReason;
use serde_json::json;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::sync::Ordering;

use super::super::calls::{Outbound, TransportGeneration};
use super::BrowserHostLink;

/// Maximum buffered early `$/attach_cut` notices and recently closed remote
/// endpoint IDs retained per Browser host link.
const MAX_TRACKED_REMOTE_LEND_CUTS: usize = 256;

/// One active raw CDP lending endpoint opened on a remote Browser host (ADR 0003).
pub(in crate::browser_host) struct OpenRemoteLend {
    pub(in crate::browser_host) cdp_endpoint_id: String,
    pub(in crate::browser_host) remote_cdp_endpoint_id: String,
    pub(in crate::browser_host) page_id: String,
    pub(in crate::browser_host) session_id: String,
    pub(in crate::browser_host) work_item_id: Option<String>,
    pub(in crate::browser_host) stop_forwarder: CancellationToken,
    pub(in crate::browser_host) _reservation: Option<AttachReservation>,
}

/// Active remote raw CDP attaches and early `$/attach_cut` notices synchronized
/// under one mutex so cuts arriving between `page.lend`'s wire reply and
/// `register_remote_lend`'s insert are never dropped (ADR 0003).
#[derive(Default)]
pub(in crate::browser_host) struct RemoteLendsState {
    /// Active remote lends keyed by engine-local `cdp_endpoint_id`.
    pub(in crate::browser_host) open: BTreeMap<String, OpenRemoteLend>,
    /// `$/attach_cut` notices received before `register_remote_lend` finished
    /// recording the open lend, keyed by Browser-host `remote_cdp_endpoint_id`.
    pub(in crate::browser_host) early_cuts: BTreeMap<String, AttachCutNotice>,
    early_cuts_order: VecDeque<String>,
    /// Remote endpoint IDs already closed or cut on this link, preventing
    /// duplicate late `$/attach_cut` notices from being buffered.
    recently_closed: BTreeSet<String>,
    recently_closed_order: VecDeque<String>,
    /// Highest transport generation whose connection was already lost, so a
    /// racing `register_remote_lend` for that generation never registers an
    /// orphaned open lend.
    lost_through: TransportGeneration,
}

impl RemoteLendsState {
    pub(in crate::browser_host) fn mark_closed(&mut self, remote_eid: String) {
        self.early_cuts.remove(&remote_eid);
        if self.recently_closed.insert(remote_eid.clone()) {
            self.recently_closed_order.push_back(remote_eid);
            while self.recently_closed_order.len() > MAX_TRACKED_REMOTE_LEND_CUTS {
                if let Some(oldest) = self.recently_closed_order.pop_front() {
                    self.recently_closed.remove(&oldest);
                }
            }
        }
    }

    pub(in crate::browser_host) fn is_recently_closed(&self, remote_eid: &str) -> bool {
        self.recently_closed.contains(remote_eid)
    }

    pub(in crate::browser_host) fn buffer_early_cut(
        &mut self,
        remote_eid: String,
        notice: AttachCutNotice,
    ) {
        if self.early_cuts.insert(remote_eid.clone(), notice).is_none() {
            self.early_cuts_order.push_back(remote_eid);
            while self.early_cuts_order.len() > MAX_TRACKED_REMOTE_LEND_CUTS {
                if let Some(oldest) = self.early_cuts_order.pop_front() {
                    self.early_cuts.remove(&oldest);
                }
            }
        }
    }

    pub(in crate::browser_host) fn clear_all(&mut self) -> Vec<OpenRemoteLend> {
        self.early_cuts.clear();
        self.early_cuts_order.clear();
        self.recently_closed.clear();
        self.recently_closed_order.clear();
        std::mem::take(&mut self.open).into_values().collect()
    }

    pub(in crate::browser_host) fn clear_all_for_lost_generation(
        &mut self,
        generation: TransportGeneration,
    ) -> Vec<OpenRemoteLend> {
        if generation > self.lost_through {
            self.lost_through = generation;
        }
        self.clear_all()
    }

    pub(in crate::browser_host) fn is_generation_lost(
        &self,
        generation: TransportGeneration,
    ) -> bool {
        generation <= self.lost_through
    }
}

impl BrowserHostLink {
    /// Allocates a unique identifier for a `$/attach_lease` `Grant` notice on
    /// this Browser host link so a matching `RevokeGrant` never clears a newer grant.
    pub(in crate::browser_host) fn next_attach_grant_id(&self) -> u64 {
        self.next_attach_grant_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Sends one `$/attach_lease` notification over `generation`'s outgoing
    /// channel only while `generation` remains active and the link is not
    /// shutting down (ADR 0003). Returns `true` when queued onto `generation`.
    pub(in crate::browser_host) async fn send_attach_lease_for_generation(
        &self,
        generation: TransportGeneration,
        notice: &AttachLeaseNotice,
    ) -> bool {
        let Some(outgoing) = self.outgoing_for_generation(generation) else {
            return false;
        };
        let bytes = wire::notification_line(ATTACH_LEASE_NOTIFICATION, notice);
        outgoing.send(Outbound::Bytes(bytes)).await.is_ok()
    }

    /// Best-effort non-blocking send of a `$/attach_lease` notification pinned
    /// to `generation` from a synchronous `Drop` cleanup path (STYLE.md:85).
    pub(in crate::browser_host) fn try_send_attach_lease_for_generation(
        &self,
        generation: TransportGeneration,
        notice: &AttachLeaseNotice,
    ) {
        let outgoing = {
            let Some(calls) = self.calls.lock_on_drop() else {
                return;
            };
            if self.shutdown.is_cancelled() || self.tracker.is_offline() || self.tracker.is_closed()
            {
                return;
            }
            calls
                .transport
                .as_ref()
                .filter(|active| active.generation == generation && active.ready)
                .map(|active| active.outgoing.clone())
        };
        if let Some(outgoing) = outgoing {
            let bytes = wire::notification_line(ATTACH_LEASE_NOTIFICATION, notice);
            let _ = outgoing.try_send(Outbound::Bytes(bytes));
        }
    }

    /// Records a remote raw CDP attach cut in Run state and the Audit log (ADR 0003).
    pub(in crate::browser_host) async fn record_remote_attach_cut(
        &self,
        cdp_endpoint_id: &str,
        page_id: &str,
        session_id: &str,
        work_item_id: Option<&str>,
        reason: AttachCutReason,
    ) {
        let attach_id = cdp_endpoint_id.to_owned();
        let cut_at = self.clock.wall();
        if let Err(error) = self
            .run_state
            .write(move |conn| {
                goodfetch_engine::run_state::raw_cdp_attaches::record_cut(
                    conn, &attach_id, reason, cut_at,
                )
            })
            .await
        {
            tracing::warn!(
                %error,
                cdp_endpoint_id,
                page_id,
                reason = reason.as_str(),
                "failed to record remote raw CDP attach cut in Run state"
            );
        }
        let mut details = json!({
            "cdp_endpoint_id": cdp_endpoint_id,
            "page_id": page_id,
            "session_id": session_id,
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
            run_id: Some(self.run_id.clone()),
        };
        let _ = self
            .audit
            .record(&origin, &LENT_PAGE_ENDED, details, self.clock.timestamp())
            .await;
    }

    /// Handles a Browser host's `$/attach_cut` report: stops forwarding renewals,
    /// releases the Session reservation, and records the cut in Run state and
    /// the Audit log once. If the notification arrives before
    /// [`Self::register_remote_lend`] finishes recording the open attach, buffers
    /// it keyed by `remote_cdp_endpoint_id` so `register_remote_lend` reconciles
    /// it right after recording the open row.
    pub(in crate::browser_host) async fn handle_attach_cut(
        &self,
        generation: TransportGeneration,
        remote_cdp_endpoint_id: String,
        local_cdp_endpoint_id: Option<String>,
        notice: AttachCutNotice,
    ) {
        let removed = {
            let calls = self.calls.lock();
            let mut lends = self.lends.lock();
            if !calls.is_generation_ready(generation)
                || lends.is_generation_lost(generation)
                || self.shutdown.is_cancelled()
            {
                return;
            }
            let open = local_cdp_endpoint_id
                .as_deref()
                .and_then(|local| lends.open.remove(local))
                .or_else(|| {
                    let local_key = lends
                        .open
                        .iter()
                        .find(|(_, entry)| entry.remote_cdp_endpoint_id == remote_cdp_endpoint_id)
                        .map(|(local, _)| local.clone())?;
                    lends.open.remove(&local_key)
                });
            if let Some(open) = open {
                lends.mark_closed(open.remote_cdp_endpoint_id.clone());
                Some(open)
            } else {
                if !self.tracker.is_closed()
                    && !self.tracker.is_offline()
                    && !lends.is_recently_closed(&remote_cdp_endpoint_id)
                {
                    lends.buffer_early_cut(remote_cdp_endpoint_id, notice.clone());
                }
                None
            }
        };
        let Some(open) = removed else {
            return;
        };
        open.stop_forwarder.cancel();
        let OpenRemoteLend {
            cdp_endpoint_id,
            page_id,
            session_id,
            work_item_id: open_work_item_id,
            _reservation: reservation,
            ..
        } = open;
        drop(reservation);
        self.tracker
            .end_lent_if(|| {
                let calls = self.calls.lock();
                let lends = self.lends.lock();
                !self.shutdown.is_cancelled()
                    && calls.is_generation_ready(generation)
                    && !lends.is_generation_lost(generation)
                    && lends.open.is_empty()
            })
            .await;
        let work_item_id = open_work_item_id
            .as_deref()
            .or(notice.work_item_id.as_deref());
        self.record_remote_attach_cut(
            &cdp_endpoint_id,
            &page_id,
            &session_id,
            work_item_id,
            notice.reason,
        )
        .await;
    }

    /// Registers a newly opened remote raw CDP attach pinned to `generation`,
    /// records it in Run state and the Audit log, reconciles any early
    /// `$/attach_cut` or transport loss that occurred while open registration
    /// was in flight, and spawns a renewal/cut forwarder when lease-bound.
    ///
    /// Returns `true` when the lend remains open on `generation`, or `false`
    /// when an early cut, lost generation, or shutdown closed it immediately.
    pub(in crate::browser_host) async fn register_remote_lend(
        self: &Arc<Self>,
        local_cdp_endpoint_id: String,
        remote_cdp_endpoint_id: String,
        page_id: String,
        reservation: Option<AttachReservation>,
        signal_rx: Option<watch::Receiver<AttachLeaseSignal>>,
        generation: TransportGeneration,
    ) -> bool {
        let session_id = self
            .session_id
            .lock()
            .as_ref()
            .map_or_else(String::new, |s| s.0.clone());
        let work_item_id = reservation
            .as_ref()
            .map(|r| r.work_item_id.clone())
            .filter(|id| !id.is_empty());
        self.record_remote_lend_open(
            &local_cdp_endpoint_id,
            &page_id,
            &session_id,
            work_item_id.as_deref(),
        )
        .await;

        let mut reservation = reservation;
        // Strict lock order: `calls -> lends` (matches `on_transport_lost`).
        let early_cut = {
            let calls = self.calls.lock();
            let mut lends = self.lends.lock();
            if !calls.is_generation_ready(generation)
                || lends.is_generation_lost(generation)
                || self.shutdown.is_cancelled()
                || self.tracker.is_closed()
                || self.tracker.is_offline()
            {
                Some((AttachCutReason::Unconfirmed, None))
            } else if let Some(cut) = lends.early_cuts.remove(&remote_cdp_endpoint_id) {
                lends.mark_closed(remote_cdp_endpoint_id);
                Some((cut.reason, cut.work_item_id))
            } else {
                let stop_forwarder = self.shutdown.child_token();
                if let Some(rx) =
                    signal_rx.or_else(|| reservation.as_ref().map(|r| r.signal.clone()))
                {
                    self.spawn_attach_lease_forwarder(
                        generation,
                        rx,
                        remote_cdp_endpoint_id.clone(),
                        stop_forwarder.clone(),
                    );
                }
                lends.open.insert(
                    local_cdp_endpoint_id.clone(),
                    OpenRemoteLend {
                        cdp_endpoint_id: local_cdp_endpoint_id.clone(),
                        remote_cdp_endpoint_id,
                        page_id: page_id.clone(),
                        session_id: session_id.clone(),
                        work_item_id: work_item_id.clone(),
                        stop_forwarder,
                        _reservation: reservation.take(),
                    },
                );
                None
            }
        };

        if let Some((reason, cut_work_item_id)) = early_cut {
            drop(reservation);
            let wid = work_item_id.as_deref().or(cut_work_item_id.as_deref());
            self.record_remote_attach_cut(
                &local_cdp_endpoint_id,
                &page_id,
                &session_id,
                wid,
                reason,
            )
            .await;
            return false;
        }
        true
    }

    async fn record_remote_lend_open(
        &self,
        local_cdp_endpoint_id: &str,
        page_id: &str,
        session_id: &str,
        work_item_id: Option<&str>,
    ) {
        let opened_at = self.clock.wall();
        let aid = local_cdp_endpoint_id.to_owned();
        let pid = page_id.to_owned();
        let sid = session_id.to_owned();
        let wid = work_item_id.map(str::to_owned);
        if let Err(error) = self
            .run_state
            .write(move |conn| {
                goodfetch_engine::run_state::raw_cdp_attaches::record_open(
                    conn,
                    &aid,
                    &pid,
                    &sid,
                    wid.as_deref(),
                    opened_at,
                )
            })
            .await
        {
            tracing::warn!(
                %error,
                cdp_endpoint_id = %local_cdp_endpoint_id,
                page_id = %page_id,
                "failed to record remote raw CDP attach open in Run state"
            );
        }

        let mut details = json!({
            "cdp_endpoint_id": local_cdp_endpoint_id,
            "page_id": page_id,
            "session_id": session_id,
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
            run_id: Some(self.run_id.clone()),
        };
        let _ = self
            .audit
            .record(
                &origin,
                &LENT_PAGE_ATTACHED,
                details,
                self.clock.timestamp(),
            )
            .await;
    }

    /// Forwards lease renewals and termination from `rx` (pinned to the signal
    /// version sent in `Grant`) over this Browser host link via `$/attach_lease`
    /// until `stop` cancels or the lease ends.
    fn spawn_attach_lease_forwarder(
        self: &Arc<Self>,
        generation: TransportGeneration,
        mut rx: watch::Receiver<AttachLeaseSignal>,
        remote_cdp_endpoint_id: String,
        stop: CancellationToken,
    ) {
        let link = Arc::clone(self);
        self.owner.spawn(async move {
            // Inspect any renewal or terminal end that arrived between `Grant`
            // and `register_remote_lend`, including when the sender already
            // dropped after sending `Ended`.
            let current = rx.borrow().clone();
            if let AttachLeaseSignal::Ended(end_reason) = current {
                let _ = rx.borrow_and_update();
                let _ = link
                    .send_attach_lease_for_generation(
                        generation,
                        &AttachLeaseNotice::Cut {
                            cdp_endpoint_id: remote_cdp_endpoint_id,
                            end_reason,
                        },
                    )
                    .await;
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    changed = rx.changed() => {
                        let signal = rx.borrow_and_update().clone();
                        match signal {
                            AttachLeaseSignal::Active { remaining } => {
                                if changed.is_err() {
                                    break;
                                }
                                let remaining_ms =
                                    u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
                                let _ = link
                                    .send_attach_lease_for_generation(
                                        generation,
                                        &AttachLeaseNotice::Renew {
                                            cdp_endpoint_id: remote_cdp_endpoint_id.clone(),
                                            remaining_ms,
                                        },
                                    )
                                    .await;
                            }
                            AttachLeaseSignal::Ended(end_reason) => {
                                let _ = link
                                    .send_attach_lease_for_generation(
                                        generation,
                                        &AttachLeaseNotice::Cut {
                                            cdp_endpoint_id: remote_cdp_endpoint_id.clone(),
                                            end_reason,
                                        },
                                    )
                                    .await;
                                break;
                            }
                        }
                    }
                }
            }
        });
    }
}
