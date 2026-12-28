//! Post-promotion recovery, promotion notifications, member re-reporting, and
//! returning former Lead Daemon fencing/demotion over the peer link (ADR 0055,
//! issue 246).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt as _};
use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::group::{
    BackupMemberWatermark, GROUP_LEAD_INFO, GROUP_MEMBER_RE_REPORT, GROUP_PROMOTION_NOTIFY,
    LEAD_EPOCH_STALE, LeadEpoch, NOT_IN_A_GROUP, PEER_PROTOCOL_VERSION, PeerLeadInfoParams,
    PeerLeadInfoResult, PeerMemberReReportParams, PeerMemberReReportResult,
    PeerPromotionNotifyParams, PeerPromotionNotifyResult, RetainedControlStateSnapshot,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::RunOwner;
use rustls::pki_types::CertificateDer;

use super::super::audit::peer_entry_from;
use super::super::{Asked, Peering, presented_name};
use crate::call_error::CallError;
use crate::group::backup::scan_volume_journaled_usage;
use crate::group::errors::{internal, store_failed};
use crate::group::leadership::ExchangeOutcome;
use crate::group::store::SwitchLeadOutcome;
use crate::group::{failure_line, result_line, stale, store};
use crate::sync::{AtomicBool, Ordering};
use crate::tasks::TaskOwner;

struct ReReportRetryGuard(Arc<AtomicBool>);

impl Drop for ReReportRetryGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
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

/// Runs on a promoted Lead Daemon (both VM and Kubernetes modes) until every
/// post-promotion recovery gate is satisfied, this Daemon is no longer Lead
/// Daemon or is fenced, or `owner` stops: retries `group.promotion.notify`
/// with exponential backoff to all pending previous/expected Group members so
/// partitioned peers switch to the promoted Lead Daemon and re-report
/// automatically (ADR 0055).
///
/// # Cancel safety
///
/// Dropping the future stops further notification attempts; recovery progress
/// already persisted stays durable.
pub(in super::super) async fn notify_promotion_until_reconciled(
    peering: Arc<Peering>,
    owner: TaskOwner,
) {
    let mut backoffs: BTreeMap<String, (u32, tokio::time::Instant)> = BTreeMap::new();
    loop {
        if owner.token().is_cancelled() || !peering.has_pending_promotion_recovery() {
            return;
        }
        let Ok(status) = peering.leadership.lock().status() else {
            return;
        };
        let lead_epoch = status.lead_epoch;
        let Ok(Some((kept, _))) = store::identity(&peering.store).await else {
            return;
        };
        if !kept.is_lead() {
            return;
        }
        let Ok(members) = store::members(&peering.store).await else {
            tokio::select! {
                () = owner.token().cancelled() => return,
                () = peering.clock.sleep(peering.waits().peer_control_retry) => continue,
            }
        };

        let target_names = pending_promotion_notify_targets(&peering);
        backoffs.retain(|name, _| target_names.contains(name));
        if target_names.is_empty() {
            return;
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
            if let Some(&(_, retry_after)) = backoffs.get(&member.name)
                && retry_after > now
            {
                next_retry = Some(match next_retry {
                    Some(current) => current.min(retry_after),
                    None => retry_after,
                });
                continue;
            }
            let params = PeerPromotionNotifyParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: peering.identity.product,
                product_version: peering.identity.product_version.clone(),
                lead_epoch,
                new_lead_name: kept.name.clone(),
                new_lead_address: kept.peer_address.clone(),
                backup_id: backup_id.clone(),
            };
            let p = Arc::clone(&peering);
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
                    sent_epoch: lead_epoch,
                    result,
                }
            });
        }

        if probes.is_empty() {
            let sleep_until = next_retry
                .unwrap_or_else(|| peering.clock.now() + peering.waits().peer_control_retry);
            let notified = peering.control_protection_notify.notified();
            tokio::select! {
                () = owner.token().cancelled() => return,
                () = peering.clock.sleep_until(sleep_until) => continue,
                () = notified => continue,
            }
        }

        while let Some(reply) = tokio::select! {
            () = owner.token().cancelled() => return,
            next = probes.next() => next,
        } {
            if handle_promotion_notify_reply(&peering, reply, &mut backoffs).await {
                return;
            }
            if !peering.has_pending_promotion_recovery() {
                return;
            }
        }
    }
}

impl Peering {
    /// Answers an incoming `group.promotion.notify` peer RPC from a newly
    /// promoted Lead Daemon: records the higher epoch, switches the lead
    /// pointer (dropping any former lead authority), and re-reports all
    /// retained state to the promoted Lead Daemon.
    pub(in super::super) async fn promotion_notify_request(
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
        let switch_outcome = {
            let _recovery_guard = self.promotion_recovery_write_lock.lock().await;
            let outcome = store::switch_lead(
                &self.store,
                params.new_lead_name.clone(),
                params.new_lead_address.clone(),
                params.lead_epoch,
            )
            .await
            .map_err(|error| store_failed(&error))?;
            if matches!(outcome, SwitchLeadOutcome::Switched { was_lead: true, .. }) {
                self.demote_leadership();
            }
            outcome
        };
        let (lead_epoch, was_lead) = match switch_outcome {
            SwitchLeadOutcome::NotInGroup => {
                return Err(CallError::new(&NOT_IN_A_GROUP, "Not in a group.", &()));
            }
            SwitchLeadOutcome::Stale(details) => {
                let mut epochs = self.epochs.lock().await;
                if details.highest_lead_epoch > epochs.highest() {
                    let _ = epochs.admit(details.highest_lead_epoch);
                }
                return Err(stale(&details));
            }
            SwitchLeadOutcome::Switched { epoch, was_lead } => {
                let mut epochs = self.epochs.lock().await;
                if epoch > epochs.highest() {
                    let _ = epochs.admit(epoch);
                }
                (epoch, was_lead)
            }
        };
        if was_lead {
            self.swap_to_member_tasks().await;
            if let Some(engine) = &self.services.engine
                && let Some(peering) = super::super::running(engine)
            {
                engine.ledger().set_authority(Some(Arc::new(
                    super::super::limits::GroupMemberLedger::new(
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
            tracing::warn!(%error, "re-report to promoted Lead Daemon failed; spawning background retry");
            self.spawn_re_report_retry();
        }
        Ok(PeerPromotionNotifyResult {
            protocol_version: settled,
            lead_epoch,
            member: self.name.clone(),
            accepted: true,
        })
    }

    /// Spawns a coalesced background retry loop calling `re_report_to_lead()`
    /// with exponential backoff until it succeeds or this member leaves its
    /// group / changes role (ADR 0055).
    fn spawn_re_report_retry(&self) {
        const MAX_BACKOFF_SHIFT: u32 = 7;

        let Some(peering) = self.self_peer.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        if self.re_report_retry_running.swap(true, Ordering::AcqRel) {
            return;
        }
        let guard = ReReportRetryGuard(Arc::clone(&self.re_report_retry_running));
        let task_future = |cancel: tokio_util::sync::CancellationToken| async move {
            let _guard = guard;
            let mut attempt = 0_u32;
            loop {
                attempt = attempt.saturating_add(1);
                let shift = attempt.saturating_sub(1).min(MAX_BACKOFF_SHIFT);
                let delay = peering
                    .waits()
                    .peer_control_retry
                    .saturating_mul(1_u32 << shift);
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = peering.clock.sleep(delay) => {}
                }
                if cancel.is_cancelled() {
                    return;
                }
                match store::identity(&peering.store).await {
                    Ok(Some((kept, _))) if !kept.is_lead() && !kept.lead_address.is_empty() => {}
                    Ok(_) => return,
                    Err(error) => {
                        tracing::debug!(%error, "group store unreadable during re-report retry");
                        continue;
                    }
                }
                match peering.re_report_to_lead().await {
                    Ok(_) => return,
                    Err(error) if error.code() == NOT_IN_A_GROUP.name => return,
                    Err(error) => {
                        tracing::debug!(
                            %error,
                            attempt,
                            "member re-report retry to promoted Lead Daemon failed; will retry"
                        );
                    }
                }
            }
        };

        if let Some(role_tasks) = self.role_tasks.lock().as_ref() {
            let cancel = role_tasks.child_token();
            role_tasks.spawn(task_future(cancel));
        } else if let Some(group_owner) = self.group_owner.get() {
            let cancel = group_owner.child_token();
            group_owner.spawn(task_future(cancel));
        } else if let Some(owner) = self.services.owner.as_ref() {
            let cancel = owner.child_token();
            owner.spawn(task_future(cancel));
        }
    }

    /// Re-reports this Group member's retained slices, charges, volume
    /// journaled Usage, uncovered Audit entries, cached read-mostly
    /// control-state snapshots, local Run index rows and write-backs to its
    /// current Lead Daemon (`group.member.re_report`, ADR 0055).
    async fn re_report_to_lead(&self) -> Result<PeerMemberReReportResult, CallError> {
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
            state.snapshots_with_epoch()
        };
        let run_index_rows = if let Some(index) = &self.services.run_index {
            index.rows().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let journaled_usage = if let Some(home) = self.services.home.clone() {
            let version = self.identity.product_version.clone();
            let now_ts = self.clock.timestamp().to_string();
            let readers = self
                .services
                .engine
                .as_ref()
                .and_then(crate::engine_context::EngineContext::runs_handle::<crate::runs::Runs>)
                .map(|r| r.limit_scope_readers())
                .unwrap_or_default();
            self.run_blocking(move || {
                scan_volume_journaled_usage(&home, &version, &now_ts, &readers)
            })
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
            writeback_only: false,
        };
        let reply: PeerMemberReReportResult = self
            .ask_lead(&kept, GROUP_MEMBER_RE_REPORT, &params)
            .await?;
        if reply.lead_epoch > lead_epoch {
            let _ = self.admit_epoch(reply.lead_epoch).await;
        }
        Ok(reply)
    }

    /// Answers an incoming `group.member.re_report` peer RPC on a promoted
    /// Lead Daemon.
    pub(in super::super) async fn member_re_report_request(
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

    #[expect(
        clippy::too_many_lines,
        reason = "applies a Group member's retained slices, charges, journaled Usage, Audit branch, control state, Run index, and write-backs in one re-report handler"
    )]
    async fn handle_member_re_report(
        &self,
        presented: &CertificateDer<'_>,
        settled: ProtocolVersion,
        params: PeerMemberReReportParams,
    ) -> Result<PeerMemberReReportResult, CallError> {
        let lead_epoch = self.admit_epoch(params.lead_epoch).await?;
        let _ = self.require_re_report_allowed(params.writeback_only)?;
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

        if let Some(index) = &self.services.run_index {
            for mut row in params.run_index_rows {
                row.owner = Some(RunOwner::GroupMember(member.as_str().to_owned()));
                index.write(row).await.map_err(|error| internal(&error))?;
            }
        }

        let mut accepted_writebacks = 0_u64;
        let mut max_wb_seq = 0_u64;
        if !params.writebacks.is_empty() {
            let engine = self.services.engine.as_ref().ok_or_else(|| {
                internal(&"no engine context wired for saved-identity writebacks")
            })?;
            let records: Vec<goodfetch_protocol::group::BackupSavedIdentity> = params
                .writebacks
                .iter()
                .map(|wb| goodfetch_protocol::group::BackupSavedIdentity {
                    name: wb.name.clone(),
                    sealed_record_base64: wb.sealed_record_base64.clone(),
                })
                .collect();
            engine
                .saved_identities()
                .restore_from_backup(&records)
                .await
                .map_err(|error| internal(&error))?;
            accepted_writebacks = u64::try_from(params.writebacks.len()).unwrap_or(0);
            max_wb_seq = params
                .writebacks
                .iter()
                .map(|wb| wb.sequence)
                .max()
                .unwrap_or(0);
        }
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

        // Rebuild read-mostly control-state stores from the newest version any
        // Group member cached ONLY while post-promotion recovery is pending
        // (ADR 0055).
        self.merge_re_report_control_state(
            member.as_str(),
            lead_epoch,
            params.control_state_snapshots,
            params.writeback_only,
        )
        .await?;

        let re_reporting_complete = if params.writeback_only {
            self.re_reporting.snapshot().0
        } else {
            self.notify_control_state();
            self.re_reporting.mark_reported(member.as_str())
        };
        self.persist_promotion_recovery().await;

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
    pub(in super::super) async fn transition_fenced_lead_to_member(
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
        let Ok(info) = self
            .ask_peer::<PeerLeadInfoResult>(
                &kept,
                peer_name,
                peer_address,
                GROUP_LEAD_INFO,
                &info_params,
            )
            .await
        else {
            // Peer did not answer `group.lead.info`; remain fenced (`lead_epoch_stale`)
            // until a replacement Lead Daemon is confirmed.
            return;
        };
        if info.lead_name.is_empty() || info.lead_name == self.name || info.lead_address.is_empty()
        {
            // No replacement Lead Daemon is known yet; stay fenced.
            return;
        }
        let (new_lead_name, new_lead_address) = (info.lead_name, info.lead_address);
        let target_epoch = info.lead_epoch.max(higher_epoch);
        let demoted = {
            let _recovery_guard = self.promotion_recovery_write_lock.lock().await;
            let result = store::demote_to_member(
                &self.store,
                Some(new_lead_name),
                Some(new_lead_address),
                Some(target_epoch),
            )
            .await;
            if let Ok(Some((_, _, true))) = &result {
                self.demote_leadership();
            }
            result
        };
        match demoted {
            Ok(Some((_, epoch, was_lead))) => {
                let mut epochs = self.epochs.lock().await;
                if epoch > epochs.highest() {
                    let _ = epochs.admit(epoch);
                }
                if !was_lead {
                    return;
                }
            }
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "could not demote fenced former Lead Daemon in group store");
                return;
            }
        }
        self.swap_to_member_tasks().await;
        if let Some(engine) = &self.services.engine
            && let Some(peering) = super::super::running(engine)
        {
            engine.ledger().set_authority(Some(Arc::new(
                super::super::limits::GroupMemberLedger::new(
                    peering,
                    tokio::runtime::Handle::current(),
                ),
            )));
        }
        if let Err(error) = self.re_report_to_lead().await {
            tracing::debug!(%error, "returning former Lead Daemon re-report deferred; spawning retry");
            self.spawn_re_report_retry();
        }
    }

    /// Resolves this Daemon's kept identity for an incoming
    /// `group.control_state.push` at `lead_epoch`. When this Daemon is a fenced
    /// former Lead Daemon (`kept.is_lead()` with `highest > bound`) receiving a
    /// higher-epoch push from a known Group member, transitions cleanly to
    /// follow the successor Lead Daemon before returning the refreshed identity
    /// (ADR 0055).
    pub(in super::super) async fn identity_for_control_state_push(
        &self,
        presented: &CertificateDer<'_>,
        lead_epoch: LeadEpoch,
    ) -> Result<crate::group::identity::KeptIdentity, CallError> {
        let Some((mut kept, highest_epoch, bound_epoch)) = store::identity_with_epochs(&self.store)
            .await
            .map_err(|error| store_failed(&error))?
        else {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidRequest,
                "this Daemon is no longer in a group",
            ));
        };
        if kept.is_lead()
            && highest_epoch > bound_epoch
            && presented_name(presented, &kept.lead_name).is_err()
            && let Ok(members) = store::members(&self.store).await
            && let Some(sender) = members
                .into_iter()
                .find(|member| presented_name(presented, &member.name).is_ok())
        {
            self.transition_fenced_lead_to_member(&sender.name, &sender.peer_address, lead_epoch)
                .await;
            if let Some((refreshed, _)) = store::identity(&self.store)
                .await
                .map_err(|error| store_failed(&error))?
            {
                kept = refreshed;
            }
        }
        Ok(kept)
    }

    async fn merge_re_report_control_state(
        &self,
        member: &str,
        lead_epoch: LeadEpoch,
        snapshots: Vec<RetainedControlStateSnapshot>,
        writeback_only: bool,
    ) -> Result<(), CallError> {
        if writeback_only {
            return Ok(());
        }
        let mut state = self.control_state.lock().await;
        if self.control_protection.lock().is_reconciled() {
            return Ok(());
        }
        for item in &snapshots {
            if item.lead_epoch >= lead_epoch {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "re-reported control-state snapshot for `{}` claims lead epoch {} >= current lead epoch {}",
                        item.snapshot.store,
                        item.lead_epoch.get(),
                        lead_epoch.get(),
                    ),
                ));
            }
        }
        if !snapshots.is_empty() {
            let tagged = snapshots
                .into_iter()
                .map(|item| (item.lead_epoch, item.snapshot))
                .collect();
            self.apply_epoch_snapshots_locked(&mut state, tagged, false)
                .await?;
        }

        let will_complete_recovery = self
            .control_protection
            .lock()
            .would_complete_recovery(member);
        if will_complete_recovery {
            store::promote_replicated_stores_to_epoch(&self.store, lead_epoch)
                .await
                .map_err(|error| store_failed(&error))?;
            state.promote_to_epoch(lead_epoch);
        }

        let became_reconciled = {
            let mut protection = self.control_protection.lock();
            let was_reconciled = protection.is_reconciled();
            let now_reconciled = protection.record_recovery_member(member);
            let became = now_reconciled && !was_reconciled;
            if became {
                protection.reset_durable_to_local(&state.versions());
            }
            became
        };
        drop(state);

        if became_reconciled {
            self.notify_control_state();
            self.control_protection_notify.notify_waiters();
        }
        Ok(())
    }

    /// Persists updated `promotion_recovery` progress to `group-store.sqlite`,
    /// clearing the row once control-state recovery, previous-membership epoch
    /// recording, and Slice re-reporting have all completed.
    pub(in super::super) async fn persist_promotion_recovery(&self) {
        let _write_guard = self.promotion_recovery_write_lock.lock().await;
        if self.leadership.lock().status().is_err() {
            return;
        }
        let updated = {
            let mut slot = self.promotion_recovery.lock();
            let Some(recovery) = slot.as_mut() else {
                return;
            };
            match self.control_protection.lock().recovery_progress() {
                Some((previous_members, recovered_from)) => {
                    recovery.previous_members = previous_members;
                    recovery.recovered_from = recovered_from;
                }
                None => {
                    if !recovery.is_control_recovered() {
                        recovery.recovered_from = recovery.previous_members.clone();
                    }
                }
            }
            let leadership_recorded = self.leadership.lock().previous_recorded();
            for member in leadership_recorded {
                if recovery.previous_members.contains(&member) {
                    recovery.previous_recorded.insert(member);
                }
            }
            let (expected, reported) = self.re_reporting.state_sets();
            recovery.expected_re_report = expected;
            recovery.reported_re_report = reported;

            let all_done = self.control_protection.lock().is_reconciled()
                && !self.needs_previous_majority()
                && !self.re_reporting.has_pending();
            if all_done {
                *slot = None;
                None
            } else {
                Some(recovery.clone())
            }
        };
        match updated {
            Some(recovery) => {
                if let Err(error) = store::save_promotion_recovery(&self.store, recovery).await {
                    tracing::warn!(%error, "could not persist promotion recovery progress");
                }
            }
            None => {
                if let Err(error) = store::clear_promotion_recovery(&self.store).await {
                    tracing::warn!(%error, "could not clear completed promotion recovery row");
                }
            }
        }
    }
}
