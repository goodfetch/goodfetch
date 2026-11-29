//! Group backups, Lead Daemon promotion, demotion, member re-reporting, and
//! returning former Lead Daemon fencing/demotion over the peer link (ADR 0055,
//! issue 246).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_protocol::audit::{Actor, GROUP_LEAD_PROMOTED};
use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::group::{
    BackupAuditHead, BackupAuthority, BackupMemberWatermark, GROUP_BACKUP_ANNOUNCED,
    GROUP_BACKUP_DESTINATION, GROUP_BACKUP_INTERVAL, GROUP_BACKUP_VERSION, GROUP_LEAD_INFO,
    GROUP_MEMBER_RE_REPORT, GROUP_PROMOTION_NOTIFY, GroupBackupDocument, GroupBackupTaken,
    GroupDemoteParams, GroupDemoted, GroupPromoteParams, GroupPromoted, LeadEpoch, NOT_IN_A_GROUP,
    PEER_PROTOCOL_VERSION, PeerBackupAnnouncedParams, PeerBackupAnnouncedResult,
    PeerLeadInfoParams, PeerLeadInfoResult, PeerMemberReReportParams, PeerMemberReReportResult,
    PeerPromotionNotifyParams, PeerPromotionNotifyResult,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::RunOwner;
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivatePkcs8KeyDer};
use serde_json::json;

use super::audit::peer_entry_from;
use super::{Asked, Peering, ask_lead, ask_peer, presented_name, start_with_mode};
use crate::audit::Origin;
use crate::call_error::CallError;
use crate::engine_context::EngineContext;
use crate::group::authority::KeptAuthority;
use crate::group::backup::{
    read_backup_location, resolve_shared_kek, scan_volume_journaled_usage, serialize_backup,
    unwrap_ca_key, wrap_ca_key, write_backup_location,
};
use crate::group::errors::{former_lead_running, group_re_reporting, internal, store_failed};
use crate::group::leadership::OPERATOR_CONFIRM_WARNING;
use crate::group::{failure_line, result_line, store};
use crate::product::Identity;
use crate::settings::get_or_default;
use crate::sync::Mutex;
use crate::tasks::TaskOwner;
use crate::transport::listen_peer;
use crate::user_store::UserStore;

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
    /// Creates a gate expecting re-reports from every member in `expected`.
    pub(super) fn expecting(expected: BTreeSet<String>) -> Self {
        Self {
            inner: Mutex::new(ReReportingState {
                expected,
                reported: BTreeSet::new(),
            }),
        }
    }

    /// Marks `member` as having re-reported; returns `true` when every
    /// expected member has now re-reported.
    pub(super) fn mark_reported(&self, member: &str) -> bool {
        let mut state = self.inner.lock();
        state.reported.insert(member.to_owned());
        state.expected.is_subset(&state.reported)
    }

    /// Returns `Ok(())` when Slice grants are allowed, or `Err(group_re_reporting)`
    /// naming the members that have not yet re-reported.
    pub(super) fn require_slices_allowed(&self) -> Result<(), CallError> {
        let state = self.inner.lock();
        let pending: Vec<String> = state
            .expected
            .difference(&state.reported)
            .cloned()
            .collect();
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
        if peering.require_confirmed_lead().is_err() {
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
            return Duration::from_secs(15 * 60);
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
    /// covering Group backup is announced (ADR 0055).
    #[cfg(test)]
    pub(in crate::group) async fn retain_saved_identity_writeback(
        &self,
        name: String,
        sealed_record_base64: String,
    ) -> Result<u64, CallError> {
        store::record_retained_writeback(&self.store, name, sealed_record_base64)
            .await
            .map_err(|error| store_failed(&error))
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
    pub(in crate::group) async fn take_group_backup(
        &self,
        destination: Option<String>,
    ) -> Result<GroupBackupTaken, CallError> {
        let lead_epoch = self.require_confirmed_lead()?;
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
        self.sync_settings_from_disk().await;
        self.sync_usage_limits().await;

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
            Default::default()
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
        let nonce = u64::try_from(millis).unwrap_or(0) ^ lead_epoch.get();
        let backup_id = format!("e{}-{millis}", lead_epoch.get());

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
            saved_identities: Vec::new(),
            pending_erasures: store_snap.pending_erasures,
            member_watermarks,
        };

        let bytes = serialize_backup(&doc).map_err(|error| internal(&error))?;
        let blocking = engine.owner().blocking_threads();
        let (location, size, sha256) = write_backup_location(
            &destination,
            &backup_id,
            bytes,
            nonce,
            engine,
            resolved,
            self.clock,
            blocking,
        )
        .await?;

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
            if let Err(error) = ask_peer::<PeerBackupAnnouncedResult>(
                &kept,
                &member.name,
                &member.peer_address,
                self.clock,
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

    /// Answers an incoming `group.promotion.notify` peer RPC from a newly
    /// promoted Lead Daemon: records the higher epoch, switches the lead
    /// pointer (dropping any former lead authority), and re-reports all
    /// retained state to the promoted Lead Daemon.
    pub(super) async fn promotion_notify_request(
        &self,
        presented: &CertificateDer<'_>,
        request: Asked<PeerPromotionNotifyParams>,
    ) -> Vec<u8> {
        match self
            .handle_promotion_notify(presented, request.settled, request.params)
            .await
        {
            Ok(reply) => result_line(&request.id, &reply),
            Err(error) => failure_line(Some(request.id), &error),
        }
    }

    async fn handle_promotion_notify(
        &self,
        presented: &CertificateDer<'_>,
        settled: ProtocolVersion,
        params: PeerPromotionNotifyParams,
    ) -> Result<PeerPromotionNotifyResult, CallError> {
        let _ = presented_name(presented, &params.new_lead_name)?;
        let lead_epoch = self.admit_epoch(params.lead_epoch).await?;
        let was_lead = store::identity(&self.store)
            .await
            .map_err(|error| store_failed(&error))?
            .is_some_and(|(kept, _)| kept.is_lead());
        let _ = store::switch_lead(
            &self.store,
            params.new_lead_name.clone(),
            params.new_lead_address.clone(),
            lead_epoch,
        )
        .await
        .map_err(|error| store_failed(&error))?;
        if was_lead {
            self.leadership.lock().demote();
            if let Some(engine) = &self.services.engine
                && let Some(peering) = super::running(engine)
            {
                engine.ledger().set_authority(Some(Arc::new(
                    super::limits::GroupMemberLedger::new(
                        peering,
                        tokio::runtime::Handle::current(),
                    ),
                )));
            }
        }
        // Immediately re-report retained slices, charges, journaled Usage,
        // uncovered Audit events, cached control-state snapshots and Run index
        // rows to the promoted Lead Daemon.
        if let Err(error) = self.re_report_to_lead().await {
            tracing::warn!(%error, "re-report to promoted Lead Daemon failed; will retry on next contact");
        }
        Ok(PeerPromotionNotifyResult {
            protocol_version: settled,
            lead_epoch,
            member: self.name.clone(),
            accepted: true,
        })
    }

    /// Re-reports this Group member's retained slices, charges, volume
    /// journaled Usage, uncovered Audit entries, cached read-mostly
    /// control-state snapshots, local Run index rows and write-backs to its
    /// current Lead Daemon (`group.member.re_report`, ADR 0055).
    pub(super) async fn re_report_to_lead(&self) -> Result<PeerMemberReReportResult, CallError> {
        let Some((kept, lead_epoch)) = store::identity(&self.store)
            .await
            .map_err(|error| store_failed(&error))?
        else {
            return Err(CallError::new(&NOT_IN_A_GROUP, "Not in a group.", &()));
        };
        if kept.is_lead() || kept.lead_address.is_empty() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidRequest,
                "cannot re-report without a replacement Lead Daemon",
            ));
        }
        let retained = store::load_retained_state(&self.store)
            .await
            .map_err(|error| store_failed(&error))?;
        let audit_entries = if let Some(audit) = self.services.audit.clone() {
            let after = retained.covered_audit_sequence;
            self.run_blocking(move || audit.entries_after(after))
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|entry| !crate::audit::is_local_maintenance_kind(&entry.kind))
                .map(peer_entry_from)
                .collect()
        } else {
            Vec::new()
        };
        let control_state_snapshots = {
            let state = self.control_state.lock().await;
            state.snapshots_newer_than(&BTreeMap::new())
        };
        let run_index_rows = if let Some(index) = &self.services.run_index {
            index.rows().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let journaled_usage = if let Some(home) = self.services.home.clone() {
            let version = self.identity.product_version.clone();
            let now_ts = self.clock.timestamp().to_string();
            self.run_blocking(move || scan_volume_journaled_usage(&home, &version, &now_ts))
                .await
        } else {
            Vec::new()
        };

        let params = PeerMemberReReportParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: self.identity.product,
            product_version: self.identity.product_version.clone(),
            lead_epoch,
            member: kept.name.clone(),
            slices: retained.slices,
            charges: retained.charges,
            journaled_usage,
            audit_entries,
            control_state_snapshots,
            run_index_rows,
            writebacks: retained.writebacks,
        };
        let reply: PeerMemberReReportResult =
            ask_lead(&kept, self.clock, GROUP_MEMBER_RE_REPORT, &params).await?;
        if reply.lead_epoch > lead_epoch {
            let _ = self.admit_epoch(reply.lead_epoch).await;
        }
        Ok(reply)
    }

    /// Answers an incoming `group.member.re_report` peer RPC on a promoted
    /// Lead Daemon.
    pub(super) async fn member_re_report_request(
        &self,
        presented: &CertificateDer<'_>,
        request: Asked<PeerMemberReReportParams>,
    ) -> Vec<u8> {
        match self
            .handle_member_re_report(presented, request.settled, request.params)
            .await
        {
            Ok(reply) => result_line(&request.id, &reply),
            Err(error) => failure_line(Some(request.id), &error),
        }
    }

    async fn handle_member_re_report(
        &self,
        presented: &CertificateDer<'_>,
        settled: ProtocolVersion,
        params: PeerMemberReReportParams,
    ) -> Result<PeerMemberReReportResult, CallError> {
        let lead_epoch = self.admit_epoch(params.lead_epoch).await?;
        let member = presented_name(presented, &params.member)?;
        // Recording a member's re-report at our lead_epoch also proves it has
        // durably recorded our lead epoch!
        let _ = self.record_peer_exchange(member.as_str(), lead_epoch);

        let mut accepted_slices = 0_u64;
        let mut accepted_charges = 0_u64;
        let mut accepted_journaled_usage = 0_u64;
        let mut max_ledger_seq = 0_u64;

        if let Some(ledger) = self.services.ledger.clone() {
            let slices = params.slices;
            let charges = params.charges;
            let journaled = params.journaled_usage;
            for s in &slices {
                max_ledger_seq = max_ledger_seq.max(s.sequence);
            }
            for c in &charges {
                max_ledger_seq = max_ledger_seq.max(c.sequence);
            }
            let (s_cnt, c_cnt, j_cnt) = self
                .run_blocking(move || {
                    let mut s_cnt = 0_u64;
                    for s in &slices {
                        if ledger.apply_retained_slice(&s.slice)? {
                            s_cnt += 1;
                        }
                    }
                    let mut c_cnt = 0_u64;
                    for c in &charges {
                        if ledger.apply_retained_charge(c.slice_id, c.charged)? {
                            c_cnt += 1;
                        }
                    }
                    let j_cnt = ledger.report_journaled_usage(&journaled)?;
                    Ok::<_, crate::ledger::LedgerError>((s_cnt, c_cnt, j_cnt))
                })
                .await
                .map_err(|error| internal(&error))?;
            accepted_slices = s_cnt;
            accepted_charges = c_cnt;
            accepted_journaled_usage = j_cnt;
        }

        let mut accepted_audit_entries = 0_u64;
        let mut max_audit_seq = 0_u64;
        if let Some(audit) = self.services.audit.as_ref() {
            for entry in params.audit_entries {
                if crate::audit::is_local_maintenance_kind(&entry.kind) {
                    continue;
                }
                max_audit_seq = max_audit_seq.max(entry.member_sequence);
                match audit
                    .record_from_member(member.as_str().to_owned(), entry)
                    .await
                    .map_err(|error| internal(&error))?
                {
                    crate::audit::MemberAppendOutcome::Appended { .. } => {
                        accepted_audit_entries += 1;
                    }
                    crate::audit::MemberAppendOutcome::Duplicate { .. } => {}
                }
            }
        }

        // Rebuild read-mostly control-state stores from the newest version any
        // Group member cached (ADR 0055).
        if !params.control_state_snapshots.is_empty() {
            let _ = self.apply_snapshots(params.control_state_snapshots).await?;
            self.notify_control_state();
        }

        if let Some(index) = &self.services.run_index {
            for mut row in params.run_index_rows {
                row.owner = Some(RunOwner::GroupMember(member.as_str().to_owned()));
                index.write(row).await.map_err(|error| internal(&error))?;
            }
        }

        let accepted_writebacks = u64::try_from(params.writebacks.len()).unwrap_or(0);
        let max_wb_seq = params
            .writebacks
            .iter()
            .map(|wb| wb.sequence)
            .max()
            .unwrap_or(0);
        let _ = store::advance_member_watermark(
            &self.store,
            member.as_str().to_owned(),
            BackupMemberWatermark {
                audit_sequence: max_audit_seq,
                ledger_sequence: max_ledger_seq,
                writeback_sequence: max_wb_seq,
            },
        )
        .await;

        let re_reporting_complete = self.re_reporting.mark_reported(member.as_str());

        Ok(PeerMemberReReportResult {
            protocol_version: settled,
            lead_epoch,
            accepted_slices,
            accepted_charges,
            accepted_journaled_usage,
            accepted_audit_entries,
            accepted_writebacks,
            re_reporting_complete,
        })
    }

    /// Transitions a fenced former Lead Daemon into an ordinary Group member
    /// once it learns of `higher_epoch` from `peer_name` at `peer_address`
    /// (ADR 0055): queries `group.lead.info` on that peer to learn the
    /// replacement Lead Daemon, drops its local authority, rewires its ledger
    /// authority to the new Lead Daemon, and re-reports its local runs and
    /// volume journaled Usage.
    pub(super) async fn transition_fenced_lead_to_member(
        &self,
        peer_name: &str,
        peer_address: &str,
        higher_epoch: LeadEpoch,
    ) {
        let Ok(Some((kept, _))) = store::identity(&self.store).await else {
            return;
        };
        if !kept.is_lead() {
            return;
        }
        let info_params = PeerLeadInfoParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: self.identity.product,
            product_version: self.identity.product_version.clone(),
            lead_epoch: higher_epoch,
        };
        let (new_lead_name, new_lead_address) = match ask_peer::<PeerLeadInfoResult>(
            &kept,
            peer_name,
            peer_address,
            self.clock,
            GROUP_LEAD_INFO,
            &info_params,
        )
        .await
        {
            Ok(info) if !info.lead_name.is_empty() && info.lead_name != self.name => {
                (info.lead_name, info.lead_address)
            }
            _ => (peer_name.to_owned(), peer_address.to_owned()),
        };
        if let Err(error) =
            store::switch_lead(&self.store, new_lead_name, new_lead_address, higher_epoch).await
        {
            tracing::warn!(%error, "could not demote fenced former Lead Daemon in group store");
            return;
        }
        self.leadership.lock().demote();
        if let Some(engine) = &self.services.engine
            && let Some(peering) = super::running(engine)
        {
            engine
                .ledger()
                .set_authority(Some(Arc::new(super::limits::GroupMemberLedger::new(
                    peering,
                    tokio::runtime::Handle::current(),
                ))));
        }
        if let Err(error) = self.re_report_to_lead().await {
            tracing::debug!(%error, "returning former Lead Daemon re-report deferred");
        }
    }
}

/// Promotes this Group member to Lead Daemon from a Group backup (ADR 0055).
pub(in crate::group) async fn promote_from_backup(
    engine: &EngineContext,
    identity: Identity,
    store: UserStore,
    params: GroupPromoteParams,
) -> Result<GroupPromoted, CallError> {
    if !params.former_lead_stopped {
        return Err(former_lead_running(
            "Promotion requires confirming that the former Lead Daemon is stopped (`--former-lead-stopped`).",
        ));
    }
    let Some((kept, current_epoch)) = store::identity(&store)
        .await
        .map_err(|error| store_failed(&error))?
    else {
        return Err(CallError::new(
            &NOT_IN_A_GROUP,
            "This Daemon belongs to no Daemon group; only a Group member can be promoted from a Group backup.",
            &(),
        ));
    };

    let settings_snapshot = engine.settings().snapshot().await;
    let resolved = settings_snapshot
        .resolved()
        .map_err(|error| internal(&error))?;
    let clock = engine.clock();
    let blocking = engine.owner().blocking_threads();

    // Read & validate the backup format version (ADR 0066).
    let backup =
        read_backup_location(&params.from_backup, engine, resolved, clock, blocking).await?;
    if backup.product != identity.product {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "Group backup belongs to Product `{:?}`, not `{:?}`.",
                backup.product, identity.product
            ),
        ));
    }
    if !backup.members.iter().any(|m| m.name == kept.name) {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "This Group member `{}` is not listed in Group backup `{}`.",
                kept.name, backup.backup_id
            ),
        ));
    }

    // Probe the former Lead Daemon if it is another member: refuse promotion
    // if it still answers as an active Lead Daemon!
    if backup.lead_name != kept.name
        && let Some(former) = backup.members.iter().find(|m| m.name == backup.lead_name)
    {
        let probe = PeerLeadInfoParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: identity.product,
            product_version: identity.product_version.clone(),
            lead_epoch: current_epoch.max(backup.lead_epoch),
        };
        if let Ok(reply) = ask_peer::<PeerLeadInfoResult>(
            &kept,
            &former.name,
            &former.peer_address,
            clock,
            GROUP_LEAD_INFO,
            &probe,
        )
        .await
            && reply.is_lead
        {
            return Err(former_lead_running(format!(
                "Former Lead Daemon `{}` at `{}` is still running as Lead Daemon: stop it or run `group demote` on it first.",
                former.name, former.peer_address
            )));
        }
    }

    // Unwrap the group's CA private key using the shared Secret provider's KEK.
    let (_, kek) =
        resolve_shared_kek(engine, resolved, Some(&backup.authority.key_reference)).await?;
    let wrapped_ca = BASE64
        .decode(backup.authority.wrapped_key.as_bytes())
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("Group backup CA wrapped_key is invalid base64: {error}"),
            )
        })?;
    let ca_key_der = unwrap_ca_key(&backup.authority.name, &wrapped_ca, &kek).map_err(|_| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            "Could not unwrap the Group backup's CA key with the shared Secret provider's key-encryption key.",
        )
    })?;
    let ca_cert_der = BASE64
        .decode(backup.authority.certificate.as_bytes())
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("Group backup CA certificate is invalid base64: {error}"),
            )
        })?;
    let revocations_der = BASE64
        .decode(backup.revocations.as_bytes())
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("Group backup revocations is invalid base64: {error}"),
            )
        })?;

    let new_epoch = LeadEpoch::new(current_epoch.max(backup.lead_epoch).get() + 1);
    let authority = KeptAuthority {
        name: backup.authority.name.clone(),
        key: PrivatePkcs8KeyDer::from(ca_key_der.to_vec()),
        certificate: CertificateDer::from(ca_cert_der),
        lists_issued: backup.authority.lists_issued,
    };

    // Restore Usage ledger, Run index, Audit log + promotion record, and group store.
    let ledger = engine.ledger().clone();
    let usage_snapshot = backup.usage_ledger.clone();
    engine
        .owner()
        .blocking(move || ledger.restore_from_backup(&usage_snapshot))
        .await
        .map_err(|error| internal(&error))?;

    for row in &backup.run_index {
        engine
            .run_index()
            .write(row.clone())
            .await
            .map_err(|error| internal(&error))?;
    }

    let audit_member_progress: BTreeMap<String, u64> = backup
        .member_watermarks
        .iter()
        .map(|(m, wm)| (m.clone(), wm.audit_sequence))
        .collect();
    engine
        .audit()
        .restore_from_backup(backup.audit_entries.clone(), audit_member_progress)
        .await
        .map_err(|error| internal(&error))?;
    let promotion_details = json!({
        "backup_id": backup.backup_id,
        "previous_lead": backup.lead_name,
        "new_lead": kept.name,
        "lead_epoch": new_epoch.get(),
        "backup_created_at": jiff::Timestamp::try_from(backup.created_at)
            .map(|t| t.to_string())
            .unwrap_or_default(),
        "backup_audit_head_sequence": backup.audit_head.as_ref().map(|h| h.sequence),
        "backup_audit_head_hash": backup.audit_head.as_ref().map(|h| h.hash.clone()),
        "backup_audit_head_time": backup.audit_head.as_ref().and_then(|h| {
            jiff::Timestamp::try_from(h.time).ok().map(|t| t.to_string())
        }),
    });
    engine
        .audit()
        .record(
            &Origin {
                actor: Actor::Engine,
                surface: None,
                layer: None,
                run_id: None,
            },
            &GROUP_LEAD_PROMOTED,
            promotion_details,
            clock.timestamp(),
        )
        .await
        .map_err(|error| internal(&error))?;

    let new_identity = store::restore_from_promotion(
        &store,
        store::PromotionRestore {
            authority,
            new_epoch,
            revocations: CertificateRevocationListDer::from(revocations_der),
            members: backup.members.clone(),
            certificates: backup.certificates.clone(),
            replicated_stores: backup.replicated_stores.clone(),
            pending_erasures: backup.pending_erasures.clone(),
        },
    )
    .await
    .map_err(|error| store_failed(&error))?;

    // Stop the old member peer listener and restart as promoted Lead Daemon.
    super::stop(engine).await;
    let listener = listen_peer(&new_identity.peer_address)
        .await
        .map_err(|error| internal(&error))?;
    let previous_members: Vec<String> = backup.members.iter().map(|m| m.name.clone()).collect();
    let expected_re_report: BTreeSet<String> = backup
        .members
        .iter()
        .filter(|m| m.name != new_identity.name && m.name != backup.lead_name)
        .map(|m| m.name.clone())
        .collect();

    start_with_mode(
        engine,
        identity.clone(),
        store.clone(),
        listener,
        &new_identity,
        new_epoch,
        previous_members,
        true,
        expected_re_report,
    )
    .await
    .map_err(|error| internal(&error))?;
    engine.settings().refresh().await;

    let peering = super::running(engine)
        .ok_or_else(|| internal(&"promoted Lead Daemon peer listener did not start"))?;

    // Apply this newly promoted member's own retained state & local volume
    // journaled Usage before notifying peers!
    if let Ok(own_retained) = store::load_retained_state(&store).await {
        let ledger = engine.ledger().clone();
        let home = engine.home().clone();
        let version = identity.product_version.clone();
        let now_ts = clock.timestamp().to_string();
        let _ = engine
            .owner()
            .blocking(move || {
                for s in &own_retained.slices {
                    let _ = ledger.apply_retained_slice(&s.slice);
                }
                for c in &own_retained.charges {
                    let _ = ledger.apply_retained_charge(c.slice_id, c.charged);
                }
                let local_usage = scan_volume_journaled_usage(&home, &version, &now_ts);
                let _ = ledger.report_journaled_usage(&local_usage);
            })
            .await;
    }

    // Notify every other non-former-lead Group member so it records `new_epoch`,
    // switches to this promoted Lead Daemon, and immediately re-reports!
    let notify_params = PeerPromotionNotifyParams {
        protocol_version: PEER_PROTOCOL_VERSION,
        product: identity.product,
        product_version: identity.product_version.clone(),
        lead_epoch: new_epoch,
        new_lead_name: new_identity.name.clone(),
        new_lead_address: new_identity.peer_address.clone(),
        backup_id: backup.backup_id.clone(),
    };
    for member in &backup.members {
        if member.name == new_identity.name || member.name == backup.lead_name {
            continue;
        }
        match ask_peer::<PeerPromotionNotifyResult>(
            &new_identity,
            &member.name,
            &member.peer_address,
            clock,
            GROUP_PROMOTION_NOTIFY,
            &notify_params,
        )
        .await
        {
            Ok(reply) => {
                let _ = peering.record_peer_exchange(&member.name, reply.lead_epoch);
            }
            Err(error) => {
                tracing::debug!(
                    peer = %member.name,
                    %error,
                    "Group member unreachable during promotion notify; will re-report when reachable"
                );
            }
        }
    }

    // Hand-confirm if requested and still unconfirmed (e.g. majority unreachable),
    // keeping the previous-membership majority guard active for membership changes!
    if params.confirm && peering.is_unconfirmed() {
        let _ = peering.confirm_by_operator()?;
    }

    let status = peering.lead_status()?;
    let (re_reporting_complete, re_reported_members) = peering.re_reporting.snapshot();
    Ok(GroupPromoted {
        name: new_identity.name,
        lead_epoch: status.lead_epoch,
        backup_id: backup.backup_id,
        confirmed: status.confirmed,
        confirmed_by_operator: status.confirmed_by_operator,
        re_reporting_complete,
        re_reported_members,
        warning: status
            .confirmed_by_operator
            .then(|| OPERATOR_CONFIRM_WARNING.to_owned()),
    })
}

/// Demotes a reachable Lead Daemon into an ordinary Group member (`group
/// demote`, ADR 0055).
pub(in crate::group) async fn demote_lead(
    engine: &EngineContext,
    identity: Identity,
    store: UserStore,
    params: GroupDemoteParams,
) -> Result<GroupDemoted, CallError> {
    if let Some(peering) = super::running(engine) {
        peering.leadership.lock().demote();
    }
    let Some((demoted_identity, final_epoch, was_lead)) = store::demote_to_member(
        &store,
        params.new_lead_name,
        params.new_lead_address,
        params.lead_epoch,
    )
    .await
    .map_err(|error| store_failed(&error))?
    else {
        return Err(CallError::new(
            &NOT_IN_A_GROUP,
            "This Daemon belongs to no Daemon group.",
            &(),
        ));
    };

    // Restart peer listener as an ordinary Group member (stops lead tasks &
    // installs GroupMemberLedger authority).
    super::stop(engine).await;
    let listener = listen_peer(&demoted_identity.peer_address)
        .await
        .map_err(|error| internal(&error))?;
    super::start(
        engine,
        identity,
        store,
        listener,
        &demoted_identity,
        final_epoch,
        Vec::new(),
    )
    .await
    .map_err(|error| internal(&error))?;
    engine.settings().refresh().await;

    Ok(GroupDemoted {
        name: demoted_identity.name,
        lead_epoch: final_epoch,
        was_lead,
    })
}
