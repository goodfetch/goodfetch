use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_crawl::CrawlRuntime;
use goodfetch_engine::PeerExtensionHandler as _;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::user_store::UserStore;
use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;
use goodfetch_protocol::group::LeadEpoch;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{Completeness, EndingError, Lifecycle, RunId, RunReport, RunUsage};
use goodfetch_test_support::TestEnv;
use serde_json::{Map, json};

use super::{
    DomainBudget, ForwardingEvidence, ForwardingUpdate, IncompleteSettlementInput, PreviousBalance,
    PriorBalanceEvidence, ReportDomains, apply_incomplete_forwards_to_report,
    build_incomplete_record, build_recovery_settlement, finish_incomplete_settlement,
    merge_confirmed_forwarding, merge_forwarding, next_settlement, project_forwarder_status,
    registration_payload, trim_diagnostic, trim_failure, trim_forward_status, trim_forwarding,
    trim_retry_failure, validate_confirmed_settlement, validate_forward_status_response,
    validate_incomplete_report_ingress, validate_recovery_ingress, validate_registration_ingress,
};
use crate::coordinator::State;
use crate::coordinator::handoff::{ForwardRecoveredHandler, ReportIncompleteForwardHandler};
use crate::handoff::{
    ForwardRecoveredRequest, ForwardStatusResponse, ReportIncompleteForwardRequest,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{
    ForwardingIncompleteReason, ForwardingIncompleteRecord, ForwardingOutcome,
    ForwardingSettlement, PartitionedCrawlRecord, STORE, load_record, save_record,
};

fn run_id(name: &str) -> RunId {
    RunId::parse(name).expect("invariant: test RunId is valid")
}

fn sample_crawl() -> PartitionedCrawlRecord {
    let slots = vec![
        PartitionSlot {
            partition: 0,
            member: "lead".to_owned(),
            run_id: run_id("crawl-p0"),
            peer_address: "lead:9671".to_owned(),
        },
        PartitionSlot {
            partition: 1,
            member: "worker-1".to_owned(),
            run_id: run_id("crawl-p1"),
            peer_address: "worker-1:9671".to_owned(),
        },
    ];
    let mut record =
        PartitionedCrawlRecord::from_map(run_id("crawl"), PartitionMap::new(1, slots), 100);
    record.report_domain_bytes = Some(128);
    record
}

fn failure(
    partition: u32,
    source: &str,
    reason: ForwardingIncompleteReason,
    count: u64,
    domains: &[&str],
) -> ForwardingIncompleteRecord {
    ForwardingIncompleteRecord {
        code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
        message: format!("detail for {source} ({domains:?})"),
        source_partition: partition,
        source_run_id: run_id(source),
        undelivered_count: count,
        domains: domains.iter().map(|d| (*d).to_owned()).collect(),
        domains_truncated: false,
        reason,
    }
}

fn settlement(
    partition: u32,
    source: &str,
    revision: u64,
    recovered: bool,
) -> ForwardingSettlement {
    ForwardingSettlement {
        source_partition: partition,
        source_run_id: run_id(source),
        revision,
        recovered,
        lost: BTreeMap::new(),
        lost_domains: Vec::new(),
        lost_domains_truncated: false,
        count_unknown: false,
        unclassified: None,
        deferred: None,
    }
}

fn blank_report() -> RunReport {
    let mut report = crate::aggregation::running_placeholder(
        &run_id("crawl"),
        SystemTime::UNIX_EPOCH,
        RunUsage::default(),
    );
    report.lifecycle = Lifecycle::Finished;
    report.completeness = Completeness::Complete;
    report.completeness_reasons.clear();
    report
}

#[rstest::rstest]
#[case::zero_revision(settlement(0, "crawl-p0", 0, true), None, false)]
#[case::recovery_with_lost_counts(
    ForwardingSettlement {
        lost: BTreeMap::from([(ForwardingIncompleteReason::OverflowInboxFull, 1)]),
        ..settlement(0, "crawl-p0", 1, true)
    },
    None,
    false
)]
#[case::recovery_with_count_unknown(
    ForwardingSettlement {
        count_unknown: true,
        ..settlement(0, "crawl-p0", 1, true)
    },
    None,
    false
)]
#[case::failure_with_recovered_true(
    settlement(0, "crawl-p0", 1, true),
    Some(failure(0, "crawl-p0", ForwardingIncompleteReason::Cancelled, 2, &[])),
    false
)]
#[case::forwarder_closed_in_lost(
    ForwardingSettlement {
        lost: BTreeMap::from([(ForwardingIncompleteReason::ForwarderClosed, 1)]),
        ..settlement(0, "crawl-p0", 1, false)
    },
    Some(failure(0, "crawl-p0", ForwardingIncompleteReason::Cancelled, 2, &[])),
    false
)]
#[case::lost_domains_length_mismatch(
    ForwardingSettlement {
        lost_domains: vec![false],
        ..settlement(0, "crawl-p0", 1, false)
    },
    Some(failure(0, "crawl-p0", ForwardingIncompleteReason::Cancelled, 2, &["a.test", "b.test"])),
    false
)]
#[case::lost_exceeds_undelivered(
    ForwardingSettlement {
        lost: BTreeMap::from([(ForwardingIncompleteReason::OverflowInboxFull, 5)]),
        lost_domains: vec![true],
        ..settlement(0, "crawl-p0", 1, false)
    },
    Some(failure(0, "crawl-p0", ForwardingIncompleteReason::Cancelled, 4, &["a.test"])),
    false
)]
#[case::valid_incomplete_pair(
    ForwardingSettlement {
        lost: BTreeMap::from([(ForwardingIncompleteReason::OverflowInboxFull, 2)]),
        lost_domains: vec![true, false],
        ..settlement(0, "crawl-p0", 2, false)
    },
    Some(failure(0, "crawl-p0", ForwardingIncompleteReason::Cancelled, 5, &["a.test", "b.test"])),
    true
)]
#[case::valid_recovery(settlement(0, "crawl-p0", 3, true), None, true)]
fn settlement_validation_enforces_snapshot_invariants(
    #[case] worker: ForwardingSettlement,
    #[case] entry: Option<ForwardingIncompleteRecord>,
    #[case] expected_ok: bool,
) {
    let result = validate_confirmed_settlement(entry.as_ref(), Some(&worker));
    assert_eq!(result.is_ok(), expected_ok);
    if let Err(err) = result {
        assert_eq!(err.code(), ProtocolFailure::InvalidParams.name());
    }
}

#[test]
fn revision_and_permanent_loss_monotonicity_reject_stale_or_shrinking_losses() {
    let mut crawl = sample_crawl();
    let f1 = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::OverflowInboxFull,
        6,
        &["lost.test", "pending.test"],
    );
    let mut s1 = settlement(0, "crawl-p0", 2, false);
    s1.lost
        .insert(ForwardingIncompleteReason::OverflowInboxFull, 2);
    s1.lost_domains = vec![true, false];
    assert!(merge_forwarding(
        &mut crawl,
        [f1],
        [s1],
        ForwardingUpdate::Confirmed
    ));

    // Equal revision and lower revision must be rejected.
    let f_stale = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        1,
        &["lost.test"],
    );
    let mut s_equal = settlement(0, "crawl-p0", 2, false);
    s_equal
        .lost
        .insert(ForwardingIncompleteReason::OverflowInboxFull, 2);
    s_equal.lost_domains = vec![true];
    assert!(!merge_forwarding(
        &mut crawl,
        [f_stale.clone()],
        [s_equal],
        ForwardingUpdate::Confirmed
    ));

    // Higher revision that drops previously recorded permanent loss is rejected.
    let mut s_shrunk = settlement(0, "crawl-p0", 3, false);
    s_shrunk
        .lost
        .insert(ForwardingIncompleteReason::OverflowInboxFull, 1);
    s_shrunk.lost_domains = vec![true];
    assert!(!merge_forwarding(
        &mut crawl,
        [f_stale],
        [s_shrunk],
        ForwardingUpdate::Confirmed
    ));

    // Original balance stays intact.
    assert_eq!(crawl.forwarding_settlements[0].revision, 2);
    assert_eq!(crawl.incomplete_forwards[0].undelivered_count, 6);

    // Higher revision preserving prior permanent loss advances cleanly.
    let f2 = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::OverflowInboxFull,
        5,
        &["lost.test"],
    );
    let mut s2 = settlement(0, "crawl-p0", 3, false);
    s2.lost
        .insert(ForwardingIncompleteReason::OverflowInboxFull, 3);
    s2.lost_domains = vec![true];
    assert!(merge_forwarding(
        &mut crawl,
        [f2],
        [s2],
        ForwardingUpdate::Confirmed
    ));
    assert_eq!(crawl.forwarding_settlements[0].revision, 3);
    assert_eq!(crawl.incomplete_forwards[0].undelivered_count, 5);
}

#[test]
fn observed_reduction_retains_losses_defers_outcome_and_waits_for_matching_confirmation() {
    let mut crawl = sample_crawl();
    // Initial confirmed balance: 4 pending + 1 permanent loss = 5 total.
    let f1 = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        5,
        &["a.test", "b.test"],
    );
    let mut s1 = settlement(0, "crawl-p0", 1, false);
    s1.lost
        .insert(ForwardingIncompleteReason::OverflowInboxFull, 1);
    s1.lost_domains = vec![true, false];
    assert!(merge_forwarding(
        &mut crawl,
        [f1],
        [s1],
        ForwardingUpdate::Confirmed
    ));

    // Observed update reduces pending from 4 -> 1 while adding 2 new permanent losses
    // (promoting overlapping `b.test` and appending `c.test` in source order).
    let f2 = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        4,
        &["c.test", "b.test", "c.test"],
    );
    let mut s2 = settlement(0, "crawl-p0", 2, false);
    s2.lost
        .insert(ForwardingIncompleteReason::OverflowInboxFull, 3);
    s2.lost_domains = vec![true, true, true];
    assert!(!merge_forwarding(
        &mut crawl,
        [f2.clone()],
        [s2.clone()],
        ForwardingUpdate::Observed
    ));

    // Pending stays conservative (4) + new lost (3) = 7; deferred holds rev 2 outcome.
    let saved = &crawl.forwarding_settlements[0];
    assert_eq!(saved.revision, 2);
    assert_eq!(
        saved.deferred,
        Some(ForwardingOutcome::Incomplete {
            pending: 1,
            count_unknown: false,
            reason: ForwardingIncompleteReason::Cancelled,
        })
    );
    assert_eq!(saved.lost_domains, vec![true, true, true]);
    assert_eq!(crawl.incomplete_forwards[0].undelivered_count, 7);
    assert_eq!(
        crawl.incomplete_forwards[0].domains,
        vec!["a.test", "b.test", "c.test"]
    );

    // Lead status projection hides deferred settlement while keeping independent refusals.
    let refusal = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::ForwarderClosed,
        2,
        &["refused.test"],
    );
    merge_forwarding(&mut crawl, [refusal], [], ForwardingUpdate::Confirmed);
    let projected =
        project_forwarder_status(None, &crawl, &run_id("crawl-p0"), 0).expect("status present");
    assert!(projected.settlement.is_none());
    assert_eq!(
        projected.incomplete.as_ref().map(|r| r.reason),
        Some(ForwardingIncompleteReason::ForwarderClosed)
    );

    // Mismatched Confirmed update at same revision does not confirm.
    let wrong_f = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        5,
        &["c.test", "b.test", "c.test"],
    );
    assert!(!merge_forwarding(
        &mut crawl,
        [wrong_f],
        [s2.clone()],
        ForwardingUpdate::Confirmed
    ));
    assert!(crawl.forwarding_settlements[0].deferred.is_some());

    // Exact matching Confirmed update confirms and clears deferred.
    assert!(merge_forwarding(
        &mut crawl,
        [f2],
        [s2],
        ForwardingUpdate::Confirmed
    ));
    assert_eq!(crawl.forwarding_settlements[0].deferred, None);
    let worker_failure = crawl
        .incomplete_forwards
        .iter()
        .find(|f| f.reason != ForwardingIncompleteReason::ForwarderClosed)
        .expect("worker failure present");
    assert_eq!(worker_failure.undelivered_count, 4);
}

#[test]
fn wire_ingress_rejects_deferred_across_all_four_messages_and_registration_strips_deferred() {
    let mut crawl = sample_crawl();
    let legacy = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::DeadlineExceeded,
        3,
        &["legacy.test"],
    );
    let refusal = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::ForwarderClosed,
        2,
        &["refused.test"],
    );
    let typed = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        4,
        &["typed.test"],
    );
    let mut deferred_worker = settlement(0, "crawl-p0", 2, false);
    deferred_worker.lost_domains = vec![false];
    deferred_worker.unclassified = Some(Box::new(legacy.clone()));
    deferred_worker.deferred = Some(ForwardingOutcome::Recovered);

    crawl.incomplete_forwards = vec![typed.clone(), refusal.clone()];
    crawl.forwarding_settlements = vec![deferred_worker.clone()];

    // 1. partition.register ingress rejects deferred.
    assert_eq!(
        validate_registration_ingress(&crawl).unwrap_err().code(),
        ProtocolFailure::InvalidParams.name()
    );

    // 2. partition.report_incomplete_forward ingress rejects deferred.
    let report_req = ReportIncompleteForwardRequest {
        crawl_id: crawl.crawl_id.clone(),
        record: typed.clone(),
        settlement: Some(deferred_worker.clone()),
    };
    assert_eq!(
        validate_incomplete_report_ingress(&report_req)
            .unwrap_err()
            .code(),
        ProtocolFailure::InvalidParams.name()
    );

    // 3. partition.forward_recovered ingress rejects deferred.
    let mut deferred_recovery = settlement(0, "crawl-p0", 3, true);
    deferred_recovery.deferred = Some(ForwardingOutcome::Recovered);
    let recovered_req = ForwardRecoveredRequest {
        crawl_id: crawl.crawl_id.clone(),
        settlement: deferred_recovery.clone(),
    };
    assert_eq!(
        validate_recovery_ingress(&recovered_req)
            .unwrap_err()
            .code(),
        ProtocolFailure::InvalidParams.name()
    );

    // 4. partition.forward_status ingress rejects deferred on both settlement and recovery slots.
    let status_with_deferred_settlement = ForwardStatusResponse {
        pending: 0,
        incomplete: Some(typed.clone()),
        refused: None,
        settlement: Some(deferred_worker),
        recovery: None,
    };
    assert_eq!(
        validate_forward_status_response(status_with_deferred_settlement, &run_id("crawl-p0"), 0)
            .unwrap_err()
            .code(),
        ProtocolFailure::InvalidParams.name()
    );
    let status_with_deferred_recovery = ForwardStatusResponse {
        pending: 0,
        incomplete: Some(legacy.clone()),
        refused: None,
        settlement: None,
        recovery: Some(deferred_recovery),
    };
    assert_eq!(
        validate_forward_status_response(status_with_deferred_recovery, &run_id("crawl-p0"), 0)
            .unwrap_err()
            .code(),
        ProtocolFailure::InvalidParams.name()
    );

    // Outgoing registration_payload strips deferred settlement + paired typed failure,
    // preserves legacy unclassified loss and ForwarderClosed refusal, and omits `"deferred"`.
    let (_map, payload) = registration_payload(crawl);
    let serialized = serde_json::to_string(&payload).expect("invariant: JSON encodes");
    assert!(!serialized.contains("\"deferred\""), "{serialized}");
    let decoded: PartitionedCrawlRecord =
        serde_json::from_value(payload).expect("sanitized registration decodes");
    assert_eq!(decoded.forwarding_settlements, Vec::new());
    assert_eq!(decoded.incomplete_forwards, vec![refusal, legacy]);
    assert!(validate_registration_ingress(&decoded).is_ok());
}

#[tokio::test]
async fn peer_handlers_reject_deferred_settlements_before_hydration() {
    // No store is bound on State, so reaching hydrate() would return InternalError;
    // fail-fast ingress delegation must return InvalidParams first.
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let typed = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        2,
        &["a.test"],
    );
    let mut deferred_s = settlement(0, "crawl-p0", 1, false);
    deferred_s.lost_domains = vec![false];
    deferred_s.deferred = Some(ForwardingOutcome::Recovered);

    let report_err = ReportIncompleteForwardHandler(Arc::clone(&state))
        .handle(
            crate::coordinator::test_support::test_ext_ctx(
                "worker-1".to_owned(),
                LeadEpoch::new(1),
            ),
            serde_json::to_value(ReportIncompleteForwardRequest {
                crawl_id: run_id("crawl"),
                record: typed,
                settlement: Some(deferred_s),
            })
            .expect("invariant: encodes"),
        )
        .await
        .unwrap_err();
    assert_eq!(report_err.code(), ProtocolFailure::InvalidParams.name());

    let mut deferred_rec = settlement(0, "crawl-p0", 2, true);
    deferred_rec.deferred = Some(ForwardingOutcome::Recovered);
    let recovered_err = ForwardRecoveredHandler(state)
        .handle(
            crate::coordinator::test_support::test_ext_ctx(
                "worker-1".to_owned(),
                LeadEpoch::new(1),
            ),
            serde_json::to_value(ForwardRecoveredRequest {
                crawl_id: run_id("crawl"),
                settlement: deferred_rec,
            })
            .expect("invariant: encodes"),
        )
        .await
        .unwrap_err();
    assert_eq!(recovered_err.code(), ProtocolFailure::InvalidParams.name());
}

#[test]
fn retry_evidence_compacts_peak_and_latest_and_aborts_on_second_decrease() {
    let crawl = sample_crawl();
    let status_for = |rev: u64, count: u64, domain: &str| {
        let mut s = settlement(0, "crawl-p0", rev, false);
        s.lost_domains = vec![false];
        ForwardStatusResponse {
            pending: 0,
            incomplete: Some(failure(
                0,
                "crawl-p0",
                ForwardingIncompleteReason::Cancelled,
                count,
                &[domain],
            )),
            refused: None,
            settlement: Some(s),
            recovery: None,
        }
    };

    // Round 1 observes pending=5; Round 2 observes pending=2 -> compacts to peak(5) + latest(2).
    let mut r1 = ForwardingEvidence::default();
    r1.observe(status_for(1, 5, "a.test"), &mut DomainBudget::new(128));
    let mut r2 = ForwardingEvidence::default();
    r2.observe(status_for(2, 2, "b.test"), &mut DomainBudget::new(128));
    let compacted = r2
        .for_retry(Some(r1), crawl.clone())
        .expect("single decrease keeps peak + latest");
    assert_eq!(compacted.settlements.len(), 2);
    assert_eq!(compacted.settlements[0].revision, 1);
    assert_eq!(compacted.settlements[1].revision, 2);

    // Round 3 observes pending=6 (>= peak 5) -> peak is covered and dropped.
    let mut r3 = ForwardingEvidence::default();
    r3.observe(status_for(3, 6, "c.test"), &mut DomainBudget::new(128));
    let covered = r3
        .for_retry(Some(compacted.clone()), crawl.clone())
        .expect("higher pending covers peak");
    assert_eq!(covered.settlements.len(), 1);
    assert_eq!(covered.settlements[0].revision, 3);

    // A second decrease (2 -> 1) while peak(5) is still held returns None so storage error surfaces.
    let mut r3_drop = ForwardingEvidence::default();
    r3_drop.observe(status_for(3, 1, "d.test"), &mut DomainBudget::new(128));
    assert!(r3_drop.for_retry(Some(compacted), crawl).is_none());
}

#[test]
fn domain_budget_and_trimming_share_budget_preserve_small_keys_and_scrub_messages() {
    // ReportDomains skips an oversized key without denying space to a later small key.
    let mut domains = ReportDomains::new(16);
    domains.insert("very-long-domain-name.test");
    domains.insert("ok.test");
    assert!(domains.truncated);
    assert_eq!(domains.keys, BTreeSet::from(["ok.test".to_owned()]));

    // JSON escaping bytes are counted accurately (escaped quotes take 2 bytes).
    let mut escaped = DomainBudget::new(6); // `["\""]` is 6 bytes: `[` + `"\""` (4) + `]` = 6.
    assert!(escaped.take("\""));
    assert!(!escaped.take("a"));

    // trim_forwarding charges copies across sources against one shared budget and aligns lost_domains.
    let mut crawl = sample_crawl();
    let f0 = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        3,
        &["a.test", "b.test"],
    );
    let mut s0 = settlement(0, "crawl-p0", 1, false);
    s0.lost
        .insert(ForwardingIncompleteReason::OverflowInboxFull, 1);
    s0.lost_domains = vec![false, true];
    let f1 = failure(
        1,
        "crawl-p1",
        ForwardingIncompleteReason::Cancelled,
        2,
        &["a.test"],
    );
    crawl.incomplete_forwards = vec![f0, f1];
    crawl.forwarding_settlements = vec![s0];

    // 10 bytes fits `["a.test"]` (10 bytes) once; `b.test` (lost=true) and second `a.test` are trimmed.
    trim_forwarding(&mut crawl, 10);
    assert_eq!(crawl.incomplete_forwards[0].domains, vec!["a.test"]);
    assert!(crawl.incomplete_forwards[0].domains_truncated);
    assert_eq!(crawl.forwarding_settlements[0].lost_domains, vec![false]);
    assert!(crawl.forwarding_settlements[0].lost_domains_truncated);
    assert_eq!(crawl.incomplete_forwards[1].domains, Vec::<String>::new());
    assert!(crawl.incomplete_forwards[1].domains_truncated);

    // Zero budget scrubs free-form messages.
    trim_forwarding(&mut crawl, 0);
    assert_eq!(
        crawl.incomplete_forwards[0].message,
        "Forwarding ended with reason cancelled"
    );

    // trim_diagnostic, trim_forward_status, trim_retry_failure, and trim_failure align cleanly.
    let mut diag = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::DeadlineExceeded,
        2,
        &["secret.test"],
    );
    trim_diagnostic(&mut diag, None, 0);
    assert_eq!(
        diag.message,
        "Forwarding ended with reason deadline_exceeded"
    );
    assert_eq!(diag.domains, Vec::<String>::new());

    let mut status = ForwardStatusResponse {
        pending: 0,
        incomplete: Some(failure(
            0,
            "crawl-p0",
            ForwardingIncompleteReason::Cancelled,
            2,
            &["a.test", "b.test"],
        )),
        refused: Some(failure(
            0,
            "crawl-p0",
            ForwardingIncompleteReason::ForwarderClosed,
            1,
            &["r.test"],
        )),
        settlement: Some({
            let mut s = settlement(0, "crawl-p0", 1, false);
            s.lost_domains = vec![true, true];
            s
        }),
        recovery: None,
    };
    trim_forward_status(&mut status, 10);
    assert_eq!(status.incomplete.as_ref().unwrap().domains, vec!["a.test"]);
    assert_eq!(status.settlement.as_ref().unwrap().lost_domains, vec![true]);
    assert!(status.settlement.as_ref().unwrap().lost_domains_truncated);
    assert_eq!(status.refused.as_ref().unwrap().domains, vec!["r.test"]);

    let mut retry_f = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        1,
        &["a.test", "b.test"],
    );
    let mut retry_s = settlement(0, "crawl-p0", 1, false);
    retry_s.lost_domains = vec![false, true];
    trim_retry_failure(&mut retry_f, &mut retry_s, 100, Some(10));
    assert_eq!(retry_f.domains, vec!["a.test"]);
    assert_eq!(retry_f.message, "Forwarding ended with reason cancelled");
    trim_failure(&mut retry_f, Some(&mut retry_s), &mut DomainBudget::new(0));
    assert_eq!(retry_f.domains, Vec::<String>::new());
}

#[test]
fn source_settlement_progression_and_recovery_vs_permanent_loss_construction() {
    let mut crawl = sample_crawl();
    // Committed revision 1 with 3 pending links and 0 permanent losses.
    let f1 = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        3,
        &["pending.test"],
    );
    let mut s1 = settlement(0, "crawl-p0", 1, false);
    s1.lost_domains = vec![false];
    merge_confirmed_forwarding(&mut crawl, Some(f1), Some(s1)).unwrap();

    // Pure recovery when counted outbox drained and no permanent losses exist.
    let (rec_failure, rec_settlement) =
        build_recovery_settlement(0, run_id("crawl-p0"), Some(&crawl), None, 128)
            .expect("pending balance yields recovery");
    assert!(rec_failure.is_none());
    assert!(rec_settlement.recovered);
    assert_eq!(rec_settlement.revision, 2);

    // Higher-revision uncommitted failure with permanent loss supersedes committed revision 1.
    let unc_f = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        5,
        &["lost.test", "pending.test"],
    );
    let mut unc_s = settlement(0, "crawl-p0", 2, false);
    unc_s
        .lost
        .insert(ForwardingIncompleteReason::OverflowInboxFull, 2);
    unc_s.lost_domains = vec![true, false];

    let mut domains = ReportDomains::new(128);
    let (next, prior) = next_settlement(
        0,
        run_id("crawl-p0"),
        Some(&crawl),
        Some((&unc_s, &unc_f)),
        Some(&mut domains),
    );
    assert_eq!(next.revision, 3);
    assert_eq!(prior, PreviousBalance::Pending(3));
    assert_eq!(domains.keys, BTreeSet::from(["lost.test".to_owned()]));

    // finish_incomplete_settlement under Missing prior evidence carries prior Pending lower bound
    // and marks count_unknown + truncated.
    let mut all = domains.clone();
    all.insert("fresh.test");
    let (built_f, built_s) = finish_incomplete_settlement(IncompleteSettlementInput {
        source_partition: 0,
        source_run_id: run_id("crawl-p0"),
        reason: ForwardingIncompleteReason::DeadlineExceeded,
        detail: "stalled".to_owned(),
        lost: 1,
        pending: 0,
        prior_evidence: PriorBalanceEvidence::Missing,
        prior,
        settlement: next,
        lost_domains: domains,
        all_domains: all,
    });
    assert_eq!(built_f.undelivered_count, 6); // prior lost(2) + fresh lost(1) + prior pending(3)
    assert!(built_s.count_unknown);
    assert!(built_f.domains_truncated);

    // Recovery construction with permanent losses produces residual incomplete record, not recovered=true.
    let (loss_failure, loss_settlement) = build_recovery_settlement(
        0,
        run_id("crawl-p0"),
        Some(&crawl),
        Some((&unc_s, &unc_f)),
        128,
    )
    .expect("pending balance with permanent loss yields residual record");
    let loss_failure = loss_failure.expect("permanent loss retains incomplete record");
    assert!(!loss_settlement.recovered);
    assert_eq!(loss_settlement.revision, 3);
    assert_eq!(loss_failure.undelivered_count, 2);
    assert_eq!(loss_failure.domains, vec!["lost.test"]);
    assert_eq!(loss_settlement.lost_domains, vec![true]);

    // Settled source yields None from build_recovery_settlement.
    merge_confirmed_forwarding(&mut crawl, None, Some(rec_settlement)).unwrap();
    assert!(build_recovery_settlement(0, run_id("crawl-p0"), Some(&crawl), None, 128).is_none());
}

#[test]
fn run_report_projection_handles_uncertain_legacy_excess_and_primary_error_nesting() {
    let mut crawl = sample_crawl();
    let legacy = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::DeadlineExceeded,
        7,
        &["legacy.test"],
    );
    let typed = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        4,
        &["typed.test"],
    );
    let mut s = settlement(0, "crawl-p0", 1, false);
    s.lost
        .insert(ForwardingIncompleteReason::OverflowInboxFull, 1);
    s.lost_domains = vec![false];
    s.unclassified = Some(Box::new(legacy));
    crawl.incomplete_forwards = vec![typed];
    crawl.forwarding_settlements = vec![s];

    // Primary error absent: creates EndingError with multi-cause `causes` array and uncertain total.
    let mut report = blank_report();
    apply_incomplete_forwards_to_report(&mut report, &crawl);
    assert_eq!(report.completeness, Completeness::Incomplete);
    let err = report.error.as_ref().expect("ending error attached");
    assert_eq!(err.code, PARTITION_FORWARD_INCOMPLETE.name);
    // 1 lost + 3 pending + 3 excess legacy (7 - 4) = 7.
    assert_eq!(err.details["undelivered_count"], json!(7));
    assert_eq!(err.details["undelivered_count_unknown"], json!(true));
    assert_eq!(err.details["domains"], json!(["legacy.test", "typed.test"]));
    assert_eq!(err.details["causes"].as_array().unwrap().len(), 3);

    // Primary error present: nests forwarding details under `partition_forward_incomplete`.
    let mut nested_report = blank_report();
    nested_report.error = Some(EndingError {
        code: "crawl_aborted".to_owned(),
        message: "aborted".to_owned(),
        details: Map::new(),
    });
    apply_incomplete_forwards_to_report(&mut nested_report, &crawl);
    let primary = nested_report.error.as_ref().unwrap();
    assert_eq!(primary.code, "crawl_aborted");
    assert_eq!(
        primary.details[PARTITION_FORWARD_INCOMPLETE.name]["undelivered_count"],
        json!(7)
    );
}

#[tokio::test]
async fn mixed_minor_wire_compat_and_lead_user_store_deferred_round_trip() {
    // 1. Legacy unclassified failure (no settlement) survives typed failure and re-emerges on recovery.
    let mut crawl = sample_crawl();
    let legacy = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::DeadlineExceeded,
        5,
        &["old.test"],
    );
    merge_forwarding(
        &mut crawl,
        [legacy.clone()],
        [],
        ForwardingUpdate::Confirmed,
    );
    let typed = failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        2,
        &["new.test"],
    );
    let mut s1 = settlement(0, "crawl-p0", 1, false);
    s1.lost_domains = vec![false];
    merge_forwarding(&mut crawl, [typed], [s1], ForwardingUpdate::Confirmed);
    assert_eq!(
        crawl.forwarding_settlements[0]
            .unclassified
            .as_deref()
            .map(|r| r.undelivered_count),
        Some(5)
    );
    let s2 = settlement(0, "crawl-p0", 2, true);
    merge_forwarding(&mut crawl, [], [s2.clone()], ForwardingUpdate::Confirmed);
    assert_eq!(crawl.incomplete_forwards.len(), 1);
    assert_eq!(crawl.incomplete_forwards[0].domains, vec!["old.test"]);

    // Projecting status puts independent recovery in `recovery` slot so earlier minors see legacy failure.
    let status = project_forwarder_status(None, &crawl, &run_id("crawl-p0"), 0).unwrap();
    assert!(status.settlement.is_none());
    assert_eq!(status.recovery.as_ref().map(|r| r.revision), Some(2));
    assert_eq!(
        status.incomplete.as_ref().unwrap().domains,
        vec!["old.test"]
    );

    // Validating that status normalizes independent `recovery` into `settlement` while preserving `incomplete`.
    let normalized = validate_forward_status_response(status, &run_id("crawl-p0"), 0)
        .expect("valid compat reply");
    assert!(normalized.recovery.is_none());
    assert_eq!(normalized.settlement.as_ref().map(|r| r.revision), Some(2));
    assert_eq!(
        normalized.incomplete.as_ref().unwrap().domains,
        vec!["old.test"]
    );

    // 2. Single-slot ForwarderClosed refusal is accepted, while duplicate ForwarderClosed in both slots is rejected.
    let single_refusal = ForwardStatusResponse {
        pending: 0,
        incomplete: Some(build_incomplete_record(
            0,
            run_id("crawl-p0"),
            ForwardingIncompleteReason::ForwarderClosed,
            "closed".to_owned(),
            3,
            ReportDomains::new(64),
        )),
        refused: None,
        settlement: None,
        recovery: None,
    };
    assert!(
        validate_forward_status_response(single_refusal.clone(), &run_id("crawl-p0"), 0).is_ok()
    );
    let invalid_double_refusal = ForwardStatusResponse {
        refused: single_refusal.incomplete.clone(),
        ..single_refusal
    };
    assert_eq!(
        validate_forward_status_response(invalid_double_refusal, &run_id("crawl-p0"), 0)
            .unwrap_err()
            .code(),
        ProtocolFailure::InvalidParams.name()
    );

    // 3. Minimal wire JSON omits default/optional settlement fields identically.
    let wire_json = serde_json::to_value(&s2).expect("invariant: encodes");
    assert_eq!(
        wire_json,
        json!({
            "source_partition": 0,
            "source_run_id": "crawl-p0",
            "revision": 2,
            "recovered": true
        })
    );

    // 4. Lead UserStore round-trip preserves Lead-only deferred balances across restarts.
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let store = UserStore::open(
        env.home().join("0.1").join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    let mut persisted = sample_crawl();
    let mut deferred = settlement(0, "crawl-p0", 4, false);
    deferred.lost_domains = vec![false];
    deferred.deferred = Some(ForwardingOutcome::Recovered);
    persisted.incomplete_forwards = vec![failure(
        0,
        "crawl-p0",
        ForwardingIncompleteReason::Cancelled,
        2,
        &["a.test"],
    )];
    persisted.forwarding_settlements = vec![deferred];

    save_record(&store, persisted.clone()).await.unwrap();
    let loaded = load_record(&store, &persisted.crawl_id)
        .await
        .unwrap()
        .expect("saved record loads");
    assert_eq!(loaded, persisted);
    assert_eq!(
        loaded.forwarding_settlements[0].deferred,
        Some(ForwardingOutcome::Recovered)
    );
    owner.stop().await;
}
