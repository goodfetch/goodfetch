//! Unit tests for indexed batch execution, Frontier duplicate-proof
//! correlation, delivery-order streaming, pinned snapshots, retry without new
//! positions, and SHA-256 continuity-chain cursors (spec #4753, #4819, #4820).

use std::collections::BTreeMap;
use std::time::SystemTime;

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::egress::Policy;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_frontier::payload::TABLES as PAYLOAD_TABLES;
use goodfetch_frontier::{
    BOUNDS_TABLES, Patterns, RULES_TABLES, SCOPE_TABLES, Scope, ScopeStrategy, VISITED_TABLES,
    sitemap, syndication, trap_links,
};
use goodfetch_protocol::foxhound::batch::{
    BatchDeliveryKind, BatchInput, DatasetRecordRef, DatasetSequence, DeliveryCursor,
    InputPosition, PositionCorrelation,
};
use goodfetch_protocol::foxhound::frontier::{HttpMethod, NotAddedReason};
use goodfetch_protocol::foxhound::outcomes::{
    AttemptError, CrawlRequestOutcome, Ending, OutcomeKind, OutcomeRequest,
};
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::batch_ledger::{
    BatchMeta, CallerAuthority, TABLES as BATCH_TABLES, admit_inputs, authorize_batch,
    count_positions, encode_cursor, init_meta, is_batch_run, positions_for_work_items,
    read_deliveries_after, read_meta, read_snapshot_entries, read_snapshot_head,
    record_missing_outcomes, record_work_item_outcome, snapshot_is_complete, verify_cursor,
    verify_snapshot_pin, work_item_ids_for_positions,
};
use crate::invariants::fixture::{PAGE_DECLARED, within};
use crate::labels::TABLES as LABEL_TABLES;
use crate::start::tests::{Reply, crawl, dependencies, run_folder};
use crate::work_items::{
    self, Changed, Failure, Positions, TABLES as WORK_ITEMS_TABLES, Unsuccessful,
};

fn open_batch_db() -> Connection {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let conn = Connection::open_in_memory().expect("in-memory SQLite opens");
    for tables in [
        &SCOPE_TABLES,
        &BOUNDS_TABLES,
        &VISITED_TABLES,
        &RULES_TABLES,
        &PAYLOAD_TABLES,
        &sitemap::TABLES,
        &syndication::TABLES,
        &trap_links::TABLES,
        &PAGE_DECLARED,
        &LABEL_TABLES,
        &WORK_ITEMS_TABLES,
        &BATCH_TABLES,
    ] {
        for stmt in tables.statements {
            conn.execute_batch(stmt).expect("table DDL succeeds");
        }
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS run (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            epoch INTEGER NOT NULL DEFAULT 1
        );
        INSERT INTO run (id, epoch) VALUES (1, 1);
        CREATE TABLE IF NOT EXISTS records (
            dataset TEXT NOT NULL,
            number INTEGER NOT NULL,
            work_item TEXT NOT NULL,
            PRIMARY KEY (dataset, number)
        );",
    )
    .expect("test run/records tables created");
    conn
}

fn input_url(url: &str) -> BatchInput {
    BatchInput {
        url: url.to_owned(),
        label: None,
        payload: None,
        method: HttpMethod::default(),
        headers: BTreeMap::new(),
        body: None,
        key: None,
        priority: 0,
        forefront: false,
    }
}

fn open_scope() -> Scope {
    Scope::new(ScopeStrategy::All, Patterns::default(), Patterns::default())
}

fn empty_policy() -> Policy {
    let empty: [&str; 0] = [];
    Policy::new(&["*"], &empty).unwrap()
}

fn insert_outcome(conn: &Connection, work_item: &str, url: &str, kind: &OutcomeKind) {
    let pos: i64 = conn
        .prepare_cached("SELECT coalesce(max(position), 0) + 1 FROM outcomes")
        .unwrap()
        .query_row([], |r| r.get(0))
        .unwrap();
    let ending = match kind {
        OutcomeKind::Failed => Ending::Failed {
            error: AttemptError {
                attempt: 1,
                code: "fetch_failed".to_owned(),
                message: "synthetic failure".to_owned(),
                details: Map::new(),
            },
        },
        _ => Ending::Succeeded {
            records: Vec::new(),
            nothing_committed: None,
            not_added: Vec::new(),
        },
    };
    let outcome = CrawlRequestOutcome {
        position: u64::try_from(pos).unwrap(),
        request: OutcomeRequest {
            id: work_item.to_owned(),
            url: url.to_owned(),
            label: "page".to_owned(),
            depth: 0,
        },
        attempts: 1,
        errors: Vec::new(),
        ended_at: SystemTime::UNIX_EPOCH,
        ending,
    };
    conn.prepare_cached(
        "INSERT INTO outcomes (position, work_item, kind, label, attempts, outcome)
         VALUES (?1, ?2, ?3, 'page', 1, ?4)",
    )
    .unwrap()
    .execute((
        pos,
        work_item,
        kind.as_str(),
        serde_json::to_string(&outcome).unwrap(),
    ))
    .unwrap();
}

#[test]
fn starting_an_ended_batch_again_returns_its_receipts_and_latest_delivery_bound() {
    let env = TestEnv::new();
    let params = json!({
        "run_id": "batch-again",
        "inputs": [{ "url": "invalid" }, { "url": "https://shop.test/page/1" }],
        "settings": {
            "fetch": { "tier": "http" },
            "network": { "resolve": goodfetch_memory_site::resolve(["shop.test"]) },
        },
    });

    let (opened, repeated) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let opened = client
                .call("batch.start", params.clone(), &mut |_| Reply::Silent)
                .await;
            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "batch-again" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(finished.get("error").is_none(), "{finished}");
            let repeated = client
                .call("batch.start", params, &mut |_| Reply::Silent)
                .await;
            (opened, repeated)
        },
    );

    assert_eq!(opened["result"]["initial_upper_bound"], 1, "{opened}");
    assert_eq!(repeated["result"]["initial_upper_bound"], 2, "{repeated}");
    assert_eq!(repeated["result"]["accepted_positions"], 2);
    assert_eq!(
        repeated["result"]["positions"],
        opened["result"]["positions"]
    );
}

#[test]
fn non_batch_run_reports_false_and_rejects_access() {
    let conn = open_batch_db();
    assert!(!is_batch_run(&conn).unwrap());
    assert!(read_meta(&conn).unwrap().is_none());

    let run_id = RunId::parse("run-non-batch").unwrap();
    let caller = CallerAuthority {
        principal: "os_user",
        account_id: None,
    };
    let err = authorize_batch(&run_id, None, &caller).unwrap_err();
    assert_eq!(err.code(), "run_not_found");
}

#[test]
fn five_input_batch_correlates_proven_duplicates_and_delivers_fast_before_slow() {
    let conn = open_batch_db();
    init_meta(
        &conn,
        &BatchMeta {
            owner_principal: "os_user".to_owned(),
            owner_account_id: None,
            detached: false,
            default_label: "page".to_owned(),
        },
    )
    .unwrap();
    assert!(is_batch_run(&conn).unwrap());

    let invariants = within(&conn, open_scope()).unwrap();
    let policy = Policy::new(&["*"], &["denied.example"]).unwrap();
    let work = CountedWork::default();
    let mut positions = Positions::of(&conn).unwrap();

    // 5 inputs: [slow A, fast B, B#frag (duplicate), invalid URL, denied C]
    let inputs = vec![
        input_url("https://allowed.example/slow-a"),
        input_url("https://allowed.example/fast-b"),
        input_url("https://allowed.example/fast-b#frag"),
        input_url("://not-a-valid-url"),
        input_url("https://denied.example/secret"),
    ];
    let admitted = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &inputs,
        "page",
    )
    .unwrap();
    assert_eq!(admitted.first_position, InputPosition(0));
    assert_eq!(admitted.receipts.len(), 5);

    // Position 0 (slow A) and position 1 (fast B) admitted as distinct work items.
    let a_id = match &admitted.receipts[0].correlation {
        PositionCorrelation::Admitted { crawl_request_id } => crawl_request_id.as_str().to_owned(),
        other => panic!("expected Admitted for pos 0, got {other:?}"),
    };
    let b_id = match &admitted.receipts[1].correlation {
        PositionCorrelation::Admitted { crawl_request_id } => crawl_request_id.as_str().to_owned(),
        other => panic!("expected Admitted for pos 1, got {other:?}"),
    };
    assert_ne!(a_id, b_id);

    // Position 2 (B#frag) correlates to B via proven Frontier identity proof.
    match &admitted.receipts[2].correlation {
        PositionCorrelation::DuplicateOf {
            original_crawl_request_id,
            original_position,
            proof,
        } => {
            assert_eq!(original_crawl_request_id.as_str(), b_id);
            assert_eq!(*original_position, Some(InputPosition(1)));
            assert_ne!(proof.matched_identity, "");
        }
        other => panic!("expected DuplicateOf for pos 2, got {other:?}"),
    }

    // Position 3 (invalid URL) and position 4 (denied C) delivered immediately.
    assert!(matches!(
        admitted.receipts[3].correlation,
        PositionCorrelation::InvalidInput { .. }
    ));
    assert_eq!(
        admitted.receipts[4].correlation,
        PositionCorrelation::Refused {
            reason: NotAddedReason::DomainPolicy
        }
    );
    assert_eq!(admitted.upper_bound_delivery, 2);

    // The indexed columns must agree with the receipt even for fields the
    // reader takes directly from correlation_json.
    let mismatches: i64 = conn
        .prepare_cached(
            "SELECT count(*) FROM batch_positions
             WHERE crawl_request_id IS NOT json_extract(correlation_json, '$.crawl_request_id')
                OR duplicate_of_request_id IS NOT json_extract(correlation_json, '$.original_crawl_request_id')
                OR duplicate_proof_identity IS NOT json_extract(correlation_json, '$.proof.matched_identity')
                OR refusal_reason IS NOT CASE json_extract(correlation_json, '$.kind')
                     WHEN 'refused' THEN json_extract(correlation_json, '$.reason') END
                OR invalid_reason IS NOT CASE json_extract(correlation_json, '$.kind')
                     WHEN 'invalid_input' THEN json_extract(correlation_json, '$.reason') END",
        )
        .unwrap()
        .query_row([], |row| row.get(0))
        .unwrap();
    assert_eq!(mismatches, 0);

    // Same URL with a distinct explicit key is NOT falsely joined by URL.
    let mut keyed_b = input_url("https://allowed.example/fast-b");
    keyed_b.key = Some("distinct-key".to_owned());
    let extra = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &[keyed_b],
        "page",
    )
    .unwrap();
    assert_eq!(extra.first_position, InputPosition(5));
    match &extra.receipts[0].correlation {
        PositionCorrelation::Admitted { crawl_request_id } => {
            assert_ne!(crawl_request_id.as_str(), b_id);
        }
        other => panic!("distinct key must be Admitted, not URL-joined: {other:?}"),
    }

    // Fast B finishes while slow A is still pending -> both pos 1 and pos 2 deliver now!
    insert_outcome(
        &conn,
        &b_id,
        "https://allowed.example/fast-b",
        &OutcomeKind::Succeeded,
    );
    record_work_item_outcome(&conn, &b_id).unwrap();

    let deliveries = read_deliveries_after(&conn, 0, 20).unwrap();
    assert_eq!(deliveries.len(), 4);
    assert_eq!(deliveries[0].position, InputPosition(3));
    assert_eq!(deliveries[0].kind, BatchDeliveryKind::InvalidInput);
    assert_eq!(deliveries[1].position, InputPosition(4));
    assert_eq!(deliveries[1].kind, BatchDeliveryKind::Refused);
    assert_eq!(deliveries[2].position, InputPosition(1));
    assert_eq!(deliveries[2].kind, BatchDeliveryKind::Outcome);
    assert_eq!(deliveries[3].position, InputPosition(2));
    assert_eq!(deliveries[3].kind, BatchDeliveryKind::Outcome);
    assert!(deliveries.iter().all(|d| d.position != InputPosition(0)));
}

#[test]
fn unavailable_original_exposes_refusal_alone_and_auth_blocks_foreign_caller() {
    let conn = open_batch_db();
    init_meta(
        &conn,
        &BatchMeta {
            owner_principal: "os_user".to_owned(),
            owner_account_id: Some("acct-1".to_owned()),
            detached: false,
            default_label: "page".to_owned(),
        },
    )
    .unwrap();

    // Reauthorization refuses mismatched principal or account before disclosing metadata.
    let run_id = RunId::parse("run-auth-check").unwrap();
    let meta = read_meta(&conn).unwrap();
    let foreign_principal = CallerAuthority {
        principal: "token_holder",
        account_id: Some("acct-1".to_owned()),
    };
    assert_eq!(
        authorize_batch(&run_id, meta.as_ref(), &foreign_principal)
            .unwrap_err()
            .code(),
        "run_not_found"
    );
    let foreign_account = CallerAuthority {
        principal: "os_user",
        account_id: Some("acct-2".to_owned()),
    };
    assert_eq!(
        authorize_batch(&run_id, meta.as_ref(), &foreign_account)
            .unwrap_err()
            .code(),
        "run_not_found"
    );
    let owner = CallerAuthority {
        principal: "os_user",
        account_id: Some("acct-1".to_owned()),
    };
    authorize_batch(&run_id, meta.as_ref(), &owner).unwrap();

    // Admit original URL, then delete its work_items row to simulate an unavailable original
    // while its Frontier visited fingerprint remains.
    let invariants = within(&conn, open_scope()).unwrap();
    let policy = empty_policy();
    let work = CountedWork::default();
    let mut positions = Positions::of(&conn).unwrap();

    let first = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &[input_url("https://allowed.example/gone-original")],
        "page",
    )
    .unwrap();
    let orig_id = match &first.receipts[0].correlation {
        PositionCorrelation::Admitted { crawl_request_id } => crawl_request_id.as_str().to_owned(),
        other => panic!("expected Admitted, got {other:?}"),
    };
    conn.prepare_cached("DELETE FROM work_items WHERE id = ?1")
        .unwrap()
        .execute([&orig_id])
        .unwrap();

    // Submitting a duplicate whose original work item is unavailable must expose Refused alone.
    let dup = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &[input_url("https://allowed.example/gone-original#dup")],
        "page",
    )
    .unwrap();
    assert_eq!(
        dup.receipts[0].correlation,
        PositionCorrelation::Refused {
            reason: NotAddedReason::Duplicate
        }
    );
    let deliveries = read_deliveries_after(&conn, 0, 10).unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].position, InputPosition(1));
    assert_eq!(deliveries[0].kind, BatchDeliveryKind::Refused);
}

fn settle_across_datasets(conn: &Connection, id: &str) {
    conn.prepare_cached(
        "INSERT INTO records (dataset, number, work_item) VALUES ('items', 2, ?1), ('items', 1, ?1), ('alpha', 3, ?1)",
    )
    .unwrap()
    .execute([id])
    .unwrap();
    insert_outcome(
        conn,
        id,
        "https://allowed.example/many",
        &OutcomeKind::Succeeded,
    );
    record_work_item_outcome(conn, id).unwrap();
}

fn ordered_record_refs() -> Vec<DatasetRecordRef> {
    vec![
        DatasetRecordRef {
            dataset: "alpha".to_owned(),
            sequence: DatasetSequence(3),
        },
        DatasetRecordRef {
            dataset: "items".to_owned(),
            sequence: DatasetSequence(1),
        },
        DatasetRecordRef {
            dataset: "items".to_owned(),
            sequence: DatasetSequence(2),
        },
    ]
}

#[test]
fn delivery_records_zero_one_and_multiple_record_refs() {
    let conn = open_batch_db();
    init_meta(
        &conn,
        &BatchMeta {
            owner_principal: "os_user".to_owned(),
            owner_account_id: None,
            detached: false,
            default_label: "page".to_owned(),
        },
    )
    .unwrap();
    let invariants = within(&conn, open_scope()).unwrap();
    let policy = empty_policy();
    let work = CountedWork::default();
    let mut positions = Positions::of(&conn).unwrap();

    let admitted = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &[
            input_url("https://allowed.example/zero"),
            input_url("https://allowed.example/one"),
            input_url("https://allowed.example/many"),
        ],
        "page",
    )
    .unwrap();
    let ids: Vec<String> = admitted
        .receipts
        .iter()
        .map(|r| match &r.correlation {
            PositionCorrelation::Admitted { crawl_request_id } => {
                crawl_request_id.as_str().to_owned()
            }
            other => panic!("expected Admitted, got {other:?}"),
        })
        .collect();

    // 0 records for ids[0]
    insert_outcome(
        &conn,
        &ids[0],
        "https://allowed.example/zero",
        &OutcomeKind::Succeeded,
    );
    record_work_item_outcome(&conn, &ids[0]).unwrap();

    // 1 record for ids[1]
    conn.prepare_cached("INSERT INTO records (dataset, number, work_item) VALUES ('pages', 1, ?1)")
        .unwrap()
        .execute([&ids[1]])
        .unwrap();
    insert_outcome(
        &conn,
        &ids[1],
        "https://allowed.example/one",
        &OutcomeKind::Succeeded,
    );
    record_work_item_outcome(&conn, &ids[1]).unwrap();

    // N records across multiple datasets for ids[2]
    settle_across_datasets(&conn, &ids[2]);

    let rows = read_deliveries_after(&conn, 0, 10).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].record_refs, Vec::<DatasetRecordRef>::new());
    assert_eq!(
        rows[1].record_refs,
        vec![DatasetRecordRef {
            dataset: "pages".to_owned(),
            sequence: DatasetSequence(1),
        }]
    );
    assert_eq!(rows[2].record_refs, ordered_record_refs());
}

#[test]
fn admitting_a_duplicate_after_settlement_delivers_the_outcome_and_ordered_record_refs() {
    let conn = open_batch_db();
    let invariants = within(&conn, open_scope()).unwrap();
    let policy = empty_policy();
    let work = CountedWork::default();
    let mut positions = Positions::of(&conn).unwrap();
    let first = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &[input_url("https://allowed.example/many")],
        "page",
    )
    .unwrap();
    let PositionCorrelation::Admitted { crawl_request_id } = &first.receipts[0].correlation else {
        panic!("expected an admitted original");
    };
    settle_across_datasets(&conn, crawl_request_id.as_str());
    let original = read_deliveries_after(&conn, 0, 1).unwrap().pop().unwrap();

    let late = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &[input_url("https://allowed.example/many#late")],
        "page",
    )
    .unwrap();
    assert_eq!(late.upper_bound_delivery, 2);
    let appended = read_deliveries_after(&conn, original.delivery_seq, 10).unwrap();
    assert_eq!(appended.len(), 1);
    assert_eq!(appended[0].delivery_seq, 2);
    assert_eq!(appended[0].position, InputPosition(1));
    assert_eq!(appended[0].kind, BatchDeliveryKind::Outcome);
    assert_eq!(appended[0].correlation, late.receipts[0].correlation);
    assert!(matches!(
        appended[0].correlation,
        PositionCorrelation::DuplicateOf {
            original_position: Some(InputPosition(0)),
            ..
        }
    ));
    assert!(original.outcome.is_some());
    assert_eq!(appended[0].outcome, original.outcome);
    assert_eq!(appended[0].record_refs, ordered_record_refs());
    assert_eq!(appended[0].record_refs, original.record_refs);
    assert!(!appended[0].attempt_superseded);
}

#[test]
fn retry_supersedes_without_creating_new_position_and_pinned_snapshot_stays_isolated() {
    let conn = open_batch_db();
    init_meta(
        &conn,
        &BatchMeta {
            owner_principal: "os_user".to_owned(),
            owner_account_id: None,
            detached: false,
            default_label: "page".to_owned(),
        },
    )
    .unwrap();
    let invariants = within(&conn, open_scope()).unwrap();
    let policy = empty_policy();
    let work = CountedWork::default();
    let mut positions = Positions::of(&conn).unwrap();

    let admitted = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &[
            input_url("https://allowed.example/retry-me"),
            input_url("https://allowed.example/retry-me#dup"),
            input_url("https://allowed.example/ok"),
        ],
        "page",
    )
    .unwrap();
    let retry_id = match &admitted.receipts[0].correlation {
        PositionCorrelation::Admitted { crawl_request_id } => crawl_request_id.as_str().to_owned(),
        other => panic!("expected Admitted, got {other:?}"),
    };
    let ok_id = match &admitted.receipts[2].correlation {
        PositionCorrelation::Admitted { crawl_request_id } => crawl_request_id.as_str().to_owned(),
        other => panic!("expected Admitted, got {other:?}"),
    };

    // Lease and fail retry_id; succeed ok_id.
    let leased = work_items::lease(&conn, std::slice::from_ref(&retry_id)).unwrap();
    let mut changed = Changed::default();
    work_items::end(
        &conn,
        &retry_id,
        leased[0].lease_epoch,
        Unsuccessful::Failed(Failure {
            code: "fetch_failed".to_owned(),
            message: "transient".to_owned(),
            details: Map::new(),
        }),
        SystemTime::UNIX_EPOCH,
        &mut changed,
    )
    .unwrap();
    record_work_item_outcome(&conn, &retry_id).unwrap();

    insert_outcome(
        &conn,
        &ok_id,
        "https://allowed.example/ok",
        &OutcomeKind::Succeeded,
    );
    record_work_item_outcome(&conn, &ok_id).unwrap();

    // Open pinned snapshot page 1 BEFORE concurrent append and retry.
    let (pin_delivery, pin_digest, pin_positions) = read_snapshot_head(&conn).unwrap();
    assert_eq!(pin_delivery, 3);
    assert_eq!(pin_positions, 3);
    verify_snapshot_pin(&conn, pin_delivery, pin_digest.as_deref())
        .unwrap()
        .unwrap();
    assert!(snapshot_is_complete(&conn, pin_delivery, pin_positions).unwrap());

    let page1 = read_snapshot_entries(&conn, pin_delivery, pin_positions, None, 2).unwrap();
    assert_eq!(page1.len(), 2);
    assert_eq!(page1[0].position, InputPosition(0));
    assert!(!page1[0].attempt_superseded);
    assert_eq!(
        page1[0].outcome.as_ref().unwrap().ending.kind(),
        OutcomeKind::Failed
    );
    assert_eq!(page1[1].position, InputPosition(1));
    assert!(!page1[1].attempt_superseded);

    // Concurrently append a new input AND retry position 0 (which shares retry_id with pos 1).
    let appended = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &[input_url("https://allowed.example/appended-later")],
        "page",
    )
    .unwrap();
    assert_eq!(appended.first_position, InputPosition(3));

    let candidates = work_item_ids_for_positions(&conn, &[InputPosition(0)]).unwrap();
    assert_eq!(candidates, vec![retry_id.clone()]);
    let eligible = work_items::filter_readmittable_ids(&conn, &candidates, false).unwrap();
    assert_eq!(eligible, vec![retry_id.clone()]);
    let retried_ids =
        work_items::readmit_ids(&conn, &eligible, false, &mut Changed::default()).unwrap();
    assert_eq!(retried_ids, vec![retry_id.clone()]);
    let retried_positions = positions_for_work_items(&conn, &retried_ids).unwrap();
    assert_eq!(retried_positions, vec![InputPosition(0), InputPosition(1)]);
    // Retry must NOT allocate any new position (still 4 = 3 initial + 1 appended).
    assert_eq!(count_positions(&conn).unwrap(), 4);

    // Retried attempt now succeeds -> emits superseding deliveries for pos 0 and pos 1!
    insert_outcome(
        &conn,
        &retry_id,
        "https://allowed.example/retry-me",
        &OutcomeKind::Succeeded,
    );
    record_work_item_outcome(&conn, &retry_id).unwrap();

    // Finishing the pinned snapshot sees ONLY position 2 (appended pos 3 and retry invisible).
    let page2 = read_snapshot_entries(
        &conn,
        pin_delivery,
        pin_positions,
        Some(InputPosition(1)),
        10,
    )
    .unwrap();
    assert_eq!(page2.len(), 1);
    assert_eq!(page2[0].position, InputPosition(2));
    let pinned_pos0 = read_snapshot_entries(&conn, pin_delivery, pin_positions, None, 1).unwrap();
    assert_eq!(
        pinned_pos0[0].outcome.as_ref().unwrap().ending.kind(),
        OutcomeKind::Failed
    );
    assert!(!pinned_pos0[0].attempt_superseded);

    // Opening a fresh snapshot sees all 4 positions and the superseded Succeeded outcome!
    let (fresh_delivery, fresh_digest, fresh_positions) = read_snapshot_head(&conn).unwrap();
    assert_eq!(fresh_delivery, 5);
    assert_eq!(fresh_positions, 4);
    verify_snapshot_pin(&conn, fresh_delivery, fresh_digest.as_deref())
        .unwrap()
        .unwrap();
    let fresh_rows =
        read_snapshot_entries(&conn, fresh_delivery, fresh_positions, None, 10).unwrap();
    assert_eq!(fresh_rows.len(), 4);
    assert!(fresh_rows[0].attempt_superseded);
    assert_eq!(
        fresh_rows[0].outcome.as_ref().unwrap().ending.kind(),
        OutcomeKind::Succeeded
    );
    assert!(fresh_rows[1].attempt_superseded);
    assert_eq!(
        fresh_rows[1].outcome.as_ref().unwrap().ending.kind(),
        OutcomeKind::Succeeded
    );
    assert!(fresh_rows[3].delivery_seq.is_none());
}

#[test]
fn cursor_survives_clean_epoch_migration_but_breaks_on_checkpoint_rollback() {
    let conn = open_batch_db();
    init_meta(
        &conn,
        &BatchMeta {
            owner_principal: "os_user".to_owned(),
            owner_account_id: None,
            detached: false,
            default_label: "page".to_owned(),
        },
    )
    .unwrap();
    let invariants = within(&conn, open_scope()).unwrap();
    let policy = empty_policy();
    let work = CountedWork::default();
    let mut positions = Positions::of(&conn).unwrap();

    // Admit 7 invalid URLs so we get 7 committed deliveries in sequence.
    let inputs: Vec<BatchInput> = (1..=7).map(|i| input_url(&format!("://bad-{i}"))).collect();
    admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &inputs,
        "page",
    )
    .unwrap();

    let run_id = RunId::parse("run-cursor-chain").unwrap();
    let rows = read_deliveries_after(&conn, 0, 10).unwrap();
    assert_eq!(rows.len(), 7);
    let cursor7 = encode_cursor(&run_id, rows[6].delivery_seq, &rows[6].chain_digest);
    // A snapshot pinned before the writer was consolidated must still resume.
    let pinned = "21f74b0fd518e46bf44e89ab2a26f3cd5cc527b13cd92f3821d82597e26e2cca";
    assert_eq!(verify_snapshot_pin(&conn, 7, Some(pinned)).unwrap(), Ok(()));

    // Clean writer-epoch migration (epoch 1 -> 2) with identical history preserves cursor!
    conn.prepare_cached("UPDATE run SET epoch = 2 WHERE id = 1")
        .unwrap()
        .execute([])
        .unwrap();
    assert_eq!(verify_cursor(&conn, &run_id, &cursor7).unwrap(), Ok(7));

    // Foreign Run ID, zero sequence, or malformed token is rejected.
    let other_run = RunId::parse("run-other").unwrap();
    assert!(verify_cursor(&conn, &other_run, &cursor7).unwrap().is_err());
    assert!(
        verify_cursor(&conn, &run_id, &DeliveryCursor("not-base64!!!".to_owned()))
            .unwrap()
            .is_err()
    );

    // Simulate Checkpoint rollback replacing delivery #7 with a different event at same seq #7.
    conn.prepare_cached("DELETE FROM batch_deliveries WHERE delivery_seq = 7")
        .unwrap()
        .execute([])
        .unwrap();
    let replacement_inputs = vec![input_url("://replaced-7")];
    admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &replacement_inputs,
        "page",
    )
    .unwrap();

    // Same (run_id, delivery_seq = 7) now has a different chain_digest -> cursor_invalid!
    let err = verify_cursor(&conn, &run_id, &cursor7)
        .unwrap()
        .expect_err("Checkpoint rollback replacing delivery #7 must invalidate cursor");
    assert!(
        err.reason.contains("continuity digest"),
        "unexpected rejection reason: {}",
        err.reason
    );
}

fn assert_refused_without_positions(method: &str, mut params: Value) {
    let env = TestEnv::new();
    params["run_id"] = json!("batch-missing");
    let refused = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| client.call(method, params, &mut |_| Reply::Silent).await,
    );

    assert_eq!(
        refused["error"]["data"]["code"], "invalid_params",
        "{refused}"
    );
    assert!(
        !run_folder(&env, "batch-missing")
            .join("run.sqlite")
            .exists()
    );
}

#[test]
fn malformed_envelope_and_invalid_page_caps_are_refused_with_zero_positions() {
    assert_refused_without_positions("batch.start", json!({ "inputs": [] }));
}

#[rstest]
#[case::delivery_zero_limit("batch.deliver", json!({"limit": 0}))]
#[case::delivery_excessive_limit("batch.deliver", json!({"limit": 1025}))]
#[case::delivery_zero_bytes("batch.deliver", json!({"limit": 10, "max_bytes": 0}))]
#[case::snapshot_zero_limit("batch.snapshot", json!({"limit": 0}))]
#[case::snapshot_excessive_limit("batch.snapshot", json!({"limit": 1025}))]
#[case::snapshot_zero_bytes("batch.snapshot", json!({"limit": 10, "max_bytes": 0}))]
fn invalid_page_caps_are_refused_before_run_lookup(#[case] method: &str, #[case] caps: Value) {
    assert_refused_without_positions(method, caps);
}

#[rstest]
#[case::delivery("batch.deliver", "items")]
#[case::snapshot("batch.snapshot", "entries")]
fn valid_page_caps_return_the_committed_position(#[case] method: &str, #[case] rows: &str) {
    let env = TestEnv::new();
    let page = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "batch.start",
                    json!({"run_id": "batch-page", "inputs": [{"url": "invalid"}]}),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("error").is_none(), "{started}");
            client
                .call(
                    method,
                    json!({"run_id": "batch-page", "limit": 10, "max_bytes": 1024}),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    assert!(page.get("error").is_none(), "{page}");
    assert_eq!(page["result"][rows][0]["position"], 0, "{page}");
}

#[test]
fn record_missing_outcomes_skips_already_delivered_correlated_positions() {
    let conn = open_batch_db();
    let invariants = within(&conn, open_scope()).unwrap();
    let policy = empty_policy();
    let work = CountedWork::default();
    let mut positions = Positions::of(&conn).unwrap();

    // Position 0 admitted, position 1 duplicate of position 0.
    let admitted = admit_inputs(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        &work,
        &[
            input_url("https://example.test/a"),
            input_url("https://example.test/a#dup"),
        ],
        "page",
    )
    .unwrap();
    let wid = match &admitted.receipts[0].correlation {
        PositionCorrelation::Admitted { crawl_request_id } => crawl_request_id.0.clone(),
        other => panic!("expected admitted, got {other:?}"),
    };

    insert_outcome(
        &conn,
        &wid,
        "https://example.test/a",
        &OutcomeKind::Succeeded,
    );

    // Emit initial deliveries for both correlated positions, then simulate
    // partial recovery where position 1's delivery was missing.
    record_work_item_outcome(&conn, &wid).unwrap();
    conn.prepare_cached("UPDATE batch_positions SET latest_delivery_seq = NULL WHERE position = 1")
        .unwrap()
        .execute([])
        .unwrap();
    conn.prepare_cached("DELETE FROM batch_deliveries WHERE position = 1")
        .unwrap()
        .execute([])
        .unwrap();

    // Partial recovery must emit ONLY for lagging position 1 (no spurious
    // attempt_superseded delivery for already-delivered position 0).
    record_missing_outcomes(&conn).unwrap();
    let rows = read_deliveries_after(&conn, 0, 10).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].position, InputPosition(0));
    assert!(!rows[0].attempt_superseded);
    assert_eq!(rows[1].position, InputPosition(1));
    assert!(!rows[1].attempt_superseded);
}

#[test]
fn batch_retry_reports_interrupted_before_returning_zero() {
    let env = TestEnv::new();
    let run_id = "batch-interrupted-zero";

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "batch.start",
                    json!({
                        "run_id": run_id,
                        "inputs": [{ "url": "invalid" }],
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("error").is_none(), "{started}");
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut |_| {
                    Reply::Silent
                })
                .await;
            assert!(finished.get("error").is_none(), "{finished}");
        },
    );

    let db = run_folder(&env, run_id).join("run.sqlite");
    #[expect(
        clippy::disallowed_methods,
        reason = "test mutates persisted run lifecycle to simulate an interrupted batch Run"
    )]
    let conn = Connection::open(&db).unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "test updates persisted run lifecycle directly on its fixture database"
    )]
    conn.execute("UPDATE run SET lifecycle = 'running'", [])
        .unwrap();
    drop(conn);

    let reply = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call("batch.retry", json!({ "run_id": run_id }), &mut |_| {
                    Reply::Silent
                })
                .await
        },
    );
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("run_interrupted"),
        "{reply}"
    );
}
