//! Majority lead-epoch confirmation on a restarting or promoted Lead Daemon
//! (ADR 0055): the Lead Daemon exchanges `hello` (carrying its lead epoch)
//! over mutual TLS with its last-known Group members until a strict majority
//! (itself included) has durably recorded its epoch, or until a peer reports
//! a higher epoch and fences it off, or until an operator confirms it with
//! `group lead --confirm`.

use std::collections::BTreeSet;
use std::sync::Arc;

use futures_util::stream::{FuturesUnordered, StreamExt as _};
use goodfetch_protocol::group::{
    HELLO, LEAD_EPOCH_STALE, LeadEpoch, PEER_PROTOCOL_VERSION, PeerHelloParams, PeerHelloResult,
};

use super::Peering;
use crate::group::identity::KeptIdentity;
use crate::group::{ExchangeOutcome, store};
use crate::tasks::TaskOwner;

/// Result of probing one unconfirmed Group member during majority confirmation.
enum ProbeOutcome {
    /// Confirmation settled: the Lead Daemon is now confirmed or fenced.
    Settled,
    /// This peer acknowledged the current epoch, but majority is not yet reached.
    Acknowledged,
    /// This peer could not be reached or answered inconclusively; retry later.
    Retry,
}

/// Exchanges lead epochs with last-known Group members until `peering` is
/// confirmed by majority or operator, fenced by a higher epoch, or `owner`
/// stops.
///
/// # Cancel safety
///
/// Dropping the future stops further rounds; each exchange that finished has
/// already updated durable state.
pub(super) async fn confirm_majority(peering: Arc<Peering>, owner: TaskOwner) {
    peering.run_confirm_majority(owner).await;
}

impl Peering {
    async fn wait_retry_or_cancel(&self, owner: &TaskOwner) -> bool {
        tokio::select! {
            () = owner.token().cancelled() => false,
            () = self.clock.sleep(self.waits().peer_control_retry) => true,
        }
    }

    async fn probe_peer(
        &self,
        kept: &KeptIdentity,
        peer_name: &str,
        peer_address: &str,
        lead_epoch: LeadEpoch,
    ) -> ProbeOutcome {
        let params = PeerHelloParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: self.identity.product,
            product_version: self.identity.product_version.clone(),
            lead_epoch,
        };
        match self
            .ask_peer::<PeerHelloResult>(kept, peer_name, peer_address, HELLO, &params)
            .await
        {
            Ok(answered) => {
                if answered.lead_epoch > lead_epoch {
                    let _ = self.admit_epoch(answered.lead_epoch).await;
                }
                match self.record_peer_exchange(peer_name, answered.lead_epoch) {
                    ExchangeOutcome::Confirmed | ExchangeOutcome::Fenced(_) => {
                        ProbeOutcome::Settled
                    }
                    ExchangeOutcome::Pending => {
                        if answered.lead_epoch == lead_epoch {
                            ProbeOutcome::Acknowledged
                        } else {
                            ProbeOutcome::Retry
                        }
                    }
                    ExchangeOutcome::Unchanged => {
                        if self.is_unconfirmed() {
                            ProbeOutcome::Retry
                        } else {
                            ProbeOutcome::Settled
                        }
                    }
                }
            }
            Err(error) if error.code() == LEAD_EPOCH_STALE.name => {
                let higher = error
                    .details()
                    .and_then(|details| details.get("highest_lead_epoch"))
                    .and_then(serde_json::Value::as_u64)
                    .map_or_else(|| LeadEpoch::new(lead_epoch.get() + 1), LeadEpoch::new);
                let _ = self.admit_epoch(higher).await;
                let _ = self.record_peer_exchange(peer_name, higher);
                ProbeOutcome::Settled
            }
            Err(error) => {
                tracing::debug!(
                    peer = %peer_name,
                    address = %peer_address,
                    %error,
                    "a Group member could not be reached for lead confirmation"
                );
                ProbeOutcome::Retry
            }
        }
    }

    async fn run_confirm_majority(&self, owner: TaskOwner) {
        while self.is_unconfirmed() {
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

            // Probe every unconfirmed peer concurrently with independent retry
            // loops so a single stalling peer cannot head-of-line block either
            // the initial probe or retries of another peer.
            let mut probes = FuturesUnordered::new();
            for member in members {
                if !unconfirmed.contains(&member.name) {
                    continue;
                }
                let kept = &kept;
                probes.push(async move {
                    loop {
                        if !self.is_unconfirmed() {
                            return ProbeOutcome::Settled;
                        }
                        let lead_epoch = self.highest_epoch().await;
                        match self
                            .probe_peer(kept, &member.name, &member.peer_address, lead_epoch)
                            .await
                        {
                            ProbeOutcome::Settled => return ProbeOutcome::Settled,
                            ProbeOutcome::Acknowledged => return ProbeOutcome::Acknowledged,
                            ProbeOutcome::Retry => {}
                        }
                        if !self.is_unconfirmed() {
                            return ProbeOutcome::Settled;
                        }
                        self.clock.sleep(self.waits().peer_control_retry).await;
                    }
                });
            }

            if probes.is_empty() {
                if !self.wait_retry_or_cancel(&owner).await {
                    return;
                }
                continue;
            }

            loop {
                tokio::select! {
                    () = owner.token().cancelled() => return,
                    next = probes.next() => match next {
                        Some(ProbeOutcome::Settled) => return,
                        Some(ProbeOutcome::Acknowledged | ProbeOutcome::Retry) => {
                            if !self.is_unconfirmed() {
                                return;
                            }
                        }
                        None => break,
                    }
                }
            }

            if !self.is_unconfirmed() || !self.wait_retry_or_cancel(&owner).await {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
