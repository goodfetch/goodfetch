//! Daemon group Audit log feed over the peer link (ADR 0055, issue 671):
//! Group members send their locally recorded Audit log entries to the Lead
//! Daemon over mutual TLS (`group.audit.append`), and the Lead Daemon appends
//! each entry through `audit`'s single writer, one transaction per entry
//! (ADR 0140's E2), tagged with the sending Group member's name and
//! deduplicated by `(member, member_sequence)`.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::audit::AuditEntry;
use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::group::{
    GROUP_AUDIT_APPEND, PEER_PROTOCOL_VERSION, PeerAuditAppendParams, PeerAuditAppendResult,
    PeerAuditEntry,
};
use rustls::pki_types::CertificateDer;
use tokio::sync::broadcast::error::RecvError;

use super::{Asked, Peering, ask_lead, presented_name};
use crate::audit::MemberAppendOutcome;
use crate::call_error::CallError;
use crate::group::errors::internal;
use crate::group::{failure_line, result_line, store};
use crate::tasks::TaskOwner;

/// How long the live Audit log feeder waits before retrying a failed send.
const FEED_RETRY: Duration = Duration::from_millis(250);

/// Maximum number of entries sent in a single `group.audit.append` request so
/// catch-up replays after restarts stay well below the peer-link line limit.
const FEED_BATCH_SIZE: usize = 64;

/// Converts a member's local [`AuditEntry`] into the wire [`PeerAuditEntry`]
/// sent to the Lead Daemon, preserving its local sequence for deduplication.
pub(crate) fn peer_entry_from(entry: AuditEntry) -> PeerAuditEntry {
    PeerAuditEntry {
        member_sequence: entry.sequence,
        time: entry.time,
        kind: entry.kind,
        actor: entry.actor,
        surface: entry.surface,
        layer: entry.layer,
        run_id: entry.run_id,
        details: entry.details,
        chained: entry.chained,
    }
}

/// Streams local Audit log entries on a non-lead Group member to its Lead
/// Daemon until `owner` stops or the Daemon leaves its group.
///
/// # Cancel safety
///
/// Dropping the future stops sending further entries; every completed send is
/// idempotent on `(member, member_sequence)`.
pub(super) async fn feed_audit_log(peering: Arc<Peering>, owner: TaskOwner) {
    let Some(audit) = peering.services.audit.clone() else {
        return;
    };
    let mut appends = audit.subscribe_appends();
    let mut acked: u64 = 0;

    // Drain any entries already recorded before the feeder subscribed.
    let initial = {
        let audit = audit.clone();
        owner.blocking(move || audit.entries_after(0)).await
    };
    if let Ok(existing) = initial
        && !existing.is_empty()
    {
        let batch: Vec<PeerAuditEntry> = existing.into_iter().map(peer_entry_from).collect();
        for chunk in batch.chunks(FEED_BATCH_SIZE) {
            if let Some(highest) = peering.send_audit_with_retry(&owner, chunk.to_vec()).await {
                acked = acked.max(highest);
            } else {
                return;
            }
        }
    }

    loop {
        let received = tokio::select! {
            () = owner.token().cancelled() => return,
            received = appends.recv() => received,
        };
        let batch = match received {
            Ok(entry) => {
                if entry.sequence <= acked {
                    continue;
                }
                vec![peer_entry_from(entry)]
            }
            Err(RecvError::Lagged(_)) => {
                let audit = audit.clone();
                let after = acked;
                match owner.blocking(move || audit.entries_after(after)).await {
                    Ok(entries) if !entries.is_empty() => {
                        entries.into_iter().map(peer_entry_from).collect()
                    }
                    _ => continue,
                }
            }
            Err(RecvError::Closed) => return,
        };
        for chunk in batch.chunks(FEED_BATCH_SIZE) {
            if let Some(highest) = peering.send_audit_with_retry(&owner, chunk.to_vec()).await {
                acked = acked.max(highest);
            } else {
                return;
            }
        }
    }
}

impl Peering {
    /// Sends `entries` to the Lead Daemon via `group.audit.append`, retrying
    /// until acknowledged or until `owner` cancels or this Daemon leaves.
    async fn send_audit_with_retry(
        &self,
        owner: &TaskOwner,
        entries: Vec<PeerAuditEntry>,
    ) -> Option<u64> {
        loop {
            let Ok(Some((kept, lead_epoch))) = store::identity(&self.store).await else {
                return None;
            };
            if kept.is_lead() {
                return None;
            }
            let params = PeerAuditAppendParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: self.identity.product,
                product_version: self.identity.product_version.clone(),
                lead_epoch,
                member: kept.name.clone(),
                entries: entries.clone(),
            };
            match ask_lead::<PeerAuditAppendResult>(&kept, self.clock, GROUP_AUDIT_APPEND, &params)
                .await
            {
                Ok(reply) => {
                    let _ = self.admit_epoch(reply.lead_epoch).await;
                    return Some(reply.highest_member_sequence);
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        "group Audit log feed to Lead Daemon failed; will retry"
                    );
                    tokio::select! {
                        () = owner.token().cancelled() => return None,
                        () = self.clock.sleep(FEED_RETRY) => {}
                    }
                }
            }
        }
    }

    /// Handles `group.audit.append` on the Lead Daemon: verifies the sending
    /// Group member's certificate matches `params.member`, admits its lead
    /// epoch, and appends each entry through `audit`'s single writer (one
    /// transaction per entry, ADR 0140's E2), tagged with the member's name.
    pub(super) async fn audit_append(
        &self,
        presented: &CertificateDer<'_>,
        request: Asked<PeerAuditAppendParams>,
    ) -> Vec<u8> {
        match self
            .apply_audit_append(presented, request.settled, request.params)
            .await
        {
            Ok(reply) => result_line(&request.id, &reply),
            Err(error) => failure_line(Some(request.id), &error),
        }
    }

    async fn apply_audit_append(
        &self,
        presented: &CertificateDer<'_>,
        settled: ProtocolVersion,
        params: PeerAuditAppendParams,
    ) -> Result<PeerAuditAppendResult, CallError> {
        let lead_epoch = self.require_confirmed_lead()?;
        let member = presented_name(presented, &params.member)?;
        let lead_epoch = self.admit_epoch(params.lead_epoch).await?.max(lead_epoch);
        let Some(audit) = self.services.audit.as_ref() else {
            return Err(internal(&"the Lead Daemon has no Audit log wired"));
        };
        let mut appended = 0_u64;
        let mut highest_member_sequence = 0_u64;
        for entry in params.entries {
            match audit
                .record_from_member(member.as_str().to_owned(), entry)
                .await
                .map_err(|error| internal(&error))?
            {
                MemberAppendOutcome::Appended {
                    highest_member_sequence: seq,
                    ..
                } => {
                    appended += 1;
                    highest_member_sequence = highest_member_sequence.max(seq);
                }
                MemberAppendOutcome::Duplicate {
                    highest_member_sequence: seq,
                } => {
                    highest_member_sequence = highest_member_sequence.max(seq);
                }
            }
        }
        Ok(PeerAuditAppendResult {
            protocol_version: settled,
            lead_epoch,
            appended,
            highest_member_sequence,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_protocol::audit::{Actor, SECRET_REFERENCE_USED};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::group::{
        GROUP_AUDIT_APPEND, LeadEpoch, PEER_PROTOCOL_VERSION, PeerAuditAppendParams,
        PeerAuditAppendResult,
    };
    use goodfetch_test_support::TestEnv;
    use serde_json::json;

    use super::peer_entry_from;
    use crate::audit::{AuditLog, Origin};
    use crate::group::peering::{PeerServices, ask_lead, loopback};
    use crate::home::Home;
    use crate::tasks::{BlockingPolicy, TaskOwner};

    /// A Group member sends its Audit log entries over mutual TLS to the Lead
    /// Daemon, which appends each entry tagged with the member's name, skips
    /// duplicate retries idempotently, and refuses a member spoofing another
    /// member's name (ADR 0055, issue 671).
    ///
    /// Covers: story:4-73
    #[test]
    fn group_member_audit_entries_land_at_lead_tagged_and_deduplicated() {
        let runtime = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let now = loopback::now();
            let clock = loopback::clock_at(now);
            let lead_audit_env = TestEnv::in_memory();
            let lead_audit = AuditLog::of(
                &Home::new(lead_audit_env.home().to_path_buf()),
                None,
                Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
            );
            lead_audit.set_group_member(Some("lead".to_owned()));

            let services = PeerServices {
                audit: Some(lead_audit.clone()),
                ..PeerServices::default()
            };
            let lead =
                loopback::lead_with_services(clock, now + Duration::from_hours(24), services).await;
            let worker_a = lead
                .admitted("worker-a", now + Duration::from_hours(24))
                .await;

            // Record two entries on worker-a's own Audit log.
            let worker_env = TestEnv::in_memory();
            let worker_audit = AuditLog::of(
                &Home::new(worker_env.home().to_path_buf()),
                None,
                Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
            );
            let e1 = worker_audit
                .record(
                    &Origin {
                        actor: Actor::Engine,
                        surface: None,
                        layer: None,
                        run_id: None,
                    },
                    &SECRET_REFERENCE_USED,
                    json!({ "placeholder": "token", "reference": "vault:secret/a#k" }),
                    clock.timestamp(),
                )
                .await
                .unwrap();
            let e2 = worker_audit
                .record(
                    &Origin {
                        actor: Actor::Engine,
                        surface: None,
                        layer: None,
                        run_id: None,
                    },
                    &SECRET_REFERENCE_USED,
                    json!({ "placeholder": "token", "reference": "vault:secret/b#k" }),
                    clock.timestamp(),
                )
                .await
                .unwrap();

            let params = PeerAuditAppendParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: Product::Collie,
                product_version: loopback::identity().product_version,
                lead_epoch: LeadEpoch::new(1),
                member: "worker-a".to_owned(),
                entries: vec![peer_entry_from(e1.clone()), peer_entry_from(e2.clone())],
            };

            let first: PeerAuditAppendResult =
                ask_lead(&worker_a, clock, GROUP_AUDIT_APPEND, &params)
                    .await
                    .unwrap();
            assert_eq!(first.appended, 2);
            assert_eq!(first.highest_member_sequence, 2);

            // Re-sending the same entries must deduplicate with 0 newly appended.
            let retry: PeerAuditAppendResult =
                ask_lead(&worker_a, clock, GROUP_AUDIT_APPEND, &params)
                    .await
                    .unwrap();
            assert_eq!(retry.appended, 0);
            assert_eq!(retry.highest_member_sequence, 2);

            // Spoofing another member's name with worker-a's certificate is refused.
            let spoofed = PeerAuditAppendParams {
                member: "worker-b".to_owned(),
                ..params
            };
            let refused =
                ask_lead::<PeerAuditAppendResult>(&worker_a, clock, GROUP_AUDIT_APPEND, &spoofed)
                    .await;
            assert!(refused.is_err(), "spoofed member name must be refused");

            // Lead's Audit log holds both entries tagged with worker-a and verifies intact.
            assert!(lead_audit.verify().unwrap().intact);
            let exported = lead_audit.export().unwrap();
            assert_eq!(exported.len(), 2);
            assert_eq!(exported[0].entry.group_member.as_deref(), Some("worker-a"));
            assert_eq!(exported[1].entry.group_member.as_deref(), Some("worker-a"));
            assert_eq!(exported[0].entry.details, e1.details);
            assert_eq!(exported[1].entry.details, e2.details);
        });
    }
}
