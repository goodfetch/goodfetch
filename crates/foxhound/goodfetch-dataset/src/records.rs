//! The Records a crawl commits (ADRs 0008 and 0103): each kept in the run
//! file's `records` table under its Dataset and its number, which counts
//! from 1 per Dataset, in commit order, with no gaps, beside the crawl
//! request whose attempt committed it, that request's URL, the time of
//! the commit and the Record's Provenance (ADR 0123). Every value the Run
//! resolved is replaced by its `%name%` before a Record, its Provenance or
//! a rejection is written, so no secret lands in a Dataset (ADR 0092).
//! Only Records that passed their Dataset's check, a
//! [`Checked`] value, are committed, inside the write that commits their
//! attempt, with the rejections the attempt staged, which enter their
//! Datasets' rejection tables. [`read`] answers the committed Records a
//! [`Query`] takes, in number order: the one query a reader, an Export and
//! a Sink share, which [`Pages`] reads a page at a time.

pub(crate) mod gaps;
mod search_text;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::StoredTime;
use goodfetch_engine::mask::{Masks, Scope};
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::{RunError, RunReader};
use goodfetch_protocol::foxhound::crawl::PushedRecord;
use goodfetch_protocol::foxhound::dataset::{DatasetRecord, RecordData};
use goodfetch_protocol::foxhound::export::ExportSelectionChangeReason;
use goodfetch_protocol::foxhound::outcomes::DatasetRecords;
use goodfetch_protocol::foxhound::provenance::RecordProvenance;
use rusqlite::{Connection, ToSql as _};

use crate::rejections::{self, Rejection};
use crate::sequences;
use search_text::{SearchTextScratch, extract_search_text};

/// One staged Record paired with the hash of the schema it was checked
/// against, taken out of [`Checked`] for `before_record_commit` Hook
/// processing so dropping or modifying a Record cannot detach its schema hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedRecord {
    record: PushedRecord,
    schema_hash: Option<Arc<str>>,
}

impl StagedRecord {
    /// The staged Record, borrowed where it is.
    #[must_use]
    pub fn record(&self) -> &PushedRecord {
        &self.record
    }

    /// The staged Record, mutably borrowed so a Hook can replace its data in
    /// place while keeping its schema hash attached.
    pub fn record_mut(&mut self) -> &mut PushedRecord {
        &mut self.record
    }

    /// The Dataset name this staged Record belongs to.
    #[must_use]
    pub fn dataset(&self) -> &str {
        &self.record.dataset
    }

    /// Transforms this staged Record's data in place without copying, keeping
    /// its Dataset name and schema hash on `Ok` and discarding both on `Err`.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `check`.
    pub fn try_map_data<E>(
        self,
        check: impl FnOnce(&str, RecordData) -> Result<RecordData, E>,
    ) -> Result<Self, E> {
        let Self {
            record: PushedRecord { dataset, data },
            schema_hash,
        } = self;
        let data = check(&dataset, data)?;
        Ok(Self {
            record: PushedRecord { dataset, data },
            schema_hash,
        })
    }

    /// Consumes this staged Record and returns its [`PushedRecord`] without
    /// copying (for example, to stage a Hook rejection), discarding its
    /// schema hash.
    #[must_use]
    pub fn into_record(self) -> PushedRecord {
        self.record
    }
}

/// Staged Records taken out of [`Checked`] for in-place `before_record_commit`
/// Hook processing without copying their data (ADR 0140, F4).
///
/// The parallel `records` and `schema_hashes` vectors stay private inside
/// this type so their lengths match by construction while [`Checked::records`]
/// continues to borrow `&[PushedRecord]` in place.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StagedRecords {
    records: Vec<PushedRecord>,
    /// The hash of the schema each Record was checked against, at the
    /// Record's position: none for a Dataset with no schema.
    schema_hashes: Vec<Option<Arc<str>>>,
}

impl StagedRecords {
    /// Creates an empty collection with capacity for `capacity` staged Records.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            records: Vec::with_capacity(capacity),
            schema_hashes: Vec::with_capacity(capacity),
        }
    }

    fn from_checked(checked: Vec<(PushedRecord, Option<Arc<str>>)>) -> Self {
        let (records, schema_hashes) = checked.into_iter().unzip();
        Self {
            records,
            schema_hashes,
        }
    }

    /// How many staged Records are held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no staged Records are held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Appends one staged Record together with its schema hash.
    pub fn push(&mut self, staged: StagedRecord) {
        self.records.push(staged.record);
        self.schema_hashes.push(staged.schema_hash);
    }

    fn append(&mut self, mut later: Self) {
        self.records.append(&mut later.records);
        self.schema_hashes.append(&mut later.schema_hashes);
    }

    fn records(&self) -> &[PushedRecord] {
        &self.records
    }

    fn iter_with_hashes(&self) -> impl Iterator<Item = (&PushedRecord, Option<&str>)> {
        self.records
            .iter()
            .zip(&self.schema_hashes)
            .map(|(record, hash)| (record, hash.as_deref()))
    }
}

/// Owning iterator over the [`StagedRecord`] values in a [`StagedRecords`].
#[derive(Debug)]
pub struct StagedRecordsIter {
    records: std::vec::IntoIter<PushedRecord>,
    schema_hashes: std::vec::IntoIter<Option<Arc<str>>>,
}

impl Iterator for StagedRecordsIter {
    type Item = StagedRecord;

    fn next(&mut self) -> Option<Self::Item> {
        let record = self.records.next()?;
        let schema_hash = self.schema_hashes.next()?;
        Some(StagedRecord {
            record,
            schema_hash,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.records.size_hint()
    }
}

impl ExactSizeIterator for StagedRecordsIter {
    fn len(&self) -> usize {
        self.records.len()
    }
}

impl std::iter::FusedIterator for StagedRecordsIter {}

impl IntoIterator for StagedRecords {
    type Item = StagedRecord;
    type IntoIter = StagedRecordsIter;

    fn into_iter(self) -> Self::IntoIter {
        StagedRecordsIter {
            records: self.records.into_iter(),
            schema_hashes: self.schema_hashes.into_iter(),
        }
    }
}

/// Records, in the order they were pushed, each of which holds for the
/// Dataset it names, and the rejections of those that did not: the only
/// value [`commit`] takes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Checked {
    staged: StagedRecords,
    rejected: Vec<Rejection>,
    /// Records dropped by `before_record_commit` Hooks, grouped per Dataset
    /// and reason (ADRs 0103 and 0104): counted in outcomes and the Run
    /// report, never stored.
    dropped: BTreeMap<String, BTreeMap<String, u64>>,
}

impl Checked {
    /// Records the check found holding, each with the hash of the schema
    /// its Dataset declares.
    pub(crate) fn new(checked: Vec<(PushedRecord, Option<Arc<str>>)>) -> Self {
        Self {
            staged: StagedRecords::from_checked(checked),
            rejected: Vec::new(),
            dropped: BTreeMap::new(),
        }
    }

    /// Records the check found holding, as [`Checked::new`] takes them,
    /// and the rejections of those it refused.
    pub(crate) fn with_rejected(
        checked: Vec<(PushedRecord, Option<Arc<str>>)>,
        rejected: Vec<Rejection>,
    ) -> Self {
        Self {
            rejected,
            ..Self::new(checked)
        }
    }

    /// Puts `later`'s Records, rejections and drops after these.
    pub fn append(&mut self, mut later: Self) {
        self.staged.append(later.staged);
        self.rejected.append(&mut later.rejected);
        for (dataset, reasons) in later.dropped {
            let entry = self.dropped.entry(dataset).or_default();
            for (reason, count) in reasons {
                *entry.entry(reason).or_insert(0) += count;
            }
        }
    }

    /// The Records, in order.
    #[must_use]
    pub fn records(&self) -> &[PushedRecord] {
        self.staged.records()
    }

    /// Takes the staged Records and their schema hashes out for in-place
    /// `before_record_commit` Hook processing without copying their data
    /// (ADR 0140, F4).
    pub fn take_staged(&mut self) -> StagedRecords {
        std::mem::take(&mut self.staged)
    }

    /// Puts the kept staged Records back after `before_record_commit` Hook
    /// processing.
    pub fn restore_staged(&mut self, staged: StagedRecords) {
        self.staged = staged;
    }

    /// Records a staged Record dropped by a `before_record_commit` Hook
    /// under `reason` (ADRs 0103 and 0104).
    pub fn record_drop(&mut self, dataset: &str, reason: String) {
        *self
            .dropped
            .entry(dataset.to_owned())
            .or_default()
            .entry(reason)
            .or_insert(0) += 1;
    }

    /// Adds a staged Record rejection from a `before_record_commit` Hook
    /// (ADRs 0103 and 0104).
    pub fn record_rejection(&mut self, rejection: Rejection) {
        self.rejected.push(rejection);
    }
}

/// The attempt whose Records commit: its crawl request's ID and URL, the
/// time of its commit, the Provenance each of its Records carries, and the
/// values its Run resolved, which no Record keeps.
#[derive(Clone, Copy, Debug)]
pub struct Committing<'a> {
    /// The crawl request's ID, its work item's.
    pub request_id: &'a str,
    /// The crawl request's URL.
    pub url: &'a str,
    /// When the attempt commits.
    pub at: &'a SystemTime,
    /// The Provenance of each Record it commits.
    pub provenance: &'a RecordProvenance,
    /// The engine's masks, which hold the values the Run resolved.
    pub masks: &'a Masks,
    /// Where each Record's work is counted (F4, ADR 0140).
    pub work: &'a CountedWork,
    /// Whether each Record enters the full-text index, its crawl's
    /// `dataset.search.index`: off, no index row is written (ADR 0138).
    pub index: bool,
}

/// Indexes one committed Record, its Dataset `?1` and number `?2`: the
/// words of every string and number extracted from its masked JSON text `?3`.
const INDEX_RECORD: &str = "INSERT INTO record_search (dataset, number, text) VALUES (?1, ?2, ?3)";

impl Committing<'_> {
    /// Commits `records` as [`commit`] does and also answers the total UTF-8
    /// byte length of accepted Record `data` written to `records`, measured
    /// directly from the single masked text without serializing again (ADR 0140
    /// F4, ADR 0142).
    ///
    /// # Errors
    ///
    /// The run file's, when a row cannot be written.
    pub fn commit_counting(
        self,
        connection: &Connection,
        records: &Checked,
    ) -> rusqlite::Result<(Vec<DatasetRecords>, u64)> {
        let mut insert = connection.prepare_cached(
            "INSERT INTO records (dataset, number, work_item, url, committed_at, data, schema_hash, provenance)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut index = if self.index {
            Some(connection.prepare_cached(INDEX_RECORD)?)
        } else {
            None
        };
        let masks = self.masks;
        let provenance = masks.json(
            &serde_json::to_value(self.provenance).expect("invariant: a Provenance encodes"),
            Scope::Kept,
        );
        // The commit's time, written once for all of its Records.
        let committed_at = StoredTime(*self.at);
        let committed_at = committed_at.to_sql()?;
        let mut counted: Vec<DatasetRecords> = Vec::new();
        let mut bytes: u64 = 0;
        let mut search_text = SearchTextScratch::default();
        let work = self.work;
        if !records.staged.is_empty() {
            let mut next_number = sequences::prepare_next_record(connection)?;
            for (record, schema_hash) in records.staged.iter_with_hashes() {
                // What the row below does per Record: its JSON text, masked as it
                // is written, its fields in the order pushed.
                work.count(Row::RecordSerializations);
                let data = masks.json_text(record.data.raw(), Scope::Kept);
                let row_bytes = u64::try_from(data.len()).unwrap_or(u64::MAX);
                let number = next_number.next(&record.dataset)?;
                insert.execute((
                    &record.dataset,
                    number,
                    self.request_id,
                    self.url,
                    &committed_at,
                    &data,
                    schema_hash,
                    &provenance,
                ))?;
                if let Some(index) = &mut index {
                    let text = extract_search_text(&data, &mut search_text);
                    index.execute((&record.dataset, number, text))?;
                }
                bytes = bytes.saturating_add(row_bytes);
                match counted
                    .iter_mut()
                    .find(|counted| counted.dataset == record.dataset)
                {
                    Some(counted) => counted.committed += 1,
                    None => counted.push(DatasetRecords {
                        dataset: record.dataset.clone(),
                        committed: 1,
                        dropped: 0,
                        rejected: 0,
                        dropped_by_reason: BTreeMap::new(),
                    }),
                }
            }
        }
        rejections::write(
            connection,
            self.request_id,
            &records.rejected,
            masks,
            &mut counted,
        )?;
        for (dataset, reasons) in &records.dropped {
            let total: u64 = reasons.values().sum();
            if total == 0 {
                continue;
            }
            match counted
                .iter_mut()
                .find(|counted| counted.dataset == *dataset)
            {
                Some(counted) => {
                    counted.dropped += total;
                    for (reason, count) in reasons {
                        *counted.dropped_by_reason.entry(reason.clone()).or_insert(0) += count;
                    }
                }
                None => counted.push(DatasetRecords {
                    dataset: dataset.clone(),
                    committed: 0,
                    dropped: total,
                    rejected: 0,
                    dropped_by_reason: reasons.clone(),
                }),
            }
        }
        Ok((counted, bytes))
    }
}

/// Commits `records`, which the attempt `committing` names staged, in
/// `connection`'s transaction: each Record takes its Dataset's next number
/// and the hash of the schema it was checked against, the one the run file
/// declares its Dataset with, and each of its rejections its Dataset's next
/// number in its rejection table; every value the Run resolved is kept as
/// its `%name%` (ADR 0092). While `committing.index` is on, each Record's
/// values also enter the full-text index, `record_search`, from the same
/// masked text its row holds. A Record's data is written from where it is,
/// never copied, and nothing constant for the Run is read for it (ADR
/// 0140's F4).
/// Answers, per Dataset in the order first pushed (those only rejected
/// after), how many it committed and rejected.
///
/// # Errors
///
/// The run file's, when a row cannot be written.
pub fn commit(
    connection: &Connection,
    committing: Committing<'_>,
    records: &Checked,
) -> rusqlite::Result<Vec<DatasetRecords>> {
    committing
        .commit_counting(connection, records)
        .map(|(counted, _)| counted)
}

/// Warms `record_search`'s internal FTS5 merge statements on `connection` so
/// the first real segment merge (at 16 flushes, SQLite's `crisismerge`)
/// prepares no statements on a crawl's hot path (ADRs 0138 and 0140,
/// `F2.prepares`).
///
/// Runs only when `record_search` exists and is empty: two single-token
/// flushes and an `'optimize'` execute inside a rolled-back transaction (or
/// savepoint when a transaction is already open), leaving zero rows, zero
/// persisted pages, zero rowid drift, and zero committed transactions while
/// SQLite's `Fts5Index` retains its cached `pDeleter` and `pIdxDeleter`
/// statements for the lifetime of `connection`. A populated index (a resumed
/// run) is skipped so startup stays O(1) instead of merging existing segments
/// before rolling back; SQLite's FTS5 only calls `fts5DataRemoveSegment` when
/// an entire level merge finishes, so a resumed connection prepares those two
/// statements lazily at most once if a later merge completes.
///
/// # Errors
///
/// The run file's, when the index cannot be inspected or warmed.
pub fn warm_search_index(connection: &Connection) -> rusqlite::Result<()> {
    let has_index = connection
        .prepare_cached(
            "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'record_search_idx'",
        )?
        .exists([])?;
    if !has_index {
        return Ok(());
    }
    let populated = connection
        .prepare_cached("SELECT 1 FROM record_search_idx LIMIT 1")?
        .exists([])?;
    if populated {
        return Ok(());
    }
    let autocommit = connection.is_autocommit();
    if autocommit {
        connection.prepare_cached("BEGIN IMMEDIATE")?.execute([])?;
    } else {
        connection
            .prepare_cached("SAVEPOINT warm_record_search")?
            .execute([])?;
    }
    let warmed = (|| -> rusqlite::Result<()> {
        let mut insert = connection.prepare_cached(INDEX_RECORD)?;
        let mut flush = connection
            .prepare_cached("INSERT INTO record_search (record_search) VALUES ('flush')")?;
        insert.execute(("", 0_i64, "a"))?;
        flush.execute([])?;
        insert.execute(("", 0_i64, "b"))?;
        flush.execute([])?;
        connection
            .prepare_cached("INSERT INTO record_search (record_search) VALUES ('optimize')")?
            .execute([])?;
        Ok(())
    })();
    let rolled_back = if connection.is_autocommit() {
        Ok(())
    } else if autocommit {
        connection
            .prepare_cached("ROLLBACK")
            .and_then(|mut statement| statement.execute([]))
            .map(drop)
    } else {
        connection
            .prepare_cached("ROLLBACK TO warm_record_search")
            .and_then(|mut statement| statement.execute([]))
            .and_then(|_| {
                connection
                    .prepare_cached("RELEASE warm_record_search")
                    .and_then(|mut statement| statement.execute([]))
            })
            .map(drop)
    };
    warmed.and(rolled_back)
}

/// Registers `sink` as a consumer of `dataset` with an initial acknowledgement
/// of `0` if not already registered, so retention will never prune `dataset`'s
/// Records before `sink` acknowledges them (ADR 0139).
///
/// # Errors
///
/// The run file's, when the row cannot be written.
pub fn register_sink(connection: &Connection, dataset: &str, sink: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO sink_acknowledgements (dataset, sink, acknowledged_number)
             VALUES (?1, ?2, 0)
             ON CONFLICT (dataset, sink) DO NOTHING",
        )?
        .execute((dataset, sink))?;
    Ok(())
}

/// Records that `sink` has acknowledged delivery of `dataset`'s Records through
/// `number` (monotonically advancing the stored watermark, ADR 0139).
///
/// # Errors
///
/// The run file's, when the row cannot be written.
pub fn acknowledge_sink(
    connection: &Connection,
    dataset: &str,
    sink: &str,
    number: u64,
) -> rusqlite::Result<()> {
    let number = i64::try_from(number).unwrap_or(i64::MAX);
    connection
        .prepare_cached(
            "INSERT INTO sink_acknowledgements (dataset, sink, acknowledged_number)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (dataset, sink) DO UPDATE
               SET acknowledged_number = max(sink_acknowledgements.acknowledged_number, excluded.acknowledged_number)",
        )?
        .execute((dataset, sink, number))?;
    Ok(())
}

/// Prunes committed Records whose Dataset has at least one registered Sink,
/// whose number every registered Sink for that Dataset has acknowledged, and
/// whose `committed_at` is at or before `cutoff` (ADR 0139).
///
/// A Dataset with no registered Sink has 0 Records removed. Returns the total
/// number of Records deleted.
///
/// # Errors
///
/// The run file's, when the rows cannot be read or deleted.
pub fn prune_acknowledged(connection: &Connection, cutoff: SystemTime) -> rusqlite::Result<u64> {
    let cutoff = StoredTime(cutoff);
    let cutoff_sql = cutoff.to_sql()?;
    let mut watermarks = connection.prepare_cached(
        "SELECT dataset, min(acknowledged_number) FROM sink_acknowledgements GROUP BY dataset",
    )?;
    let targets: Vec<(String, i64)> = watermarks
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut deleted = 0_u64;
    let mut delete_index = connection.prepare_cached(
        "DELETE FROM record_search
         WHERE dataset = ?1
           AND number IN (
               SELECT number FROM records
               WHERE dataset = ?1 AND number <= ?2 AND committed_at <= ?3
           )",
    )?;
    let mut delete_records = connection.prepare_cached(
        "DELETE FROM records WHERE dataset = ?1 AND number <= ?2 AND committed_at <= ?3",
    )?;
    for (dataset, min_ack) in targets {
        if min_ack <= 0 {
            continue;
        }
        sequences::preserve_record_sequence(connection, &dataset)?;
        delete_index.execute((&dataset, min_ack, &cutoff_sql))?;
        let removed = delete_records.execute((&dataset, min_ack, &cutoff_sql))?;
        deleted = deleted.saturating_add(u64::try_from(removed).unwrap_or(u64::MAX));
    }
    Ok(deleted)
}

/// Which committed Records a read takes: one Dataset's, after a number,
/// and with or without a Wall marker (ADR 0052). Every reader of a Dataset
/// filters here, alike.
#[derive(Clone, Copy, Debug)]
pub struct Query<'a> {
    /// The Dataset's name.
    pub dataset: &'a str,
    /// The number of the last Record already read: 0 reads from the first.
    pub after: u64,
    /// The number of the last Record to read, such as the last one
    /// committed when an Export began; none reads to the last committed.
    pub through: Option<u64>,
    /// `true` takes only the Records whose Provenance marks a Wall read
    /// past, `false` only the others; none takes every Record.
    pub wall: Option<bool>,
}

/// Retained selection summary for one Dataset within `(0, through]` and an
/// optional Wall filter, captured atomically at Export start (ADR 0103).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SelectionBounds {
    /// How many retained Records match the selection.
    pub(crate) count: u64,
    /// The lowest matching retained Record number, or 0 when `count == 0`.
    pub(crate) first_number: u64,
    /// The highest matching retained Record number, or 0 when `count == 0`.
    pub(crate) last_number: u64,
}

/// Authorized source history and retained selection fixed when `run.export`
/// starts (ADR 0103).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SelectionSnapshot {
    /// The Run's epoch when the Export began.
    pub(crate) run_epoch: u64,
    /// The Run's immutable instance identity and live writer epoch, if present.
    pub(crate) run_instance: Option<run_row::RunInstance>,
    /// The Dataset's last assigned Record number when the Export began.
    pub(crate) through: u64,
    /// Retained count and boundary numbers matching the selection at start.
    pub(crate) bounds: SelectionBounds,
}

/// Outcome of one consistency-checked Export page read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExportPage {
    /// A consistent page of committed Records and whether another page may follow.
    Page {
        records: Vec<CommittedText>,
        full: bool,
    },
    /// The fixed selection or source history changed before the read completed.
    Changed(ExportSelectionChangeReason),
}

/// Computes the retained [`SelectionBounds`] for `dataset` within `(0, through]`
/// matching `wall`, inside the caller's read transaction.
///
/// # Errors
///
/// The run file's, when it cannot be read.
pub(crate) fn selection_bounds(
    connection: &Connection,
    dataset: &str,
    through: u64,
    wall: Option<bool>,
) -> rusqlite::Result<SelectionBounds> {
    if through == 0 {
        return Ok(SelectionBounds::default());
    }
    let through_sql = i64::try_from(through).unwrap_or(i64::MAX);
    let wall_sql = wall_condition(3);
    let (count, first_number, last_number): (i64, i64, i64) = connection
        .prepare_cached(&format!(
            "SELECT count(*), coalesce(min(number), 0), coalesce(max(number), 0)
             FROM records
             WHERE dataset = ?1 AND number > 0 AND number <= ?2 AND {wall_sql}"
        ))?
        .query_row((dataset, through_sql, wall), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    Ok(SelectionBounds {
        count: u64::try_from(count).unwrap_or_default(),
        first_number: u64::try_from(first_number).unwrap_or_default(),
        last_number: u64::try_from(last_number).unwrap_or_default(),
    })
}

/// One committed Record as an Export reads it: its number, its value's
/// JSON text as committed, its Wall marker's JSON text, and when it was
/// committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommittedText {
    /// Its number in its Dataset.
    pub(crate) number: u64,
    /// Its value's JSON text, as committed.
    pub(crate) value: String,
    /// The JSON text of the Wall marker its Provenance holds, if any.
    pub(crate) wall: Option<String>,
    /// When it was committed, RFC 3339.
    pub(crate) committed_at: String,
}

/// The most Records one read of the run file takes.
pub(crate) const PAGE: usize = 256;

/// A cursor over one Dataset's committed Records that a [`Query`] takes,
/// read a page of at most 256 at a time in number order, each page after
/// the last Record the one before held: the paging of `run.records` and of
/// an Export; `dataset.page` and the rejected Records' read run their own
/// SQL.
#[derive(Clone, Debug)]
pub(crate) struct Pages {
    dataset: String,
    after: u64,
    through: Option<u64>,
    wall: Option<bool>,
    gap_check: gaps::GapCheck,
}

impl Pages {
    /// The cursor over `dataset`'s Records after the number `after`,
    /// through the number `through` (none: to the last committed), with or
    /// without a Wall marker as `wall` says.
    pub(crate) fn new(dataset: &str, after: u64, through: Option<u64>, wall: Option<bool>) -> Self {
        Self {
            dataset: dataset.to_owned(),
            after,
            through,
            wall,
            gap_check: gaps::GapCheck::Always,
        }
    }

    /// Configures gap detection for `run.records` reads.
    pub(crate) fn with_gap_check(mut self, gap_check: gaps::GapCheck) -> Self {
        self.gap_check = gap_check;
        self
    }

    /// The number of the last Record it read, or the one it started after.
    pub(crate) fn after(&self) -> u64 {
        self.after
    }

    fn query(&self) -> Query<'_> {
        Query {
            dataset: &self.dataset,
            after: self.after,
            through: self.through,
            wall: self.wall,
        }
    }

    /// Goes on after `last`, the number of the last of the `read` Records
    /// of a page, and answers whether the page was full, so another may
    /// follow.
    fn advance(&mut self, read: usize, last: Option<u64>) -> bool {
        if let Some(last) = last {
            self.after = last;
        }
        read == PAGE
    }

    /// The next page, each value its JSON text as committed, as an Export
    /// writes it, and whether it was full.
    ///
    /// # Errors
    ///
    /// The run file's, when it cannot be read.
    pub(crate) fn values(
        &mut self,
        connection: &Connection,
    ) -> rusqlite::Result<(Vec<CommittedText>, bool)> {
        let page = read_values(connection, self.query(), PAGE)?;
        let full = self.advance(page.len(), page.last().map(|record| record.number));
        Ok((page, full))
    }

    /// Consistency-checked [`Pages::values`] on `reader`'s read-only connection:
    /// verifies that the Run's epoch and instance identity match `snapshot` inside
    /// the page's read transaction, and when reaching the final page with
    /// `verify_final_bounds`, verifies that the retained selection bounds still
    /// match `snapshot.bounds`.
    ///
    /// # Errors
    ///
    /// The Run's, when its run file cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: a dropped read leaves the cursor where it was.
    pub(crate) async fn next_values_checked(
        &mut self,
        reader: &mut RunReader,
        snapshot: SelectionSnapshot,
        verify_final_bounds: bool,
    ) -> Result<ExportPage, RunError> {
        let mut pages = self.clone();
        let (pages, outcome) = reader
            .read(move |connection| {
                let transaction = connection.unchecked_transaction()?;
                let current_epoch = match run_row::epoch(&transaction) {
                    Ok(epoch) => epoch,
                    Err(rusqlite::Error::QueryReturnedNoRows) => {
                        transaction.finish()?;
                        return Ok((
                            pages,
                            ExportPage::Changed(ExportSelectionChangeReason::HistoryReplaced),
                        ));
                    }
                    Err(error) => return Err(error),
                };
                let current_instance = run_row::instance(&transaction)?;
                if current_epoch != snapshot.run_epoch || current_instance != snapshot.run_instance
                {
                    transaction.finish()?;
                    return Ok((
                        pages,
                        ExportPage::Changed(ExportSelectionChangeReason::HistoryReplaced),
                    ));
                }
                let (records, full) = pages.values(&transaction)?;
                let full = full && pages.after() < snapshot.through;
                if !full && verify_final_bounds {
                    let bounds = selection_bounds(
                        &transaction,
                        &pages.dataset,
                        snapshot.through,
                        pages.wall,
                    )?;
                    if bounds != snapshot.bounds {
                        transaction.finish()?;
                        return Ok((
                            pages,
                            ExportPage::Changed(ExportSelectionChangeReason::RecordsRemoved),
                        ));
                    }
                }
                transaction.finish()?;
                Ok((pages, ExportPage::Page { records, full }))
            })
            .await?;
        *self = pages;
        Ok(outcome)
    }

    /// Gap-checked read of at most `most` Records on `reader`'s read-only
    /// connection, updating the cursor atomically inside the same transaction.
    ///
    /// # Errors
    ///
    /// The Run's, when its run file cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: a dropped read leaves the cursor where it was.
    pub(crate) async fn next_records_through_capped(
        &mut self,
        reader: &mut RunReader,
        most: usize,
    ) -> Result<gaps::RecordsPage, RunError> {
        let mut pages = self.clone();
        let (pages, page) = reader
            .read(move |connection| {
                let (page, next_after, next_gap_check) =
                    gaps::read_through_checked(connection, pages.query(), most, pages.gap_check)?;
                pages.after = next_after;
                pages.gap_check = next_gap_check;
                Ok((pages, page))
            })
            .await?;
        *self = pages;
        Ok(page)
    }

    /// Whether any matching Record or unread gap remains in `(self.after, through]`
    /// on `reader`'s read-only connection. Used after confirmed writer exit on a
    /// bounded read so exact-credit reads finish without waiting for another credit.
    ///
    /// # Errors
    ///
    /// The Run's, when its run file cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: leaves the cursor unchanged.
    pub(crate) async fn has_unread_in_bound(
        &self,
        reader: &mut RunReader,
    ) -> Result<bool, RunError> {
        let pages = self.clone();
        reader
            .read(move |connection| gaps::has_unread(connection, pages.query(), pages.gap_check))
            .await
    }
}

/// The number of `dataset`'s last committed Record, 0 when it has none.
///
/// # Errors
///
/// The run file's, when it cannot be read.
pub(crate) fn last_number(connection: &Connection, dataset: &str) -> rusqlite::Result<u64> {
    sequences::last_record_number(connection, dataset)
}

/// The committed Records `query` takes, at most `most`, in number order,
/// each value its JSON text as committed: what an Export writes, byte for
/// byte.
///
/// # Errors
///
/// The run file's, when it cannot be read.
pub(crate) fn read_values(
    connection: &Connection,
    query: Query<'_>,
    most: usize,
) -> rusqlite::Result<Vec<CommittedText>> {
    selected(
        connection,
        &format!("number, data, {WALL_MARKER}, committed_at"),
        query,
        most,
        |row| {
            Ok(CommittedText {
                number: u64::try_from(row.get::<_, i64>(0)?).unwrap_or_default(),
                value: row.get(1)?,
                wall: row.get(2)?,
                committed_at: row.get(3)?,
            })
        },
    )
}

/// A committed Record's Wall marker, as SQL reads it from its Provenance:
/// null for a Record read with no Wall in its way (ADR 0052). The one place
/// that says where the marker is stored.
const WALL_MARKER: &str = "json_extract(provenance, '$.wall')";

/// The condition that keeps the committed Records the Wall filter bound as
/// `?{at}` asks for: those with a Wall marker when it is true, those
/// without one when false, every Record when it is null. Every reader of
/// a Dataset filters by it: a page of Records and an Export alike.
pub(crate) fn wall_condition(at: usize) -> String {
    format!("(?{at} IS NULL OR ({WALL_MARKER} IS NOT NULL) = ?{at})")
}

/// The rows of `columns` of the committed Records `query` takes, each read
/// by `row`: the one query every reader of a Dataset filters through.
fn selected<T>(
    connection: &Connection,
    columns: &str,
    query: Query<'_>,
    most: usize,
    row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    let number = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    let wall = wall_condition(5);
    connection
        .prepare_cached(&format!(
            "SELECT {columns} FROM records
             WHERE dataset = ?1 AND number > ?2 AND number <= ?3
               AND {wall}
             ORDER BY number LIMIT ?4"
        ))?
        .query_map(
            (
                query.dataset,
                number(query.after),
                query.through.map_or(i64::MAX, number),
                i64::try_from(most).unwrap_or(i64::MAX),
                query.wall,
            ),
            row,
        )?
        .collect()
}

/// The committed Records `query` takes, at most `most`, in number order.
///
/// # Errors
///
/// The run file's, when it cannot be read or a Record is no JSON.
pub fn read(
    connection: &Connection,
    query: Query<'_>,
    most: usize,
) -> rusqlite::Result<Vec<DatasetRecord>> {
    selected(connection, RECORD_COLUMNS, query, most, dataset_record)
}

/// The columns of `records` [`dataset_record`] reads, in its order.
pub const RECORD_COLUMNS: &str = "number, data, work_item, url, committed_at, provenance";

/// The Record a row of [`RECORD_COLUMNS`] holds.
///
/// # Errors
///
/// When a column is missing or its JSON does not read.
pub fn dataset_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<DatasetRecord> {
    let data: String = row.get(1)?;
    let value = json_column(1, &data)?;
    let provenance: String = row.get(5)?;
    let provenance = json_column(5, &provenance)?;
    Ok(DatasetRecord {
        number: u64::try_from(row.get::<_, i64>(0)?).unwrap_or_default(),
        value,
        request_id: row.get(2)?,
        url: row.get(3)?,
        committed_at: row.get::<_, StoredTime>(4)?.0,
        provenance,
    })
}

/// The JSON text `text` of the column `column` read as `T`.
fn json_column<T: serde::de::DeserializeOwned>(column: usize, text: &str) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

#[cfg(test)]
mod tests;
