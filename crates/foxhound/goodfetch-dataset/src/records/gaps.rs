//! Unread-gap detection for continuing `run.records` reads (ADR 0103, spec #4876).
//!
//! Within one read transaction, checks whether every committed Record number in
//! `(after, window_end]` is still retained in `records` (unfiltered by `wall`,
//! so intentional Wall exclusions never look like gaps). If any unread number
//! vanished, any intact leading Records before the first missing number are
//! returned first, and the gap is reported before skipping past it or claiming
//! completion.

use goodfetch_protocol::foxhound::dataset::DatasetRecord;
use rusqlite::{Connection, OptionalExtension as _};

use super::{Query, last_number, read};

/// One step of a gap-checked `run.records` read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecordsPage {
    /// A contiguous page of committed Records (possibly empty), whether the
    /// reader should immediately poll again (`full`), and whether `through`
    /// has committed (`false` without `through`).
    Page {
        records: Vec<DatasetRecord>,
        full: bool,
        committed: bool,
    },
    /// One or more unread committed Records after `after` vanished from
    /// `records` (expired or erased).
    Gap {
        after: u64,
        next_retained: Option<u64>,
    },
}

/// Reads at most `most` Records matching `query` in one read transaction,
/// checking for missing committed Record numbers when `check_gap` is `true`.
///
/// Returns `(page, next_after, next_check_gap)`.
///
/// # Errors
///
/// The run file's, when it cannot be read or a Record is no JSON.
pub(crate) fn read_through_checked(
    connection: &Connection,
    query: Query<'_>,
    most: usize,
    check_gap: bool,
) -> rusqlite::Result<(RecordsPage, u64, bool)> {
    let most = most.max(1);
    let transaction = connection.unchecked_transaction()?;
    let last_assigned = last_number(&transaction, query.dataset)?;
    let committed = query
        .through
        .is_some_and(|through| last_assigned >= through);
    let check_to = query
        .through
        .map_or(last_assigned, |through| last_assigned.min(through));
    let page = read(&transaction, query, most)?;
    let hit_limit = page.len() == most;
    let window_end = if hit_limit {
        page.last().map_or(query.after, |record| record.number)
    } else {
        check_to.max(query.after)
    };
    let full = hit_limit && window_end < check_to;

    if check_gap && window_end > query.after {
        let expected = window_end - query.after;
        let retained = count_retained(&transaction, query.dataset, query.after, window_end)?;
        if retained < expected {
            let first_missing =
                first_missing_number(&transaction, query.dataset, query.after, window_end)?
                    .unwrap_or_else(|| query.after.saturating_add(1));
            let leading: Vec<DatasetRecord> = page
                .into_iter()
                .take_while(|record| record.number < first_missing)
                .collect();
            if let Some(last_leading) = leading.last().map(|record| record.number) {
                transaction.finish()?;
                return Ok((
                    RecordsPage::Page {
                        records: leading,
                        full: true,
                        committed: false,
                    },
                    last_leading,
                    true,
                ));
            }
            let next_retained = next_retained_number(&transaction, query.dataset, query.after)?;
            transaction.finish()?;
            return Ok((
                RecordsPage::Gap {
                    after: query.after,
                    next_retained,
                },
                query.after,
                true,
            ));
        }
    }

    transaction.finish()?;
    let next_after = window_end.max(query.after);
    Ok((
        RecordsPage::Page {
            records: page,
            full,
            committed,
        },
        next_after,
        true,
    ))
}

fn to_sql_number(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn count_retained(
    connection: &Connection,
    dataset: &str,
    after: u64,
    through: u64,
) -> rusqlite::Result<u64> {
    let raw: i64 = connection
        .prepare_cached(
            "SELECT count(*) FROM records
             WHERE dataset = ?1 AND number > ?2 AND number <= ?3",
        )?
        .query_row(
            (dataset, to_sql_number(after), to_sql_number(through)),
            |row| row.get(0),
        )?;
    Ok(u64::try_from(raw).unwrap_or_default())
}

fn first_missing_number(
    connection: &Connection,
    dataset: &str,
    after: u64,
    through: u64,
) -> rusqlite::Result<Option<u64>> {
    let raw: Option<i64> = connection
        .prepare_cached(
            "SELECT min(n) FROM (
                 SELECT ?2 + 1 AS n
                 WHERE NOT EXISTS (
                     SELECT 1 FROM records WHERE dataset = ?1 AND number = ?2 + 1
                 )
                 UNION ALL
                 SELECT r.number + 1 AS n
                 FROM records r
                 WHERE r.dataset = ?1 AND r.number > ?2 AND r.number < ?3
                   AND NOT EXISTS (
                       SELECT 1 FROM records r2
                       WHERE r2.dataset = ?1 AND r2.number = r.number + 1
                   )
             )",
        )?
        .query_row(
            (dataset, to_sql_number(after), to_sql_number(through)),
            |row| row.get(0),
        )?;
    Ok(raw.and_then(|value| u64::try_from(value).ok()))
}

fn next_retained_number(
    connection: &Connection,
    dataset: &str,
    after: u64,
) -> rusqlite::Result<Option<u64>> {
    let raw: Option<i64> = connection
        .prepare_cached("SELECT min(number) FROM records WHERE dataset = ?1 AND number > ?2")?
        .query_row((dataset, to_sql_number(after)), |row| row.get(0))
        .optional()?
        .flatten();
    Ok(raw.and_then(|value| u64::try_from(value).ok()))
}

#[cfg(test)]
mod tests;
