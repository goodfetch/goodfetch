//! Row-store Sink parity tests across built-in SQL Sinks (and MongoDB in
//! subsequent tickets): canonical 11-column / 3-metadata-table alignment,
//! delivery-ID idempotency, uniform keyed-mode enforcement, scoped `history`
//! takeover reopening (including open-tombstone semantics), concurrent
//! multi-Run `replace` staging isolation, read-only ad-hoc `probe`, and
//! 0-Record Run-scoped `probe` fencing (ADR 0026, ADR 0129).

use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_protocol::foxhound::sink::{SchemaContract, SinkSchema, WriteMode};
use goodfetch_sink::{
    Batch, Delivered, DeliveryId, Driver, DuckDbSink, FailureKind, GuaranteeClass, Primitives as _,
    ProbeOutcome, RunCopy, SqliteSink, Status, Written,
};
use rusqlite::Connection;
use serde_json::json;

use crate::run_files::{commit_at, run_file};

const TARGET: &str = "items";
const SINK: &str = "warehouse";

const T1: &str = "2026-01-01T00:00:00Z";
const T2: &str = "2026-01-02T00:00:00Z";
const T3: &str = "2026-01-03T00:00:00Z";
const T4: &str = "2026-01-04T00:00:00Z";
const T5: &str = "2026-01-05T00:00:00Z";

const CANONICAL_SYSTEM_COLUMNS: [&str; 11] = [
    "_goodfetch_delivery_id",
    "_goodfetch_dataset",
    "_goodfetch_record_number",
    "_goodfetch_run_id",
    "_goodfetch_run_epoch",
    "_goodfetch_committed_at",
    "_goodfetch_meta",
    "_goodfetch_key",
    "_goodfetch_deleted",
    "_goodfetch_valid_from",
    "_goodfetch_valid_to",
];

fn copy(run_id: &str, run_epoch: u64) -> RunCopy {
    RunCopy {
        run_id: run_id.to_owned(),
        run_epoch,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "test opens SQLite directly to seed or inspect fixture database"
)]
fn open_sqlite(path: &std::path::Path) -> Connection {
    Connection::open(path).unwrap()
}

/// SQLite creates all 11 canonical system columns unconditionally in exact
/// canonical order (`_goodfetch_deleted` defaulting to `0` in `STRICT` mode)
/// and creates all 3 metadata tables (`_goodfetch_deliveries`,
/// `_goodfetch_delivery_log`, `_goodfetch_swaps`).
#[test]
fn sqlite_creates_canonical_11_system_columns_and_3_metadata_tables() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("canonical.sqlite");
    let run = run_file(&[]);
    commit_at(
        &run,
        "products",
        1,
        &[json!({ "sku": "a", "price": 10 })],
        T1,
    );

    let mut driver = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&db_path), TARGET),
        copy("run-1", 1),
        vec!["products".to_owned()],
    );
    assert_eq!(driver.deliver(&run).unwrap(), Status::Complete);
    drop(driver);

    let conn = open_sqlite(&db_path);
    #[expect(
        clippy::disallowed_methods,
        reason = "test inspects SQLite schema outside Shared paths"
    )]
    let cols: Vec<(String, String, Option<String>)> = conn
        .prepare("SELECT name, type, dflt_value FROM pragma_table_info('items') ORDER BY cid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let system_names: Vec<&str> = cols
        .iter()
        .take(CANONICAL_SYSTEM_COLUMNS.len())
        .map(|(n, _, _)| n.as_str())
        .collect();
    assert_eq!(system_names, CANONICAL_SYSTEM_COLUMNS);

    let deleted_col = cols
        .iter()
        .find(|(n, _, _)| n == "_goodfetch_deleted")
        .unwrap();
    assert_eq!(deleted_col.1, "INTEGER");
    assert_eq!(deleted_col.2.as_deref(), Some("0"));

    let deleted_val: i64 = conn
        .prepare_cached("SELECT _goodfetch_deleted FROM items")
        .unwrap()
        .query_row([], |r| r.get(0))
        .unwrap();
    assert_eq!(deleted_val, 0);

    for meta_table in [
        "_goodfetch_deliveries",
        "_goodfetch_delivery_log",
        "_goodfetch_swaps",
    ] {
        let count: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1")
            .unwrap()
            .query_row([meta_table], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "expected metadata table `{meta_table}`");
    }

    let delivery_cols: Vec<String> = conn
        .prepare_cached("SELECT name FROM pragma_table_info('_goodfetch_deliveries') ORDER BY cid")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(delivery_cols, vec!["target", "run_id", "run_epoch"]);

    let log_cols: Vec<String> = conn
        .prepare_cached(
            "SELECT name FROM pragma_table_info('_goodfetch_delivery_log') ORDER BY cid",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        log_cols,
        vec![
            "target",
            "delivery_id",
            "run_id",
            "run_epoch",
            "dataset",
            "record_number"
        ]
    );
}

/// SQLite tracks delivery IDs in `_goodfetch_delivery_log` so redelivering an
/// older `upsert` Record whose row was later overwritten does not clobber the
/// newer value, and `discard_row` Records are logged idempotently.
#[test]
fn sqlite_delivery_log_enforces_upsert_and_discard_row_idempotency() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("idemp.sqlite");

    // 1. Upsert redelivery after key overwrite must not revert newer value.
    let mut upsert_sink =
        SqliteSink::new(open_sqlite(&db_path), "upsert_items").with_mode(WriteMode::Upsert);
    let run = copy("run-upsert", 1);
    let _ = upsert_sink.probe(&run).unwrap();

    let rec1 = Delivered {
        delivery_id: DeliveryId::new("run-upsert", SINK, "products", 1),
        number: 1,
        committed_at: T1.to_owned(),
        value: json!({ "sku": "K1", "price": 10 }),
        key: Some(json!(["K1"])),
    };
    let rec2 = Delivered {
        delivery_id: DeliveryId::new("run-upsert", SINK, "products", 2),
        number: 2,
        committed_at: T2.to_owned(),
        value: json!({ "sku": "K1", "price": 25 }),
        key: Some(json!(["K1"])),
    };
    let batch1 = Batch {
        run: run.clone(),
        dataset: "products".to_owned(),
        declared_schema: None,
        records: Arc::from([rec1.clone()]),
    };
    let batch2 = Batch {
        run: run.clone(),
        dataset: "products".to_owned(),
        declared_schema: None,
        records: Arc::from([rec2]),
    };
    assert_eq!(upsert_sink.write(&batch1).unwrap(), Written::Delivered);
    assert_eq!(upsert_sink.write(&batch2).unwrap(), Written::Delivered);
    // Redeliver record 1 (its delivery_id was overwritten in `upsert_items` by record 2).
    assert_eq!(upsert_sink.write(&batch1).unwrap(), Written::Delivered);

    let price: i64 = upsert_sink
        .connection()
        .prepare_cached("SELECT price FROM upsert_items WHERE sku = 'K1'")
        .unwrap()
        .query_row([], |r| r.get(0))
        .unwrap();
    assert_eq!(
        price, 25,
        "redelivering older delivery_id must not revert upserted value"
    );

    // 2. DiscardRow records are recorded in `_goodfetch_delivery_log`.
    let mut discard_sink =
        SqliteSink::new(open_sqlite(&db_path), "discard_items").with_schema(SinkSchema {
            contract: Some(SchemaContract::DiscardRow),
            flatten: None,
        });
    let drun = copy("run-discard", 1);
    let _ = discard_sink.probe(&drun).unwrap();
    let d_batch = Batch {
        run: drun.clone(),
        dataset: "products".to_owned(),
        declared_schema: Some(json!({
            "type": "object",
            "properties": { "sku": { "type": "string" } }
        })),
        records: Arc::from([
            Delivered {
                delivery_id: DeliveryId::new("run-discard", SINK, "products", 1),
                number: 1,
                committed_at: T1.to_owned(),
                value: json!({ "sku": "ok" }),
                key: None,
            },
            Delivered {
                delivery_id: DeliveryId::new("run-discard", SINK, "products", 2),
                number: 2,
                committed_at: T2.to_owned(),
                value: json!({ "sku": "bad", "extra": 99 }),
                key: None,
            },
        ]),
    };
    assert_eq!(discard_sink.write(&d_batch).unwrap(), Written::Delivered);
    let probed = discard_sink.probe(&drun).unwrap();
    assert_eq!(
        probed.delivered.get("products"),
        Some(&2),
        "discarded row must still advance delivery watermark in _goodfetch_delivery_log"
    );
}

/// Direct `SqliteSink::write` in any keyed mode refuses a keyless Record with
/// `FailureKind::RejectedRecords`, matching PostgreSQL, MySQL, and DuckDB.
#[test]
fn sqlite_direct_write_refuses_keyless_records_in_keyed_modes() {
    for mode in [
        WriteMode::Upsert,
        WriteMode::InsertOnly,
        WriteMode::Replace,
        WriteMode::History,
    ] {
        #[expect(
            clippy::disallowed_methods,
            reason = "test opens in-memory SQLite directly"
        )]
        let conn = Connection::open_in_memory().unwrap();
        let mut sink = SqliteSink::new(conn, TARGET).with_mode(mode);
        let run = copy("run-keyless", 1);
        let _ = sink.probe(&run).unwrap();
        let batch = Batch {
            run,
            dataset: "products".to_owned(),
            declared_schema: None,
            records: Arc::from([Delivered {
                delivery_id: DeliveryId::new("run-keyless", SINK, "products", 1),
                number: 1,
                committed_at: T1.to_owned(),
                value: json!({ "sku": "no-key" }),
                key: None,
            }]),
        };
        let err = sink
            .write(&batch)
            .expect_err("keyed mode must refuse keyless Record");
        assert_eq!(
            sink.map_failure(err).kind(),
            FailureKind::RejectedRecords,
            "mode {mode:?} must map keyless Record refusal to RejectedRecords"
        );
    }
}

/// Scoped `WriteMode::History` takeover reopening on SQLite:
/// - reopens prior Run's latest version for keys deleted from stale epoch;
/// - does NOT reopen earlier closed versions of the same key when multiple
///   versions existed before takeover;
/// - does NOT touch untouched keys (including a key whose only rows are closed);
/// - does NOT reopen an earlier version when another Run already holds an open
///   version (live OR open tombstone `_goodfetch_deleted = 1, _goodfetch_valid_to IS NULL`);
/// - cleanly reverts a stale epoch's tombstone so the prior live version reopens.
#[test]
fn sqlite_scoped_history_takeover_and_open_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("hist_sqlite.sqlite");

    // Seed prior Run `run-0` with two versions of `k1` (v1 closed, v2 open),
    // one open version of `k_tomb_reverted`, one open version of `k_other_tomb`,
    // one open version of `k_concurrent`, and one untouched key `k_untouched`.
    let r0 = run_file(&[]);
    commit_at(&r0, "products", 1, &[json!({ "sku": "k1", "v": 1 })], T1);
    commit_at(&r0, "products", 2, &[json!({ "sku": "k1", "v": 2 })], T2);
    commit_at(
        &r0,
        "products",
        3,
        &[json!({ "sku": "k_tomb_reverted", "v": 10 })],
        T1,
    );
    commit_at(
        &r0,
        "products",
        4,
        &[json!({ "sku": "k_other_tomb", "v": 20 })],
        T1,
    );
    commit_at(
        &r0,
        "products",
        5,
        &[json!({ "sku": "k_concurrent", "v": 30 })],
        T1,
    );
    commit_at(
        &r0,
        "products",
        6,
        &[json!({ "sku": "k_untouched", "v": 40 })],
        T1,
    );
    let mut d0 = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&db_path), TARGET).with_mode(WriteMode::History),
        copy("run-0", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(d0.deliver(&r0).unwrap(), Status::Complete);
    drop(d0);

    // Manually insert an untouched closed-only key to prove takeover does not
    // scan unrelated keys across the table (old SQLite rowid bug).
    {
        let conn = open_sqlite(&db_path);
        conn.prepare_cached(
            "INSERT INTO items (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                'run-x/warehouse/products/1', 'products', 1,
                'run-x', 1, ?1, NULL, '[\"k_closed_only\"]', 0, ?1, ?2, 'k_closed_only', 99
            )",
        )
        .unwrap()
        .execute((T1, T2))
        .unwrap();
    }

    // Stale copy `run-1` epoch 1 writes:
    // - two versions of `k1` (v3, v4) closing run-0's v2;
    // - one version of `k_other_tomb` (v21) closing run-0's v20;
    // - one version of `k_concurrent` (v31) closing run-0's v30;
    // - one new key `k_only_stale` (v50).
    let r1_e1 = run_file(&[]);
    commit_at(&r1_e1, "products", 1, &[json!({ "sku": "k1", "v": 3 })], T3);
    commit_at(&r1_e1, "products", 2, &[json!({ "sku": "k1", "v": 4 })], T4);
    commit_at(
        &r1_e1,
        "products",
        3,
        &[json!({ "sku": "k_other_tomb", "v": 21 })],
        T3,
    );
    commit_at(
        &r1_e1,
        "products",
        4,
        &[json!({ "sku": "k_concurrent", "v": 31 })],
        T3,
    );
    commit_at(
        &r1_e1,
        "products",
        5,
        &[json!({ "sku": "k_only_stale", "v": 50 })],
        T3,
    );
    let mut d1_e1 = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&db_path), TARGET).with_mode(WriteMode::History),
        copy("run-1", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(d1_e1.deliver(&r1_e1).unwrap(), Status::Complete);
    drop(d1_e1);

    // Seed two SCD Type 2 open tombstones directly per ADR 0026:
    // 1. Stale epoch `run-1` epoch 1 soft-deleted `k_tomb_reverted` (closed v10 at T3, inserted open tombstone).
    // 2. Concurrent Run `run-2` epoch 1 soft-deleted `k_other_tomb` (closed v21 at T4, inserted open tombstone).
    {
        let conn = open_sqlite(&db_path);
        conn.prepare_cached(
            "UPDATE items SET _goodfetch_valid_to = ?1
             WHERE _goodfetch_dataset = 'products' AND _goodfetch_key = '[\"k_tomb_reverted\"]' AND _goodfetch_valid_to IS NULL",
        )
        .unwrap()
        .execute([T3])
        .unwrap();
        conn.prepare_cached(
            "INSERT INTO items (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                'run-1/warehouse/products/6', 'products', 6,
                'run-1', 1, ?1, NULL, '[\"k_tomb_reverted\"]', 1, ?1, NULL, 'k_tomb_reverted', 10
            )",
        )
        .unwrap()
        .execute([T3])
        .unwrap();
        conn.prepare_cached(
            "UPDATE items SET _goodfetch_valid_to = ?1
             WHERE _goodfetch_dataset = 'products' AND _goodfetch_key = '[\"k_other_tomb\"]' AND _goodfetch_valid_to IS NULL",
        )
        .unwrap()
        .execute([T4])
        .unwrap();
        conn.prepare_cached(
            "INSERT INTO items (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                'run-2/warehouse/products/1', 'products', 1,
                'run-2', 1, ?1, NULL, '[\"k_other_tomb\"]', 1, ?1, NULL, 'k_other_tomb', 21
            )",
        )
        .unwrap()
        .execute([T4])
        .unwrap();
    }

    // Concurrent Run `run-2` also rewrites `k_concurrent` (v32, open).
    let r2 = run_file(&[]);
    commit_at(
        &r2,
        "products",
        2,
        &[json!({ "sku": "k_concurrent", "v": 32 })],
        T4,
    );
    let mut d2 = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&db_path), TARGET).with_mode(WriteMode::History),
        copy("run-2", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(d2.deliver(&r2).unwrap(), Status::Complete);
    drop(d2);

    // Now `run-1` epoch 2 takes over via 0-Record probe!
    let mut d1_e2 = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&db_path), TARGET).with_mode(WriteMode::History),
        copy("run-1", 2),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(
        d1_e2.probe().unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    drop(d1_e2);

    // Verify exact post-takeover state!
    let conn = open_sqlite(&db_path);
    #[expect(
        clippy::disallowed_methods,
        reason = "test inspects SQLite history rows outside Shared paths"
    )]
    let rows: Vec<(String, i64, i64, Option<String>)> = conn
        .prepare(
            "SELECT sku, v, _goodfetch_deleted, _goodfetch_valid_to
             FROM items
             ORDER BY sku, v",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();

    assert_eq!(
        rows,
        vec![
            // k1: v1 stays closed, v2 (prior Run's latest) is reopened; v3 & v4 deleted.
            ("k1".into(), 1, 0, Some(T2.into())),
            ("k1".into(), 2, 0, None),
            // k_closed_only: untouched key stays closed (NOT erroneously reopened).
            ("k_closed_only".into(), 99, 0, Some(T2.into())),
            // k_concurrent: run-0's v30 stays closed; run-1's v31 deleted; run-2's v32 stays open.
            ("k_concurrent".into(), 30, 0, Some(T3.into())),
            ("k_concurrent".into(), 32, 0, None),
            // k_other_tomb: run-0's v20 stays closed (NOT resurrected); run-2's open tombstone stays open.
            ("k_other_tomb".into(), 20, 0, Some(T3.into())),
            ("k_other_tomb".into(), 21, 1, None),
            // k_tomb_reverted: run-1's stale tombstone deleted; run-0's live v10 reopened!
            ("k_tomb_reverted".into(), 10, 0, None),
            // k_untouched: untouched live key stays open.
            ("k_untouched".into(), 40, 0, None),
        ]
    );
}

/// DuckDB scoped `WriteMode::History` takeover reopening matches SQLite
/// identically across prior-Run versions, multiple versions, untouched keys,
/// concurrent rewrites, and open tombstones.
#[test]
fn duckdb_scoped_history_takeover_and_open_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("hist_duck.duckdb");
    let dsn = format!("duckdb://{}", db_path.display());

    let r0 = run_file(&[]);
    commit_at(&r0, "products", 1, &[json!({ "sku": "k1", "v": 1 })], T1);
    commit_at(&r0, "products", 2, &[json!({ "sku": "k1", "v": 2 })], T2);
    commit_at(
        &r0,
        "products",
        3,
        &[json!({ "sku": "k_tomb_reverted", "v": 10 })],
        T1,
    );
    commit_at(
        &r0,
        "products",
        4,
        &[json!({ "sku": "k_other_tomb", "v": 20 })],
        T1,
    );
    commit_at(
        &r0,
        "products",
        5,
        &[json!({ "sku": "k_concurrent", "v": 30 })],
        T1,
    );
    commit_at(
        &r0,
        "products",
        6,
        &[json!({ "sku": "k_untouched", "v": 40 })],
        T1,
    );
    let mut d0 = Driver::new(
        SINK,
        DuckDbSink::open(
            &dsn,
            TARGET,
            WriteMode::History,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-0", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(d0.deliver(&r0).unwrap(), Status::Complete);
    drop(d0);

    {
        let conn = duckdb::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                'run-x/warehouse/products/1', 'products', 1,
                'run-x', 1, ?, NULL, '[\"k_closed_only\"]', FALSE, ?, ?, 'k_closed_only', 99
            )",
            duckdb::params![T1, T1, T2],
        )
        .unwrap();
    }

    let r1_e1 = run_file(&[]);
    commit_at(&r1_e1, "products", 1, &[json!({ "sku": "k1", "v": 3 })], T3);
    commit_at(&r1_e1, "products", 2, &[json!({ "sku": "k1", "v": 4 })], T4);
    commit_at(
        &r1_e1,
        "products",
        3,
        &[json!({ "sku": "k_other_tomb", "v": 21 })],
        T3,
    );
    commit_at(
        &r1_e1,
        "products",
        4,
        &[json!({ "sku": "k_concurrent", "v": 31 })],
        T3,
    );
    commit_at(
        &r1_e1,
        "products",
        5,
        &[json!({ "sku": "k_only_stale", "v": 50 })],
        T3,
    );
    let mut d1_e1 = Driver::new(
        SINK,
        DuckDbSink::open(
            &dsn,
            TARGET,
            WriteMode::History,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-1", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(d1_e1.deliver(&r1_e1).unwrap(), Status::Complete);
    drop(d1_e1);

    {
        let conn = duckdb::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE items SET _goodfetch_valid_to = ?
             WHERE _goodfetch_dataset = 'products' AND _goodfetch_key = '[\"k_tomb_reverted\"]' AND _goodfetch_valid_to IS NULL",
            [T3],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO items (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                'run-1/warehouse/products/6', 'products', 6,
                'run-1', 1, ?, NULL, '[\"k_tomb_reverted\"]', TRUE, ?, NULL, 'k_tomb_reverted', 10
            )",
            duckdb::params![T3, T3],
        )
        .unwrap();
        conn.execute(
            "UPDATE items SET _goodfetch_valid_to = ?
             WHERE _goodfetch_dataset = 'products' AND _goodfetch_key = '[\"k_other_tomb\"]' AND _goodfetch_valid_to IS NULL",
            [T4],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO items (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                'run-2/warehouse/products/1', 'products', 1,
                'run-2', 1, ?, NULL, '[\"k_other_tomb\"]', TRUE, ?, NULL, 'k_other_tomb', 21
            )",
            duckdb::params![T4, T4],
        )
        .unwrap();
    }

    let r2 = run_file(&[]);
    commit_at(
        &r2,
        "products",
        2,
        &[json!({ "sku": "k_concurrent", "v": 32 })],
        T4,
    );
    let mut d2 = Driver::new(
        SINK,
        DuckDbSink::open(
            &dsn,
            TARGET,
            WriteMode::History,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-2", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(d2.deliver(&r2).unwrap(), Status::Complete);
    drop(d2);

    // 0-Record Run-scoped probe takeover by `run-1` epoch 2.
    let mut d1_e2 = Driver::new(
        SINK,
        DuckDbSink::open(
            &dsn,
            TARGET,
            WriteMode::History,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-1", 2),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(
        d1_e2.probe().unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    drop(d1_e2);

    let conn = duckdb::Connection::open(&db_path).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT sku, v, _goodfetch_deleted, _goodfetch_valid_to
             FROM items
             ORDER BY sku, v",
        )
        .unwrap();
    let rows: Vec<(String, i64, bool, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();

    assert_eq!(
        rows,
        vec![
            ("k1".into(), 1, false, Some(T2.into())),
            ("k1".into(), 2, false, None),
            ("k_closed_only".into(), 99, false, Some(T2.into())),
            ("k_concurrent".into(), 30, false, Some(T3.into())),
            ("k_concurrent".into(), 32, false, None),
            ("k_other_tomb".into(), 20, false, Some(T3.into())),
            ("k_other_tomb".into(), 21, true, None),
            ("k_tomb_reverted".into(), 10, false, None),
            ("k_untouched".into(), 40, false, None),
        ]
    );
}

/// Concurrent multi-Run `WriteMode::Replace` staging isolation on SQLite and
/// DuckDB: two Runs stage overlapping keys concurrently without clobbering
/// each other's staged entries before `finish`.
#[test]
fn sqlite_and_duckdb_isolate_concurrent_replace_staging_by_run_id() {
    let dir = tempfile::tempdir().unwrap();

    // --- SQLite ---
    let sq_path = dir.path().join("replace_iso.sqlite");
    let r_a = run_file(&[]);
    commit_at(
        &r_a,
        "products",
        1,
        &[
            json!({ "sku": "shared", "owner": "A1" }),
            json!({ "sku": "only-a", "owner": "A" }),
        ],
        T1,
    );
    let r_b = run_file(&[]);
    commit_at(
        &r_b,
        "products",
        1,
        &[
            json!({ "sku": "shared", "owner": "B1" }),
            json!({ "sku": "only-b", "owner": "B" }),
        ],
        T2,
    );
    let mut sq_a = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&sq_path), TARGET).with_mode(WriteMode::Replace),
        copy("run-a", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    let mut sq_b = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&sq_path), TARGET).with_mode(WriteMode::Replace),
        copy("run-b", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(sq_a.deliver(&r_a).unwrap(), Status::Complete);
    assert_eq!(sq_b.deliver(&r_b).unwrap(), Status::Complete);
    assert_eq!(sq_a.finish(), Status::Complete);
    assert_eq!(sq_a.delivered_count(), 2);
    {
        let conn = open_sqlite(&sq_path);
        #[expect(
            clippy::disallowed_methods,
            reason = "test inspects SQLite target rows outside Shared paths"
        )]
        let landed: Vec<(String, String)> = conn
            .prepare("SELECT sku, owner FROM items ORDER BY sku")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            landed,
            vec![
                ("only-a".into(), "A".into()),
                ("shared".into(), "A1".into())
            ]
        );
    }
    assert_eq!(sq_b.finish(), Status::Complete);
    assert_eq!(sq_b.delivered_count(), 2);
    {
        let conn = open_sqlite(&sq_path);
        #[expect(
            clippy::disallowed_methods,
            reason = "test inspects SQLite target rows outside Shared paths"
        )]
        let landed: Vec<(String, String)> = conn
            .prepare("SELECT sku, owner FROM items ORDER BY sku")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            landed,
            vec![
                ("only-b".into(), "B".into()),
                ("shared".into(), "B1".into())
            ]
        );
    }

    // --- DuckDB ---
    let dk_path = dir.path().join("replace_iso.duckdb");
    let dk_dsn = format!("duckdb://{}", dk_path.display());
    // Stage Run A, then stage Run B (same `shared` key!), then finish Run A
    // and confirm Run B did not delete Run A's `shared` staged row!
    let mut dk_a = Driver::new(
        SINK,
        DuckDbSink::open(
            &dk_dsn,
            TARGET,
            WriteMode::Replace,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-a", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(dk_a.deliver(&r_a).unwrap(), Status::Complete);
    drop(dk_a);

    let mut dk_b = Driver::new(
        SINK,
        DuckDbSink::open(
            &dk_dsn,
            TARGET,
            WriteMode::Replace,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-b", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(dk_b.deliver(&r_b).unwrap(), Status::Complete);
    drop(dk_b);

    let mut dk_first_fin = Driver::new(
        SINK,
        DuckDbSink::open(
            &dk_dsn,
            TARGET,
            WriteMode::Replace,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-a", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(dk_first_fin.finish(), Status::Complete);
    assert_eq!(dk_first_fin.delivered_count(), 2);
    drop(dk_first_fin);
    {
        let conn = duckdb::Connection::open(&dk_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT sku, owner FROM items ORDER BY sku")
            .unwrap();
        let landed: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            landed,
            vec![
                ("only-a".into(), "A".into()),
                ("shared".into(), "A1".into())
            ]
        );
    }

    let mut dk_second_fin = Driver::new(
        SINK,
        DuckDbSink::open(
            &dk_dsn,
            TARGET,
            WriteMode::Replace,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-b", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(dk_second_fin.finish(), Status::Complete);
    assert_eq!(dk_second_fin.delivered_count(), 2);
    drop(dk_second_fin);
    {
        let conn = duckdb::Connection::open(&dk_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT sku, owner FROM items ORDER BY sku")
            .unwrap();
        let landed: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            landed,
            vec![
                ("only-b".into(), "B".into()),
                ("shared".into(), "B1".into())
            ]
        );
    }
}

/// Ad-hoc `probe` with empty `run_id` stays strictly read-only without writing
/// to `_goodfetch_deliveries`, while a 0-Record Run-scoped `probe` atomically
/// bumps the epoch fence and surfaces `ProbeOutcome::Superseded` to older copies
/// on SQLite and DuckDB.
#[test]
fn sqlite_and_duckdb_probe_fencing_and_readonly_adhoc_probe() {
    let dir = tempfile::tempdir().unwrap();

    // --- SQLite ---
    let sq_path = dir.path().join("probe_fence.sqlite");
    let r1 = run_file(&[]);
    commit_at(&r1, "products", 1, &[json!({ "sku": "a" })], T1);
    let mut sq_e1 = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&sq_path), TARGET),
        copy("run-1", 1),
        vec!["products".to_owned()],
    );
    assert_eq!(sq_e1.deliver(&r1).unwrap(), Status::Complete);

    // Ad-hoc empty-Run probe must NOT insert an empty-run_id row into `_goodfetch_deliveries`.
    let mut sq_adhoc = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&sq_path), TARGET),
        copy("", 0),
        vec!["products".to_owned()],
    );
    assert_eq!(
        sq_adhoc.probe().unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    {
        let conn = open_sqlite(&sq_path);
        let empty_rows: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM _goodfetch_deliveries WHERE run_id = ''")
            .unwrap()
            .query_row([], |r| r.get(0))
            .unwrap();
        assert_eq!(
            empty_rows, 0,
            "ad-hoc probe must not write _goodfetch_deliveries"
        );
    }

    // 0-Record Run-scoped probe at epoch 2 fences out epoch 1 immediately.
    let mut sq_e2 = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&sq_path), TARGET),
        copy("run-1", 2),
        vec!["products".to_owned()],
    );
    assert_eq!(
        sq_e2.probe().unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );

    // Older copy probing again gets `ProbeOutcome::Superseded { run_epoch: 2 }`
    // and attempting delivery gets `Status::Superseded { run_epoch: 2 }`.
    let mut sq_e1_fresh = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&sq_path), TARGET),
        copy("run-1", 1),
        vec!["products".to_owned()],
    );
    assert_eq!(
        sq_e1_fresh.probe().unwrap(),
        ProbeOutcome::Superseded { run_epoch: 2 }
    );
    commit_at(&r1, "products", 2, &[json!({ "sku": "b" })], T5);
    assert_eq!(
        sq_e1.deliver(&r1).unwrap(),
        Status::Superseded { run_epoch: 2 }
    );

    // --- DuckDB ---
    let dk_path = dir.path().join("probe_fence.duckdb");
    let dk_dsn = format!("duckdb://{}", dk_path.display());
    let mut dk_e1 = Driver::new(
        SINK,
        DuckDbSink::open(
            &dk_dsn,
            TARGET,
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-1", 1),
        vec!["products".to_owned()],
    );
    let r1_dk = run_file(&[]);
    commit_at(&r1_dk, "products", 1, &[json!({ "sku": "a" })], T1);
    assert_eq!(dk_e1.deliver(&r1_dk).unwrap(), Status::Complete);
    drop(dk_e1);

    let mut dk_adhoc = Driver::new(
        SINK,
        DuckDbSink::open(
            &dk_dsn,
            TARGET,
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("", 0),
        vec!["products".to_owned()],
    );
    assert_eq!(
        dk_adhoc.probe().unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    drop(dk_adhoc);
    {
        let conn = duckdb::Connection::open(&dk_path).unwrap();
        let empty_rows: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM _goodfetch_deliveries WHERE run_id = ''")
            .unwrap()
            .query_row([], |r| r.get(0))
            .unwrap();
        assert_eq!(
            empty_rows, 0,
            "DuckDB ad-hoc probe must not write _goodfetch_deliveries"
        );
    }

    // 0-Record Run-scoped probe at epoch 2 fences out epoch 1 immediately.
    let mut dk_e2 = Driver::new(
        SINK,
        DuckDbSink::open(
            &dk_dsn,
            TARGET,
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-1", 2),
        vec!["products".to_owned()],
    );
    assert_eq!(
        dk_e2.probe().unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    drop(dk_e2);

    let mut dk_e1_fresh = Driver::new(
        SINK,
        DuckDbSink::open(
            &dk_dsn,
            TARGET,
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap(),
        copy("run-1", 1),
        vec!["products".to_owned()],
    );
    assert_eq!(
        dk_e1_fresh.probe().unwrap(),
        ProbeOutcome::Superseded { run_epoch: 2 }
    );
    assert_eq!(
        dk_e1_fresh.deliver(&r1_dk).unwrap(),
        Status::Superseded { run_epoch: 2 }
    );
    let _ = SystemTime::UNIX_EPOCH;
}
