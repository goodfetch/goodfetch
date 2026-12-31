//! Unified deletion of committed Records and their `record_search` FTS5 index
//! rows (ADRs 0016, 0031, 0103 and 0139): preserves monotonic
//! `dataset_sequences` before deleting, enables `secure-delete` on
//! `record_search` once when present, and filters age cutoffs in SQL.

use std::time::SystemTime;

use goodfetch_engine::sqlite_store::has_table;
use rusqlite::Connection;

use crate::sequences;

/// Normalizes a UTC RFC 3339 `committed_at` string in SQL so lexicographical
/// comparison matches exact `SystemTime` order across both whole-second
/// (`...Z`) and fractional-second (`...123Z`) timestamps.
const NORMALIZED_COMMITTED_AT: &str = "CASE WHEN instr(committed_at, '.') > 0 \
    THEN rtrim(rtrim(rtrim(committed_at, 'Z'), '0'), '.') \
    ELSE rtrim(committed_at, 'Z') END";

/// Formats `at` as a normalized UTC RFC 3339 key matching
/// [`NORMALIZED_COMMITTED_AT`].
fn normalized_timestamp(at: SystemTime) -> rusqlite::Result<String> {
    let text = goodfetch_protocol::point_in_time::to_rfc3339(at)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    Ok(text.trim_end_matches('Z').to_owned())
}

/// Unified deletion helper for committed Records and their `record_search`
/// FTS5 index rows: preserves monotonic `dataset_sequences` before deleting,
/// enables `secure-delete` on `record_search` once when present, and deletes
/// index rows alongside `records` rows.
pub(crate) struct RecordDeleter<'a> {
    connection: &'a Connection,
    has_search: bool,
    secured: bool,
}

impl<'a> RecordDeleter<'a> {
    /// Prepares a deleter for `connection`, checking once whether
    /// `record_search` exists.
    ///
    /// # Errors
    ///
    /// The run file's, when `sqlite_schema` cannot be queried.
    pub(crate) fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            connection,
            has_search: has_table(connection, "record_search")?,
            secured: false,
        })
    }

    fn ensure_secure_delete(&mut self) -> rusqlite::Result<()> {
        if self.has_search && !self.secured {
            self.connection
                .prepare_cached(
                    "INSERT INTO record_search(record_search, rank) VALUES ('secure-delete', 1)",
                )?
                .execute([])?;
            self.secured = true;
        }
        Ok(())
    }

    /// Deletes every committed Record of `dataset` and its `record_search`
    /// rows, preserving `dataset`'s monotonic Record sequence.
    ///
    /// # Errors
    ///
    /// The run file's, when the rows cannot be deleted.
    pub(crate) fn delete_dataset(&mut self, dataset: &str) -> rusqlite::Result<u64> {
        sequences::preserve_record_sequence(self.connection, dataset)?;
        self.ensure_secure_delete()?;
        if self.has_search {
            self.connection
                .prepare_cached("DELETE FROM record_search WHERE dataset = ?1")?
                .execute([dataset])?;
        }
        let deleted = self
            .connection
            .prepare_cached("DELETE FROM records WHERE dataset = ?1")?
            .execute([dataset])?;
        Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
    }

    /// Deletes the specific `(dataset, number)` committed Records and their
    /// `record_search` rows, preserving each affected Dataset's sequence.
    ///
    /// # Errors
    ///
    /// The run file's, when the rows cannot be deleted.
    pub(crate) fn delete_numbers(&mut self, targets: &[(String, i64)]) -> rusqlite::Result<u64> {
        if targets.is_empty() {
            return Ok(0);
        }
        sequences::preserve_record_sequences(
            self.connection,
            targets.iter().map(|(dataset, _)| dataset.as_str()),
        )?;
        self.ensure_secure_delete()?;
        let mut delete_record = self
            .connection
            .prepare_cached("DELETE FROM records WHERE dataset = ?1 AND number = ?2")?;
        let mut delete_search =
            if self.has_search {
                Some(self.connection.prepare_cached(
                    "DELETE FROM record_search WHERE dataset = ?1 AND number = ?2",
                )?)
            } else {
                None
            };
        let mut deleted = 0_u64;
        for (dataset, number) in targets {
            if let Some(delete_search) = &mut delete_search {
                delete_search.execute((dataset, number))?;
            }
            let removed = delete_record.execute((dataset, number))?;
            deleted = deleted.saturating_add(u64::try_from(removed).unwrap_or(u64::MAX));
        }
        Ok(deleted)
    }

    /// Deletes committed Records of `dataset` with `committed_at < cutoff` in
    /// SQL along with their `record_search` rows, preserving the Dataset's
    /// sequence when at least one row matches.
    ///
    /// # Errors
    ///
    /// The run file's, when the rows cannot be queried or deleted.
    pub(crate) fn delete_before(
        &mut self,
        dataset: &str,
        cutoff: SystemTime,
    ) -> rusqlite::Result<u64> {
        let cutoff_key = normalized_timestamp(cutoff)?;
        let any_expired = self
            .connection
            .prepare_cached(&format!(
                "SELECT 1 FROM records WHERE dataset = ?1 AND {NORMALIZED_COMMITTED_AT} < ?2 LIMIT 1"
            ))?
            .exists((dataset, &cutoff_key))?;
        if !any_expired {
            return Ok(0);
        }
        sequences::preserve_record_sequence(self.connection, dataset)?;
        self.ensure_secure_delete()?;
        if self.has_search {
            self.connection
                .prepare_cached(&format!(
                    "DELETE FROM record_search
                     WHERE dataset = ?1
                       AND number IN (
                           SELECT number FROM records
                           WHERE dataset = ?1 AND {NORMALIZED_COMMITTED_AT} < ?2
                       )"
                ))?
                .execute((dataset, &cutoff_key))?;
        }
        let removed = self
            .connection
            .prepare_cached(&format!(
                "DELETE FROM records WHERE dataset = ?1 AND {NORMALIZED_COMMITTED_AT} < ?2"
            ))?
            .execute((dataset, &cutoff_key))?;
        Ok(u64::try_from(removed).unwrap_or(u64::MAX))
    }

    /// Deletes committed Records of `dataset` whose number is at most
    /// `max_number` and whose `committed_at <= cutoff`, together with their
    /// `record_search` rows.
    ///
    /// # Errors
    ///
    /// The run file's, when the rows cannot be deleted.
    pub(crate) fn delete_acknowledged_through(
        &mut self,
        dataset: &str,
        max_number: i64,
        cutoff: SystemTime,
    ) -> rusqlite::Result<u64> {
        let cutoff_key = normalized_timestamp(cutoff)?;
        sequences::preserve_record_sequence(self.connection, dataset)?;
        self.ensure_secure_delete()?;
        if self.has_search {
            self.connection
                .prepare_cached(&format!(
                    "DELETE FROM record_search
                     WHERE dataset = ?1
                       AND number IN (
                           SELECT number FROM records
                           WHERE dataset = ?1 AND number <= ?2 AND {NORMALIZED_COMMITTED_AT} <= ?3
                       )"
                ))?
                .execute((dataset, max_number, &cutoff_key))?;
        }
        let removed = self
            .connection
            .prepare_cached(&format!(
                "DELETE FROM records
                 WHERE dataset = ?1 AND number <= ?2 AND {NORMALIZED_COMMITTED_AT} <= ?3"
            ))?
            .execute((dataset, max_number, &cutoff_key))?;
        Ok(u64::try_from(removed).unwrap_or(u64::MAX))
    }
}
