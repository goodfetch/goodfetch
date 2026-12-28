//! Group backups, backup announcement, write-back retention, and re-reporting
//! gate tracking over the peer link (ADR 0055, issue 246).

mod recovery;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::group::{
    BackupAuditHead, BackupAuthority, GROUP_BACKUP_ANNOUNCED, GROUP_BACKUP_DESTINATION,
    GROUP_BACKUP_INTERVAL, GROUP_BACKUP_VERSION, GROUP_MEMBER_RE_REPORT, GroupBackupDocument,
    GroupBackupTaken, LeadEpoch, NOT_IN_A_GROUP, PEER_PROTOCOL_VERSION, PeerBackupAnnouncedParams,
    PeerBackupAnnouncedResult, PeerLeadInfoParams, PeerLeadInfoResult, PeerMemberReReportParams,
    PeerMemberReReportResult, SavedIdentityWritebackReport,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use rustls::pki_types::CertificateDer;

use super::{Asked, Peering, presented_name};
use crate::call_error::CallError;
use crate::group::backup::{
    resolve_shared_kek, serialize_backup, wrap_ca_key, write_backup_location,
};
use crate::group::errors::{group_re_reporting, internal, store_failed};
use crate::group::{failure_line, result_line, store};
use crate::settings::get_or_default;
use crate::sync::Mutex;
use crate::tasks::TaskOwner;
pub(super) use recovery::notify_promotion_until_reconciled;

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
