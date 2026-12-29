//! Group backups, backup announcement, write-back retention, and re-reporting
//! gate tracking over the peer link (ADR 0055, issue 246).

mod recovery;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use data_encoding::BASE64;
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::group::{
    BackupAuditHead, BackupAuthority, GROUP_BACKUP_ANNOUNCED, GROUP_BACKUP_DESTINATION,
    GROUP_BACKUP_INTERVAL, GROUP_BACKUP_VERSION, GROUP_MEMBER_RE_REPORT, GROUP_PROMOTION_NOTIFY,
    GroupBackupDocument, GroupBackupTaken, LEAD_EPOCH_STALE, LeadEpoch, NOT_IN_A_GROUP,
    PEER_PROTOCOL_VERSION, PeerBackupAnnouncedParams, PeerBackupAnnouncedResult,
    PeerLeadInfoParams, PeerLeadInfoResult, PeerMemberReReportParams, PeerMemberReReportResult,
    PeerPromotionNotifyParams, PeerPromotionNotifyResult, SavedIdentityWritebackReport,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use rustls::pki_types::CertificateDer;

use super::{Asked, Peering, presented_name};
use crate::call_error::CallError;
use crate::group::backup::{
    resolve_shared_kek, serialize_backup, wrap_ca_key, write_backup_location,
};
use crate::group::errors::{group_re_reporting, internal, store_failed};
use crate::group::leadership::ExchangeOutcome;
use crate::group::{failure_line, result_line, store};
use crate::settings::get_or_default;
use crate::sync::Mutex;
use crate::tasks::TaskOwner;

/// Tracks Group members that must re-report to a promoted Lead Daemon before
/// any Usage ledger Slice may be granted (ADR 0055).
#[derive(Debug, Default)]
pub(super) struct ReReportingGate {
    inner: Mutex<ReReportingState>,
}

#[derive(Debug, Default)]
struct ReReportingState {
    expected: BTreeSet<String>,
    reported: BTreeSet<String>,
}

impl ReReportingGate {
    /// Creates a gate expecting re-reports from every member in `expected`,
    /// wired to `owner` for ADR 0148 panic propagation when present.
    pub(super) fn expecting(
        expected: BTreeSet<String>,
        owner: Option<crate::sync::StateOwner>,
    ) -> Self {
        Self::restored(expected, BTreeSet::new(), owner)
    }

    /// Restores a gate with persisted `expected` and `reported` member sets
    /// across a promoted Lead Daemon restart (`peering::resume`).
    pub(super) fn restored(
        expected: BTreeSet<String>,
        reported: BTreeSet<String>,
        owner: Option<crate::sync::StateOwner>,
    ) -> Self {
        let state = ReReportingState { expected, reported };
        Self {
            inner: match owner {
                Some(owner) => Mutex::owned(state, owner),
                None => Mutex::new(state),
            },
        }
    }

    /// Marks `member` as having re-reported; returns `true` when every
    /// expected member has now re-reported.
    pub(super) fn mark_reported(&self, member: &str) -> bool {
        let mut state = self.inner.lock();
        state.reported.insert(member.to_owned());
        state.expected.is_subset(&state.reported)
    }

    /// Whether any expected member has not yet re-reported.
    pub(super) fn has_pending(&self) -> bool {
        let state = self.inner.lock();
        !state.expected.is_subset(&state.reported)
    }

    /// Expected members that have not yet re-reported.
    pub(super) fn pending_members(&self) -> Vec<String> {
        let state = self.inner.lock();
        state
            .expected
            .difference(&state.reported)
            .cloned()
            .collect()
    }

    /// Returns `(expected, reported)` for durable persistence.
    pub(super) fn state_sets(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        let state = self.inner.lock();
        (state.expected.clone(), state.reported.clone())
    }

    /// Returns `Ok(())` when Slice grants are allowed, or `Err(group_re_reporting)`
    /// naming the members that have not yet re-reported.
    pub(super) fn require_slices_allowed(&self) -> Result<(), CallError> {
        let pending = self.pending_members();
        if pending.is_empty() {
            Ok(())
        } else {
            Err(group_re_reporting(&pending))
        }
    }

    /// Snapshot of `(complete, reported_members)`.
    pub(super) fn snapshot(&self) -> (bool, Vec<String>) {
        let state = self.inner.lock();
        let complete = state.expected.is_subset(&state.reported);
        let reported = state.reported.iter().cloned().collect();
        (complete, reported)
    }
}

/// Runs on the Lead Daemon until `owner` stops: takes a periodic Group backup
/// every `group.backup.interval` (15 minutes by default) whenever
/// `group.backup.destination` is configured (ADR 0055).
///
/// # Cancel safety
///
/// Dropping the future stops future backups; any backup already written stays
/// durable.
pub(super) async fn backup_periodically(peering: Arc<Peering>, owner: TaskOwner) {
    loop {
        let interval = peering.backup_interval().await;
        tokio::select! {
            () = owner.token().cancelled() => return,
            () = peering.clock.sleep(interval) => {}
        }
        if owner.token().is_cancelled() {
            return;
        }
        if peering.require_protected_action_allowed().is_err() {
            continue;
        }
        let configured = peering.configured_backup_destination().await;
        if configured.is_none() {
            continue;
        }
        if let Err(error) = peering.take_group_backup(configured).await {
            tracing::warn!(%error, "periodic Group backup failed; will try again at next interval");
        }
    }
}

impl Peering {
    async fn backup_interval(&self) -> Duration {
        let Some(settings) = &self.services.settings else {
            return Duration::from_mins(15);
        };
        let snapshot = settings.snapshot().await;
        get_or_default(snapshot.resolved().ok(), &GROUP_BACKUP_INTERVAL)
    }

    async fn configured_backup_destination(&self) -> Option<String> {
        let settings = self.services.settings.as_ref()?;
        let snapshot = settings.snapshot().await;
        snapshot
            .resolved()
            .ok()
            .and_then(|resolved| resolved.get::<Option<&str>>(&GROUP_BACKUP_DESTINATION))
            .map(str::to_owned)
            .filter(|dest| !dest.trim().is_empty())
    }

    /// Retains a saved-identity write-back on this Group member until a
    /// covering Group backup is announced and replicates it immediately to the
    /// Lead Daemon so the member's `writeback_sequence` watermark advances
    /// during normal operation (ADR 0055).
    pub(in crate::group) async fn retain_saved_identity_writeback(
        &self,
        name: String,
        sealed_record_base64: String,
    ) -> Result<u64, CallError> {
        let _guard = self.writeback_lock.lock().await;
        let sequence = store::record_retained_writeback(
            &self.store,
            name.clone(),
            sealed_record_base64.clone(),
        )
        .await
        .map_err(|error| store_failed(&error))?;
        if let Ok(Some((kept, lead_epoch))) = store::identity(&self.store).await
            && !kept.is_lead()
            && !kept.lead_address.is_empty()
        {
            let params = PeerMemberReReportParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: self.identity.product,
                product_version: self.identity.product_version.clone(),
                lead_epoch,
                member: kept.name.clone(),
                slices: Vec::new(),
                charges: Vec::new(),
                journaled_usage: Vec::new(),
                audit_entries: Vec::new(),
                control_state_snapshots: Vec::new(),
                run_index_rows: Vec::new(),
                writebacks: vec![SavedIdentityWritebackReport {
                    sequence,
                    name,
                    sealed_record_base64,
                }],
                writeback_only: true,
            };
            match self
                .ask_lead::<PeerMemberReReportResult>(&kept, GROUP_MEMBER_RE_REPORT, &params)
                .await
            {
                Ok(reply) => {
                    if reply.lead_epoch > lead_epoch {
                        let _ = self.admit_epoch(reply.lead_epoch).await;
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        sequence,
                        "could not replicate saved-identity write-back to Lead Daemon; retained locally"
                    );
                }
            }
        }
        Ok(sequence)
    }

    /// Checks whether this Lead Daemon may grant a Usage ledger Slice right
    /// now (confirmed lead AND re-reporting complete after promotion).
    pub(super) fn require_slices_allowed(&self) -> Result<LeadEpoch, CallError> {
        let epoch = self.require_confirmed_lead()?;
        self.re_reporting.require_slices_allowed()?;
        Ok(epoch)
    }

    /// Takes a consistent Group backup of the Lead Daemon's stores, wraps the
    /// CA key under the shared Secret provider's KEK, writes it atomically to
    /// `destination` (or `group.backup.destination`), and announces it to all
    /// Group members (ADR 0055).
    #[expect(
        clippy::too_many_lines,
        reason = "takes a single consistent Group backup across all Lead Daemon stores, wraps the CA key, writes atomically, and announces watermarks"
    )]
    pub(in crate::group) async fn take_group_backup(
        &self,
        destination: Option<String>,
    ) -> Result<GroupBackupTaken, CallError> {
        let lead_epoch = self.require_protected_action_allowed()?;
        let engine = self
            .services
            .engine
            .as_ref()
            .ok_or_else(|| internal(&"Group backup requires an engine context"))?;
        let settings = self
            .services
            .settings
            .as_ref()
            .ok_or_else(|| internal(&"Group backup requires settings"))?;
        let snapshot_settings = settings.snapshot().await;
        let resolved = snapshot_settings
            .resolved()
            .map_err(|error| internal(&error))?;
        let destination = destination
            .filter(|d| !d.trim().is_empty())
            .or_else(|| {
                resolved
                    .get::<Option<&str>>(&GROUP_BACKUP_DESTINATION)
                    .map(str::to_owned)
                    .filter(|d| !d.trim().is_empty())
            })
            .ok_or_else(|| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "No Group backup destination given: pass `--destination` or configure `group.backup.destination`.",
                )
            })?;

        // Resolve the shared Secret provider's KEK (refuses local-only providers
        // with `secret_provider_not_shared`).
        let (key_reference, kek) = resolve_shared_kek(engine, resolved, None).await?;

        // Sync settings & limits into replicated control-state before snapshotting.
        self.sync_settings_from_disk().await?;
        self.sync_usage_limits().await?;

        let store_snap = store::snapshot_for_backup(&self.store)
            .await
            .map_err(|error| store_failed(&error))?
            .ok_or_else(crate::group::errors::not_lead)?;

        let wrapped_ca = wrap_ca_key(
            &store_snap.authority.name,
            store_snap.authority.key.secret_pkcs8_der(),
            &kek,
        )
        .map_err(|error| internal(&error))?;

        let usage_ledger = if let Some(ledger) = self.services.ledger.clone() {
            self.run_blocking(move || ledger.snapshot_for_backup())
                .await
                .map_err(|error| internal(&error))?
        } else {
            goodfetch_protocol::group::BackupUsageLedger::default()
        };

        let run_index = if let Some(index) = &self.services.run_index {
            index.rows().await.map_err(|error| internal(&error))?
        } else {
            Vec::new()
        };

        let (audit_entries, audit_member_progress) =
            if let Some(audit) = self.services.audit.clone() {
                self.run_blocking(move || {
                    let entries = audit.export()?;
                    let progress = audit.member_progress()?;
                    Ok::<_, crate::audit::AuditError>((entries, progress))
                })
                .await
                .map_err(|error| internal(&error))?
            } else {
                (Vec::new(), BTreeMap::new())
            };

        let audit_head = audit_entries.last().map(|last| BackupAuditHead {
            sequence: last.entry.sequence,
            hash: last.hash.clone(),
            time: last.entry.time,
        });

        let mut member_watermarks = store_snap.member_watermarks;
        for (member, audit_seq) in audit_member_progress {
            let entry = member_watermarks.entry(member).or_default();
            entry.audit_sequence = entry.audit_sequence.max(audit_seq);
        }

        let created_at = self.clock.wall();
        let millis = created_at
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let backup_id = format!("e{}-{millis}", lead_epoch.get());

        let saved_identities = engine
            .saved_identities()
            .snapshot_for_backup()
            .await
            .map_err(|error| internal(&error))?;

        let doc = GroupBackupDocument {
            format_version: GROUP_BACKUP_VERSION,
            backup_id: backup_id.clone(),
            created_at,
            lead_name: self.name.clone(),
            lead_epoch,
            product: self.identity.product,
            product_version: self.identity.product_version.clone(),
            authority: BackupAuthority {
                name: store_snap.authority.name,
                wrapped_key: BASE64.encode(&wrapped_ca),
                key_reference,
                certificate: BASE64.encode(&store_snap.authority.certificate),
                lists_issued: store_snap.authority.lists_issued,
            },
            members: store_snap.members,
            certificates: store_snap.certificates,
            revocations: BASE64.encode(&store_snap.identity.revocations),
            replicated_stores: store_snap.replicated_stores,
            usage_ledger,
            run_index,
            audit_head: audit_head.clone(),
            audit_entries,
            saved_identities,
            pending_erasures: store_snap.pending_erasures,
            member_watermarks,
        };

        let bytes = serialize_backup(&doc).map_err(|error| internal(&error))?;
        let (location, size, sha256) =
            write_backup_location(&destination, &backup_id, bytes, engine, resolved).await?;

        self.announce_backup_to_members(&doc).await;

        Ok(GroupBackupTaken {
            backup_id,
            location,
            lead_epoch,
            created_at,
            size,
            sha256,
            audit_head_sequence: audit_head.as_ref().map(|h| h.sequence),
            audit_head_hash: audit_head.map(|h| h.hash),
        })
    }

    /// Announces a completed Group backup to every non-lead Group member so
    /// each can trim its retained slices, charges, Audit events and
    /// write-backs covered by that backup (ADR 0055).
    async fn announce_backup_to_members(&self, doc: &GroupBackupDocument) {
        let Ok(Some((kept, _))) = store::identity(&self.store).await else {
            return;
        };
        for member in &doc.members {
            if member.name == self.name {
                continue;
            }
            let watermark = doc
                .member_watermarks
                .get(&member.name)
                .cloned()
                .unwrap_or_default();
            let params = PeerBackupAnnouncedParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: self.identity.product,
                product_version: self.identity.product_version.clone(),
                lead_epoch: doc.lead_epoch,
                backup_id: doc.backup_id.clone(),
                created_at: doc.created_at,
                watermark,
            };
            if let Err(error) = self
                .ask_peer::<PeerBackupAnnouncedResult>(
                    &kept,
                    &member.name,
                    &member.peer_address,
                    GROUP_BACKUP_ANNOUNCED,
                    &params,
                )
                .await
            {
                tracing::debug!(
                    peer = %member.name,
                    %error,
                    "could not announce covering Group backup to member; it retains its local records"
                );
            }
        }
    }

    /// Answers an incoming `group.backup.announced` peer RPC on a Group member.
    pub(super) async fn backup_announced_request(
        &self,
        presented: &CertificateDer<'_>,
        request: Asked<PeerBackupAnnouncedParams>,
    ) -> Vec<u8> {
        match self
            .handle_backup_announced(presented, request.settled, request.params)
            .await
        {
            Ok(reply) => result_line(&request.id, &reply),
            Err(error) => failure_line(Some(request.id), &error),
        }
    }

    async fn handle_backup_announced(
        &self,
        presented: &CertificateDer<'_>,
        settled: ProtocolVersion,
        params: PeerBackupAnnouncedParams,
    ) -> Result<PeerBackupAnnouncedResult, CallError> {
        let lead_epoch = self.admit_epoch(params.lead_epoch).await?;
        let Some((kept, _)) = store::identity(&self.store)
            .await
            .map_err(|error| store_failed(&error))?
        else {
            return Err(CallError::new(&NOT_IN_A_GROUP, "Not in a group.", &()));
        };
        let _ = presented_name(presented, &kept.lead_name)?;
        store::trim_retained_to_watermark(&self.store, params.backup_id, params.watermark)
            .await
            .map_err(|error| store_failed(&error))?;
        Ok(PeerBackupAnnouncedResult {
            protocol_version: settled,
            lead_epoch,
            acknowledged: true,
        })
    }

    /// Answers an incoming `group.lead.info` peer RPC.
    pub(super) async fn lead_info_request(
        &self,
        _presented: &CertificateDer<'_>,
        request: Asked<PeerLeadInfoParams>,
    ) -> Vec<u8> {
        match self.handle_lead_info(request.settled, request.params).await {
            Ok(reply) => result_line(&request.id, &reply),
            Err(error) => failure_line(Some(request.id), &error),
        }
    }

    async fn handle_lead_info(
        &self,
        settled: ProtocolVersion,
        params: PeerLeadInfoParams,
    ) -> Result<PeerLeadInfoResult, CallError> {
        let lead_epoch = self.admit_epoch(params.lead_epoch).await?;
        let Some((kept, _)) = store::identity(&self.store)
            .await
            .map_err(|error| store_failed(&error))?
        else {
            return Err(CallError::new(&NOT_IN_A_GROUP, "Not in a group.", &()));
        };
        let is_lead = kept.is_lead() && self.leadership.lock().status().is_ok();
        Ok(PeerLeadInfoResult {
            protocol_version: settled,
            lead_epoch,
            is_lead,
            lead_name: kept.lead_name,
            lead_address: kept.lead_address,
        })
    }

    /// Sends one concurrent wave of `group.promotion.notify` probes to pending
    /// targets (excluding `skip_member`), applying uniform reply handling.
    pub(super) async fn notify_promotion_peers_once(self: &Arc<Self>, skip_member: Option<&str>) {
        let mut backoffs = BTreeMap::new();
        let _ = run_promotion_notify_wave(self, None, skip_member, &mut backoffs, false).await;
    }
}

struct PromotionNotifyReply {
    member: store::Member,
    sent_epoch: LeadEpoch,
    result: Result<PeerPromotionNotifyResult, CallError>,
}

const MAX_PROMOTION_NOTIFY_BACKOFF_SHIFT: u32 = 7;

fn record_promotion_notify_backoff(
    peering: &Peering,
    backoffs: &mut BTreeMap<String, (u32, tokio::time::Instant)>,
    member_name: String,
) -> (u32, Duration) {
    let attempts = backoffs
        .get(&member_name)
        .map_or(1, |(prev, _)| prev.saturating_add(1));
    let shift = attempts
        .saturating_sub(1)
        .min(MAX_PROMOTION_NOTIFY_BACKOFF_SHIFT);
    let delay = peering
        .waits()
        .peer_control_retry
        .saturating_mul(1_u32 << shift);
    backoffs.insert(member_name, (attempts, peering.clock.now() + delay));
    (attempts, delay)
}

fn pending_promotion_notify_targets(peering: &Peering) -> BTreeSet<String> {
    let mut target_names = BTreeSet::new();
    for name in peering
        .control_protection
        .lock()
        .recovery_state()
        .pending_members()
    {
        target_names.insert(name);
    }
    for name in peering.re_reporting.pending_members() {
        target_names.insert(name);
    }
    if peering.needs_previous_majority() {
        for name in peering.unconfirmed_peers() {
            target_names.insert(name);
        }
    }
    target_names.remove(&peering.name);
    target_names
}

/// Processes one `group.promotion.notify` probe reply, returning `true` if
/// this Lead Daemon was fenced and must stop notifying.
async fn handle_promotion_notify_reply(
    peering: &Peering,
    reply: PromotionNotifyReply,
    backoffs: &mut BTreeMap<String, (u32, tokio::time::Instant)>,
) -> bool {
    match reply.result {
        Ok(answered) => {
            if answered.lead_epoch > reply.sent_epoch {
                let _ = peering.admit_epoch(answered.lead_epoch).await;
                let _ = peering.record_peer_exchange(&reply.member.name, answered.lead_epoch);
                peering
                    .transition_fenced_lead_to_member(
                        &reply.member.name,
                        &reply.member.peer_address,
                        answered.lead_epoch,
                    )
                    .await;
                return true;
            }
            match peering.record_peer_exchange(&reply.member.name, answered.lead_epoch) {
                ExchangeOutcome::Fenced(higher) => {
                    peering
                        .transition_fenced_lead_to_member(
                            &reply.member.name,
                            &reply.member.peer_address,
                            higher,
                        )
                        .await;
                    return true;
                }
                ExchangeOutcome::Confirmed
                | ExchangeOutcome::Pending
                | ExchangeOutcome::Unchanged => {
                    peering.persist_promotion_recovery().await;
                }
            }
            let _ = record_promotion_notify_backoff(peering, backoffs, reply.member.name);
        }
        Err(error) if error.code() == LEAD_EPOCH_STALE.name => {
            let higher = error
                .details()
                .and_then(|details| details.get("highest_lead_epoch"))
                .and_then(serde_json::Value::as_u64)
                .filter(|&epoch| epoch > reply.sent_epoch.get())
                .map_or_else(
                    || LeadEpoch::new(reply.sent_epoch.get().saturating_add(1)),
                    LeadEpoch::new,
                );
            let _ = peering.admit_epoch(higher).await;
            let _ = peering.record_peer_exchange(&reply.member.name, higher);
            peering
                .transition_fenced_lead_to_member(
                    &reply.member.name,
                    &reply.member.peer_address,
                    higher,
                )
                .await;
            return true;
        }
        Err(error) => {
            let (attempts, delay) =
                record_promotion_notify_backoff(peering, backoffs, reply.member.name.clone());
            tracing::debug!(
                peer = %reply.member.name,
                %error,
                attempts,
                retry_in_ms = delay.as_millis(),
                "promotion notify to pending Group member failed; will retry"
            );
        }
    }
    false
}

enum WaveResult {
    /// No further notification needed (reconciled, demoted, fenced, or stopped).
    Done,
    /// Reload members after retry delay.
    RetryMembers,
    /// All pending peers are currently in backoff until `next_retry`.
    WaitUntil(Option<tokio::time::Instant>),
    /// Completed one wave of probes; continue loop.
    Continue,
}

async fn run_promotion_notify_wave(
    peering: &Arc<Peering>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    skip_member: Option<&str>,
    backoffs: &mut BTreeMap<String, (u32, tokio::time::Instant)>,
    apply_backoff_filter: bool,
) -> WaveResult {
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        || !peering.has_pending_promotion_recovery()
    {
        return WaveResult::Done;
    }
    let Ok(status) = peering.leadership.lock().status() else {
        return WaveResult::Done;
    };
    let Ok(Some((kept, _))) = store::identity(&peering.store).await else {
        return WaveResult::Done;
    };
    if !kept.is_lead() {
        return WaveResult::Done;
    }
    let Ok(members) = store::members(&peering.store).await else {
        return WaveResult::RetryMembers;
    };
    let mut target_names = pending_promotion_notify_targets(peering);
    if let Some(skip) = skip_member {
        target_names.remove(skip);
    }
    backoffs.retain(|name, _| target_names.contains(name));
    if target_names.is_empty() {
        return WaveResult::Done;
    }

    let backup_id = peering
        .promotion_recovery
        .lock()
        .as_ref()
        .map(|rec| rec.backup_id.clone())
        .unwrap_or_default();
    let now = peering.clock.now();
    let mut next_retry: Option<tokio::time::Instant> = None;
    let mut probes = FuturesUnordered::new();
    for member in members {
        if !target_names.contains(&member.name) {
            continue;
        }
        if apply_backoff_filter
            && let Some(&(_, retry_after)) = backoffs.get(&member.name)
            && retry_after > now
        {
            next_retry = Some(next_retry.map_or(retry_after, |cur| cur.min(retry_after)));
            continue;
        }
        let params = PeerPromotionNotifyParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: peering.identity.product,
            product_version: peering.identity.product_version.clone(),
            lead_epoch: status.lead_epoch,
            new_lead_name: kept.name.clone(),
            new_lead_address: kept.peer_address.clone(),
            backup_id: backup_id.clone(),
        };
        let p = Arc::clone(peering);
        let k = kept.clone();
        probes.push(async move {
            let result = p
                .ask_peer::<PeerPromotionNotifyResult>(
                    &k,
                    &member.name,
                    &member.peer_address,
                    GROUP_PROMOTION_NOTIFY,
                    &params,
                )
                .await;
            PromotionNotifyReply {
                member,
                sent_epoch: status.lead_epoch,
                result,
            }
        });
    }
    if probes.is_empty() {
        return WaveResult::WaitUntil(next_retry);
    }
    loop {
        let next = match cancel {
            Some(token) => tokio::select! {
                () = token.cancelled() => return WaveResult::Done,
                next = probes.next() => next,
            },
            None => probes.next().await,
        };
        let Some(reply) = next else {
            return WaveResult::Continue;
        };
        if handle_promotion_notify_reply(peering, reply, backoffs).await
            || !peering.has_pending_promotion_recovery()
        {
            return WaveResult::Done;
        }
    }
}

/// Runs on a promoted Lead Daemon until every post-promotion recovery gate is
/// satisfied, this Daemon is no longer Lead Daemon or is fenced, or `owner`
/// stops: retries `group.promotion.notify` with exponential backoff (ADR 0055).
///
/// # Cancel safety
///
/// Dropping the future stops further notification attempts; persisted progress
/// stays durable.
pub(super) async fn notify_promotion_until_reconciled(
    peering: Arc<Peering>,
    owner: TaskOwner,
    defer_initial_notify: bool,
) {
    if defer_initial_notify {
        tokio::select! {
            () = owner.token().cancelled() => return,
            () = peering.clock.sleep(peering.waits().peer_control_retry) => {}
        }
    }
    let mut backoffs: BTreeMap<String, (u32, tokio::time::Instant)> = BTreeMap::new();
    loop {
        match run_promotion_notify_wave(&peering, Some(owner.token()), None, &mut backoffs, true)
            .await
        {
            WaveResult::Done => return,
            WaveResult::Continue => {}
            WaveResult::RetryMembers => tokio::select! {
                () = owner.token().cancelled() => return,
                () = peering.clock.sleep(peering.waits().peer_control_retry) => {}
            },
            WaveResult::WaitUntil(next_retry) => {
                let until = next_retry
                    .unwrap_or_else(|| peering.clock.now() + peering.waits().peer_control_retry);
                let notified = peering.control_protection_notify.notified();
                tokio::select! {
                    () = owner.token().cancelled() => return,
                    () = peering.clock.sleep_until(until) => {}
                    () = notified => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::ReReportingGate;

    #[expect(
        clippy::doc_markdown,
        reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
    )]
    /// Covers: story:3-113, error:group_re_reporting
    #[test]
    fn re_reporting_gate_blocks_slices_until_every_expected_member_reports() {
        let expected: BTreeSet<String> = ["worker-a".to_owned(), "worker-b".to_owned()]
            .into_iter()
            .collect();
        let gate = ReReportingGate::expecting(expected, None);

        let err = gate.require_slices_allowed().unwrap_err();
        assert_eq!(err.code(), "group_re_reporting");

        assert!(!gate.mark_reported("worker-a"));
        let err = gate.require_slices_allowed().unwrap_err();
        assert_eq!(err.code(), "group_re_reporting");

        assert!(gate.mark_reported("worker-b"));
        assert!(gate.require_slices_allowed().is_ok());
    }
}
