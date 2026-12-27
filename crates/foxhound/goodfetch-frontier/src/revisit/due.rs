//! Eligibility by date and placement of due work at admission (ADR 0139).

use goodfetch_engine::admission::Waiting;
use rusqlite::{Connection, OptionalExtension as _, params};

use super::{ScheduledRevisit, i64_to_u64, u64_to_i64};
use crate::queue_position::{QueuePosition, queue_columns};
use crate::queues::{BOUND, LANE_REVISIT};

/// Default bounded window of due revisit rows read per domain queue fill
/// when revisit state is read from the run file (ADR 0139).
pub const DUE_WINDOW_LIMIT: usize = BOUND;

impl ScheduledRevisit {
    /// The queue entry for a scheduled visit. Gone URLs have no due time.
    #[must_use]
    pub fn due_entry(&self, now_ms: u64) -> Option<DueEntry> {
        Some(DueEntry {
            next_visit_at: self.row.next_visit_at.filter(|&due| due <= now_ms)?,
            work_item: self.row.work_item.clone(),
            domain_key: self.row.domain_key.clone(),
            position: self.position,
        })
    }
}

/// A due revisit and its place in its domain's queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueEntry {
    /// Work item ID.
    pub work_item: String,
    /// Domain key.
    pub domain_key: String,
    /// Scheduled due timestamp in milliseconds since Unix epoch.
    pub next_visit_at: u64,
    /// Where this work item waits within its domain.
    pub position: QueuePosition,
}

impl DueEntry {
    /// A due source competes with new sources. A returning page competes with other revisits.
    #[must_use]
    pub fn into_waiting(self) -> Waiting {
        self.position
            .waiting(self.work_item, self.domain_key, LANE_REVISIT)
    }
}

// Seek the next unread tuple. Several domains and whole windows of items
// can have the same timestamp. A time-only cursor would lose those ties.
pub(super) const DUE_FOR_DOMAIN: &str = concat!(
    "SELECT r.work_item, r.domain_key, r.next_visit_at, ",
    queue_columns!(),
    " FROM revisits r CROSS JOIN work_items w ON w.id = r.work_item
      WHERE r.domain_key = ?2 AND (r.next_visit_at, r.work_item) >= (?1, ?3)
        AND r.next_visit_at IS NOT NULL AND w.status IN ('succeeded', 'failed', 'unchanged')
      ORDER BY r.next_visit_at, r.work_item LIMIT ?4"
);

pub(super) const DUE_GLOBALLY: &str = concat!(
    "SELECT r.work_item, r.domain_key, r.next_visit_at, ",
    queue_columns!(),
    " FROM revisits r CROSS JOIN work_items w ON w.id = r.work_item
      WHERE (r.next_visit_at, r.domain_key, r.work_item) >= (?1, ?2, ?3)
        AND r.next_visit_at IS NOT NULL AND w.status IN ('succeeded', 'failed', 'unchanged')
      ORDER BY r.next_visit_at, r.domain_key, r.work_item LIMIT ?4"
);

/// The inclusive start of a window in the schedule's chronological index.
/// The empty key and ID sort before the first item at the given millisecond.
pub type DueKey = (u64, String, String);

/// One bounded read, by date for discovery or by place for a refill.
#[derive(Debug, Default)]
pub struct DueWindow<K = DueKey> {
    /// Eligible candidates in index order. The gate chooses within each domain.
    pub entries: Vec<DueEntry>,
    /// First unread entry in the same index, possibly a future wake.
    pub next: Option<K>,
}

/// Reads a bounded prefix starting at `from`, optionally within one domain.
/// A lookahead row gives the next key without another reader checkout.
///
/// # Errors
///
/// Returns errors from reading the schedule and work items.
pub fn due_window(
    connection: &Connection,
    domain_key: Option<&str>,
    from: &DueKey,
    now_ms: u64,
    limit: usize,
) -> rusqlite::Result<DueWindow> {
    let mut statement = connection.prepare_cached(if domain_key.is_some() {
        DUE_FOR_DOMAIN
    } else {
        DUE_GLOBALLY
    })?;
    let cap = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut rows = statement.query(params![
        u64_to_i64(from.0),
        domain_key.unwrap_or(&from.1),
        &from.2,
        cap
    ])?;
    let mut window = DueWindow::default();
    while let Some(row) = rows.next()? {
        let due = i64_to_u64(row.get(2)?);
        if due > now_ms || window.entries.len() == limit {
            window.next = Some((due, row.get(1)?, row.get(0)?));
            break;
        }
        window.entries.push(decode_due(row)?);
    }
    Ok(window)
}

// The index starts with (status, domain, forefront DESC, priority DESC,
// position). SQLite can merge one ordered stream per ended status without
// sorting the domain. The leading part of each range is always fixed.
macro_rules! by_status {
    ($status:literal, $range:literal) => {
        concat!(
            "SELECT w.id, w.domain_key, r.next_visit_at, ",
            queue_columns!(),
            " AS source, w.forefront
             FROM work_items w CROSS JOIN revisits r ON r.work_item = w.id
             WHERE w.status = '",
            $status,
            "' AND w.domain_key = ?1
               AND r.next_visit_at <= ?2 AND source = ?3 AND ",
            $range
        )
    };
}

macro_rules! by_place {
    ($range:literal) => {
        concat!(
            by_status!("succeeded", $range),
            " UNION ALL ",
            by_status!("failed", $range),
            " UNION ALL ",
            by_status!("unchanged", $range),
            " ORDER BY w.forefront DESC, w.priority DESC, w.position LIMIT ?6"
        )
    };
}

pub(super) const BEYOND_WINDOW: &str =
    "SELECT 1 FROM revisits WHERE domain_key = ?1 AND next_visit_at <= ?2
     ORDER BY next_visit_at, work_item LIMIT 1 OFFSET ?3";
pub(super) const FOREMOST: &str = by_place!("w.forefront <= ?4");
pub(super) const SAME_PRIORITY: &str =
    by_place!("w.forefront IS NULL AND w.priority = ?4 AND w.position >= ?5");
pub(super) const LOWER_PRIORITY: &str = by_place!("w.forefront IS NULL AND w.priority < ?4");

/// A domain lane that exhausted its resident requests. Start at its first
/// excluded position, even while earlier claims await the writer.
///
/// # Errors
///
/// Returns errors from reading the schedule and work items.
pub fn refill_window(
    connection: &Connection,
    key: &str,
    from: QueuePosition,
    now_ms: u64,
) -> rusqlite::Result<DueWindow<QueuePosition>> {
    // When only a few dates have elapsed, selecting by date also avoids
    // walking past an arbitrary number of sleeping higher-priority rows.
    let dense = connection.prepare_cached(BEYOND_WINDOW)?.exists(params![
        key,
        u64_to_i64(now_ms),
        i64::try_from(BOUND).unwrap_or(i64::MAX)
    ])?;
    if !dense {
        let mut entries =
            due_window(connection, Some(key), &DueKey::default(), now_ms, BOUND)?.entries;
        entries.retain(|entry| {
            entry.position.source == from.source && entry.position.place() >= from.place()
        });
        return Ok(DueWindow {
            entries,
            next: None,
        });
    }
    let mut entries = Vec::new();
    let mut read = |sql: &str, bound: i64, position: i64| -> rusqlite::Result<()> {
        let room = (BOUND + 1).saturating_sub(entries.len());
        if room > 0 {
            let mut query = connection.prepare_cached(sql)?;
            let mut rows = query.query(params![
                key,
                u64_to_i64(now_ms),
                from.source,
                bound,
                position,
                i64::try_from(room).unwrap_or(i64::MAX)
            ])?;
            while let Some(row) = rows.next()? {
                entries.push(decode_due(row)?);
            }
        }
        Ok(())
    };
    let (priority, position) = if from.forefront {
        read(FOREMOST, from.order, 0)?;
        (i64::MAX, i64::MIN)
    } else {
        (from.priority, from.order)
    };
    read(SAME_PRIORITY, priority, position)?;
    read(LOWER_PRIORITY, priority, 0)?;
    let next = if entries.len() > BOUND {
        entries.pop().map(|entry| entry.position)
    } else {
        None
    };
    Ok(DueWindow { entries, next })
}

/// Returns the earliest `next_visit_at` across all scheduled revisits in
/// `connection`, using the `revisits_next_due` index, or `None` if none is
/// scheduled.
///
/// # Errors
///
/// Returns SQLite errors from reading the index.
pub fn earliest_due(connection: &Connection) -> rusqlite::Result<Option<u64>> {
    let mut statement = connection.prepare_cached(
        "SELECT next_visit_at FROM revisits
         WHERE next_visit_at IS NOT NULL
         ORDER BY next_visit_at ASC
         LIMIT 1",
    )?;
    statement
        .query_row([], |row| Ok(i64_to_u64(row.get::<_, i64>(0)?)))
        .optional()
}

fn decode_due(row: &rusqlite::Row<'_>) -> rusqlite::Result<DueEntry> {
    Ok(DueEntry {
        work_item: row.get(0)?,
        domain_key: row.get(1)?,
        next_visit_at: i64_to_u64(row.get::<_, i64>(2)?),
        position: QueuePosition::read(row, 3)?,
    })
}
