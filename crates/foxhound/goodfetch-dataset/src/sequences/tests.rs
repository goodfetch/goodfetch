#![expect(
    clippy::disallowed_methods,
    reason = "a test's own statements, on no Shared path (ADR 0140)"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::mask::Masks;
use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
use goodfetch_protocol::foxhound::provenance::RecordProvenance;
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::records::{
    Committing, Query, acknowledge_sink, commit, prune_acknowledged, read, register_sink,
};
use crate::{Datasets, TABLES, prune_expired};

fn prov() -> RecordProvenance {
    serde_json::from_value(json!({ "request_id": "req-1" })).unwrap()
}

fn open_db(path: &Path, datasets: &Datasets) -> Connection {
    let conn = Connection::open(path).unwrap();
    for stmt in TABLES.statements {
        conn.execute(stmt, []).unwrap();
    }
    datasets.record(&conn).unwrap();
    conn
}

fn commit_value(conn: &Connection, datasets: &Datasets, ds: &str, value: &Value, at: SystemTime) {
    let work = CountedWork::default();
    let checked = datasets
        .check_pushed(ds, vec![RecordData::of(value).unwrap()], &work)
        .unwrap();
    let p = prov();
    let masks = Masks::new();
    commit(
        conn,
        Committing {
            request_id: "r1",
            url: "https://shop.test/",
            at: &at,
            provenance: &p,
            masks: &masks,
            work: &work,
            index: true,
        },
        &checked,
    )
    .unwrap();
}

fn commit_rejected(
    conn: &Connection,
    datasets: &Datasets,
    ds: &str,
    values: &[Value],
    at: SystemTime,
) {
    let work = CountedWork::default();
    let pushed: Vec<RecordData> = values.iter().map(|v| RecordData::of(v).unwrap()).collect();
    let refused = datasets.check_pushed(ds, pushed, &work).unwrap_err();
    let p = prov();
    let masks = Masks::new();
    commit(
        conn,
        Committing {
            request_id: "r2",
            url: "https://shop.test/",
            at: &at,
            provenance: &p,
            masks: &masks,
            work: &work,
            index: false,
        },
        &refused.staged,
    )
    .unwrap();
}

fn record_numbers(conn: &Connection, ds: &str) -> Vec<u64> {
    read(
        conn,
        Query {
            dataset: ds,
            after: 0,
            through: None,
            wall: None,
        },
        50,
    )
    .unwrap()
    .into_iter()
    .map(|r| r.number)
    .collect()
}

fn test_datasets() -> Datasets {
    Datasets::declare(&[
        DatasetDeclaration {
            name: "alpha".to_owned(),
            schema: Some(json!({ "type": "object", "required": ["v"] })),
            key: Vec::new(),
        },
        DatasetDeclaration {
            name: "beta".to_owned(),
            schema: None,
            key: Vec::new(),
        },
    ])
    .unwrap()
}

#[test]
fn numbers_advance_after_full_expiry_restart_and_erasure_of_last_row() {
    let env = TestEnv::in_memory();
    let file = env.folder().join("seq_expiry.sqlite");
    let datasets = test_datasets();
    let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let t1 = t0 + Duration::from_secs(60);

    {
        let conn = open_db(&file, &datasets);
        commit_value(&conn, &datasets, "alpha", &json!({ "v": 1 }), t0);
        commit_value(&conn, &datasets, "alpha", &json!({ "v": 2 }), t0);
        commit_value(&conn, &datasets, "alpha", &json!({ "v": 3 }), t0);
        commit_value(&conn, &datasets, "beta", &json!({ "b": 1 }), t0);

        let retentions = BTreeMap::from([("alpha".to_owned(), Duration::from_secs(10))]);
        assert_eq!(prune_expired(&conn, &retentions, t1).unwrap(), 3);
        assert_eq!(record_numbers(&conn, "alpha"), Vec::<u64>::new());
    }

    // Reopen after restart and commit another Record in alpha -> #4.
    let conn = Connection::open(&file).unwrap();
    commit_value(&conn, &datasets, "alpha", &json!({ "v": 4 }), t1);
    assert_eq!(record_numbers(&conn, "alpha"), vec![4]);

    // Rollback spends no number -> next commit gets #5.
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    commit_value(&conn, &datasets, "alpha", &json!({ "v": 99 }), t1);
    conn.execute_batch("ROLLBACK").unwrap();
    commit_value(&conn, &datasets, "alpha", &json!({ "v": 5 }), t1);
    assert_eq!(record_numbers(&conn, "alpha"), vec![4, 5]);

    // Erase the last row and commit again -> #6; beta advances independently to #2.
    conn.execute(
        "DELETE FROM records WHERE dataset = 'alpha' AND number = 5",
        [],
    )
    .unwrap();
    commit_value(&conn, &datasets, "alpha", &json!({ "v": 6 }), t1);
    commit_value(&conn, &datasets, "beta", &json!({ "b": 2 }), t1);
    assert_eq!(record_numbers(&conn, "alpha"), vec![4, 6]);
    assert_eq!(record_numbers(&conn, "beta"), vec![1, 2]);
}

#[test]
fn rejection_numbers_advance_independently_after_full_purge() {
    let env = TestEnv::in_memory();
    let file = env.folder().join("seq_rej.sqlite");
    let datasets = test_datasets();
    let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let conn = open_db(&file, &datasets);

    commit_value(&conn, &datasets, "alpha", &json!({ "v": 1 }), t0);
    commit_value(&conn, &datasets, "alpha", &json!({ "v": 2 }), t0);
    commit_rejected(
        &conn,
        &datasets,
        "alpha",
        &[json!({ "bad": 1 }), json!({ "bad": 2 })],
        t0,
    );

    // Purge all rejections and commit another -> #3, independent of Records (#2).
    conn.execute("DELETE FROM rejected_records WHERE dataset = 'alpha'", [])
        .unwrap();
    commit_rejected(&conn, &datasets, "alpha", &[json!({ "bad": 3 })], t0);

    let page = crate::rejections::page(&conn, "alpha", 0, None, |_, _| Ok(None)).unwrap();
    let numbers: Vec<u64> = page.records.into_iter().map(|r| r.number).collect();
    assert_eq!(numbers, vec![3]);
    assert_eq!(record_numbers(&conn, "alpha"), vec![1, 2]);
}

#[test]
fn allocation_respects_rows_and_sink_acknowledgements_ahead_of_the_saved_counters() {
    let env = TestEnv::in_memory();
    let datasets = test_datasets();
    let conn = open_db(&env.folder().join("stale.sqlite"), &datasets);
    let at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    commit_value(&conn, &datasets, "alpha", &json!({ "v": 1 }), at);
    acknowledge_sink(&conn, "alpha", "sink", 9).unwrap();
    commit_value(&conn, &datasets, "alpha", &json!({ "v": 2 }), at);
    commit_rejected(&conn, &datasets, "alpha", &[json!({ "bad": 1 })], at);

    conn.execute(
        "UPDATE dataset_sequences SET last_record_number = 1, last_rejected_number = 0
         WHERE dataset = 'alpha'",
        [],
    )
    .unwrap();
    commit_value(&conn, &datasets, "alpha", &json!({ "v": 3 }), at);
    commit_rejected(&conn, &datasets, "alpha", &[json!({ "bad": 2 })], at);

    assert_eq!(record_numbers(&conn, "alpha"), [1, 10, 11]);
    let page = crate::rejections::page(&conn, "alpha", 0, None, |_, _| Ok(None)).unwrap();
    assert_eq!(
        page.records
            .iter()
            .map(|row| row.number)
            .collect::<Vec<_>>(),
        [1, 2]
    );
}

#[test]
fn continuous_pruning_requires_age_and_all_sinks_and_preserves_sequence() {
    let env = TestEnv::in_memory();
    let file = env.folder().join("seq_continuous.sqlite");
    let datasets = test_datasets();
    let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let conn = open_db(&file, &datasets);

    commit_value(&conn, &datasets, "beta", &json!({ "i": 1 }), t0);
    commit_value(&conn, &datasets, "beta", &json!({ "i": 2 }), t0);

    // No Sink registered: removes nothing even past age threshold.
    assert_eq!(
        prune_acknowledged(&conn, t0 + Duration::from_secs(100)).unwrap(),
        0
    );

    // Outstanding Sink acknowledgement: removes nothing.
    register_sink(&conn, "beta", "sink_a").unwrap();
    register_sink(&conn, "beta", "sink_b").unwrap();
    acknowledge_sink(&conn, "beta", "sink_a", 2).unwrap();
    assert_eq!(
        prune_acknowledged(&conn, t0 + Duration::from_secs(100)).unwrap(),
        0
    );

    // All Sinks caught up, before age threshold: removes nothing.
    acknowledge_sink(&conn, "beta", "sink_b", 2).unwrap();
    assert_eq!(
        prune_acknowledged(&conn, t0 - Duration::from_secs(1)).unwrap(),
        0
    );

    // All Sinks caught up, after age threshold: removes both and next commit gets #3.
    assert_eq!(
        prune_acknowledged(&conn, t0 + Duration::from_secs(1)).unwrap(),
        2
    );
    commit_value(
        &conn,
        &datasets,
        "beta",
        &json!({ "i": 3 }),
        t0 + Duration::from_secs(2),
    );
    assert_eq!(record_numbers(&conn, "beta"), vec![3]);
}

#[test]
fn committing_records_and_rejections_runs_zero_sqlite_schema_queries() {
    use std::cell::Cell;

    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    thread_local! {
        static SCHEMA_QUERIES: Cell<u32> = const { Cell::new(0) };
    }

    let env = TestEnv::in_memory();
    let file = env.folder().join("seq_no_schema_query.sqlite");
    let datasets = test_datasets();
    let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let conn = open_db(&file, &datasets);

    // Warm statement cache with one commit first, then trace subsequent batch.
    commit_value(&conn, &datasets, "alpha", &json!({ "v": 1 }), t0);

    SCHEMA_QUERIES.with(|count| count.set(0));
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event: TraceEvent<'_>| {
            if let TraceEvent::Stmt(_, sql) = event
                && sql.contains("sqlite_schema")
            {
                SCHEMA_QUERIES.with(|count| count.set(count.get() + 1));
            }
        }),
    );

    let work = CountedWork::default();
    let checked = datasets
        .check_pushed(
            "alpha",
            vec![
                RecordData::of(&json!({ "v": 2 })).unwrap(),
                RecordData::of(&json!({ "v": 3 })).unwrap(),
                RecordData::of(&json!({ "v": 4 })).unwrap(),
            ],
            &work,
        )
        .unwrap();
    let p = prov();
    let masks = Masks::new();
    commit(
        &conn,
        Committing {
            request_id: "r-batch",
            url: "https://shop.test/",
            at: &t0,
            provenance: &p,
            masks: &masks,
            work: &work,
            index: true,
        },
        &checked,
    )
    .unwrap();
    commit_rejected(
        &conn,
        &datasets,
        "alpha",
        &[json!({ "bad": 1 }), json!({ "bad": 2 })],
        t0,
    );
    conn.trace_v2(TraceEventCodes::empty(), None);

    assert_eq!(
        SCHEMA_QUERIES.with(Cell::get),
        0,
        "F4 commit path must execute zero sqlite_schema queries"
    );
    assert_eq!(record_numbers(&conn, "alpha"), vec![1, 2, 3, 4]);
}
