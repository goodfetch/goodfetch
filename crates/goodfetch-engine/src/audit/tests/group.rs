//! Daemon group Audit log storage, tagging, per-member deduplication, and
//! hash-chain tamper property tests (ADRs 0055 and 0067, issue 671).

use std::time::{Duration, SystemTime};

use goodfetch_protocol::audit::{
    AUDIT_LOG_ANCHOR, AUDIT_LOG_PRUNED, Actor, AuditVerified, SECRET_REFERENCE_USED,
};
use goodfetch_protocol::group::PeerAuditEntry;
use goodfetch_test_support::{TestEnv, runtime};
use jiff::SignedDuration;
use proptest::prelude::*;
use serde_json::json;

use super::export::{joined, jsonl};
use super::{at, broken, log, log_and_sequence, now, origin, tamper};
use crate::audit::{AuditLog, MemberAppendOutcome, verify_exported};

/// Entries received from Group members land in the Lead Daemon's Audit log
/// tagged with their sending member, verify intact, and deduplicate retries
/// even after reopening the log from disk.
///
/// Covers: story:4-73
#[test]
fn member_entries_are_tagged_verified_and_deduplicated_across_reopen() {
    let env = TestEnv::in_memory();
    let audit = log(&env);
    audit.set_group_member(Some("lead".to_owned()));

    let peer_entry = |seq: u64, label: &str| PeerAuditEntry {
        member_sequence: seq,
        time: SystemTime::from(now()),
        kind: SECRET_REFERENCE_USED.name.to_owned(),
        actor: Actor::Engine,
        surface: None,
        layer: None,
        run_id: None,
        details: json!({ "label": label }),
        chained: true,
    };

    runtime().block_on(async {
        let local = audit
            .record(
                &origin(),
                &SECRET_REFERENCE_USED,
                json!({ "label": "lead-1" }),
                now(),
            )
            .await
            .unwrap();
        assert_eq!(local.group_member.as_deref(), Some("lead"));

        let first = audit
            .record_from_member("member-a".to_owned(), peer_entry(1, "a-1"))
            .await
            .unwrap();
        assert!(matches!(
            first,
            MemberAppendOutcome::Appended {
                highest_member_sequence: 1,
                ..
            }
        ));

        let dup = audit
            .record_from_member("member-a".to_owned(), peer_entry(1, "a-1"))
            .await
            .unwrap();
        assert_eq!(
            dup,
            MemberAppendOutcome::Duplicate {
                highest_member_sequence: 1
            }
        );

        let second = audit
            .record_from_member("member-b".to_owned(), peer_entry(1, "b-1"))
            .await
            .unwrap();
        assert!(matches!(
            second,
            MemberAppendOutcome::Appended {
                highest_member_sequence: 1,
                ..
            }
        ));
    });

    // Reopen from disk and retry member-a's seq 1: must still deduplicate.
    let reopened = log(&env);
    runtime().block_on(async {
        let dup_after_reopen = reopened
            .record_from_member("member-a".to_owned(), peer_entry(1, "a-1"))
            .await
            .unwrap();
        assert_eq!(
            dup_after_reopen,
            MemberAppendOutcome::Duplicate {
                highest_member_sequence: 1
            }
        );
    });

    assert!(reopened.verify().unwrap().intact);
    let exported = reopened.export().unwrap();
    assert_eq!(exported.len(), 3);
    assert_eq!(exported[0].entry.group_member.as_deref(), Some("lead"));
    assert_eq!(exported[1].entry.group_member.as_deref(), Some("member-a"));
    assert_eq!(exported[2].entry.group_member.as_deref(), Some("member-b"));
}

/// On a single machine (`group_member` unset), canonical JSON omits
/// `group_member` completely so single-machine hashes stay unchanged.
#[test]
fn single_machine_audit_entry_omits_group_member() {
    let env = TestEnv::in_memory();
    let audit = log(&env);
    assert_eq!(audit.group_member(), None);
    let entry = runtime()
        .block_on(audit.record(&origin(), &SECRET_REFERENCE_USED, json!({}), now()))
        .unwrap();
    assert_eq!(entry.group_member, None);
    let serialized = serde_json::to_value(&entry).unwrap();
    assert!(serialized.get("group_member").is_none());
}

/// Local retention maintenance rows (`audit.anchor` and `audit.pruned`) are
/// never returned by `entries_after` for forwarding and are refused if passed
/// to `record_from_member`, so a pruned Lead Daemon's verification stays
/// intact (ADR 0055, issue 671).
#[test]
fn local_maintenance_entries_are_excluded_from_entries_after_and_refused_from_members() {
    let member_env = TestEnv::in_memory();
    let member_audit = log(&member_env);
    member_audit.set_group_member(Some("member-a".to_owned()));

    let lead_env = TestEnv::in_memory();
    let lead_audit = log(&lead_env);
    lead_audit.set_group_member(Some("lead".to_owned()));

    let later = now().checked_add(SignedDuration::from_hours(48)).unwrap();
    runtime().block_on(async {
        member_audit
            .record(
                &origin(),
                &SECRET_REFERENCE_USED,
                json!({ "step": "old" }),
                now(),
            )
            .await
            .unwrap();
        let pruned = member_audit
            .prune(Duration::from_hours(24), None, later)
            .await
            .unwrap();
        assert!(pruned.is_some());
        member_audit
            .record(
                &origin(),
                &SECRET_REFERENCE_USED,
                json!({ "step": "fresh" }),
                later,
            )
            .await
            .unwrap();

        let forwardable = member_audit.entries_after(0).unwrap();
        assert_eq!(forwardable.len(), 1);
        assert_eq!(forwardable[0].kind, SECRET_REFERENCE_USED.name);
        assert_eq!(forwardable[0].details, json!({ "step": "fresh" }));

        // Prune Lead's own Audit log, then verify forged maintenance rows are refused.
        lead_audit
            .record(
                &origin(),
                &SECRET_REFERENCE_USED,
                json!({ "step": "lead-old" }),
                now(),
            )
            .await
            .unwrap();
        assert!(
            lead_audit
                .prune(Duration::from_hours(24), None, later)
                .await
                .unwrap()
                .is_some()
        );
        for kind in [AUDIT_LOG_ANCHOR.name, AUDIT_LOG_PRUNED.name] {
            let refused = lead_audit
                .record_from_member(
                    "member-a".to_owned(),
                    PeerAuditEntry {
                        member_sequence: 1,
                        time: SystemTime::from(later),
                        kind: kind.to_owned(),
                        actor: Actor::Engine,
                        surface: None,
                        layer: None,
                        run_id: None,
                        details: json!({ "through_sequence": 1, "last_pruned_hash": "00" }),
                        chained: true,
                    },
                )
                .await;
            assert!(refused.is_err(), "{kind} must be refused from a member");
        }
        assert!(lead_audit.verify().unwrap().intact);
    });
}

/// Builds a multi-member Daemon group Audit log of `count` entries interleaved
/// across `lead`, `member-a`, and `member-b`.
async fn written_group(env: &TestEnv, count: u64) -> AuditLog {
    let audit = log(env);
    audit.set_group_member(Some("lead".to_owned()));
    let mut seq_a = 0_u64;
    let mut seq_b = 0_u64;
    for index in 1..=count {
        match index % 3 {
            1 => {
                audit
                    .record(
                        &origin(),
                        &SECRET_REFERENCE_USED,
                        json!({ "reference": format!("vault:secret/s_{index}"), "domain": "example.com" }),
                        now(),
                    )
                    .await
                    .unwrap();
            }
            2 => {
                seq_a += 1;
                audit
                    .record_from_member(
                        "member-a".to_owned(),
                        PeerAuditEntry {
                            member_sequence: seq_a,
                            time: SystemTime::from(now()),
                            kind: SECRET_REFERENCE_USED.name.to_owned(),
                            actor: Actor::Engine,
                            surface: None,
                            layer: None,
                            run_id: None,
                            details: json!({ "reference": format!("vault:secret/s_{index}"), "domain": "example.com" }),
                            chained: true,
                        },
                    )
                    .await
                    .unwrap();
            }
            _ => {
                seq_b += 1;
                audit
                    .record_from_member(
                        "member-b".to_owned(),
                        PeerAuditEntry {
                            member_sequence: seq_b,
                            time: SystemTime::from(now()),
                            kind: SECRET_REFERENCE_USED.name.to_owned(),
                            actor: Actor::Engine,
                            surface: None,
                            layer: None,
                            run_id: None,
                            details: json!({ "reference": format!("vault:secret/s_{index}"), "domain": "example.com" }),
                            chained: true,
                        },
                    )
                    .await
                    .unwrap();
            }
        }
    }
    audit
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Positive control: an untouched multi-member Daemon group Audit log
    /// verifies intact both in SQLite and after JSONL export.
    /// Covers: story:4-73
    #[test]
    fn an_untouched_group_log_verifies_intact((count, _sequence) in log_and_sequence()) {
        let env = TestEnv::in_memory();
        let audit = runtime().block_on(written_group(&env, count));
        let expected = AuditVerified {
            intact: true,
            entries: count,
            first_broken: None,
        };
        prop_assert_eq!(audit.verify(), Ok(expected.clone()));
        let lines = jsonl(&audit.export().unwrap());
        prop_assert_eq!(verify_exported(&joined(&lines)), expected);
    }

    /// Editing `group_member` or entry details breaks the Daemon group chain
    /// at the edited sequence.
    /// Covers: story:4-73
    #[test]
    fn an_edited_group_entry_is_reported_at_its_sequence((count, sequence) in log_and_sequence()) {
        let env = TestEnv::in_memory();
        let audit = runtime().block_on(written_group(&env, count));
        tamper(&audit)
            .execute(
                "UPDATE entries SET entry = replace(entry, 'example.com', 'example.org') WHERE sequence = ?1",
                [at(sequence)],
            )
            .unwrap();

        prop_assert_eq!(audit.verify(), Ok(broken(count, sequence)));
    }

    /// Deleting an entry from a Daemon group Audit log breaks verification at
    /// that sequence.
    /// Covers: story:4-73
    #[test]
    fn a_deleted_group_entry_is_reported_at_its_sequence((count, sequence) in log_and_sequence()) {
        let env = TestEnv::in_memory();
        let audit = runtime().block_on(written_group(&env, count));
        tamper(&audit)
            .execute("DELETE FROM entries WHERE sequence = ?1", [at(sequence)])
            .unwrap();

        prop_assert_eq!(audit.verify(), Ok(broken(count - 1, sequence)));
    }

    /// Reordering an adjacent pair of entries in a Daemon group Audit log
    /// breaks verification at the first sequence of the pair.
    /// Covers: story:4-73
    #[test]
    fn a_reordered_group_pair_is_reported_at_its_first_sequence((count, sequence) in log_and_sequence()) {
        prop_assume!(sequence < count);
        let env = TestEnv::in_memory();
        let audit = runtime().block_on(written_group(&env, count));
        tamper(&audit)
            .execute_batch(&format!(
                "UPDATE entries SET sequence = -1 WHERE sequence = {sequence};
                 UPDATE entries SET sequence = {sequence} WHERE sequence = {sequence} + 1;
                 UPDATE entries SET sequence = {sequence} + 1 WHERE sequence = -1;"
            ))
            .unwrap();

        prop_assert_eq!(audit.verify(), Ok(broken(count, sequence)));
    }

    /// Truncating the tail of a Daemon group Audit log breaks verification at
    /// the first missing sequence recorded by the head file.
    /// Covers: story:4-73
    #[test]
    fn a_truncated_group_tail_is_reported_at_its_first_sequence((count, sequence) in log_and_sequence()) {
        let env = TestEnv::in_memory();
        let audit = runtime().block_on(written_group(&env, count));
        tamper(&audit)
            .execute("DELETE FROM entries WHERE sequence >= ?1", [at(sequence)])
            .unwrap();

        prop_assert_eq!(audit.verify(), Ok(broken(sequence - 1, sequence)));
    }
}
