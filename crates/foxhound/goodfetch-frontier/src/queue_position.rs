//! Queue placement for pending and previously visited work items (ADR 0139).
//! Both reads use the source registrations that dispatch consults. A page
//! can declare an empty Label, just like the placeholder stored for a source.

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
    () => {
        "w.priority, w.position, w.forefront IS NOT NULL,
         (EXISTS (SELECT 1 FROM sitemaps WHERE work_item = w.id)
          OR EXISTS (SELECT 1 FROM syndication_sources WHERE work_item = w.id))"
    };
}
pub(crate) use queue_columns;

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

/// Pending work for one domain or every domain, up to `bound` per domain.
///
/// # Errors
///
/// Returns SQLite errors from reading the pending items.
pub fn waiting(
    connection: &Connection,
    key: Option<&str>,
    bound: usize,
) -> rusqlite::Result<Vec<Waiting>> {
    let bound = i64::try_from(bound).unwrap_or(i64::MAX);
    match key {
        Some(key) => connection
            .prepare_cached(concat!(
                "SELECT w.id, w.domain_key, ",
                queue_columns!(),
                " FROM work_items w WHERE w.status = 'pending' AND w.domain_key = ?1
                 ORDER BY w.forefront DESC, w.priority DESC, w.position LIMIT ?2",
            ))?
            .query_map((key, bound), waiting_from_row)?
            .collect(),
        None => connection
            .prepare_cached(concat!(
                "SELECT w.id, w.domain_key, ",
                queue_columns!(),
                " FROM (
                     SELECT id, domain_key, priority, position, forefront, row_number() OVER (
                         PARTITION BY domain_key ORDER BY forefront DESC, priority DESC, position
                     ) AS rank
                     FROM work_items WHERE status = 'pending' AND domain_key IS NOT NULL
                 ) w WHERE w.rank <= ?1 ORDER BY w.position",
            ))?
            .query_map([bound], waiting_from_row)?
            .collect(),
    }
}
