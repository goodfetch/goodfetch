//! Queue placement for pending and previously visited work items (ADR 0139).
//! Both reads use the source registrations that dispatch consults. A page
//! can declare an empty Label, just like the placeholder stored for a source.

use std::collections::BTreeMap;

use goodfetch_engine::admission::Waiting;
use rusqlite::Connection;

use crate::queues::{LANE_FIRST_VISIT, LANE_SOURCE, Place};

/// The place of a work item in its domain, independent of any cached lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueuePosition {
    /// Larger values run first among items outside the forefront.
    pub priority: i64,
    /// Position in the crawl, independent of the work item ID.
    pub order: i64,
    /// The latest item at the forefront runs first.
    pub forefront: bool,
    /// A sitemap or syndication source keeps its own lane on every visit.
    pub source: bool,
}

// Keep the projection next to its decoder. The work item is always aliased as w.
macro_rules! queue_columns {
    (source) => {
        "(EXISTS (SELECT 1 FROM sitemaps WHERE work_item = w.id)
          OR EXISTS (SELECT 1 FROM syndication_sources WHERE work_item = w.id))"
    };
    () => {
        $crate::queue_position::queue_columns!($crate::queue_position::queue_columns!(source))
    };
    ($source:expr) => {
        concat!("w.priority, w.position, w.forefront IS NOT NULL, ", $source)
    };
}
pub(crate) use queue_columns;

macro_rules! ranked {
    ($from:expr) => {
        concat!(
            "SELECT w.id, w.domain_key, w.priority, w.position, w.forefront,
                    row_number() OVER (
                        PARTITION BY w.domain_key ORDER BY w.forefront DESC, w.priority DESC, w.position
                    ) AS rank",
            $from,
            " AND w.domain_key IS NOT NULL"
        )
    };
}

impl QueuePosition {
    /// Where this row competes within its lane.
    #[must_use]
    pub fn place(self) -> Place {
        Place::new(self.forefront, self.priority, self.order)
    }

    pub(crate) fn read(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            priority: row.get(column)?,
            order: row.get(column + 1)?,
            forefront: row.get(column + 2)?,
            source: row.get(column + 3)?,
        })
    }

    /// How this item waits for its first visit or a later visit.
    #[must_use]
    pub(crate) fn waiting(self, id: String, key: String, page_lane: u8) -> Waiting {
        Waiting {
            id,
            key,
            priority: self.priority,
            order: self.order,
            forefront: self.forefront,
            lane: if self.source { LANE_SOURCE } else { page_lane },
        }
    }
}

/// The first `limit` work items not keyed yet, in order, each paired with its URL.
///
/// # Errors
///
/// Returns SQLite errors from reading the pending items.
pub fn unkeyed(connection: &Connection, limit: usize) -> rusqlite::Result<Vec<(String, Waiting)>> {
    connection
        .prepare_cached(concat!(
            "SELECT w.url, w.id, ",
            queue_columns!(),
            " FROM work_items w WHERE w.domain_key IS NULL ORDER BY w.position LIMIT ?1",
        ))?
        .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
            let item =
                QueuePosition::read(row, 2)?.waiting(row.get(1)?, String::new(), LANE_FIRST_VISIT);
            Ok((row.get(0)?, item))
        })?
        .collect()
}

fn waiting_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Waiting> {
    Ok(QueuePosition::read(row, 2)?.waiting(row.get(0)?, row.get(1)?, LANE_FIRST_VISIT))
}

/// How many candidates the domain queue needs before choosing its next item.
#[derive(Clone, Copy, Debug)]
pub enum PendingBound {
    /// Batch crawls rank all pending work together.
    PerDomain(usize),
    /// Continuous crawls choose between sources and first visits at admission.
    PerLane(usize),
}

impl PendingBound {
    /// The bound for the queues in this Run.
    #[must_use]
    pub const fn for_run(continuous: bool, bound: usize) -> Self {
        if continuous {
            Self::PerLane(bound)
        } else {
            Self::PerDomain(bound)
        }
    }

    /// The length of each queue's prefix.
    #[must_use]
    pub const fn count(self) -> usize {
        match self {
            Self::PerDomain(count) | Self::PerLane(count) => count,
        }
    }
}

/// Pending work for one domain or every domain, in the caller's read transaction.
/// Across domains the earliest position gets the first turn.
///
/// # Errors
///
/// Returns SQLite errors from reading the pending items.
pub fn waiting(
    connection: &Connection,
    key: Option<&str>,
    bound: PendingBound,
) -> rusqlite::Result<Vec<Waiting>> {
    let limit = i64::try_from(bound.count()).unwrap_or(i64::MAX);
    let mut prefix = match key {
        Some(key) => connection
            .prepare_cached(concat!(
                "SELECT w.id, w.domain_key, ",
                queue_columns!(),
                " FROM work_items w WHERE w.status = 'pending' AND w.domain_key = ?1
                 ORDER BY w.forefront DESC, w.priority DESC, w.position LIMIT ?2",
            ))?
            .query_map((key, limit), waiting_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => connection
            .prepare_cached(concat!(
                "SELECT w.id, w.domain_key, ",
                queue_columns!(),
                " FROM (",
                ranked!(" FROM work_items w WHERE w.status = 'pending'"),
                ") w WHERE w.rank <= ?1 ORDER BY w.position",
            ))?
            .query_map([limit], waiting_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    if let PendingBound::PerLane(count) = bound
        && count > 0
        && prefix.len() >= count
    {
        let more = complete_lanes(connection, &prefix, limit)?;
        if !more.is_empty() {
            prefix.extend(more);
            if key.is_none() {
                prefix.sort_unstable_by_key(|item| item.order);
            }
        }
    }
    Ok(prefix)
}

/// A full mixed prefix may hide a whole lane. Each lane needs as many
/// more candidates as the other lane took from the prefix.
fn complete_lanes(
    connection: &Connection,
    prefix: &[Waiting],
    bound: i64,
) -> rusqlite::Result<Vec<Waiting>> {
    let mut counts = BTreeMap::<&str, [i64; 2]>::new();
    for item in prefix {
        counts.entry(&item.key).or_default()[usize::from(item.lane == LANE_SOURCE)] += 1;
    }
    let mut more = Vec::new();
    let mut offsets = BTreeMap::new();
    for (key, [pages, sources]) in counts {
        if pages + sources < bound {
            continue;
        }
        if sources > 0 {
            let mut query = connection.prepare_cached(concat!(
                "SELECT w.id, w.domain_key, ",
                queue_columns!("0"),
                " FROM work_items w WHERE w.status = 'pending' AND w.domain_key = ?1 AND NOT ",
                queue_columns!(source),
                " ORDER BY w.forefront DESC, w.priority DESC, w.position LIMIT ?2 OFFSET ?3",
            ))?;
            for item in query.query_map((key, sources, pages), waiting_from_row)? {
                more.push(item?);
            }
        }
        if pages > 0 {
            offsets.insert(key, sources);
        }
    }
    complete_sources(connection, &offsets, bound, &mut more)?;
    Ok(more)
}

/// Drive the read from the registrations. A rare source may follow any
/// number of higher-priority pages. A source in both tables waits only once.
macro_rules! registered_sources {
    () => {
        " FROM (
             SELECT work_item FROM sitemaps
             UNION ALL
             SELECT f.work_item FROM syndication_sources f
             WHERE NOT EXISTS (SELECT 1 FROM sitemaps WHERE work_item = f.work_item)
         ) s CROSS JOIN work_items w ON w.id = s.work_item
         WHERE w.status = 'pending'"
    };
}

fn complete_sources(
    connection: &Connection,
    offsets: &BTreeMap<&str, i64>,
    bound: i64,
    more: &mut Vec<Waiting>,
) -> rusqlite::Result<()> {
    let Some((&key, &offset)) = offsets.first_key_value() else {
        return Ok(());
    };
    if offsets.len() == 1 {
        let mut query = connection.prepare_cached(concat!(
            "SELECT w.id, w.domain_key, ",
            queue_columns!("1"),
            registered_sources!(),
            " AND w.domain_key = ?1
              ORDER BY w.forefront DESC, w.priority DESC, w.position LIMIT ?2 OFFSET ?3",
        ))?;
        for item in query.query_map((key, bound - offset, offset), waiting_from_row)? {
            more.push(item?);
        }
        return Ok(());
    }

    // Opening a Run can fill thousands of domains. Rank the registrations
    // once across all of them, returning at most one prefix per domain.
    let mut query = connection.prepare_cached(concat!(
        "SELECT w.id, w.domain_key, ",
        queue_columns!("1"),
        ", w.rank FROM (",
        ranked!(registered_sources!()),
        ") w WHERE w.rank <= ?1",
    ))?;
    let mut rows = query.query([bound])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(1)?;
        let rank: i64 = row.get(6)?;
        if offsets.get(key.as_str()).is_some_and(|&seen| rank > seen) {
            more.push(QueuePosition::read(row, 2)?.waiting(row.get(0)?, key, LANE_SOURCE));
        }
    }
    Ok(())
}
