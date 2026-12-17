//! Bounded selection snapshots and consistency-checked Export paging over the
//! run file's `records` table (ADR 0103).

use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::{RunError, RunReader};
use goodfetch_protocol::foxhound::export::ExportSelectionChangeReason;
use rusqlite::Connection;

use super::{CommittedText, Pages, wall_condition};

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

impl Pages {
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
}
