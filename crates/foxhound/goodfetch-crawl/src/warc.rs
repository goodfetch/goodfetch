//! A crawl's WARC 1.1 archive configuration and committed-length table
//! (ADRs 0105 and 0122; spec #582): resolves `warc.*` settings, stores each
//! WARC file's committed byte length in `warc_files` inside the same SQLite
//! transaction as the attempt whose records it holds, and reads those lengths
//! on resume so the Run trace's WARC writer cuts back any torn or uncommitted
//! bytes before continuing the same files.

use std::path::{Path, PathBuf};

use goodfetch_engine::run_state::RunStateTables;
use goodfetch_engine::run_trace::CommittedWarcFile;
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::foxhound::warc::{
    WARC_COMPRESSION, WARC_CONTENT, WARC_ENABLED, WARC_FOLDER, WARC_MAX_FILE_SIZE, WarcCompression,
    WarcContent,
};
use rusqlite::Connection;

/// The run-state table holding each WARC file's committed length alongside the
/// attempts whose records it holds (ADR 0122).
pub(crate) const TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-crawl-warc",
    statements: &["CREATE TABLE IF NOT EXISTS warc_files ( \
            sequence INTEGER NOT NULL PRIMARY KEY, \
            filename TEXT NOT NULL, \
            committed_length INTEGER NOT NULL \
        ) STRICT"],
};

/// Resolved WARC output configuration for a live crawl when `warc.enabled` is true.
#[derive(Clone, Debug)]
pub(crate) struct WarcSettings {
    /// Folder where WARC files are written (`warc.folder`, or `<run_folder>/warc`).
    folder: PathBuf,
    /// Which HTTP exchanges to archive (`all` or `documents`).
    content: WarcContent,
    /// Rollover threshold in bytes (`warc.max_file_size`).
    max_file_size: u64,
    /// Per-record gzip (`gzip`) or plain (`none`).
    compression: WarcCompression,
}

pub(crate) fn resolve_folder(run_folder: &Path, configured: Option<&str>) -> PathBuf {
    configured
        .filter(|text| !text.is_empty())
        .map_or_else(|| run_folder.join("warc"), PathBuf::from)
}

impl WarcSettings {
    /// Resolves WARC settings for a Run whose folder is `run_folder`; returns
    /// `None` when `warc.enabled` is false.
    #[must_use]
    pub(crate) fn from_resolved(settings: &Resolved, run_folder: &Path) -> Option<Self> {
        if !settings.get::<bool>(&WARC_ENABLED) {
            return None;
        }
        let content = match settings.get::<&str>(&WARC_CONTENT) {
            "documents" => WarcContent::Documents,
            _ => WarcContent::All,
        };
        let compression = match settings.get::<&str>(&WARC_COMPRESSION) {
            "none" => WarcCompression::None,
            _ => WarcCompression::Gzip,
        };
        let max_file_size = settings.get::<u64>(&WARC_MAX_FILE_SIZE);
        let folder = resolve_folder(run_folder, settings.get::<Option<&str>>(&WARC_FOLDER));
        Some(Self {
            folder,
            content,
            max_file_size,
            compression,
        })
    }

    /// Folder where the Run's WARC files are written.
    #[must_use]
    pub(crate) fn folder(&self) -> &Path {
        &self.folder
    }

    /// Which HTTP exchanges to archive (`all` or `documents`).
    #[must_use]
    pub(crate) fn content(&self) -> WarcContent {
        self.content
    }

    /// Builds the [`goodfetch_engine::run_trace::WarcOutputConfig`] for this Run.
    #[must_use]
    pub(crate) fn output_config(
        &self,
        run_id: goodfetch_protocol::run::RunId,
        now: std::time::SystemTime,
        id_seed: u64,
        committed: Vec<CommittedWarcFile>,
    ) -> goodfetch_engine::run_trace::WarcOutputConfig {
        goodfetch_engine::run_trace::WarcOutputConfig {
            folder: self.folder.clone(),
            run_id,
            software: format!("Foxhound {}", env!("CARGO_PKG_VERSION")),
            gzip: self.compression == WarcCompression::Gzip,
            max_file_size: self.max_file_size,
            now,
            id_seed,
            committed,
        }
    }
}

/// Reads all committed WARC files for the Run from `connection`, ordered by
/// sequence number ascending.
///
/// # Errors
///
/// Returns any SQLite error.
pub(crate) fn read_committed(connection: &Connection) -> rusqlite::Result<Vec<CommittedWarcFile>> {
    let mut statement = connection.prepare_cached(
        "SELECT sequence, filename, committed_length FROM warc_files ORDER BY sequence ASC",
    )?;
    let rows = statement.query_map([], |row| {
        let sequence: i64 = row.get(0)?;
        let filename: String = row.get(1)?;
        let committed_length: i64 = row.get(2)?;
        Ok(CommittedWarcFile {
            sequence: u64::try_from(sequence).unwrap_or(1),
            filename,
            committed_length: u64::try_from(committed_length).unwrap_or(0),
        })
    })?;
    rows.collect()
}

/// Records updated committed WARC file lengths inside the current SQLite
/// transaction (alongside the attempt's Records and outcome, ADR 0122).
///
/// # Errors
///
/// Returns any SQLite error.
pub(crate) fn record_committed(
    connection: &Connection,
    files: &[CommittedWarcFile],
) -> rusqlite::Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let mut statement = connection.prepare_cached(
        "INSERT INTO warc_files (sequence, filename, committed_length) \
         VALUES (?1, ?2, ?3) \
         ON CONFLICT(sequence) DO UPDATE SET \
             filename = excluded.filename, \
             committed_length = excluded.committed_length",
    )?;
    for file in files {
        let sequence = i64::try_from(file.sequence).unwrap_or(i64::MAX);
        let length = i64::try_from(file.committed_length).unwrap_or(i64::MAX);
        statement.execute((sequence, &file.filename, length))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
