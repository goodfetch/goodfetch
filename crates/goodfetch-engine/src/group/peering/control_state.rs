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
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::group::{
    CONTROL_STATE_PUSH, CONTROL_STATE_SYNC, ControlStateSnapshot, GROUP_LEAD_UNREACHABLE,
    LEAD_EPOCH_STALE, LEAD_UNREACHABLE, LeadEpoch, PEER_PROTOCOL_VERSION,
    PeerControlStatePushParams, PeerControlStatePushResult, PeerControlStateSyncParams,
    PeerControlStateSyncResult,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::settings::SettingsLayer;
use rustls::pki_types::CertificateDer;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{Asked, Peering, presented_name};
use crate::call_error::CallError;
use crate::control_state::{ApplyOutcome, STORE_OPERATOR_POLICY, STORE_USER_CONFIGURATION};
use crate::group::errors::{internal, protection_cancelled, protection_refusal, store_failed};
use crate::group::identity::KeptIdentity;
use crate::group::protection::ProtectionRefusal;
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

/// Maximum number of concurrent in-flight pushes that retrying peers may
/// occupy, strictly below [`MAX_CONCURRENT_CONTROL_PUSHES`] so fresh healthy
/// peers and updates always have reserved push slots.
const MAX_RETRYING_CONTROL_PUSHES: usize = MAX_CONCURRENT_CONTROL_PUSHES / 2;

/// Maximum exponent applied to `peer_control_retry` during per-peer
/// exponential backoff (`2^7 = 128x`, ~25.6 s at the default 200 ms base).
const MAX_CONTROL_PUSH_BACKOFF_SHIFT: u32 = 7;

/// Maximum queued `group.control_state.sync` refresh requests waiting on the
/// Lead Daemon's single-owner control-state publisher task.
const MAX_CONTROL_REFRESH_WAITERS: usize = 64;

type ControlRefreshReply = oneshot::Sender<Result<(), CallError>>;

/// Registration state for the Lead Daemon's single-owner control-state
/// publisher task.
#[derive(Default)]
pub(super) enum ControlRefreshSlot {
    /// No background publisher was started (isolated sync-only unit tests).
    #[default]
    Unstarted,
    /// Background publisher task owns all control-state reads and publishes.
    Active {
        generation: u64,
        tx: mpsc::Sender<ControlRefreshReply>,
    },
    /// Background publisher task stopped (Lead Daemon shutdown or group leave).
    Stopped { generation: u64 },
}

struct ControlRefreshGuard {
    peering: Arc<Peering>,
    generation: u64,
}

impl Drop for ControlRefreshGuard {
    fn drop(&mut self) {
        if let Some(mut slot) = self.peering.control_refresh.lock_on_drop()
            && matches!(
                *slot,
                ControlRefreshSlot::Active { generation, .. } if generation == self.generation
            )
        {
            *slot = ControlRefreshSlot::Stopped {
                generation: self.generation,
            };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PushPriority {
    /// Peer has no unrecovered push failure and may use any free push slot.
    Fresh,
    /// Peer failed its previous push and is capped at
    /// [`MAX_RETRYING_CONTROL_PUSHES`] concurrent slots.
    Retrying,
}

#[derive(Clone, Copy, Debug)]
struct RetryBackoff {
    consecutive_failures: u32,
    retry_after: Instant,
}

#[derive(Default)]
struct PushState {
    acked: BTreeMap<String, BTreeMap<String, u64>>,
    in_flight: BTreeMap<String, PushPriority>,
    retries: BTreeMap<String, RetryBackoff>,
}

impl PushState {
    fn retrying_in_flight(&self) -> usize {
        self.in_flight
            .values()
            .filter(|&&priority| priority == PushPriority::Retrying)
            .count()
    }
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
    priority: PushPriority,
    retry_after: Option<Instant>,
}

/// Runs on the Lead Daemon until `owner` stops: watches settings file changes
/// and newly admitted Group members, publishes versioned snapshots for
/// Operator policy and user configuration, and pushes unacknowledged snapshots
/// to every Group member over mutual TLS.
///
/// Registers the single-owner control-state refresh channel synchronously so
/// incoming `group.control_state.sync` RPCs serialize through the publisher
/// task immediately.
///
/// # Cancel safety
///
/// Dropping the future stops further pushes and marks the refresh channel
/// stopped; each snapshot already persisted and acknowledged stays durable.
pub(super) fn replicate_control_state(
    peering: Arc<Peering>,
    owner: TaskOwner,
) -> impl Future<Output = ()> + Send {
    let (refresh_tx, refresh_rx) = mpsc::channel(MAX_CONTROL_REFRESH_WAITERS);
    let guard = peering.register_control_refresh(refresh_tx);
    async move {
        peering
            .run_replicate_control_state(owner, refresh_rx, guard)
            .await;
    }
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
    fn register_control_refresh(
        self: &Arc<Self>,
        tx: mpsc::Sender<ControlRefreshReply>,
    ) -> ControlRefreshGuard {
        let mut slot = self.control_refresh.lock();
        let next_generation = match *slot {
            ControlRefreshSlot::Unstarted => 1,
            ControlRefreshSlot::Active { generation, .. }
            | ControlRefreshSlot::Stopped { generation } => generation.wrapping_add(1),
        };
        *slot = ControlRefreshSlot::Active {
            generation: next_generation,
            tx,
        };
        drop(slot);
        ControlRefreshGuard {
            peering: Arc::clone(self),
            generation: next_generation,
        }
    }

    async fn run_replicate_control_state(
        self: Arc<Self>,
        owner: TaskOwner,
        refresh_rx: mpsc::Receiver<ControlRefreshReply>,
        refresh_guard: ControlRefreshGuard,
    ) {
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
            refresh_rx,
            refresh_guard,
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
        mut refresh_rx: mpsc::Receiver<ControlRefreshReply>,
        _refresh_guard: ControlRefreshGuard,
    ) {
        let mut pending_waiters = Vec::new();
        loop {
            if cancel.is_cancelled() {
                return;
            }
            // Drain waiters queued before reading disk/SQLite so every waiter
            // observes a snapshot read strictly after its request arrived.
            while let Ok(waiter) = refresh_rx.try_recv() {
                pending_waiters.push(waiter);
            }
            let recovery_notified = self.control_protection_notify.notified();
            tokio::pin!(recovery_notified);
            recovery_notified.as_mut().enable();
            let recovery_check = self.require_protected_action_allowed().map(|_| ());
            let wait_for_recovery = recovery_check.is_err();
            let result = match recovery_check {
                Ok(()) => self.refresh_control_stores_once().await,
                Err(error) => Err(error),
            };
            for waiter in pending_waiters.drain(..) {
                let _ = waiter.send(result.clone());
            }
            let wait_recovery = async {
                if wait_for_recovery {
                    recovery_notified.await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let recv_change = recv_broadcast(&mut changes);
            let recv_ledger = recv_broadcast(&mut ledger_changes);
            tokio::select! {
                () = cancel.cancelled() => return,
                received = refresh_rx.recv() => {
                    match received {
                        Some(waiter) => pending_waiters.push(waiter),
                        None => return,
                    }
                }
                () = wait_recovery => {}
                () = recv_change => {}
                () = recv_ledger => {}
            }
        }
    }

    async fn refresh_control_stores_once(&self) -> Result<(), CallError> {
        let settings_result = self.sync_settings_from_disk().await;
        let limits_result = self.sync_usage_limits().await;
        settings_result.and(limits_result)
    }

    async fn refresh_control_state(&self) -> Result<(), CallError> {
        let refresh_tx = {
            let slot = self.control_refresh.lock();
            match &*slot {
                ControlRefreshSlot::Unstarted => None,
                ControlRefreshSlot::Active { tx, .. } => Some(tx.clone()),
                ControlRefreshSlot::Stopped { .. } => {
                    return Err(internal(&"control-state publisher has stopped"));
                }
            }
        };
        let Some(tx) = refresh_tx else {
            // Isolated unit tests may serve `group.control_state.sync` without
            // spawning `replicate_control_state`.
            return self.refresh_control_stores_once().await;
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(reply_tx)
            .await
            .map_err(|_| internal(&"control-state publisher has stopped"))?;
        reply_rx
            .await
            .map_err(|_| internal(&"control-state publisher stopped before refreshing"))?
    }

    async fn handle_push_outcome(&self, outcome: PushOutcome, state: &mut PushState) {
        state.in_flight.remove(&outcome.member);
        match outcome.result {
            Ok(answered) => {
                if answered.lead_epoch > outcome.lead_epoch {
                    let _ = self.admit_epoch(answered.lead_epoch).await;
                    return;
                }
                state.retries.remove(&outcome.member);
                let changed = self
                    .control_protection
                    .lock()
                    .record_peer_versions(&outcome.member, &answered.versions);
                let member_acked = state.acked.entry(outcome.member).or_default();
                for (store_name, version) in answered.versions {
                    let slot = member_acked.entry(store_name).or_insert(0);
                    if version > *slot {
                        *slot = version;
                    }
                }
                if changed {
                    self.control_protection_notify.notify_waiters();
                }
            }
            Err(error) if error.code() == LEAD_EPOCH_STALE.name => {
                let higher = error
                    .details()
                    .and_then(|details| details.get("highest_lead_epoch"))
                    .and_then(serde_json::Value::as_u64)
                    .filter(|&epoch| epoch > outcome.lead_epoch.get())
                    .map_or_else(
                        || LeadEpoch::new(outcome.lead_epoch.get().saturating_add(1)),
                        LeadEpoch::new,
                    );
                let _ = self.admit_epoch(higher).await;
                let _ = self.record_peer_exchange(&outcome.member, higher);
            }
            Err(error) => {
                let consecutive_failures = state
                    .retries
                    .get(&outcome.member)
                    .map_or(1, |prev| prev.consecutive_failures.saturating_add(1));
                let delay =
                    retry_backoff_delay(self.waits().peer_control_retry, consecutive_failures);
                tracing::debug!(
                    %error,
                    member = %outcome.member,
                    consecutive_failures,
                    retry_in_ms = delay.as_millis(),
                    "control-state push to Group member failed; will retry"
                );
                state.retries.insert(
                    outcome.member,
                    RetryBackoff {
                        consecutive_failures,
                        retry_after: self.clock.now() + delay,
                    },
                );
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
            let versions = self
                .control_state
                .lock()
                .await
                .versions_for_epoch(lead_epoch);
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
                    let apply_epoch = match self.admit_epoch(answered.lead_epoch).await {
                        Ok(epoch) => epoch,
                        Err(error) => {
                            tracing::warn!(%error, "ignoring stale control-state sync reply");
                            tokio::select! {
                                () = owner.token().cancelled() => return,
                                () = self.clock.sleep(self.waits().peer_control_retry) => continue,
                            }
                        }
                    };
                    self.report_lead_reachable(true, None).await;
                    if let Err(error) = self
                        .apply_snapshots_at_epoch(apply_epoch, answered.snapshots)
                        .await
                    {
                        tracing::warn!(%error, "failed to apply synced control-state snapshots");
                        tokio::select! {
                            () = owner.token().cancelled() => return,
                            () = self.clock.sleep(self.waits().peer_control_retry) => continue,
                        }
                    }
                    return;
                }
                Err(error) if error.code() == LEAD_EPOCH_STALE.name => {
                    if let Some(higher) = error
                        .details()
                        .and_then(|details| details.get("highest_lead_epoch"))
                        .and_then(serde_json::Value::as_u64)
                        .filter(|&epoch| epoch > lead_epoch.get())
                    {
                        let _ = self.admit_epoch(LeadEpoch::new(higher)).await;
                    }
                    tokio::select! {
                        () = owner.token().cancelled() => return,
                        () = self.clock.sleep(self.waits().peer_control_retry) => {}
                    }
                }
                Err(error) => {
                    let is_unreachable = error.code() == GROUP_LEAD_UNREACHABLE.name
                        || error.code() == LEAD_UNREACHABLE.name;
                    if is_unreachable {
                        self.report_lead_reachable(false, Some(error.to_string()))
                            .await;
                    }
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
        match store::load_replicated_stores_with_epoch(&self.store).await {
            Ok(stored) => {
                let versions = {
                    let mut state = self.control_state.lock().await;
                    state.hydrate_with_epoch(stored);
                    state.versions()
                };
                let mut protection = self.control_protection.lock();
                for (store_name, version) in versions {
                    protection.record_local_durable(&store_name, version);
                }
            }
            Err(error) => {
                tracing::warn!(%error, "could not load persisted replicated control-state stores");
            }
        }
    }

    /// Publishes a protected control-state change for `store_name` on a
    /// confirmed, reconciled Lead Daemon and confirms it only once a strict
    /// majority of current Group members (self included) has durably persisted
    /// at least the published version (ADR 0055,
    /// `## Confirmation across promotion`).
    pub(in crate::group) async fn publish_protected_control_store(
        &self,
        store_name: &str,
        content: Option<String>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Option<ControlStateSnapshot>, CallError> {
        let _ = self.require_protected_action_allowed()?;
        let snapshot = {
            let mut state = self.control_state.lock().await;
            let lead_epoch = self.require_protected_action_allowed()?;
            match state
                .next_snapshot_at_epoch(store_name, lead_epoch, content)
                .map_err(|error| {
                    CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
                })? {
                Some(published) => {
                    store::save_replicated_store_at_epoch(
                        &self.store,
                        lead_epoch,
                        published.clone(),
                    )
                    .await
                    .map_err(|error| store_failed(&error))?;
                    let _ = state
                        .commit_snapshot_at_epoch(lead_epoch, published.clone())
                        .map_err(|error| {
                            CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
                        })?;
                    self.control_protection
                        .lock()
                        .record_local_durable(&published.store, published.version);
                    self.control_wake.notify_one();
                    self.control_protection_notify.notify_waiters();
                    published
                }
                None => match state.get(store_name) {
                    Some(existing) => {
                        let existing_snap = ControlStateSnapshot {
                            store: store_name.to_owned(),
                            version: existing.version,
                            content: existing.content.clone(),
                        };
                        self.control_protection
                            .lock()
                            .record_local_durable(store_name, existing.version);
                        self.control_wake.notify_one();
                        existing_snap
                    }
                    None => return Ok(None),
                },
            }
        };
        self.wait_for_control_protection(&snapshot.store, snapshot.version, deadline, cancel)
            .await?;
        Ok(Some(snapshot))
    }

    async fn wait_for_control_protection(
        &self,
        store_name: &str,
        version: u64,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<(), CallError> {
        loop {
            let notified = self.control_protection_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let _ = self.require_protected_action_allowed()?;
            match self
                .control_protection
                .lock()
                .check_confirmed(store_name, version)
            {
                Ok(()) => return Ok(()),
                Err(ProtectionRefusal::InsufficientReplication { .. }) => {}
                Err(other) => return Err(protection_refusal(other)),
            }

            if cancel.is_cancelled() {
                return Err(protection_cancelled());
            }
            if self.clock.now() >= deadline {
                return self
                    .control_protection
                    .lock()
                    .check_confirmed(store_name, version)
                    .map_err(protection_refusal);
            }

            let wake_at = match *self.k8s_lease_deadline.lock() {
                Some(lease_end) if lease_end < deadline => lease_end,
                _ => deadline,
            };
            tokio::select! {
                () = cancel.cancelled() => return Err(protection_cancelled()),
                () = self.clock.sleep_until(wake_at) => {
                    let _ = self.require_protected_action_allowed()?;
                    if self.clock.now() >= deadline {
                        return self
                            .control_protection
                            .lock()
                            .check_confirmed(store_name, version)
                            .map_err(protection_refusal);
                    }
                }
                () = notified => {}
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
    pub(super) async fn sync_settings_from_disk(&self) -> Result<(), CallError> {
        let Some(settings) = self.services.settings.clone() else {
            return Ok(());
        };
        let mut first_error: Option<CallError> = None;
        for (store_name, layer) in SETTINGS_STORES {
            let text = match settings.read_file_text(layer).await {
                Ok(text) => text,
                Err(error) => {
                    tracing::warn!(%error, store = store_name, "could not read settings file for replication");
                    first_error.get_or_insert_with(|| internal(&error));
                    continue;
                }
            };
            if let Err(error) = self.publish_control_store(store_name, text).await {
                tracing::warn!(%error, store = store_name, "could not publish control-state store");
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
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
        let Ok(lead_epoch) = self.require_protected_action_allowed() else {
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
        // Prioritize fresh peers ahead of retrying peers, and among retrying
        // peers dispatch those whose backoff expired earliest.
        ready.sort_by_key(|push| (push.priority, push.retry_after));

        let kept = Arc::new(kept);
        let mut retrying_in_flight = state.retrying_in_flight();
        for push in ready {
            if state.in_flight.len() >= MAX_CONCURRENT_CONTROL_PUSHES {
                break;
            }
            if push.priority == PushPriority::Retrying {
                if retrying_in_flight >= MAX_RETRYING_CONTROL_PUSHES {
                    break;
                }
                retrying_in_flight += 1;
            }
            state
                .in_flight
                .insert(push.member_name.clone(), push.priority);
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
            if member.name == self.name || state.in_flight.contains_key(&member.name) {
                continue;
            }
            let member_acked = state.acked.entry(member.name.clone()).or_default();
            let snapshots = replicated.snapshots_newer_than(member_acked);
            if snapshots.is_empty() {
                state.retries.remove(&member.name);
                continue;
            }
            if let Some(backoff) = state.retries.get(&member.name)
                && backoff.retry_after > now
            {
                let deadline = backoff.retry_after;
                next_retry = Some(match next_retry {
                    Some(current) => current.min(deadline),
                    None => deadline,
                });
                continue;
            }
            let (priority, retry_after) = match state.retries.get(&member.name) {
                Some(backoff) => (PushPriority::Retrying, Some(backoff.retry_after)),
                None => (PushPriority::Fresh, None),
            };
            ready.push(PendingPush {
                member_name: member.name,
                peer_address: member.peer_address,
                snapshots,
                priority,
                retry_after,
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

    /// Applies `snapshots` monotonically at `lead_epoch` while holding the
    /// control-state lock across SQLite persistence and cached settings file
    /// writes, returning `versions_for_epoch(lead_epoch)`.
    pub(super) async fn apply_snapshots_at_epoch(
        &self,
        lead_epoch: LeadEpoch,
        snapshots: Vec<ControlStateSnapshot>,
    ) -> Result<BTreeMap<String, u64>, CallError> {
        let mut state = self.control_state.lock().await;
        let tagged = snapshots
            .into_iter()
            .map(|snapshot| (lead_epoch, snapshot))
            .collect();
        self.apply_epoch_snapshots_locked(&mut state, tagged, true)
            .await?;
        Ok(state.versions_for_epoch(lead_epoch))
    }

    /// Applies epoch-tagged `snapshots` with `self.control_state` already
    /// locked under strict `(snapshot_epoch, version)` order, persisting each
    /// accepted snapshot to SQLite before mutating in-memory state.
    pub(super) async fn apply_epoch_snapshots_locked(
        &self,
        state: &mut crate::control_state::ReplicatedState,
        snapshots: Vec<(LeadEpoch, ControlStateSnapshot)>,
        record_local_durable: bool,
    ) -> Result<(), CallError> {
        for (snap_epoch, snapshot) in &snapshots {
            let _ = state
                .check_apply_at_epoch(*snap_epoch, snapshot)
                .map_err(|error| {
                    CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
                })?;
        }
        for (snap_epoch, snapshot) in snapshots {
            let store_name = snapshot.store.clone();
            let content = snapshot.content.clone();
            if state
                .check_apply_at_epoch(snap_epoch, &snapshot)
                .map_err(|error| {
                    CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
                })?
                != ApplyOutcome::Applied
            {
                continue;
            }
            let version = snapshot.version;
            store::save_replicated_store_at_epoch(&self.store, snap_epoch, snapshot.clone())
                .await
                .map_err(|error| store_failed(&error))?;
            let _ = state
                .commit_snapshot_at_epoch(snap_epoch, snapshot)
                .map_err(|error| {
                    CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
                })?;
            if record_local_durable {
                self.control_protection
                    .lock()
                    .record_local_durable(&store_name, version);
            }
            if let Some(settings) = &self.services.settings
                && let Some(layer) = settings_layer_for(&store_name)
            {
                settings
                    .write_cached_file(layer, content)
                    .await
                    .map_err(|error| internal(&error))?;
            }
        }
        Ok(())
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
        let kept = self
            .identity_for_control_state_push(presented, lead_epoch)
            .await?;
        // Only the Lead Daemon may push control-state snapshots.
        let _ = presented_name(presented, &kept.lead_name)?;
        let versions = self
            .apply_snapshots_at_epoch(lead_epoch, params.snapshots)
            .await?;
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
        let _ = self.require_protected_action_allowed()?;
        self.refresh_control_state().await?;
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

fn retry_backoff_delay(base: Duration, consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures
        .saturating_sub(1)
        .min(MAX_CONTROL_PUSH_BACKOFF_SHIFT);
    base.saturating_mul(1_u32 << shift)
}

fn prune_departed_members(members: &[store::Member], own_name: &str, state: &mut PushState) {
    let active_names: BTreeSet<&str> = members
        .iter()
        .filter(|member| member.name != own_name)
        .map(|member| member.name.as_str())
        .collect();
    state.acked.retain(|name, _| {
        active_names.contains(name.as_str()) || state.in_flight.contains_key(name)
    });
    state.retries.retain(|name, _| {
        active_names.contains(name.as_str()) || state.in_flight.contains_key(name)
    });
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
