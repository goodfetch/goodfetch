//! Replicated read-mostly control-state push and sync over the peer link
//! (ADR 0055, issue 243):
//!
//! - The Lead Daemon publishes each change to Operator policy and user
//!   configuration with a strictly increasing version, persists it in its
//!   group store, and pushes unacknowledged snapshots to every Group member
//!   over mutual TLS (`group.control_state.push`).
//! - A Group member verifies the peer certificate names the Lead Daemon,
//!   admits the lead epoch, applies each snapshot strictly monotonically (never
//!   applying an older or duplicate version), persists it in its group store,
//!   and atomically writes the cached TOML file so its own and Attached
//!   engines resolve the Lead Daemon's policy and configuration alongside this
//!   member's `[group_member.<name>]` scope.
//! - On join or restart, a non-lead Group member asks the Lead Daemon for any
//!   snapshots newer than its persisted versions (`group.control_state.sync`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::group::{
    CONTROL_STATE_PUSH, CONTROL_STATE_SYNC, ControlStateSnapshot, LeadEpoch, PEER_PROTOCOL_VERSION,
    PeerControlStatePushParams, PeerControlStatePushResult, PeerControlStateSyncParams,
    PeerControlStateSyncResult,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::settings::SettingsLayer;
use rustls::pki_types::CertificateDer;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{Asked, Peering, presented_name};
use crate::call_error::CallError;
use crate::control_state::{ApplyOutcome, STORE_OPERATOR_POLICY, STORE_USER_CONFIGURATION};
use crate::group::errors::{internal, store_failed};
use crate::group::identity::KeptIdentity;
use crate::group::{failure_line, result_line, store};
use crate::tasks::TaskOwner;

/// The two machine settings files replicated as read-mostly control-state
/// stores (ADR 0055).
const SETTINGS_STORES: [(&str, SettingsLayer); 2] = [
    (STORE_OPERATOR_POLICY, SettingsLayer::OperatorPolicy),
    (STORE_USER_CONFIGURATION, SettingsLayer::UserConfiguration),
];

/// Maximum number of concurrent outbound `group.control_state.push` RPCs
/// in flight from the Lead Daemon at once.
const MAX_CONCURRENT_CONTROL_PUSHES: usize = 16;

#[derive(Default)]
struct PushState {
    acked: BTreeMap<String, BTreeMap<String, u64>>,
    in_flight: BTreeSet<String>,
    retry_after: BTreeMap<String, Instant>,
}

struct PushOutcome {
    member: String,
    lead_epoch: LeadEpoch,
    result: Result<PeerControlStatePushResult, CallError>,
}

struct PendingPush {
    member_name: String,
    peer_address: String,
    snapshots: Vec<ControlStateSnapshot>,
    retrying: bool,
}

/// Runs on the Lead Daemon until `owner` stops: watches settings file changes
/// and newly admitted Group members, publishes versioned snapshots for
/// Operator policy and user configuration, and pushes unacknowledged snapshots
/// to every Group member over mutual TLS.
///
/// # Cancel safety
///
/// Dropping the future stops further pushes; each snapshot already persisted
/// and acknowledged stays durable.
pub(super) async fn replicate_control_state(peering: Arc<Peering>, owner: TaskOwner) {
    peering.run_replicate_control_state(owner).await;
}

/// Runs on a non-lead Group member at join or startup: asks the Lead Daemon
/// for every read-mostly control-state snapshot newer than its persisted
/// versions, retrying while the Lead Daemon is unreachable.
///
/// # Cancel safety
///
/// Dropping the future stops retrying; any snapshot already applied stays
/// durable.
pub(super) async fn sync_control_state(peering: Arc<Peering>, owner: TaskOwner) {
    peering.run_sync_control_state(owner).await;
}

impl Peering {
    async fn run_replicate_control_state(self: Arc<Self>, owner: TaskOwner) {
        let changes = self
            .services
            .settings
            .as_ref()
            .map(crate::settings::Settings::subscribe_changes);
        let ledger_changes = self
            .services
            .ledger
            .as_ref()
            .map(crate::ledger::Ledger::subscribe_changes);
        owner.spawn(Arc::clone(&self).run_publish_control_state(
            owner.child_token(),
            changes,
            ledger_changes,
        ));
        let (done_tx, mut done_rx) = mpsc::channel(MAX_CONCURRENT_CONTROL_PUSHES);
        let mut state = PushState::default();
        loop {
            if owner.token().is_cancelled() {
                break;
            }
            while let Ok(outcome) = done_rx.try_recv() {
                self.handle_push_outcome(outcome, &mut state).await;
            }
            let next_retry = self.dispatch_pushes(&owner, &done_tx, &mut state).await;
            let retry_sleep = async {
                match next_retry {
                    Some(deadline) => self.clock.sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                () = owner.token().cancelled() => break,
                Some(outcome) = done_rx.recv() => {
                    self.handle_push_outcome(outcome, &mut state).await;
                }
                () = self.control_wake.notified() => {}
                () = retry_sleep => {}
            }
        }
        owner.stop().await;
    }

    async fn run_publish_control_state(
        self: Arc<Self>,
        cancel: CancellationToken,
        mut changes: Option<tokio::sync::broadcast::Receiver<()>>,
        mut ledger_changes: Option<tokio::sync::broadcast::Receiver<()>>,
    ) {
        loop {
            if cancel.is_cancelled() {
                return;
            }
            self.sync_settings_from_disk().await;
            self.sync_usage_limits().await;
            let recv_change = recv_broadcast(&mut changes);
            let recv_ledger = recv_broadcast(&mut ledger_changes);
            tokio::select! {
                () = cancel.cancelled() => return,
                () = recv_change => {}
                () = recv_ledger => {}
            }
        }
    }

    async fn handle_push_outcome(&self, outcome: PushOutcome, state: &mut PushState) {
        state.in_flight.remove(&outcome.member);
        match outcome.result {
            Ok(answered) => {
                if answered.lead_epoch > outcome.lead_epoch {
                    let _ = self.admit_epoch(answered.lead_epoch).await;
                }
                state.retry_after.remove(&outcome.member);
                let member_acked = state.acked.entry(outcome.member).or_default();
                for (store_name, version) in answered.versions {
                    let slot = member_acked.entry(store_name).or_insert(0);
                    if version > *slot {
                        *slot = version;
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    %error,
                    member = %outcome.member,
                    "control-state push to Group member failed; will retry"
                );
                let retry_at = self.clock.now() + self.waits().peer_control_retry;
                state.retry_after.insert(outcome.member, retry_at);
            }
        }
    }

    async fn run_sync_control_state(self: Arc<Self>, owner: TaskOwner) {
        loop {
            if owner.token().is_cancelled() {
                return;
            }
            let Ok(Some((kept, _))) = store::identity(&self.store).await else {
                return;
            };
            if kept.is_lead() {
                return;
            }
            let lead_epoch = self.highest_epoch().await;
            let versions = self.control_state.lock().await.versions();
            let params = PeerControlStateSyncParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: self.identity.product,
                product_version: self.identity.product_version.clone(),
                lead_epoch,
                versions,
            };
            match self
                .ask_lead::<PeerControlStateSyncResult>(&kept, CONTROL_STATE_SYNC, &params)
                .await
            {
                Ok(answered) => {
                    if answered.lead_epoch > lead_epoch {
                        let _ = self.admit_epoch(answered.lead_epoch).await;
                    }
                    self.report_lead_reachable(true, None).await;
                    if let Err(error) = self.apply_snapshots(answered.snapshots).await {
                        tracing::warn!(%error, "failed to apply synced control-state snapshots");
                        tokio::select! {
                            () = owner.token().cancelled() => return,
                            () = self.clock.sleep(self.waits().peer_control_retry) => continue,
                        }
                    }
                    return;
                }
                Err(error) => {
                    self.report_lead_reachable(false, Some(error.to_string()))
                        .await;
                    tracing::debug!(
                        %error,
                        "failed to sync control-state stores from Lead Daemon; retrying"
                    );
                    tokio::select! {
                        () = owner.token().cancelled() => return,
                        () = self.clock.sleep(self.waits().peer_control_retry) => {}
                    }
                }
            }
        }
    }

    /// Loads persisted read-mostly control-state snapshots from the group
    /// store into memory before the peer listener accepts links.
    pub(super) async fn hydrate_control_state(&self) {
        match store::load_replicated_stores(&self.store).await {
            Ok(stored) => {
                self.control_state.lock().await.hydrate(stored);
            }
            Err(error) => {
                tracing::warn!(%error, "could not load persisted replicated control-state stores");
            }
        }
    }

    /// Wakes the Lead Daemon's control-state replicator (for example when a
    /// new Group member joins or a store updates).
    pub(super) fn notify_control_state(&self) {
        self.control_wake.notify_one();
    }

    /// Reads Operator policy and user configuration from disk on the Lead
    /// Daemon and publishes a new version for whichever file changed.
    pub(super) async fn sync_settings_from_disk(&self) {
        let Some(settings) = self.services.settings.clone() else {
            return;
        };
        for (store_name, layer) in SETTINGS_STORES {
            let text = match settings.read_file_text(layer).await {
                Ok(text) => text,
                Err(error) => {
                    tracing::warn!(%error, store = store_name, "could not read settings file for replication");
                    continue;
                }
            };
            if let Err(error) = self.publish_control_store(store_name, text).await {
                tracing::warn!(%error, store = store_name, "could not publish control-state store");
            }
        }
    }

    /// Dispatches unacknowledged control-state pushes to eligible non-lead
    /// Group members with bounded concurrency via `owner`. Returns the earliest
    /// retry deadline if the Lead Daemon is still unconfirmed or any member
    /// awaits retry backoff.
    async fn dispatch_pushes(
        self: &Arc<Self>,
        owner: &TaskOwner,
        done_tx: &mpsc::Sender<PushOutcome>,
        state: &mut PushState,
    ) -> Option<Instant> {
        let Ok(lead_epoch) = self.require_confirmed_lead() else {
            return Some(self.clock.now() + self.waits().peer_control_retry);
        };
        let Ok(Some((kept, _))) = store::identity(&self.store).await else {
            return None;
        };
        if !kept.is_lead() {
            return None;
        }
        let Ok(members) = store::members(&self.store).await else {
            return Some(self.clock.now() + self.waits().peer_control_retry);
        };

        prune_departed_members(&members, &self.name, state);
        let now = self.clock.now();
        let (mut ready, next_retry) = self.collect_ready_pushes(members, state, now).await;
        // Prioritize peers without a recent failure so healthy peers never
        // starve behind retrying dead peers when at the concurrency cap.
        ready.sort_by_key(|push| push.retrying);

        let kept = Arc::new(kept);
        for push in ready {
            if state.in_flight.len() >= MAX_CONCURRENT_CONTROL_PUSHES {
                break;
            }
            state.in_flight.insert(push.member_name.clone());
            self.spawn_peer_push(owner, Arc::clone(&kept), lead_epoch, push, done_tx.clone());
        }
        next_retry
    }

    async fn collect_ready_pushes(
        &self,
        members: Vec<store::Member>,
        state: &mut PushState,
        now: Instant,
    ) -> (Vec<PendingPush>, Option<Instant>) {
        let mut next_retry: Option<Instant> = None;
        let mut ready = Vec::new();
        let replicated = self.control_state.lock().await;
        for member in members {
            if member.name == self.name || state.in_flight.contains(&member.name) {
                continue;
            }
            let member_acked = state.acked.entry(member.name.clone()).or_default();
            let snapshots = replicated.snapshots_newer_than(member_acked);
            if snapshots.is_empty() {
                state.retry_after.remove(&member.name);
                continue;
            }
            if let Some(&deadline) = state.retry_after.get(&member.name)
                && deadline > now
            {
                next_retry = Some(match next_retry {
                    Some(current) => current.min(deadline),
                    None => deadline,
                });
                continue;
            }
            let retrying = state.retry_after.contains_key(&member.name);
            ready.push(PendingPush {
                member_name: member.name,
                peer_address: member.peer_address,
                snapshots,
                retrying,
            });
        }
        (ready, next_retry)
    }

    fn spawn_peer_push(
        self: &Arc<Self>,
        owner: &TaskOwner,
        kept: Arc<KeptIdentity>,
        lead_epoch: LeadEpoch,
        push: PendingPush,
        done_tx: mpsc::Sender<PushOutcome>,
    ) {
        let params = PeerControlStatePushParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: self.identity.product,
            product_version: self.identity.product_version.clone(),
            lead_epoch,
            snapshots: push.snapshots,
        };
        let peering = Arc::clone(self);
        let cancel = owner.child_token();
        let member_name = push.member_name;
        let peer_address = push.peer_address;
        owner.spawn(async move {
            let result = tokio::select! {
                () = cancel.cancelled() => return,
                result = peering.ask_peer::<PeerControlStatePushResult>(
                    &kept,
                    &member_name,
                    &peer_address,
                    CONTROL_STATE_PUSH,
                    &params,
                ) => result,
            };
            let _ = done_tx
                .send(PushOutcome {
                    member: member_name,
                    lead_epoch,
                    result,
                })
                .await;
        });
    }

    /// Applies `snapshots` monotonically while holding the control-state lock
    /// across SQLite persistence and cached settings file writes so concurrent
    /// pushes never apply or write out of order.
    pub(super) async fn apply_snapshots(
        &self,
        snapshots: Vec<ControlStateSnapshot>,
    ) -> Result<BTreeMap<String, u64>, CallError> {
        let mut state = self.control_state.lock().await;
        for snapshot in snapshots {
            let store_name = snapshot.store.clone();
            let content = snapshot.content.clone();
            let outcome = state.apply(snapshot.clone()).map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
            })?;
            if outcome == ApplyOutcome::Applied {
                store::save_replicated_store(&self.store, snapshot)
                    .await
                    .map_err(|error| store_failed(&error))?;
                if let Some(settings) = &self.services.settings
                    && let Some(layer) = settings_layer_for(&store_name)
                {
                    settings
                        .write_cached_file(layer, content)
                        .await
                        .map_err(|error| internal(&error))?;
                }
            }
        }
        Ok(state.versions())
    }

    /// The answer to `group.control_state.push` from `presented`.
    pub(super) async fn control_state_push(
        &self,
        presented: &CertificateDer<'_>,
        request: Asked<PeerControlStatePushParams>,
    ) -> Vec<u8> {
        match self
            .receive_control_state_push(presented, request.settled, request.params)
            .await
        {
            Ok(result) => result_line(&request.id, &result),
            Err(error) => failure_line(Some(request.id), &error),
        }
    }

    async fn receive_control_state_push(
        &self,
        presented: &CertificateDer<'_>,
        settled: ProtocolVersion,
        params: PeerControlStatePushParams,
    ) -> Result<PeerControlStatePushResult, CallError> {
        let lead_epoch = self.admit_epoch(params.lead_epoch).await?;
        let Some((kept, _)) = store::identity(&self.store)
            .await
            .map_err(|error| store_failed(&error))?
        else {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidRequest,
                "this Daemon is no longer in a group",
            ));
        };
        // Only the Lead Daemon may push control-state snapshots.
        let _ = presented_name(presented, &kept.lead_name)?;
        let versions = self.apply_snapshots(params.snapshots).await?;
        Ok(PeerControlStatePushResult {
            protocol_version: settled,
            lead_epoch,
            versions,
        })
    }

    /// The answer to `group.control_state.sync` from `presented`.
    pub(super) async fn control_state_sync(
        &self,
        _presented: &CertificateDer<'_>,
        request: Asked<PeerControlStateSyncParams>,
    ) -> Vec<u8> {
        match self
            .answer_control_state_sync(request.settled, request.params)
            .await
        {
            Ok(result) => result_line(&request.id, &result),
            Err(error) => failure_line(Some(request.id), &error),
        }
    }

    async fn answer_control_state_sync(
        &self,
        settled: ProtocolVersion,
        params: PeerControlStateSyncParams,
    ) -> Result<PeerControlStateSyncResult, CallError> {
        let lead_epoch = self.admit_epoch(params.lead_epoch).await?;
        let _ = self.require_confirmed_lead()?;
        self.sync_settings_from_disk().await;
        self.sync_usage_limits().await;
        let snapshots = self
            .control_state
            .lock()
            .await
            .snapshots_newer_than(&params.versions);
        Ok(PeerControlStateSyncResult {
            protocol_version: settled,
            lead_epoch,
            snapshots,
        })
    }
}

fn prune_departed_members(members: &[store::Member], own_name: &str, state: &mut PushState) {
    let active_names: BTreeSet<&str> = members
        .iter()
        .filter(|member| member.name != own_name)
        .map(|member| member.name.as_str())
        .collect();
    state
        .acked
        .retain(|name, _| active_names.contains(name.as_str()) || state.in_flight.contains(name));
    state
        .retry_after
        .retain(|name, _| active_names.contains(name.as_str()) || state.in_flight.contains(name));
}

async fn recv_broadcast(receiver: &mut Option<tokio::sync::broadcast::Receiver<()>>) {
    match receiver.as_mut() {
        Some(rx) => match rx.recv().await {
            Ok(()) | Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => std::future::pending::<()>().await,
        },
        None => std::future::pending::<()>().await,
    }
}

fn settings_layer_for(store_name: &str) -> Option<SettingsLayer> {
    SETTINGS_STORES
        .iter()
        .find_map(|&(name, layer)| (name == store_name).then_some(layer))
}

#[cfg(test)]
mod tests;
