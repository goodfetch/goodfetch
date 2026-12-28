//! Majority lead-epoch confirmation on a restarting or promoted Lead Daemon
//! (ADR 0055): the Lead Daemon exchanges `hello` (carrying its lead epoch)
//! over mutual TLS with its last-known Group members until a strict majority
//! (itself included) has durably recorded its epoch, or until a peer reports
//! a higher epoch and fences it off, or until an operator confirms it with
//! `group lead --confirm`.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt as _};
use goodfetch_protocol::group::{
    HELLO, LEAD_EPOCH_STALE, LeadEpoch, PEER_PROTOCOL_VERSION, PeerHelloParams, PeerHelloResult,
};

use super::Peering;
use crate::call_error::CallError;
use crate::group::identity::KeptIdentity;
use crate::group::{ExchangeOutcome, store};
use crate::tasks::TaskOwner;

/// Raw network reply from probing one unconfirmed Group member during majority
/// confirmation. State transitions (`admit_epoch` and `record_peer_exchange`)
/// run sequentially in the outer confirmation loop so no sibling probe can
/// cancel an in-flight durable epoch write.
struct ProbeReply {
    member: store::Member,
    sent_epoch: LeadEpoch,
    result: Result<PeerHelloResult, CallError>,
}

/// Exchanges lead epochs with last-known Group members until `peering` is
/// confirmed by majority or operator, fenced by a higher epoch, or `owner`
/// stops.
///
/// # Cancel safety
///
/// Dropping the future stops further probes; durable epoch writes execute
/// sequentially in the outer loop and are never cancelled by sibling probes.
pub(super) async fn confirm_majority(peering: Arc<Peering>, owner: TaskOwner) {
    peering.run_confirm_majority(owner).await;
}

/// Continuously confirms a Kubernetes `StatefulSet` Lead Daemon's lead epoch
/// against its `StatefulSet`'s `spec.template`, self-fencing whenever it cannot
/// re-read the `StatefulSet` within `lease_period` or when a re-read no longer
/// names this pod as lead (ADR 0055, issue 247).
///
/// # Cancel safety
///
/// Dropping the future stops future lease polls; the last confirmed deadline
/// stays enforced synchronously on `require_confirmed_lead`.
pub(super) async fn confirm_kubernetes(peering: Arc<Peering>, owner: TaskOwner) {
    peering.run_confirm_kubernetes(owner).await;
}

impl Peering {
    async fn wait_retry_or_cancel(&self, owner: &TaskOwner) -> bool {
        tokio::select! {
            () = owner.token().cancelled() => false,
            () = self.clock.sleep(self.waits().peer_control_retry) => true,
        }
    }

    async fn run_confirm_kubernetes(self: Arc<Self>, owner: TaskOwner) {
        loop {
            let poll_interval = self.confirm_kubernetes_once().await;
            tokio::select! {
                () = owner.token().cancelled() => return,
                () = self.clock.sleep(poll_interval) => {}
            }
        }
    }

    /// Runs one Kubernetes `StatefulSet` confirmation / lease-renewal poll and
    /// returns the recommended delay before the next poll (ADR 0055).
    pub(super) async fn confirm_kubernetes_once(&self) -> Duration {
        let Some(k8s) = self.kubernetes_client().await else {
            return Duration::from_secs(5);
        };
        let lease_period = k8s.config().lease_period;
        let poll_interval =
            (lease_period / 3).clamp(Duration::from_millis(50), Duration::from_secs(5));
        match k8s.read_statefulset().await {
            Ok(state) => {
                let named_as_lead =
                    state.lead_pod.as_deref() == Some(k8s.config().pod_name.as_str());
                if named_as_lead {
                    let deadline = self.clock.now() + lease_period;
                    *self.k8s_lease_deadline.lock() = Some(deadline);
                    let became_confirmed = {
                        let mut leadership = self.leadership.lock();
                        let was_unconfirmed = leadership.is_unconfirmed();
                        let _ = leadership.confirm_from_kubernetes();
                        was_unconfirmed
                    };
                    if became_confirmed {
                        self.control_protection_notify.notify_waiters();
                    }
                } else {
                    *self.k8s_lease_deadline.lock() = None;
                    if self.leadership.lock().self_fence(
                        "Kubernetes StatefulSet spec.template no longer names this pod as lead",
                    ) {
                        self.control_protection_notify.notify_waiters();
                    }
                }
            }
            Err(error) => {
                let expired = {
                    let deadline = *self.k8s_lease_deadline.lock();
                    match deadline {
                        Some(until) => self.clock.now() >= until,
                        None => true,
                    }
                };
                if expired {
                    *self.k8s_lease_deadline.lock() = None;
                    if self.leadership.lock().self_fence(&format!(
                        "could not re-read Kubernetes StatefulSet within lease period: {error}"
                    )) {
                        self.control_protection_notify.notify_waiters();
                    }
                } else {
                    tracing::warn!(
                        %error,
                        "Kubernetes StatefulSet lease renewal failed; will self-fence if unreachable past lease period"
                    );
                }
            }
        }
        poll_interval
    }

    fn needs_peer_confirmation(&self) -> bool {
        self.is_unconfirmed() || self.needs_previous_majority()
    }

    fn pending_confirmation_epoch(&self) -> Option<LeadEpoch> {
        let leadership = self.leadership.lock();
        leadership.unconfirmed_epoch().or_else(|| {
            leadership
                .needs_previous_majority()
                .then(|| leadership.status().ok().map(|status| status.lead_epoch))
                .flatten()
        })
    }

    async fn probe_member(
        &self,
        kept: Arc<KeptIdentity>,
        member: store::Member,
        delay: Option<Duration>,
    ) -> Option<ProbeReply> {
        if let Some(delay) = delay {
            self.clock.sleep(delay).await;
        }
        let sent_epoch = self.pending_confirmation_epoch()?;
        let params = PeerHelloParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: self.identity.product,
            product_version: self.identity.product_version.clone(),
            lead_epoch: sent_epoch,
        };
        let result = self
            .ask_peer::<PeerHelloResult>(&kept, &member.name, &member.peer_address, HELLO, &params)
            .await;
        Some(ProbeReply {
            member,
            sent_epoch,
            result,
        })
    }

    /// Applies one peer's `hello` reply sequentially outside
    /// `FuturesUnordered`, returning `true` when this peer should be retried
    /// while confirmation remains pending.
    async fn handle_probe_reply(
        &self,
        member: &store::Member,
        sent_epoch: LeadEpoch,
        result: Result<PeerHelloResult, CallError>,
    ) -> bool {
        match result {
            Ok(answered) => {
                if answered.lead_epoch > sent_epoch {
                    let _ = self.admit_epoch(answered.lead_epoch).await;
                    let _ = self.record_peer_exchange(&member.name, answered.lead_epoch);
                    self.transition_fenced_lead_to_member(
                        &member.name,
                        &member.peer_address,
                        answered.lead_epoch,
                    )
                    .await;
                    return false;
                }
                let outcome = self.record_peer_exchange(&member.name, answered.lead_epoch);
                if !matches!(outcome, ExchangeOutcome::Fenced(_)) {
                    self.persist_promotion_recovery().await;
                }
                match outcome {
                    ExchangeOutcome::Confirmed => false,
                    ExchangeOutcome::Fenced(higher) => {
                        self.transition_fenced_lead_to_member(
                            &member.name,
                            &member.peer_address,
                            higher,
                        )
                        .await;
                        false
                    }
                    ExchangeOutcome::Pending => answered.lead_epoch != sent_epoch,
                    ExchangeOutcome::Unchanged => {
                        answered.lead_epoch != sent_epoch && self.needs_peer_confirmation()
                    }
                }
            }
            Err(error) if error.code() == LEAD_EPOCH_STALE.name => {
                let higher = error
                    .details()
                    .and_then(|details| details.get("highest_lead_epoch"))
                    .and_then(serde_json::Value::as_u64)
                    .filter(|&epoch| epoch > sent_epoch.get())
                    .map_or_else(
                        || LeadEpoch::new(sent_epoch.get().saturating_add(1)),
                        LeadEpoch::new,
                    );
                if higher > sent_epoch {
                    let _ = self.admit_epoch(higher).await;
                    let _ = self.record_peer_exchange(&member.name, higher);
                    self.transition_fenced_lead_to_member(
                        &member.name,
                        &member.peer_address,
                        higher,
                    )
                    .await;
                    return false;
                }
                self.needs_peer_confirmation()
            }
            Err(error) => {
                tracing::debug!(
                    peer = %member.name,
                    address = %member.peer_address,
                    %error,
                    "a Group member could not be reached for lead confirmation"
                );
                true
            }
        }
    }

    /// Reloads `kept` from the group store once its certificate enters its
    /// renewal window so a Lead Daemon isolated past `CERTIFICATE_LIFETIME`
    /// picks up self-renewed certificates. Returns `false` if this Daemon left
    /// its group.
    async fn refresh_identity_if_due(&self, kept: &mut Arc<KeptIdentity>) -> bool {
        if self.clock.wall() < kept.renew_at {
            return true;
        }
        match store::identity(&self.store).await {
            Ok(Some((fresh, _))) => {
                *kept = Arc::new(fresh);
                true
            }
            Ok(None) => false,
            Err(_) => true,
        }
    }

    async fn run_confirm_majority(&self, owner: TaskOwner) {
        while self.needs_peer_confirmation() {
            let unconfirmed: BTreeSet<String> = self.unconfirmed_peers().into_iter().collect();
            if unconfirmed.is_empty() {
                return;
            }
            let Ok(Some((kept, _))) = store::identity(&self.store).await else {
                if !self.wait_retry_or_cancel(&owner).await {
                    return;
                }
                continue;
            };
            let Ok(members) = store::members(&self.store).await else {
                if !self.wait_retry_or_cancel(&owner).await {
                    return;
                }
                continue;
            };

            let mut kept = Arc::new(kept);
            // Keep only pure network I/O and per-peer retry sleeps inside
            // `FuturesUnordered` so a stalling peer never head-of-line blocks
            // other peers and no sibling probe can cancel an in-flight
            // `admit_epoch` write.
            let mut probes = FuturesUnordered::new();
            for member in members {
                if !unconfirmed.contains(&member.name) {
                    continue;
                }
                probes.push(self.probe_member(Arc::clone(&kept), member, None));
            }

            if probes.is_empty() {
                if !self.wait_retry_or_cancel(&owner).await {
                    return;
                }
                continue;
            }

            loop {
                let next = tokio::select! {
                    () = owner.token().cancelled() => return,
                    next = probes.next() => next,
                };
                match next {
                    Some(Some(reply)) => {
                        let should_retry = self
                            .handle_probe_reply(&reply.member, reply.sent_epoch, reply.result)
                            .await;
                        if !self.needs_peer_confirmation() {
                            return;
                        }
                        if should_retry {
                            if !self.refresh_identity_if_due(&mut kept).await {
                                return;
                            }
                            probes.push(self.probe_member(
                                Arc::clone(&kept),
                                reply.member,
                                Some(self.waits().peer_control_retry),
                            ));
                        }
                    }
                    Some(None) => {
                        if !self.needs_peer_confirmation() {
                            return;
                        }
                    }
                    None => break,
                }
            }

            if !self.needs_peer_confirmation() || !self.wait_retry_or_cancel(&owner).await {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
