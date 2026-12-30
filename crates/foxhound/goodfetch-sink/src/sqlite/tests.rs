//! The SQLite Sink's translation point: one named case per SQLite result
//! code it knows, and one it does not (ADR 0127).

use rstest::rstest;
use rusqlite::ffi;

use super::SqliteSink;
use crate::contract::{FailureKind, Primitives};
use crate::row_store::RowStoreDialect as _;

#[rstest]
#[case::busy(ffi::SQLITE_BUSY, FailureKind::Transient)]
#[case::locked(ffi::SQLITE_LOCKED, FailureKind::Transient)]
#[case::disk_full(ffi::SQLITE_FULL, FailureKind::Transient)]
#[case::io(ffi::SQLITE_IOERR, FailureKind::Transient)]
#[case::out_of_memory(ffi::SQLITE_NOMEM, FailureKind::Transient)]
#[case::read_only(ffi::SQLITE_READONLY, FailureKind::Auth)]
#[case::permission(ffi::SQLITE_PERM, FailureKind::Auth)]
#[case::authorization(ffi::SQLITE_AUTH, FailureKind::Auth)]
#[case::cannot_open(ffi::SQLITE_CANTOPEN, FailureKind::Gone)]
#[case::not_a_database(ffi::SQLITE_NOTADB, FailureKind::Gone)]
#[case::constraint(ffi::SQLITE_CONSTRAINT, FailureKind::RejectedRecords)]
#[case::too_big(ffi::SQLITE_TOOBIG, FailureKind::RejectedRecords)]
#[case::mismatch(ffi::SQLITE_MISMATCH, FailureKind::RejectedRecords)]
#[case::unknown_code(ffi::SQLITE_PROTOCOL, FailureKind::Unrecognized)]
fn sqlite_result_codes_become_delivery_failures(#[case] code: i32, #[case] expected: FailureKind) {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let sink = SqliteSink::new(rusqlite::Connection::open_in_memory().unwrap(), "records");
    let error = rusqlite::Error::SqliteFailure(ffi::Error::new(code), None);

    assert_eq!(sink.dialect().map_failure(error.into()).kind(), expected);
}

#[test]
fn a_failure_that_is_not_sqlites_is_unrecognized() {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let sink = SqliteSink::new(rusqlite::Connection::open_in_memory().unwrap(), "records");

    assert_eq!(
        sink.dialect()
            .map_failure(rusqlite::Error::InvalidQuery.into())
            .kind(),
        FailureKind::Unrecognized
    );
}

#[test]
fn a_schema_freeze_refusal_maps_to_rejected_records() {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let sink = SqliteSink::new(rusqlite::Connection::open_in_memory().unwrap(), "records");

    assert_eq!(
        sink.dialect()
            .map_failure(super::SqliteError::SchemaFrozen("extra".to_owned()))
            .kind(),
        FailureKind::RejectedRecords
    );
}

#[test]
fn a_concurrent_schema_drift_maps_to_transient() {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let sink = SqliteSink::new(rusqlite::Connection::open_in_memory().unwrap(), "records");

    assert_eq!(
        sink.dialect()
            .map_failure(super::SqliteError::SchemaDrift("price".to_owned()))
            .kind(),
        FailureKind::Transient
    );
}

#[test]
fn a_failed_write_leaves_the_declared_schema_and_discard_counts_for_the_retry() {
    use crate::{Batch, Delivered, RunCopy, Written};
    use goodfetch_protocol::foxhound::sink::{SchemaContract, SinkSchema};
    use serde_json::json;

    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let mut sink = SqliteSink::new(
        rusqlite::Connection::open_in_memory().unwrap(),
        "sale\"items",
    )
    .with_schema(SinkSchema {
        contract: Some(SchemaContract::DiscardValue),
        flatten: None,
    });
    let batch = Batch {
        run: RunCopy {
            run_id: "r1".to_owned(),
            run_epoch: 1,
        },
        dataset: "products".to_owned(),
        declared_schema: Some(json!({
            "type": "object",
            "properties": {"sku": {"type": "string"}}
        })),
        records: [Delivered::new(
            "r1",
            "out",
            "products",
            1,
            std::time::SystemTime::UNIX_EPOCH,
            json!({"sku": "a", "extra": 7}),
        )]
        .into(),
    };
    sink.probe(&batch.run).unwrap();
    sink.connection()
        .execute_batch(
            r#"CREATE TRIGGER reject_batch BEFORE INSERT ON "sale""items"
               BEGIN SELECT RAISE(ABORT, 'reject'); END;"#,
        )
        .unwrap();

    let failure = sink.write(&batch).unwrap_err();
    assert_eq!(failure.kind(), FailureKind::RejectedRecords);
    assert_eq!(sink.schema_changes(), []);
    assert_eq!(sink.schema_counters().discarded_values, 0);

    sink.connection()
        .execute_batch("DROP TRIGGER reject_batch")
        .unwrap();
    assert_eq!(sink.write(&batch).unwrap(), Written::Delivered);
    assert_eq!(sink.schema_counters().discarded_values, 1);
    let sku: String = sink
        .connection()
        .prepare_cached(r#"SELECT sku FROM "sale""items""#)
        .unwrap()
        .query_row([], |row| row.get(0))
        .unwrap();
    assert_eq!(sku, "a");
}
