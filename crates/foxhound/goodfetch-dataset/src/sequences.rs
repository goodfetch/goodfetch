//! Monotonic per-Dataset sequence counters (ADR 0103, spec #4876):
//! `dataset_sequences` records each Dataset's last assigned committed Record
//! number (`last_record_number`) and last assigned committed rejection number
//! (`last_rejected_number`) atomically inside the committing attempt's write
//! transaction, without retaining erased payloads or sort values. A rollback
//! spends no number, and full expiry, erasure, or restart never resets either
//! sequence.

use std::collections::BTreeSet;

use rusqlite::{CachedStatement, Connection};

const NEXT_RECORD_SQL: &str = "INSERT INTO dataset_sequences (dataset, last_record_number, last_rejected_number)
     VALUES (
         ?1,
         max(
             coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0),
             coalesce((SELECT max(acknowledged_number) FROM sink_acknowledgements WHERE dataset = ?1), 0)
         ) + 1,
         0
     )
     ON CONFLICT (dataset) DO UPDATE SET
         last_record_number = max(
             dataset_sequences.last_record_number,
             coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0),
             coalesce((SELECT max(acknowledged_number) FROM sink_acknowledgements WHERE dataset = ?1), 0)
         ) + 1
     RETURNING last_record_number";

const LEGACY_NEXT_RECORD_SQL: &str = "SELECT max(
         coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0),
         coalesce((SELECT max(acknowledged_number) FROM sink_acknowledgements WHERE dataset = ?1), 0)
     ) + 1";

const NEXT_REJECTED_SQL: &str =
    "INSERT INTO dataset_sequences (dataset, last_record_number, last_rejected_number)
     VALUES (
         ?1,
         0,
         coalesce((SELECT max(number) FROM rejected_records WHERE dataset = ?1), 0) + 1
     )
     ON CONFLICT (dataset) DO UPDATE SET
         last_rejected_number = max(
             dataset_sequences.last_rejected_number,
             coalesce((SELECT max(number) FROM rejected_records WHERE dataset = ?1), 0)
         ) + 1
     RETURNING last_rejected_number";

const LEGACY_NEXT_REJECTED_SQL: &str =
    "SELECT coalesce(max(number), 0) + 1 FROM rejected_records WHERE dataset = ?1";

const LAST_RECORD_SQL: &str = "SELECT max(
         coalesce((SELECT last_record_number FROM dataset_sequences WHERE dataset = ?1), 0),
         coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0),
         coalesce((SELECT max(acknowledged_number) FROM sink_acknowledgements WHERE dataset = ?1), 0)
     )";

const LEGACY_LAST_RECORD_SQL: &str = "SELECT max(
         coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0),
         coalesce((SELECT max(acknowledged_number) FROM sink_acknowledgements WHERE dataset = ?1), 0)
     )";

const FALLBACK_LAST_RECORD_SQL: &str =
    "SELECT coalesce(max(number), 0) FROM records WHERE dataset = ?1";

const LAST_REJECTED_SQL: &str = "SELECT max(
         coalesce((SELECT last_rejected_number FROM dataset_sequences WHERE dataset = ?1), 0),
         coalesce((SELECT max(number) FROM rejected_records WHERE dataset = ?1), 0)
     )";

const LEGACY_LAST_REJECTED_SQL: &str =
    "SELECT coalesce(max(number), 0) FROM rejected_records WHERE dataset = ?1";

fn is_missing_table(error: &rusqlite::Error, table: &str) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(_, Some(message))
            if message.contains(&format!("no such table: {table}"))
    )
}

/// A prepared monotonic sequence allocator for one commit batch, avoiding
/// per-Record `sqlite_schema` lookups on Shared path `F4` (ADR 0140).
pub(crate) struct SequenceAllocator<'conn> {
    statement: CachedStatement<'conn>,
}

impl SequenceAllocator<'_> {
    /// Allocates and returns the next monotonic number for `dataset`.
    ///
    /// # Errors
    ///
    /// The run file's, when the sequence row cannot be updated.
    pub(crate) fn next(&mut self, dataset: &str) -> rusqlite::Result<i64> {
        self.statement.query_row([dataset], |row| row.get(0))
    }
}

/// Prepares the committed Record sequence allocator once per commit batch.
///
/// # Errors
///
/// The run file's, when the sequence statement cannot be prepared.
pub(crate) fn prepare_next_record(
    connection: &Connection,
) -> rusqlite::Result<SequenceAllocator<'_>> {
    let statement = match connection.prepare_cached(NEXT_RECORD_SQL) {
        Ok(statement) => statement,
        Err(error) if is_missing_table(&error, "dataset_sequences") => {
            connection.prepare_cached(LEGACY_NEXT_RECORD_SQL)?
        }
        Err(error) => return Err(error),
    };
    Ok(SequenceAllocator { statement })
}

/// Prepares the committed rejection sequence allocator once per commit batch.
///
/// # Errors
///
/// The run file's, when the sequence statement cannot be prepared.
pub(crate) fn prepare_next_rejected(
    connection: &Connection,
) -> rusqlite::Result<SequenceAllocator<'_>> {
    let statement = match connection.prepare_cached(NEXT_REJECTED_SQL) {
        Ok(statement) => statement,
        Err(error) if is_missing_table(&error, "dataset_sequences") => {
            connection.prepare_cached(LEGACY_NEXT_REJECTED_SQL)?
        }
        Err(error) => return Err(error),
    };
    Ok(SequenceAllocator { statement })
}

/// Atomically allocates and returns the next committed Record number for
/// `dataset` inside the active commit transaction, advancing past any
/// surviving `records` row, `sink_acknowledgements` watermark, or prior
/// `dataset_sequences` high-water mark.
///
/// # Errors
///
/// The run file's, when the sequence row cannot be updated.
#[cfg(test)]
pub(crate) fn next_record_number(connection: &Connection, dataset: &str) -> rusqlite::Result<i64> {
    prepare_next_record(connection)?.next(dataset)
}

/// The highest committed Record number assigned to `dataset`, surviving expiry
/// and erasure; 0 when no Record has ever committed.
///
/// # Errors
///
/// The run file's, when it cannot be read.
pub(crate) fn last_record_number(connection: &Connection, dataset: &str) -> rusqlite::Result<u64> {
    let raw: i64 = match connection.prepare_cached(LAST_RECORD_SQL) {
        Ok(mut stmt) => stmt.query_row([dataset], |row| row.get(0))?,
        Err(error) if is_missing_table(&error, "dataset_sequences") => {
            match connection.prepare_cached(LEGACY_LAST_RECORD_SQL) {
                Ok(mut stmt) => stmt.query_row([dataset], |row| row.get(0))?,
                Err(error) if is_missing_table(&error, "sink_acknowledgements") => connection
                    .prepare_cached(FALLBACK_LAST_RECORD_SQL)?
                    .query_row([dataset], |row| row.get(0))?,
                Err(error) => return Err(error),
            }
        }
        Err(error) if is_missing_table(&error, "sink_acknowledgements") => connection
            .prepare_cached(FALLBACK_LAST_RECORD_SQL)?
            .query_row([dataset], |row| row.get(0))?,
        Err(error) => return Err(error),
    };
    Ok(u64::try_from(raw).unwrap_or_default())
}

/// The highest committed rejection number assigned to `dataset`, surviving
/// erasure; 0 when no rejection has ever committed.
///
/// # Errors
///
/// The run file's, when it cannot be read.
pub(crate) fn last_rejected_number(
    connection: &Connection,
    dataset: &str,
) -> rusqlite::Result<u64> {
    let raw: i64 = match connection.prepare_cached(LAST_REJECTED_SQL) {
        Ok(mut stmt) => stmt.query_row([dataset], |row| row.get(0))?,
        Err(error) if is_missing_table(&error, "dataset_sequences") => connection
            .prepare_cached(LEGACY_LAST_REJECTED_SQL)?
            .query_row([dataset], |row| row.get(0))?,
        Err(error) => return Err(error),
    };
    Ok(u64::try_from(raw).unwrap_or_default())
}

/// Records `dataset`'s current maximum committed Record number into
/// `dataset_sequences` before deletion so rows inserted outside
/// [`prepare_next_record`] (for example from older run files) still preserve
/// monotonic numbering.
///
/// # Errors
///
/// The run file's, when the sequence row cannot be updated.
pub(crate) fn preserve_record_sequence(
    connection: &Connection,
    dataset: &str,
) -> rusqlite::Result<()> {
    let mut statement = match connection.prepare_cached(
        "INSERT INTO dataset_sequences (dataset, last_record_number, last_rejected_number)
         VALUES (?1, coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0), 0)
         ON CONFLICT (dataset) DO UPDATE SET
             last_record_number = max(
                 dataset_sequences.last_record_number,
                 excluded.last_record_number
             )",
    ) {
        Ok(statement) => statement,
        Err(error) if is_missing_table(&error, "dataset_sequences") => return Ok(()),
        Err(error) => return Err(error),
    };
    statement.execute([dataset])?;
    Ok(())
}

/// Records `dataset`'s current maximum committed rejection number into
/// `dataset_sequences` before deletion.
///
/// # Errors
///
/// The run file's, when the sequence row cannot be updated.
pub(crate) fn preserve_rejected_sequence(
    connection: &Connection,
    dataset: &str,
) -> rusqlite::Result<()> {
    let mut statement = match connection.prepare_cached(
        "INSERT INTO dataset_sequences (dataset, last_record_number, last_rejected_number)
         VALUES (?1, 0, coalesce((SELECT max(number) FROM rejected_records WHERE dataset = ?1), 0))
         ON CONFLICT (dataset) DO UPDATE SET
             last_rejected_number = max(
                 dataset_sequences.last_rejected_number,
                 excluded.last_rejected_number
             )",
    ) {
        Ok(statement) => statement,
        Err(error) if is_missing_table(&error, "dataset_sequences") => return Ok(()),
        Err(error) => return Err(error),
    };
    statement.execute([dataset])?;
    Ok(())
}

/// Preserves committed Record sequences for every distinct Dataset in `datasets`.
///
/// # Errors
///
/// The run file's, when a sequence row cannot be updated.
pub(crate) fn preserve_record_sequences<'a>(
    connection: &Connection,
    datasets: impl IntoIterator<Item = &'a str>,
) -> rusqlite::Result<()> {
    let unique: BTreeSet<&str> = datasets.into_iter().collect();
    for dataset in unique {
        preserve_record_sequence(connection, dataset)?;
    }
    Ok(())
}

/// Preserves committed rejection sequences for every distinct Dataset in `datasets`.
///
/// # Errors
///
/// The run file's, when a sequence row cannot be updated.
pub(crate) fn preserve_rejected_sequences<'a>(
    connection: &Connection,
    datasets: impl IntoIterator<Item = &'a str>,
) -> rusqlite::Result<()> {
    let unique: BTreeSet<&str> = datasets.into_iter().collect();
    for dataset in unique {
        preserve_rejected_sequence(connection, dataset)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
