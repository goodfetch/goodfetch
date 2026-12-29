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
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use rustls::pki_types::CertificateDer;
use tokio::sync::broadcast::error::RecvError;

use super::{Asked, Peering, presented_name};
use crate::audit::{AuditLog, MemberAppendOutcome, is_local_maintenance_kind};
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::group::errors::internal;
use crate::group::{failure_line, result_line, store};
use crate::tasks::TaskOwner;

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

/// Reads local entries strictly after `after`, retrying on transient SQLite
/// read failures until `owner` cancels so no catch-up batch is ever skipped.
async fn read_entries_after_with_retry(
    audit: &AuditLog,
    owner: &TaskOwner,
    clock: Clock,
    feed_retry: Duration,
    after: u64,
) -> Option<Vec<AuditEntry>> {
    loop {
        let audit = audit.clone();
        match owner.blocking(move || audit.entries_after(after)).await {
            Ok(entries) => return Some(entries),
            Err(error) => {
                tracing::debug!(
                    %error,
                    after,
                    "reading local Audit log for group feed failed; will retry"
                );
                tokio::select! {
                    () = owner.token().cancelled() => return None,
                    () = clock.sleep(feed_retry) => {}
                }
            }
        }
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
    let Some(audit) = peering.services.audit().cloned() else {
        return;
    };
    let mut appends = audit.subscribe_appends();
    let mut acked: u64 = 0;

    // Drain any entries already recorded before the feeder subscribed.
    let Some(existing) = read_entries_after_with_retry(
        &audit,
        &owner,
        peering.clock,
        peering.waits().peer_feed_retry,
        0,
    )
    .await
    else {
        return;
    };
    if !existing.is_empty() {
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
                if entry.sequence <= acked || is_local_maintenance_kind(&entry.kind) {
                    continue;
                }
                if entry.sequence > acked + 1 {
                    let Some(entries) = read_entries_after_with_retry(
                        &audit,
                        &owner,
                        peering.clock,
                        peering.waits().peer_feed_retry,
                        acked,
                    )
                    .await
                    else {
                        return;
                    };
                    if entries.is_empty() {
                        continue;
                    }
                    entries.into_iter().map(peer_entry_from).collect()
                } else {
                    vec![peer_entry_from(entry)]
                }
            }
            Err(RecvError::Lagged(_)) => {
                let Some(entries) = read_entries_after_with_retry(
                    &audit,
                    &owner,
                    peering.clock,
                    peering.waits().peer_feed_retry,
                    acked,
                )
                .await
                else {
                    return;
                };
                if entries.is_empty() {
                    continue;
                }
                entries.into_iter().map(peer_entry_from).collect()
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
            match self
                .ask_lead::<PeerAuditAppendResult>(&kept, GROUP_AUDIT_APPEND, &params)
                .await
            {
                Ok(reply) => {
                    if let Err(error) = self.admit_epoch(reply.lead_epoch).await {
                        tracing::debug!(
                            %error,
                            "discarding group Audit log reply with stale lead epoch; will retry"
                        );
                        tokio::select! {
                            () = owner.token().cancelled() => return None,
                            () = self.clock.sleep(self.waits().peer_feed_retry) => {}
                        }
                        continue;
                    }
                    return Some(reply.highest_member_sequence);
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        "group Audit log feed to Lead Daemon failed; will retry"
                    );
                    tokio::select! {
                        () = owner.token().cancelled() => return None,
                        () = self.clock.sleep(self.waits().peer_feed_retry) => {}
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
        let lead_epoch = self.admit_epoch(params.lead_epoch).await?;
        let _ = self.require_confirmed_lead()?;
        let member = presented_name(presented, &params.member)?;
        if params
            .entries
            .iter()
            .any(|entry| is_local_maintenance_kind(&entry.kind))
        {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "local retention Audit log entries cannot be appended over the peer link",
            ));
        }
        let Some(audit) = self.services.audit() else {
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
    use std::time::{Duration, SystemTime};

    use goodfetch_protocol::audit::{
        AUDIT_LOG_ANCHOR, AUDIT_LOG_PRUNED, Actor, ExportedAuditEntry, SECRET_REFERENCE_USED,
    };
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::group::{
        GROUP_AUDIT_APPEND, LeadEpoch, PEER_PROTOCOL_VERSION, PeerAuditAppendParams,
        PeerAuditAppendResult, PeerAuditEntry,
    };
    use goodfetch_test_support::TestEnv;
    use jiff::SignedDuration;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_rustls::TlsAcceptor;

    use super::{feed_audit_log, peer_entry_from};
    use crate::audit::{AuditLog, Origin};
    use crate::clock::Clock;
    use crate::group::accepting;
    use crate::group::peering::ask_lead;
    use crate::group::peering::loopback::{self, LoopbackPeerServices};
    use crate::home::Home;
    use crate::sync::Mutex;
    use crate::tasks::{BlockingPolicy, TaskOwner};
    use crate::transport::listen_peer;

    fn test_origin() -> Origin {
        Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: None,
        }
    }

    fn test_audit_log(member: &str) -> (TestEnv, AuditLog) {
        let env = TestEnv::in_memory();
        let audit = AuditLog::of(
            &Home::new(env.home().to_path_buf()),
            None,
            Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        );
        audit.set_group_member(Some(member.to_owned()));
        (env, audit)
    }

    async fn record_label(audit: &AuditLog, origin: &Origin, label: &str, ts: jiff::Timestamp) {
        audit
            .record(
                origin,
                &SECRET_REFERENCE_USED,
                json!({ "label": label }),
                ts,
            )
            .await
            .unwrap();
    }

    async fn wait_for_member_entries(
        lead_audit: &AuditLog,
        member: &str,
        expected: usize,
        clock: Clock,
    ) -> Vec<ExportedAuditEntry> {
        let deadline = clock.now() + Duration::from_secs(5);
        loop {
            let from_member: Vec<_> = lead_audit
                .export()
                .unwrap()
                .into_iter()
                .filter(|item| item.entry.group_member.as_deref() == Some(member))
                .collect();
            if from_member.len() >= expected {
                return from_member;
            }
            assert!(
                clock.now() < deadline,
                "timed out waiting for live feed_audit_log entries; got {}",
                from_member.len()
            );
            clock.sleep(Duration::from_millis(20)).await;
        }
    }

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
            let (_lead_env, lead_audit) = test_audit_log("lead");

            let services = LoopbackPeerServices {
                audit: Some(lead_audit.clone()),
                ..LoopbackPeerServices::default()
            };
            let lead =
                loopback::lead_with_services(clock, now + Duration::from_hours(24), services).await;
            let member_a = lead
                .admitted("member-a", now + Duration::from_hours(24))
                .await;

            // Record two entries on member-a's own Audit log.
            let (_member_env, member_audit) = test_audit_log("member-a");
            let e1 = member_audit
                .record(
                    &test_origin(),
                    &SECRET_REFERENCE_USED,
                    json!({ "placeholder": "token", "reference": "vault:secret/a#k" }),
                    clock.timestamp(),
                )
                .await
                .unwrap();
            let e2 = member_audit
                .record(
                    &test_origin(),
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
                member: "member-a".to_owned(),
                entries: vec![peer_entry_from(e1.clone()), peer_entry_from(e2.clone())],
            };

            let timeout = crate::waits::Waits::catalog_defaults().peer_opening_timeout;
            let first: PeerAuditAppendResult =
                ask_lead(&member_a, clock, timeout, GROUP_AUDIT_APPEND, &params)
                    .await
                    .unwrap();
            assert_eq!(first.appended, 2);
            assert_eq!(first.highest_member_sequence, 2);

            // Re-sending the same entries must deduplicate with 0 newly appended.
            let retry: PeerAuditAppendResult =
                ask_lead(&member_a, clock, timeout, GROUP_AUDIT_APPEND, &params)
                    .await
                    .unwrap();
            assert_eq!(retry.appended, 0);
            assert_eq!(retry.highest_member_sequence, 2);

            // Spoofing another member's name with member-a's certificate is refused.
            let spoofed = PeerAuditAppendParams {
                member: "member-b".to_owned(),
                ..params
            };
            let refused = ask_lead::<PeerAuditAppendResult>(
                &member_a,
                clock,
                timeout,
                GROUP_AUDIT_APPEND,
                &spoofed,
            )
            .await;
            assert!(refused.is_err(), "spoofed member name must be refused");

            // Lead's Audit log holds both entries tagged with member-a and verifies intact.
            assert!(lead_audit.verify().unwrap().intact);
            let exported = lead_audit.export().unwrap();
            assert_eq!(exported.len(), 2);
            assert_eq!(exported[0].entry.group_member.as_deref(), Some("member-a"));
            assert_eq!(exported[1].entry.group_member.as_deref(), Some("member-a"));
            assert_eq!(exported[0].entry.details, e1.details);
            assert_eq!(exported[1].entry.details, e2.details);
        });
    }

    /// `apply_audit_append` fences a Lead Daemon that observes a higher
    /// `lead_epoch` before touching the Audit log, and refuses forged local
    /// retention maintenance entries (`audit.anchor` / `audit.pruned`).
    #[test]
    fn apply_audit_append_fences_higher_epoch_and_refuses_maintenance_kinds() {
        let runtime = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let now = loopback::now();
            let clock = loopback::clock_at(now);
            let (_lead_env, lead_audit) = test_audit_log("lead");

            let lead = loopback::lead_with_services(
                clock,
                now + Duration::from_hours(24),
                LoopbackPeerServices {
                    audit: Some(lead_audit.clone()),
                    ..LoopbackPeerServices::default()
                },
            )
            .await;
            let member_a = lead
                .admitted("member-a", now + Duration::from_hours(24))
                .await;

            // Local retention maintenance kinds from a peer must be refused before writing.
            for kind in [AUDIT_LOG_ANCHOR.name, AUDIT_LOG_PRUNED.name] {
                let forged = PeerAuditAppendParams {
                    protocol_version: PEER_PROTOCOL_VERSION,
                    product: Product::Collie,
                    product_version: loopback::identity().product_version,
                    lead_epoch: LeadEpoch::new(1),
                    member: "member-a".to_owned(),
                    entries: vec![PeerAuditEntry {
                        member_sequence: 1,
                        time: now,
                        kind: kind.to_owned(),
                        actor: Actor::Engine,
                        surface: None,
                        layer: None,
                        run_id: None,
                        details: json!({ "through_sequence": 1, "last_pruned_hash": "00" }),
                        chained: true,
                    }],
                };
                let timeout = crate::waits::Waits::catalog_defaults().peer_opening_timeout;
                let refused = ask_lead::<PeerAuditAppendResult>(
                    &member_a,
                    clock,
                    timeout,
                    GROUP_AUDIT_APPEND,
                    &forged,
                )
                .await;
                assert!(refused.is_err(), "{kind} must be refused on peer link");
            }
            assert_eq!(lead_audit.export().unwrap().len(), 0);

            // A higher lead_epoch must fence the Lead Daemon and append nothing.
            let higher_epoch = PeerAuditAppendParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: Product::Collie,
                product_version: loopback::identity().product_version,
                lead_epoch: LeadEpoch::new(2),
                member: "member-a".to_owned(),
                entries: vec![PeerAuditEntry {
                    member_sequence: 1,
                    time: now,
                    kind: SECRET_REFERENCE_USED.name.to_owned(),
                    actor: Actor::Engine,
                    surface: None,
                    layer: None,
                    run_id: None,
                    details: json!({ "step": "must-not-append" }),
                    chained: true,
                }],
            };
            let fenced = ask_lead::<PeerAuditAppendResult>(
                &member_a,
                clock,
                crate::waits::Waits::catalog_defaults().peer_opening_timeout,
                GROUP_AUDIT_APPEND,
                &higher_epoch,
            )
            .await;
            assert!(
                fenced.is_err(),
                "Lead Daemon must fence itself on higher lead_epoch"
            );
            assert_eq!(lead_audit.export().unwrap().len(), 0);
        });
    }

    /// Driving the real `feed_audit_log` task over loopback mTLS delivers
    /// pre-existing entries, concurrent appends in commit order, and post-prune
    /// entries while excluding local `audit.anchor` / `audit.pruned` rows so a
    /// pruned Lead Daemon stays `verify().intact == true`.
    ///
    /// Covers: story:4-73
    #[test]
    fn live_feed_audit_log_delivers_initial_concurrent_and_post_prune_entries() {
        let runtime = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let now = loopback::now();
            let clock = loopback::clock_at(now);
            let (_lead_env, lead_audit) = test_audit_log("lead");
            let origin = test_origin();

            // Prune Lead's own Audit log so any leaked member `audit.pruned` would break verify().
            let old_ts = clock
                .timestamp()
                .checked_sub(SignedDuration::from_hours(48))
                .unwrap();
            let ts = clock.timestamp();
            record_label(&lead_audit, &origin, "lead-old", old_ts).await;
            assert!(
                lead_audit
                    .prune(Duration::from_hours(24), None, ts)
                    .await
                    .unwrap()
                    .is_some()
            );

            let lead = loopback::lead_with_services(
                clock,
                now + Duration::from_hours(24),
                LoopbackPeerServices {
                    audit: Some(lead_audit.clone()),
                    ..LoopbackPeerServices::default()
                },
            )
            .await;
            let member_kept = lead
                .admitted("member-a", now + Duration::from_hours(24))
                .await;
            let (_member_env, member_audit) = test_audit_log("member-a");

            // Record one entry before `feed_audit_log` starts (initial catch-up drain).
            record_label(&member_audit, &origin, "initial", old_ts).await;

            let member = loopback::joined_with_services(
                &member_kept,
                clock,
                LoopbackPeerServices {
                    audit: Some(member_audit.clone()),
                    ..LoopbackPeerServices::default()
                },
            )
            .await;
            let member_peering = Arc::clone(&member.peering);
            let feed_owner = TaskOwner::root(BlockingPolicy::Inline);
            feed_owner.spawn(feed_audit_log(
                Arc::clone(&member_peering),
                feed_owner.part("audit log feed"),
            ));

            // Concurrent writes must broadcast in commit order with zero drops.
            tokio::join!(
                record_label(&member_audit, &origin, "c1", ts),
                record_label(&member_audit, &origin, "c2", ts),
                record_label(&member_audit, &origin, "c3", ts),
                record_label(&member_audit, &origin, "c4", ts),
            );

            // Prune member's local Audit log (creates local audit.anchor + audit.pruned),
            // then record one more entry whose sequence jumps past the maintenance row.
            assert!(
                member_audit
                    .prune(Duration::from_hours(24), None, ts)
                    .await
                    .unwrap()
                    .is_some()
            );
            record_label(&member_audit, &origin, "post-prune", ts).await;

            let from_member = wait_for_member_entries(&lead_audit, "member-a", 6, clock).await;
            feed_owner.stop().await;

            assert!(
                lead_audit.verify().unwrap().intact,
                "pruned Lead Daemon must stay intact after receiving member feed"
            );
            assert_eq!(from_member.len(), 6);
            assert!(
                from_member
                    .iter()
                    .all(|item| item.entry.kind == SECRET_REFERENCE_USED.name),
                "no local maintenance rows may be forwarded from a member"
            );
        });
    }

    /// `send_audit_with_retry` discards an `Ok` reply carrying a stale
    /// `lead_epoch` and retries until an authoritative Lead Daemon answers.
    #[test]
    fn send_audit_with_retry_discards_stale_lead_epoch_reply() {
        let runtime = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let now = loopback::now();
            let clock = loopback::clock_at(now);
            let lead = loopback::lead(clock, now + Duration::from_hours(24)).await;

            // Stand-in TLS listener using Lead's certificate: answers epoch 1
            // (stale) on the first RPC and epoch 2 (authoritative) on the second.
            let listener = listen_peer("127.0.0.1:0").await.unwrap();
            let addr = listener.local_address().unwrap().to_string();
            let acceptor = TlsAcceptor::from(Arc::new(
                accepting(lead.kept.presented(), &lead.kept.trust(), clock).unwrap(),
            ));
            let attempts = Arc::new(Mutex::new(0_usize));
            let server_attempts = Arc::clone(&attempts);
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            owner.spawn(async move {
                for _ in 0..2 {
                    let stream = listener.accept().await.unwrap();
                    let mut tls = acceptor.accept(stream).await.unwrap();
                    let mut reader = BufReader::new(&mut tls);
                    let mut req_line = String::new();
                    reader.read_line(&mut req_line).await.unwrap();
                    let req: serde_json::Value = serde_json::from_str(&req_line).unwrap();
                    let attempt = {
                        let mut count = server_attempts.lock();
                        *count += 1;
                        *count
                    };
                    let reply_epoch = if attempt == 1 { 1 } else { 2 };
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "protocol_version": PEER_PROTOCOL_VERSION,
                            "lead_epoch": reply_epoch,
                            "appended": 1,
                            "highest_member_sequence": 1,
                        }
                    });
                    let mut encoded = serde_json::to_vec(&reply).unwrap();
                    encoded.push(b'\n');
                    tls.write_all(&encoded).await.unwrap();
                    tls.flush().await.unwrap();
                }
            });

            let mut member_kept = lead
                .admitted("member-a", now + Duration::from_hours(24))
                .await;
            member_kept.lead_address = addr;
            let member = loopback::joined(&member_kept, clock).await;
            // Member has already observed Lead epoch 2.
            assert_eq!(
                member.peering.admit_epoch(LeadEpoch::new(2)).await.unwrap(),
                LeadEpoch::new(2)
            );

            let entry = PeerAuditEntry {
                member_sequence: 1,
                time: SystemTime::from(clock.timestamp()),
                kind: SECRET_REFERENCE_USED.name.to_owned(),
                actor: Actor::Engine,
                surface: None,
                layer: None,
                run_id: None,
                details: json!({ "label": "epoch-check" }),
                chained: true,
            };
            let highest = member
                .peering
                .send_audit_with_retry(&owner, vec![entry])
                .await;
            assert_eq!(highest, Some(1));
            assert_eq!(
                *attempts.lock(),
                2,
                "stale epoch-1 reply must be discarded and retried"
            );
            owner.wait().await;
        });
    }
}
