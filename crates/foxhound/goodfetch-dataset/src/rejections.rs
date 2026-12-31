//! Each Dataset's rejection table (ADR 0103): the Records rejected rather
//! than committed, kept in the run file's `rejected_records` table under
//! their Dataset and their number, which counts from 1 per Dataset, in
//! commit order, with no gaps, beside the crawl request whose attempt
//! staged them, the Record as JSON and why it was rejected. A rejection is
//! staged with its attempt and written inside the write that commits it,
//! so a discarded attempt's rejections never enter the table.

use std::collections::BTreeMap;

use goodfetch_engine::mask::{Masks, Scope};
use goodfetch_protocol::foxhound::dataset::{RecordData, RecordIssue};
use goodfetch_protocol::foxhound::outcomes::DatasetRecords;
use goodfetch_protocol::foxhound::rejections::{REJECTED_RECORDS_PAGE, RejectedRecord};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A Record rejected rather than committed, staged with its attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    /// The Dataset it was pushed into.
    pub(crate) dataset: String,
    /// The Record as pushed.
    pub(crate) data: RecordData,
    /// Why.
    pub(crate) why: Why,
}

impl Rejection {
    /// Why the Record was rejected.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.why.reason
    }

    /// A Record rejected explicitly by a `before_record_commit` Hook via
    /// `reject(reason)` (ADRs 0103 and 0104).
    #[must_use]
    pub fn from_hook(dataset: String, data: RecordData, reason: String, hook: String) -> Self {
        Self {
            dataset,
            data,
            why: Why {
                reason,
                issues: Vec::new(),
                hook: Some(hook),
            },
        }
    }
}

/// Why a Record was rejected, as the `rejection` column keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Why {
    /// The reason, as text.
    pub(crate) reason: String,
    /// Each issue by its path.
    pub(crate) issues: Vec<RecordIssue>,
    /// The Hook that rejected it; none for the engine's own check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hook: Option<String>,
}

/// Returns the mutable [`DatasetRecords`] entry for `dataset`, inserting a
/// zeroed entry at the end if `dataset` has not been counted yet.
pub(crate) fn count_entry<'a>(
    counted: &'a mut Vec<DatasetRecords>,
    dataset: &str,
) -> &'a mut DatasetRecords {
    if let Some(index) = counted.iter().position(|entry| entry.dataset == dataset) {
        return &mut counted[index];
    }
    counted.push(DatasetRecords {
        dataset: dataset.to_owned(),
        committed: 0,
        dropped: 0,
        rejected: 0,
        dropped_by_reason: BTreeMap::new(),
    });
    counted
        .last_mut()
        .expect("invariant: entry was just pushed")
}

/// Writes `rejections`, which the attempt of the crawl request `work_item`
/// staged, in `connection`'s transaction: each takes its Dataset's next
/// number, its Record and why written with every value the Run resolved as
/// its `%name%`, as `masks` keeps them, the Record from where it is. Counts
/// each in `counted`, adding a Dataset not yet counted.
///
/// # Errors
///
/// The run file's, when a row cannot be written.
pub(crate) fn write(
    connection: &Connection,
    work_item: &str,
    rejections: &[Rejection],
    masks: &Masks,
    counted: &mut Vec<DatasetRecords>,
) -> rusqlite::Result<()> {
    if rejections.is_empty() {
        return Ok(());
    }
    let mut insert = connection.prepare_cached(
        "INSERT INTO rejected_records (dataset, number, work_item, data, rejection)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let mut next_number = crate::sequences::prepare_next_rejected(connection)?;
    for rejection in rejections {
        let number = next_number.next(&rejection.dataset)?;
        let why = serde_json::to_value(&rejection.why).expect("invariant: a rejection encodes");
        insert.execute((
            &rejection.dataset,
            number,
            work_item,
            masks.json_text(rejection.data.raw(), Scope::Kept),
            masks.json(&why, Scope::Kept),
        ))?;
        count_entry(counted, &rejection.dataset).rejected += 1;
    }
    Ok(())
}

/// One page of a Dataset's rejection table as read: its entries after a
/// number, and the number the next page starts after.
pub(crate) struct Page {
    pub(crate) records: Vec<RejectedRecord>,
    pub(crate) next: u64,
}

/// How a reader of a rejection table finds an entry's URL, its crawl
/// request's: the reader of the crawl's work items, which own each crawl
/// request's URL (`goodfetch_crawl::url_of`); `None` for an ID no work item
/// has.
pub type RequestUrl = fn(&Connection, &str) -> rusqlite::Result<Option<String>>;

/// The entries of `dataset`'s rejection table after `after`, and through
/// `through` when it is given, at most a page, in number order, read in one
/// transaction. Each entry's URL is its crawl request's, as `request_url`
/// reads it, empty for a request it does not find.
///
/// # Errors
///
/// The run file's, when the rows cannot be read or an entry no longer
/// decodes.
pub(crate) fn page(
    connection: &Connection,
    dataset: &str,
    after: u64,
    through: Option<u64>,
    request_url: RequestUrl,
) -> rusqlite::Result<Page> {
    let through = through.unwrap_or(u64::MAX);
    let transaction = connection.unchecked_transaction()?;
    let records = transaction
        .prepare_cached(
            "SELECT number, data, rejection, work_item
             FROM rejected_records
             WHERE dataset = ?1 AND number > ?2 AND number <= ?4
             ORDER BY number LIMIT ?3",
        )?
        .query_map(
            (
                dataset,
                integer(after),
                integer(u64::try_from(REJECTED_RECORDS_PAGE).unwrap_or(u64::MAX)),
                integer(through),
            ),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?
        .map(|row| {
            row.and_then(|(number, data, rejection, request_id)| {
                let url = request_url(&transaction, &request_id)?.unwrap_or_default();
                let (data, why) = decode(&data, &rejection).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                Ok(RejectedRecord {
                    number: u64::try_from(number).unwrap_or_default(),
                    data,
                    reason: why.reason,
                    issues: why.issues,
                    hook: why.hook,
                    request_id,
                    url,
                })
            })
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let last = crate::sequences::last_rejected_number(&transaction, dataset)?;
    transaction.finish()?;
    let next = match records.last() {
        Some(entry) if records.len() == REJECTED_RECORDS_PAGE => entry.number,
        _ => last.min(through).max(after),
    };
    Ok(Page { records, next })
}

/// An entry's Record and why it was rejected, from its `data` and
/// `rejection` columns.
fn decode(data: &str, rejection: &str) -> serde_json::Result<(Value, Why)> {
    Ok((
        serde_json::from_str(data)?,
        serde_json::from_str(rejection)?,
    ))
}

/// The fuzz target's body for the rejection table's JSON (ADR 0067):
/// reads `data` as an entry's `rejection` column, as the reader decodes
/// it; one that decodes encodes back to JSON that decodes to itself. It
/// panics only on a bug.
pub fn fuzz_rejection(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let Ok((_, why)) = decode("null", &text) else {
        return;
    };
    let encoded = serde_json::to_string(&why).expect("invariant: a rejection encodes");
    let (_, again) = decode("null", &encoded).expect("invariant: an encoded rejection decodes");
    assert_eq!(again, why, "a rejection survives its own encoding");
}

fn integer(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests;
