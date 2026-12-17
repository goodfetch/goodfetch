//! Monotonic per-Dataset sequence counters (ADR 0103, spec #4876):
//! `dataset_sequences` records each Dataset's last assigned committed Record
//! number (`last_record_number`) and last assigned committed rejection number
//! (`last_rejected_number`) atomically inside the committing attempt's write
//! transaction, without retaining erased payloads or sort values. A rollback
//! spends no number, and full expiry, erasure, or restart never resets either
//! sequence.

use std::collections::BTreeSet;

use rusqlite::Connection;

/// Whether the run file holds the `dataset_sequences` table (absent in older
/// run files written before `dataset_sequences` existed).
pub(crate) fn has_sequences_table(connection: &Connection) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'dataset_sequences'",
        )?
        .exists([])
}

/// Atomically allocates and returns the next committed Record number for
/// `dataset` inside the active commit transaction, advancing past any
/// surviving `records` row, `sink_acknowledgements` watermark, or prior
/// `dataset_sequences` high-water mark.
///
/// # Errors
///
/// The run file's, when the sequence row cannot be updated.
pub(crate) fn next_record_number(connection: &Connection, dataset: &str) -> rusqlite::Result<i64> {
    if !has_sequences_table(connection)? {
        return connection
            .prepare_cached(
                "SELECT max(
                     coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0),
                     coalesce((SELECT max(acknowledged_number) FROM sink_acknowledgements WHERE dataset = ?1), 0)
                 ) + 1",
            )?
            .query_row([dataset], |row| row.get(0));
    }
    connection
        .prepare_cached(
            "INSERT INTO dataset_sequences (dataset, last_record_number, last_rejected_number)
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
             RETURNING last_record_number",
        )?
        .query_row([dataset], |row| row.get(0))
}

/// Atomically allocates and returns the next committed rejection number for
/// `dataset` inside the active commit transaction, independent of kept Record
/// numbers.
///
/// # Errors
///
/// The run file's, when the sequence row cannot be updated.
pub(crate) fn next_rejected_number(
    connection: &Connection,
    dataset: &str,
) -> rusqlite::Result<i64> {
    if !has_sequences_table(connection)? {
        return connection
            .prepare_cached(
                "SELECT coalesce(max(number), 0) + 1 FROM rejected_records WHERE dataset = ?1",
            )?
            .query_row([dataset], |row| row.get(0));
    }
    connection
        .prepare_cached(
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
             RETURNING last_rejected_number",
        )?
        .query_row([dataset], |row| row.get(0))
}

/// The highest committed Record number assigned to `dataset`, surviving expiry
/// and erasure; 0 when no Record has ever committed.
///
/// # Errors
///
/// The run file's, when it cannot be read.
pub(crate) fn last_record_number(connection: &Connection, dataset: &str) -> rusqlite::Result<u64> {
    let raw: i64 = if has_sequences_table(connection)? {
        connection
            .prepare_cached(
                "SELECT max(
                     coalesce((SELECT last_record_number FROM dataset_sequences WHERE dataset = ?1), 0),
                     coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0)
                 )",
            )?
            .query_row([dataset], |row| row.get(0))?
    } else {
        connection
            .prepare_cached("SELECT coalesce(max(number), 0) FROM records WHERE dataset = ?1")?
            .query_row([dataset], |row| row.get(0))?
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
    let raw: i64 = if has_sequences_table(connection)? {
        connection
            .prepare_cached(
                "SELECT max(
                     coalesce((SELECT last_rejected_number FROM dataset_sequences WHERE dataset = ?1), 0),
                     coalesce((SELECT max(number) FROM rejected_records WHERE dataset = ?1), 0)
                 )",
            )?
            .query_row([dataset], |row| row.get(0))?
    } else {
        connection
            .prepare_cached(
                "SELECT coalesce(max(number), 0) FROM rejected_records WHERE dataset = ?1",
            )?
            .query_row([dataset], |row| row.get(0))?
    };
    Ok(u64::try_from(raw).unwrap_or_default())
}

/// Records `dataset`'s current maximum committed Record number into
/// `dataset_sequences` before deletion so rows inserted outside
/// [`next_record_number`] (for example from older run files) still preserve
/// monotonic numbering.
///
/// # Errors
///
/// The run file's, when the sequence row cannot be updated.
pub(crate) fn preserve_record_sequence(
    connection: &Connection,
    dataset: &str,
) -> rusqlite::Result<()> {
    if !has_sequences_table(connection)? {
        return Ok(());
    }
    connection
        .prepare_cached(
            "INSERT INTO dataset_sequences (dataset, last_record_number, last_rejected_number)
             VALUES (?1, coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0), 0)
             ON CONFLICT (dataset) DO UPDATE SET
                 last_record_number = max(
                     dataset_sequences.last_record_number,
                     excluded.last_record_number
                 )",
        )?
        .execute([dataset])?;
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
    if !has_sequences_table(connection)? {
        return Ok(());
    }
    connection
        .prepare_cached(
            "INSERT INTO dataset_sequences (dataset, last_record_number, last_rejected_number)
             VALUES (?1, 0, coalesce((SELECT max(number) FROM rejected_records WHERE dataset = ?1), 0))
             ON CONFLICT (dataset) DO UPDATE SET
                 last_rejected_number = max(
                     dataset_sequences.last_rejected_number,
                     excluded.last_rejected_number
                 )",
        )?
        .execute([dataset])?;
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
