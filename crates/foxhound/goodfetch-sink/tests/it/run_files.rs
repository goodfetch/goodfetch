//! Run files holding committed Records, written with the tables
//! `goodfetch-dataset` adds to every crawl's run file, and the SQLite
//! destination's rows read back.

use std::path::Path;

use goodfetch_sink::{RunCopy, SqliteSink};
use rusqlite::Connection;
use serde_json::Value;

/// The table every test delivers into.
pub(crate) const TARGET: &str = "records";

/// A run file in memory whose Datasets hold `records`, each a Dataset's
/// name and the values it committed, numbered from 1 in order.
pub(crate) fn run_file(records: &[(&str, Vec<Value>)]) -> Connection {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let connection = Connection::open_in_memory().unwrap();
    for statement in goodfetch_dataset::TABLES.statements {
        connection.execute_batch(statement).unwrap();
    }
    for (dataset, values) in records {
        commit(&connection, dataset, 1, values);
    }
    connection
}

/// Commits `values` to `dataset` of `run_file`, numbered from `first`.
pub(crate) fn commit(run_file: &Connection, dataset: &str, first: i64, values: &[Value]) {
    commit_at(run_file, dataset, first, values, "2026-01-05T09:00:00Z");
}

/// Commits `values` to `dataset` of `run_file`, numbered from `first`, at
/// the time `committed_at`, RFC 3339 in UTC.
pub(crate) fn commit_at(
    run_file: &Connection,
    dataset: &str,
    first: i64,
    values: &[Value],
    committed_at: &str,
) {
    let mut insert = run_file
        .prepare_cached(
            "INSERT INTO records (dataset, number, work_item, url, committed_at, data, schema_hash, provenance)
             VALUES (?1, ?2, 'request-1', 'https://shop.test/', ?4, ?3, NULL, '{\"request_id\":\"request-1\"}')",
        )
        .unwrap();
    for (number, value) in (first..).zip(values) {
        insert
            .execute((dataset, number, value.to_string(), committed_at))
            .unwrap();
    }
}

/// `count` values `{"item": "<prefix><n>"}`, from 1.
pub(crate) fn items(prefix: &str, count: u32) -> Vec<Value> {
    (1..=count)
        .map(|n| serde_json::json!({ "item": format!("{prefix}{n}") }))
        .collect()
}

/// The copy `run_epoch` of the Run `run-1`.
pub(crate) fn copy(run_epoch: u64) -> RunCopy {
    RunCopy {
        run_id: "run-1".to_owned(),
        run_epoch,
    }
}

/// The SQLite Sink on the destination file `destination`, opened anew as
/// a restarted engine opens it.
#[expect(
    clippy::disallowed_methods,
    reason = "test opens SQLite directly to seed or inspect fixture database"
)]
pub(crate) fn sink(destination: &Path) -> SqliteSink {
    SqliteSink::new(Connection::open(destination).unwrap(), TARGET)
}

/// One row of the destination's table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) delivery_id: String,
    pub(crate) run_id: String,
    pub(crate) run_epoch: u64,
    pub(crate) dataset: String,
    pub(crate) number: u64,
    pub(crate) committed_at: String,
    pub(crate) record: Value,
}

/// The non-system columns of `table` in `connection`, in column order.
pub(crate) fn user_columns(connection: &Connection, table: &str) -> Vec<String> {
    connection
        .prepare_cached("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
        .unwrap()
        .query_map([table], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .into_iter()
        .filter(|name| !name.starts_with("_goodfetch_"))
        .collect()
}

/// Reconstructs a JSON object from `user_cols` starting at `offset` in
/// `row`, omitting SQL `NULL` values.
pub(crate) fn user_record_of(
    row: &rusqlite::Row<'_>,
    user_cols: &[String],
    offset: usize,
) -> rusqlite::Result<Value> {
    let mut map = serde_json::Map::new();
    for (idx, name) in user_cols.iter().enumerate() {
        let value = match row.get_ref(offset + idx)? {
            rusqlite::types::ValueRef::Null => continue,
            rusqlite::types::ValueRef::Integer(i) => Value::from(i),
            rusqlite::types::ValueRef::Real(f) => Value::from(f),
            rusqlite::types::ValueRef::Text(bytes) => {
                let text = std::str::from_utf8(bytes)
                    .map_err(|error| rusqlite::Error::Utf8Error(offset + idx, error))?;
                Value::String(text.to_owned())
            }
            rusqlite::types::ValueRef::Blob(bytes) => Value::from(bytes.to_vec()),
        };
        map.insert(name.clone(), value);
    }
    Ok(Value::Object(map))
}

/// The destination's rows, in the order they were first written.
pub(crate) fn rows(destination: &Path) -> Vec<Row> {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let connection = Connection::open(destination).unwrap();
    let cols = user_columns(&connection, TARGET);
    let extra = if cols.is_empty() {
        String::new()
    } else {
        format!(
            ", {}",
            cols.iter()
                .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let sql = format!(
        "SELECT _goodfetch_delivery_id, _goodfetch_run_id, _goodfetch_run_epoch,
                _goodfetch_dataset, _goodfetch_record_number, _goodfetch_committed_at{extra}
         FROM \"{TARGET}\" ORDER BY rowid"
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
    )]
    let mut select = connection.prepare(&sql).unwrap();
    select
        .query_map((), |row| {
            let run_epoch: i64 = row.get(2)?;
            let number: i64 = row.get(4)?;
            Ok(Row {
                delivery_id: row.get(0)?,
                run_id: row.get(1)?,
                run_epoch: u64::try_from(run_epoch).unwrap(),
                dataset: row.get(3)?,
                number: u64::try_from(number).unwrap(),
                committed_at: row.get(5)?,
                record: user_record_of(row, &cols, 6)?,
            })
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The text of each row's record, reconstructed from its typed columns.
pub(crate) fn record_texts(destination: &Path) -> Vec<String> {
    rows(destination)
        .into_iter()
        .map(|row| row.record.to_string())
        .collect()
}

/// Each row's Dataset and number, in the order first written.
pub(crate) fn numbers(destination: &Path) -> Vec<(String, u64)> {
    rows(destination)
        .into_iter()
        .map(|row| (row.dataset, row.number))
        .collect()
}
