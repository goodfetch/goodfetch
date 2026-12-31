//! Admission-time evidence learning for offset and cursor pagination rules
//! and trap-streak resets (ADR 0005, ADR 0140): tracks integer query parameter
//! steps, detects cursor links on offset-paged listings, and resets trap-path
//! streaks when a page links outside its path pattern.

use goodfetch_counted_work::{CountedWork, Row};
use rusqlite::{Connection, OptionalExtension as _};
use url::Url;

use super::evidence::pattern;
use super::{
    CURSOR_PAGINATION, OFFSET_STEP, OFFSET_VALUES, Parts, RuleSpec, learn_rule, name, value,
};

/// The statement [`admitted`] ends a path pattern's streak with, which
/// [`crate::admission_statements`] has the Run prepare as it starts.
pub(crate) const STREAK_ENDED: &str =
    "UPDATE rules_patterns SET streak = 0, first = NULL WHERE host = ?1 AND pattern = ?2";

/// The statement [`offset_value`] reads what a parameter's values on a
/// path showed with, which [`crate::admission_statements`] has the Run prepare as
/// it starts.
pub(crate) const OFFSET_SEEN: &str =
    "SELECT anchor, step, low, high, count, paged FROM rules_offsets
     WHERE host = ?1 AND path = ?2 AND parameter = ?3";

/// The statement [`cursor`] reads a path's offset parameters with, which
/// [`crate::admission_statements`] has the Run prepare as it starts.
pub(crate) const PAGED_OFFSETS: &str = "SELECT parameter, step FROM rules_offsets
     WHERE host = ?1 AND path = ?2 AND paged = 1 ORDER BY parameter";

/// What the admission of the URL whose key is `key`, a link of the page
/// whose key is `from` when an attempt enqueued it, teaches: its integer
/// parameter values, which show an offset; a cursor link on an offset
/// listing; and, for a URL outside its page's path pattern, that the
/// pattern's page brought something new. `work`, the Run's counted work
/// when it counts on one, counts each row of that evidence read or written
/// (`F2.admission_evidence`, ADR 0140).
///
/// # Errors
///
/// When the run file cannot be read or written.
pub(crate) fn admitted(
    connection: &Connection,
    key: &Url,
    from: Option<&Url>,
    work: Option<&CountedWork>,
) -> rusqlite::Result<()> {
    let mut touched = Touched::default();
    let taught = teach(connection, key, from, &mut touched);
    if let Some(work) = work {
        work.count_many(Row::AdmissionEvidence, touched.0);
    }
    taught
}

/// The rows of learning's evidence one admission read or wrote.
#[derive(Default)]
struct Touched(u64);

impl Touched {
    /// Adds `rows` read or written.
    fn add(&mut self, rows: usize) {
        self.0 = self
            .0
            .saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
    }

    /// Adds the row a read found, when it found one.
    fn found<T>(&mut self, row: Option<T>) -> Option<T> {
        self.add(usize::from(row.is_some()));
        row
    }
}

/// What [`admitted`] teaches, each row of evidence it reads or writes
/// added to `touched`.
fn teach(
    connection: &Connection,
    key: &Url,
    from: Option<&Url>,
    touched: &mut Touched,
) -> rusqlite::Result<()> {
    let parts = Parts::of(key);
    for pair in &parts.pairs {
        if let Some(number) = integer(value(pair)) {
            offset_value(connection, &parts, (name(pair), number), key, touched)?;
        }
    }
    let Some(from) = from else {
        return Ok(());
    };
    let parent = Parts::of(from);
    if parent.host != parts.host {
        return Ok(());
    }
    if parent.path == parts.path {
        cursor(connection, &parts, from, key, touched)?;
    }
    let from_pattern = pattern(parent.path);
    if from_pattern != pattern(parts.path) {
        touched.add(
            connection
                .prepare_cached(STREAK_ENDED)?
                .execute((parent.host, from_pattern.as_ref()))?,
        );
    }
    Ok(())
}

/// A query value read as an offset: an integer written as such, without
/// a sign or a leading zero.
fn integer(value: &str) -> Option<i64> {
    let canonical = !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && (value == "0" || !value.starts_with('0'));
    canonical.then(|| value.parse().ok()).flatten()
}

/// Records `value` of `parameter` on `parts`' path, and whether the values
/// now step by one page size: every value seen is the first plus a
/// multiple of their greatest common step, and they fill every step from
/// the lowest to the highest.
///
/// A parameter takes only the values its decision still needs. One whose
/// values step by 1 is never an offset, as no later value raises their
/// common step, and takes none. One that pages keeps its step, which a
/// later value may still lower, and its [`OFFSET_VALUES`] lowest values,
/// which a cursor rule's evidence names; its lowest, highest and count
/// stay as they were when it paged.
fn offset_value(
    connection: &Connection,
    parts: &Parts<'_>,
    (parameter, value): (&str, i64),
    key: &Url,
    touched: &mut Touched,
) -> rusqlite::Result<()> {
    let listing = (parts.host, parts.path, parameter);
    let seen = connection
        .prepare_cached(OFFSET_SEEN)?
        .query_row(listing, |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, bool>(5)?,
            ))
        })
        .optional()?;
    let seen = touched.found(seen);
    match seen {
        Some((anchor, step, .., true)) => {
            return paged_value(
                connection,
                parts,
                PagedOffset {
                    parameter,
                    value,
                    anchor,
                    step,
                },
                key,
                touched,
            );
        }
        Some((_, 1, .., false)) => return Ok(()),
        _ => {}
    }
    let inserted = connection
        .prepare_cached(
            "INSERT INTO rules_offset_values (host, path, parameter, value, url)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
        )?
        .execute((parts.host, parts.path, parameter, value, key.as_str()))?;
    touched.add(inserted);
    if inserted == 0 {
        return Ok(());
    }
    let (anchor, step, low, high, count) = match seen {
        None => (value, 0, value, value, 1),
        Some((anchor, step, low, high, count, _)) => (
            anchor,
            greatest_common_divisor(step, value.abs_diff(anchor)),
            low.min(value),
            high.max(value),
            count + 1,
        ),
    };
    let paged = step >= OFFSET_STEP && count >= OFFSET_VALUES && (high - low) / step + 1 == count;
    let recorded = connection
        .prepare_cached(
            "INSERT INTO rules_offsets (host, path, parameter, anchor, step, low, high, count, paged)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (host, path, parameter) DO UPDATE SET step = excluded.step,
                 low = excluded.low, high = excluded.high, count = excluded.count,
                 paged = excluded.paged",
        )?
        .execute((
            parts.host,
            parts.path,
            parameter,
            anchor,
            step,
            low,
            high,
            count,
            paged,
        ))?;
    touched.add(recorded);
    if paged {
        touched.add(
            connection
                .prepare_cached(
                    "DELETE FROM rules_offset_values
                     WHERE host = ?1 AND path = ?2 AND parameter = ?3 AND value > (
                         SELECT value FROM rules_offset_values
                         WHERE host = ?1 AND path = ?2 AND parameter = ?3
                         ORDER BY value LIMIT 1 OFFSET ?4)",
                )?
                .execute((parts.host, parts.path, parameter, OFFSET_VALUES - 1))?,
        );
    }
    Ok(())
}

/// Parameters describing an observed paged offset value.
#[derive(Clone, Copy)]
struct PagedOffset<'a> {
    parameter: &'a str,
    value: i64,
    anchor: i64,
    step: i64,
}

/// Records `offset.value` of `offset.parameter`, which pages `parts`' path
/// from `offset.anchor` by `offset.step`: lowers the step when the value is
/// off it, and keeps the value in place of the highest kept when it is lower.
fn paged_value(
    connection: &Connection,
    parts: &Parts<'_>,
    offset: PagedOffset<'_>,
    key: &Url,
    touched: &mut Touched,
) -> rusqlite::Result<()> {
    let PagedOffset {
        parameter,
        value,
        anchor,
        step,
    } = offset;
    let listing = (parts.host, parts.path, parameter);
    let lowered = greatest_common_divisor(step, value.abs_diff(anchor));
    if lowered != step {
        touched.add(
            connection
                .prepare_cached(
                    "UPDATE rules_offsets SET step = ?4
                     WHERE host = ?1 AND path = ?2 AND parameter = ?3",
                )?
                .execute((parts.host, parts.path, parameter, lowered))?,
        );
    }
    let highest: i64 = connection
        .prepare_cached(
            "SELECT value FROM rules_offset_values
             WHERE host = ?1 AND path = ?2 AND parameter = ?3 ORDER BY value DESC LIMIT 1",
        )?
        .query_row(listing, |row| row.get(0))?;
    touched.add(1);
    if value >= highest {
        return Ok(());
    }
    let inserted = connection
        .prepare_cached(
            "INSERT INTO rules_offset_values (host, path, parameter, value, url)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
        )?
        .execute((parts.host, parts.path, parameter, value, key.as_str()))?;
    touched.add(inserted);
    if inserted == 1 {
        touched.add(
            connection
                .prepare_cached(
                    "DELETE FROM rules_offset_values
                     WHERE host = ?1 AND path = ?2 AND parameter = ?3 AND value = ?4",
                )?
                .execute((parts.host, parts.path, parameter, highest))?,
        );
    }
    Ok(())
}

/// The greatest common divisor of `step` and `difference`, 0 being the
/// divisor of nothing yet.
fn greatest_common_divisor(step: i64, difference: u64) -> i64 {
    let (mut one, mut other) = (step.unsigned_abs(), difference);
    while other != 0 {
        (one, other) = (other, one % other);
    }
    i64::try_from(one).unwrap_or(i64::MAX)
}

/// Counts the link `key`, which the listing's page `from` gave to its own
/// path `parts`, as evidence of a cursor, and learns that the listing
/// prefers its cursor to each offset parameter the link lacks once three
/// of its pages each linked a value of one parameter of their own.
fn cursor(
    connection: &Connection,
    parts: &Parts<'_>,
    from: &Url,
    key: &Url,
    touched: &mut Touched,
) -> rusqlite::Result<()> {
    let mut statement = connection.prepare_cached(PAGED_OFFSETS)?;
    let offsets = statement
        .query_map((parts.host, parts.path), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    touched.add(offsets.len());
    if offsets.is_empty() {
        return Ok(());
    }
    let mut shown = None;
    for pair in &parts.pairs {
        let parameter = name(pair);
        if offsets.iter().any(|(offset, _)| offset == parameter) {
            continue;
        }
        if let Some(earlier) = cursor_link(connection, parts, pair, (from, key), touched)? {
            shown.get_or_insert((parameter, earlier));
        }
    }
    let Some((parameter, [(first_page, first_link), (second_page, second_link)])) = shown else {
        return Ok(());
    };
    for (offset, step) in offsets.iter().filter(|(offset, _)| !parts.has(offset)) {
        let mut statement = connection.prepare_cached(
            "SELECT url FROM rules_offset_values
             WHERE host = ?1 AND path = ?2 AND parameter = ?3 ORDER BY value LIMIT ?4",
        )?;
        let first: Vec<String> = statement
            .query_map((parts.host, parts.path, offset, OFFSET_VALUES), |row| {
                row.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?;
        touched.add(first.len());
        let mut listing = key.clone();
        listing.set_query(None);
        let evidence = format!(
            "`{offset}` steps by {step} on {listing} ({}), and three of its pages each link one value of `{parameter}` of their own: {first_page} links {first_link}, {second_page} links {second_link}, and {from} links {key}.",
            first.join(", ")
        );
        learn_rule(
            connection,
            RuleSpec {
                kind: CURSOR_PAGINATION,
                host: parts.host,
                path: parts.path,
                parameter: offset,
                form: "",
                evidence: &evidence,
            },
        )?;
    }
    Ok(())
}

/// Reads the link `key` that the page `from` gave under the query pair
/// `pair` of a listing's path `parts` against the links kept under its
/// parameter, those of the first two pages that gave one: keeps it when
/// it is the first or the second page's, answers those two pages, each
/// with its link, when a third page gave it with a value of its own, which
/// shows a cursor, and refutes the parameter when one page gave two values
/// or two pages the same one.
fn cursor_link(
    connection: &Connection,
    parts: &Parts<'_>,
    pair: &str,
    (from, key): (&Url, &Url),
    touched: &mut Touched,
) -> rusqlite::Result<Option<[(String, String); 2]>> {
    type Link = (String, String, String);
    let (parameter, value) = (name(pair), value(pair));
    let listing = (parts.host, parts.path, parameter);
    let kept = connection
        .prepare_cached(
            "SELECT value, page, url, second_value, second_page, second_url, refuted
             FROM rules_cursors WHERE host = ?1 AND path = ?2 AND parameter = ?3",
        )?
        .query_row(listing, |row| {
            let first: Link = (row.get(0)?, row.get(1)?, row.get(2)?);
            let second: Option<Link> = row
                .get::<_, Option<String>>(3)?
                .map(|value| Ok::<_, rusqlite::Error>((value, row.get(4)?, row.get(5)?)))
                .transpose()?;
            Ok((first, second, row.get::<_, bool>(6)?))
        })
        .optional()?;
    let Some((first, second, refuted)) = touched.found(kept) else {
        let kept = connection
            .prepare_cached(
                "INSERT INTO rules_cursors (host, path, parameter, value, page, url, refuted)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
            )?
            .execute((
                parts.host,
                parts.path,
                parameter,
                value,
                from.as_str(),
                key.as_str(),
            ))?;
        touched.add(kept);
        return Ok(None);
    };
    if refuted {
        return Ok(None);
    }
    let pages = std::iter::once(&first).chain(&second);
    let own = pages.clone().find(|(_, page, _)| page == from.as_str());
    let consistent = match own {
        // A page that gave a link already gives the same value again.
        Some((own, ..)) => own == value,
        // Another page gives a value no page gave before.
        None => pages.clone().all(|(other, ..)| other != value),
    };
    if !consistent {
        touched.add(
            connection
                .prepare_cached(
                    "UPDATE rules_cursors SET refuted = 1
                     WHERE host = ?1 AND path = ?2 AND parameter = ?3",
                )?
                .execute(listing)?,
        );
        return Ok(None);
    }
    if own.is_some() {
        return Ok(None);
    }
    let Some(second) = second else {
        let kept = connection
            .prepare_cached(
                "UPDATE rules_cursors SET second_value = ?4, second_page = ?5, second_url = ?6
                 WHERE host = ?1 AND path = ?2 AND parameter = ?3",
            )?
            .execute((
                parts.host,
                parts.path,
                parameter,
                value,
                from.as_str(),
                key.as_str(),
            ))?;
        touched.add(kept);
        return Ok(None);
    };
    Ok(Some([(first.1, first.2), (second.1, second.2)]))
}
