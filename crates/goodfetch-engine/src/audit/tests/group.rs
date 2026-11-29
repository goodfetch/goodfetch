//! Daemon group Audit log storage, tagging, and per-member deduplication
//! (ADR 0055, issue 671).

use std::time::SystemTime;

use goodfetch_protocol::audit::{Actor, SECRET_REFERENCE_USED};
use goodfetch_protocol::group::PeerAuditEntry;
use goodfetch_test_support::{TestEnv, runtime};
use serde_json::json;

use super::{log, now, origin};
use crate::audit::MemberAppendOutcome;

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
            .record_from_member("worker-a".to_owned(), peer_entry(1, "a-1"))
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
            .record_from_member("worker-a".to_owned(), peer_entry(1, "a-1"))
            .await
            .unwrap();
        assert_eq!(
            dup,
            MemberAppendOutcome::Duplicate {
                highest_member_sequence: 1
            }
        );

        let second = audit
            .record_from_member("worker-b".to_owned(), peer_entry(1, "b-1"))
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

    // Reopen from disk and retry worker-a's seq 1: must still deduplicate.
    let reopened = log(&env);
    runtime().block_on(async {
        let dup_after_reopen = reopened
            .record_from_member("worker-a".to_owned(), peer_entry(1, "a-1"))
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
    assert_eq!(exported[1].entry.group_member.as_deref(), Some("worker-a"));
    assert_eq!(exported[2].entry.group_member.as_deref(), Some("worker-b"));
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
