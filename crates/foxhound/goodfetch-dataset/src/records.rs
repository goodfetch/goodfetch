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
//!
//! Size: one concern — committed Record lifecycle in `records`, `record_search`,
//! and `sink_acknowledgements` (commit with FTS5 scalar text extraction,
//! index warming, Sink watermark pruning, and paged reads).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::StoredTime;
use goodfetch_engine::mask::{Masks, Scope};
use goodfetch_engine::runs::{RunError, RunReader};
use goodfetch_protocol::foxhound::crawl::PushedRecord;
use goodfetch_protocol::foxhound::dataset::DatasetRecord;
use goodfetch_protocol::foxhound::outcomes::DatasetRecords;
use goodfetch_protocol::foxhound::provenance::RecordProvenance;
use rusqlite::{Connection, ToSql as _};

use crate::rejections::{self, Rejection};

/// Records, in the order they were pushed, each of which holds for the
/// Dataset it names, and the rejections of those that did not: the only
/// value [`commit`] takes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Checked {
    records: Vec<PushedRecord>,
    /// The hash of the schema each Record was checked against, at the
    /// Record's position: none for a Dataset with no schema.
    schema_hashes: Vec<Option<Arc<str>>>,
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
        let (records, schema_hashes) = checked.into_iter().unzip();
        Self {
            records,
            schema_hashes,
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
        self.records.append(&mut later.records);
        self.schema_hashes.append(&mut later.schema_hashes);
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
        &self.records
    }

    /// Takes the staged Records and their schema hashes out for in-place
    /// `before_record_commit` Hook processing without copying their data
    /// (ADR 0140, F4).
    pub fn take_staged(&mut self) -> (Vec<PushedRecord>, Vec<Option<Arc<str>>>) {
        (
            std::mem::take(&mut self.records),
            std::mem::take(&mut self.schema_hashes),
        )
    }

    /// Puts the kept Records and their schema hashes back after
    /// `before_record_commit` Hook processing.
    pub fn restore_staged(
        &mut self,
        records: Vec<PushedRecord>,
        schema_hashes: Vec<Option<Arc<str>>>,
    ) {
        debug_assert_eq!(records.len(), schema_hashes.len());
        self.records = records;
        self.schema_hashes = schema_hashes;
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

#[derive(Clone, Copy)]
enum JsonContainer {
    Object,
    Array,
}

/// Extracts every scalar string and number value from valid JSON `json` in
/// depth-first order, separated by a single ASCII space, into `buffer`.
///
/// Matches SQLite's
/// `SELECT group_concat(value, ' ') FROM json_tree(?1) WHERE type IN ('text', 'integer', 'real')`:
/// object keys, `null`, `true`, and `false` are excluded; returns `None` when
/// no scalar string or number is present (matching SQL `NULL`), and `Some("")`
/// when a single empty string `""` is present.
fn extract_search_text<'a>(json: &str, buffer: &'a mut String) -> Option<&'a str> {
    buffer.clear();
    let bytes = json.as_bytes();
    let (mut pos, mut found) = (0, false);
    let mut stack = Vec::new();
    loop {
        skip_json_ws(bytes, &mut pos);
        match bytes.get(pos).copied() {
            Some(b'{') => {
                pos += 1;
                skip_json_ws(bytes, &mut pos);
                if bytes.get(pos) == Some(&b'}') {
                    pos += 1;
                } else {
                    stack.push(JsonContainer::Object);
                    skip_object_key_and_colon(bytes, &mut pos);
                    continue;
                }
            }
            Some(b'[') => {
                pos += 1;
                skip_json_ws(bytes, &mut pos);
                if bytes.get(pos) == Some(&b']') {
                    pos += 1;
                } else {
                    stack.push(JsonContainer::Array);
                    continue;
                }
            }
            Some(b'"') => {
                if found {
                    buffer.push(' ');
                }
                found = true;
                decode_json_string(json, &mut pos, buffer);
            }
            Some(b'-' | b'0'..=b'9') => {
                if found {
                    buffer.push(' ');
                }
                found = true;
                decode_json_number(json, &mut pos, buffer);
            }
            Some(b't' | b'n') => pos = pos.saturating_add(4),
            Some(b'f') => pos = pos.saturating_add(5),
            _ => break,
        }
        if !advance_json_containers(bytes, &mut pos, &mut stack) {
            break;
        }
    }
    found.then_some(buffer.as_str())
}

fn advance_json_containers(bytes: &[u8], pos: &mut usize, stack: &mut Vec<JsonContainer>) -> bool {
    while let Some(&container) = stack.last() {
        skip_json_ws(bytes, pos);
        match (container, bytes.get(*pos)) {
            (JsonContainer::Array, Some(&b',')) => {
                *pos += 1;
                return true;
            }
            (JsonContainer::Object, Some(&b',')) => {
                *pos += 1;
                skip_json_ws(bytes, pos);
                skip_object_key_and_colon(bytes, pos);
                return true;
            }
            (JsonContainer::Array, Some(&b']')) | (JsonContainer::Object, Some(&b'}')) => {
                *pos += 1;
                stack.pop();
            }
            _ => return false,
        }
    }
    false
}

fn skip_json_ws(bytes: &[u8], pos: &mut usize) {
    while matches!(bytes.get(*pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        *pos += 1;
    }
}

fn skip_object_key_and_colon(bytes: &[u8], pos: &mut usize) {
    if bytes.get(*pos) == Some(&b'"') {
        *pos += 1;
        while let Some(&b) = bytes.get(*pos) {
            *pos += 1;
            if b == b'"' {
                break;
            }
            if b == b'\\' && *pos < bytes.len() {
                *pos += 1;
            }
        }
    }
    skip_json_ws(bytes, pos);
    if bytes.get(*pos) == Some(&b':') {
        *pos += 1;
    }
}

fn decode_json_string(json: &str, pos: &mut usize, out: &mut String) {
    let bytes = json.as_bytes();
    let (mut i, mut chunk_start) = (*pos + 1, *pos + 1);
    while let Some(&b) = bytes.get(i) {
        if b == b'"' {
            out.push_str(&json[chunk_start..i]);
            *pos = i + 1;
            return;
        }
        if b != b'\\' {
            i += 1;
            continue;
        }
        out.push_str(&json[chunk_start..i]);
        i += 1;
        let Some(&esc) = bytes.get(i) else { break };
        i += 1;
        match esc {
            b'"' | b'\\' | b'/' => out.push(char::from(esc)),
            b'b' => out.push('\u{0008}'),
            b'f' => out.push('\u{000c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                if let Some(code) = parse_hex4(bytes, i) {
                    i += 4;
                    let ch = if (0xD800..=0xDBFF).contains(&code)
                        && bytes.get(i..i + 2) == Some(b"\\u")
                        && let Some(low) = parse_hex4(bytes, i + 2)
                        && (0xDC00..=0xDFFF).contains(&low)
                    {
                        i += 6;
                        0x10000 + ((u32::from(code - 0xD800) << 10) | u32::from(low - 0xDC00))
                    } else {
                        u32::from(code)
                    };
                    out.push(char::from_u32(ch).unwrap_or(char::REPLACEMENT_CHARACTER));
                }
            }
            _ => {}
        }
        chunk_start = i;
    }
    *pos = i;
}

fn parse_hex4(bytes: &[u8], start: usize) -> Option<u16> {
    let mut value = 0_u16;
    for &b in bytes.get(start..start + 4)? {
        let digit = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        value = (value << 4) | u16::from(digit);
    }
    Some(value)
}

fn decode_json_number(json: &str, pos: &mut usize, out: &mut String) {
    let bytes = json.as_bytes();
    let start = *pos;
    let (mut has_dot, mut has_exp) = (false, false);
    while let Some(&b) = bytes.get(*pos) {
        match b {
            b'0'..=b'9' | b'-' | b'+' => *pos += 1,
            b'.' => {
                has_dot = true;
                *pos += 1;
            }
            b'e' | b'E' => {
                has_exp = true;
                *pos += 1;
            }
            _ => break,
        }
    }
    let token = &json[start..*pos];
    if !has_dot && !has_exp {
        if token == "-0" {
            out.push('0');
        } else if token.len() <= 18 || token.parse::<i64>().is_ok() {
            out.push_str(token);
        } else if let Ok(v) = token.parse::<f64>() {
            format_sqlite_real(v, out);
        } else {
            out.push_str(token);
        }
        return;
    }
    if !has_exp
        && !token.starts_with("-0.")
        && !token.starts_with("0.0000")
        && token.bytes().filter(u8::is_ascii_digit).count() <= 14
        && (!token.ends_with('0') || token.ends_with(".0"))
    {
        out.push_str(token);
    } else if let Ok(v) = token.parse::<f64>() {
        format_sqlite_real(v, out);
    } else {
        out.push_str(token);
    }
}

/// Formats `value` identically to SQLite's `REAL -> TEXT` (`%!.17g` with
/// shortest-round-trip reduction in `sqlite3FpDecode`).
fn format_sqlite_real(value: f64, out: &mut String) {
    use std::fmt::Write as _;

    if !value.is_finite() {
        if value.is_infinite() {
            out.push_str(if value.is_sign_negative() {
                "-Inf"
            } else {
                "Inf"
            });
        }
        return;
    }
    if value == 0.0 {
        out.push_str("0.0");
        return;
    }
    if value.is_sign_negative() {
        out.push('-');
    }
    let abs = value.abs();
    let (mut digits, mut ndigits, mut exp) = decode_sci(abs, false);
    if ndigits >= 15 {
        (digits, ndigits, exp) = decode_sci(abs, true);
    }
    let digits = std::str::from_utf8(&digits[..ndigits])
        .expect("invariant: decimal mantissa bytes are ASCII");

    if (-4..=16).contains(&exp) {
        if exp < 0 {
            out.push_str("0.");
            for _ in 0..usize::try_from(-(exp + 1)).unwrap_or(0) {
                out.push('0');
            }
            out.push_str(digits);
        } else {
            let int_digits = usize::try_from(exp).unwrap_or(0) + 1;
            if int_digits >= ndigits {
                out.push_str(digits);
                for _ in 0..(int_digits - ndigits) {
                    out.push('0');
                }
                out.push_str(".0");
            } else {
                out.push_str(&digits[..int_digits]);
                out.push('.');
                out.push_str(&digits[int_digits..]);
            }
        }
    } else {
        out.push_str(&digits[..1]);
        out.push('.');
        out.push_str(if ndigits == 1 { "0" } else { &digits[1..] });
        let _ = write!(
            out,
            "e{}{:02}",
            if exp < 0 { '-' } else { '+' },
            exp.unsigned_abs()
        );
    }
}

fn decode_sci(abs: f64, fixed_17: bool) -> ([u8; 24], usize, i32) {
    use std::fmt::Write as _;

    struct SliceFmt<'a>(&'a mut [u8], &'a mut usize);
    impl std::fmt::Write for SliceFmt<'_> {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            let take = text.len().min(self.0.len().saturating_sub(*self.1));
            self.0[*self.1..*self.1 + take].copy_from_slice(&text.as_bytes()[..take]);
            *self.1 += take;
            Ok(())
        }
    }
    let (mut buf, mut len) = ([0_u8; 32], 0);
    let _ = if fixed_17 {
        write!(SliceFmt(&mut buf, &mut len), "{abs:.16e}")
    } else {
        write!(SliceFmt(&mut buf, &mut len), "{abs:e}")
    };
    let text = std::str::from_utf8(&buf[..len]).expect("invariant: formatted ASCII float is UTF-8");
    let (mantissa, exp_str) = text.split_once('e').unwrap_or((text, "0"));
    let exp = exp_str.parse::<i32>().unwrap_or(0);
    let (mut digits, mut ndigits) = ([0_u8; 24], 0);
    for b in mantissa.bytes().filter(|&b| b != b'.') {
        if ndigits < digits.len() {
            digits[ndigits] = b;
            ndigits += 1;
        }
    }
    while ndigits > 1 && digits[ndigits - 1] == b'0' {
        ndigits -= 1;
    }
    (digits, ndigits, exp)
}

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
             VALUES (?1, max(coalesce((SELECT max(number) FROM records WHERE dataset = ?1), 0), coalesce((SELECT max(acknowledged_number) FROM sink_acknowledgements WHERE dataset = ?1), 0)) + 1, ?2, ?3, ?4, ?5, ?6, ?7)
             RETURNING number",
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
        let mut search_text = String::new();
        let work = self.work;
        for (record, schema_hash) in records.records.iter().zip(&records.schema_hashes) {
            // What the row below does per Record: its JSON text, masked as it
            // is written, its fields in the order pushed.
            work.count(Row::RecordSerializations);
            let data = masks.json_text(record.data.raw(), Scope::Kept);
            let row_bytes = u64::try_from(data.len()).unwrap_or(u64::MAX);
            let number: i64 = insert.query_row(
                (
                    &record.dataset,
                    self.request_id,
                    self.url,
                    &committed_at,
                    &data,
                    schema_hash.as_deref(),
                    &provenance,
                ),
                |row| row.get(0),
            )?;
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
const PAGE: usize = 256;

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
        }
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

    /// The next page, whether it was full, and whether every Record
    /// numbered through its `through` has committed (`false` without one),
    /// all read from one state of the run file, as [`read_through`] does.
    ///
    /// # Errors
    ///
    /// As [`read`].
    pub(crate) fn records_through(
        &mut self,
        connection: &Connection,
    ) -> rusqlite::Result<(Vec<DatasetRecord>, bool, bool)> {
        let (page, committed) = read_through(connection, self.query(), PAGE)?;
        let full = self.advance(page.len(), page.last().map(|record| record.number));
        Ok((page, full, committed))
    }

    /// [`Pages::values`] on `reader`'s read-only connection.
    ///
    /// # Errors
    ///
    /// The Run's, when its run file cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: a dropped read leaves the cursor where it was.
    pub(crate) async fn next_values(
        &mut self,
        reader: &mut RunReader,
    ) -> Result<(Vec<CommittedText>, bool), RunError> {
        self.next_on(reader, Self::values).await
    }

    /// [`Pages::records_through`] on `reader`'s read-only connection.
    ///
    /// # Errors
    ///
    /// The Run's, when its run file cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: a dropped read leaves the cursor where it was.
    pub(crate) async fn next_records_through(
        &mut self,
        reader: &mut RunReader,
    ) -> Result<(Vec<DatasetRecord>, bool, bool), RunError> {
        self.next_on(reader, Self::records_through).await
    }

    /// The next page `read` reads on `reader`'s read-only connection, the
    /// cursor moved there and back.
    async fn next_on<T: Send + 'static>(
        &mut self,
        reader: &mut RunReader,
        read: fn(&mut Self, &Connection) -> rusqlite::Result<T>,
    ) -> Result<T, RunError> {
        let mut pages = self.clone();
        let (pages, page) = reader
            .read(move |connection| {
                let page = read(&mut pages, connection)?;
                Ok((pages, page))
            })
            .await?;
        *self = pages;
        Ok(page)
    }
}

/// The number of `dataset`'s last committed Record, 0 when it has none.
///
/// # Errors
///
/// The run file's, when it cannot be read.
pub(crate) fn last_number(connection: &Connection, dataset: &str) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("SELECT coalesce(max(number), 0) FROM records WHERE dataset = ?1")
        .and_then(|mut cached| {
            cached.query_row([dataset], |row| {
                Ok(u64::try_from(row.get::<_, i64>(0)?).unwrap_or_default())
            })
        })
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

/// The committed Records `query` takes, at most `most`, in number order,
/// and whether every Record numbered through `query.through` has
/// committed (`false` without one), both read in one transaction, so from
/// one state of the run file: when it has and fewer than `most` came, the
/// page holds the last Record through it, however the writer commits
/// meanwhile.
///
/// # Errors
///
/// As [`read`].
pub(crate) fn read_through(
    connection: &Connection,
    query: Query<'_>,
    most: usize,
) -> rusqlite::Result<(Vec<DatasetRecord>, bool)> {
    let transaction = connection.unchecked_transaction()?;
    let page = read(&transaction, query, most)?;
    let committed = match query.through {
        Some(through) => last_number(&transaction, query.dataset)? >= through,
        None => false,
    };
    transaction.finish()?;
    Ok((page, committed))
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
