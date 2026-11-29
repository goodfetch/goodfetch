//! WARC 1.1 output writer running on the Run trace's single actor (ADRs 0105,
//! 0122 and 0140 D9): writes whole `request` + `response` record pairs through
//! Collie's one [`crate::warc::Writer`], rolls over at `warc.max_file_size`,
//! and cuts committed files back to their committed length on resume so no
//! torn or uncommitted record survives a crash or storage stop.
//!
//! Sharing the Run trace's writer actor keeps per-record opens and spawns at
//! zero (`E5.file_opens`, `E5.spawns`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::run::RunId;

use crate::response_recording::{self, SanitizedExchange};
use crate::warc::{self, WRITER_VERSION, WarcInfo, Writer};

use super::opening;

/// One WARC file's committed state recorded in the Run's run state alongside
/// the attempt whose records it holds (ADR 0122).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedWarcFile {
    /// 1-based sequence number in the Run's rollover sequence.
    pub sequence: u64,
    /// File name within the WARC folder (e.g. `<run_id>-00001.warc.gz`).
    pub filename: String,
    /// Exact committed byte length of the file.
    pub committed_length: u64,
}

/// Configuration for a Run's WARC 1.1 output writer on its `RunTrace` actor.
#[derive(Clone, Debug)]
pub struct WarcOutputConfig {
    /// Folder where the Run's WARC files are written.
    pub folder: PathBuf,
    /// The Run's ID (used in filenames and `warcinfo`).
    pub run_id: RunId,
    /// Engine Product and version recorded in `warcinfo` (`software` field).
    pub software: String,
    /// Whether each WARC record is written as its own gzip member (`.warc.gz`).
    pub gzip: bool,
    /// Byte threshold at which the writer rolls over to the next file.
    pub max_file_size: u64,
    /// Timestamp for `warcinfo` records.
    pub now: std::time::SystemTime,
    /// Deterministic seed for `WARC-Record-ID` UUIDs.
    pub id_seed: u64,
    /// Committed WARC files from run state (empty on fresh start; non-empty on resume).
    pub committed: Vec<CommittedWarcFile>,
}

/// State of the WARC output folder creation on the actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FolderState {
    Unchecked,
    Tried,
    Ready,
}

/// Pre-append snapshot of [`WarcOutput`] so an I/O error mid-append or a
/// subsequent SQLite refusal / `LeaseLost` can roll back any uncommitted bytes
/// without ever letting a later attempt seal them into `committed_length`.
#[derive(Clone)]
struct RollbackPoint {
    sequence: u64,
    filename: String,
    length: u64,
    has_data_records: bool,
    file_tried: bool,
    record_counter: u64,
    /// Whether `filename` already existed with committed bytes before this
    /// append (`length > 0`). When false, rollback removes the newly created
    /// file.
    existed: bool,
}

/// State of a Run's WARC output writer held by the `RunTrace` actor.
pub(super) struct WarcOutput {
    config: WarcOutputConfig,
    work: CountedWork,
    folder_state: FolderState,
    file_tried: bool,
    current_sequence: u64,
    current_filename: String,
    current_length: u64,
    has_data_records: bool,
    record_counter: u64,
    file: Option<File>,
    /// Latched once any WARC write or rollback fails so subsequent appends on
    /// this Run immediately fail instead of writing past uncommitted bytes.
    failed: bool,
    /// Snapshot captured before the last successful `append`, available for
    /// [`Self::rollback`] if SQLite does not commit that attempt.
    pending_rollback: Option<RollbackPoint>,
}

impl WarcOutput {
    /// Configures the WARC writer for a fresh start or resume, cutting any
    /// existing committed files back to their committed length and removing
    /// any uncommitted files left by an earlier stop or crash (ADR 0122).
    pub(super) fn configure(config: WarcOutputConfig, work: CountedWork) -> io::Result<Self> {
        cut_back_and_clean(&config.folder, &config.run_id, &config.committed, &work)?;
        let (current_sequence, current_filename, current_length, has_data_records, record_counter) =
            if let Some(last) = config.committed.last() {
                let offset = config
                    .committed
                    .iter()
                    .fold(0_u64, |acc, f| acc.saturating_add(f.committed_length))
                    .saturating_add(config.committed.len() as u64);
                (
                    last.sequence,
                    last.filename.clone(),
                    last.committed_length,
                    last.committed_length > 0,
                    offset,
                )
            } else {
                (
                    1,
                    warc_filename(&config.run_id, 1, config.gzip),
                    0,
                    false,
                    0,
                )
            };
        Ok(Self {
            config,
            work,
            folder_state: FolderState::Unchecked,
            file_tried: false,
            current_sequence,
            current_filename,
            current_length,
            has_data_records,
            record_counter,
            file: None,
            failed: false,
            pending_rollback: None,
        })
    }

    /// Appends `exchanges` as whole `request` + `response` record pairs,
    /// rolling over at `max_file_size`, flushes the active file, and returns
    /// the updated committed-length entries for every file touched.
    ///
    /// On any I/O error, latches [`Self::failed`] and best-effort truncates or
    /// removes anything written by this call so no uncommitted bytes can be
    /// sealed by a subsequent attempt.
    pub(super) fn append(
        &mut self,
        exchanges: &[SanitizedExchange],
    ) -> io::Result<Vec<CommittedWarcFile>> {
        if self.failed {
            return Err(io::Error::other(
                "WARC output has already failed for this Run",
            ));
        }
        if exchanges.is_empty() {
            return Ok(Vec::new());
        }
        let before = self.snapshot();
        match self.append_inner(exchanges) {
            Ok(touched) => {
                self.pending_rollback = Some(before);
                Ok(touched)
            }
            Err(error) => {
                self.failed = true;
                self.pending_rollback = None;
                let _ = self.restore_to(&before);
                Err(error)
            }
        }
    }

    /// Rolls back the bytes written by the immediately preceding [`Self::append`]
    /// when its attempt did not commit in SQLite (`LeaseLost`, refusal, or
    /// write failure). If rollback itself encounters an I/O error, latches
    /// [`Self::failed`] and returns the error.
    pub(super) fn rollback(&mut self) -> io::Result<()> {
        let Some(before) = self.pending_rollback.take() else {
            return Ok(());
        };
        if let Err(error) = self.restore_to(&before) {
            self.failed = true;
            return Err(error);
        }
        Ok(())
    }

    fn snapshot(&self) -> RollbackPoint {
        RollbackPoint {
            sequence: self.current_sequence,
            filename: self.current_filename.clone(),
            length: self.current_length,
            has_data_records: self.has_data_records,
            file_tried: self.file_tried,
            record_counter: self.record_counter,
            existed: self.current_length > 0,
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the Run trace's dedicated blocking actor thread (ADR 0140)"
    )]
    fn restore_to(&mut self, before: &RollbackPoint) -> io::Result<()> {
        self.file = None;
        for seq in before.sequence.saturating_add(1)..=self.current_sequence {
            let path =
                self.config
                    .folder
                    .join(warc_filename(&self.config.run_id, seq, self.config.gzip));
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(error);
            }
        }
        let path = self.config.folder.join(&before.filename);
        if before.existed {
            let current_len = std::fs::metadata(&path)?.len();
            if current_len != before.length {
                let file = self.work.open_file(
                    Row::RunTraceFileOpens,
                    OpenOptions::new().write(true),
                    &path,
                )?;
                file.set_len(before.length)?;
            }
        } else if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
        self.current_sequence = before.sequence;
        self.current_filename.clone_from(&before.filename);
        self.current_length = before.length;
        self.has_data_records = before.has_data_records;
        self.file_tried = before.file_tried;
        self.record_counter = before.record_counter;
        Ok(())
    }

    fn append_inner(
        &mut self,
        exchanges: &[SanitizedExchange],
    ) -> io::Result<Vec<CommittedWarcFile>> {
        let mut touched: BTreeMap<u64, CommittedWarcFile> = BTreeMap::new();
        for exchange in exchanges {
            let pair_bytes = self.encode_exchange(exchange)?;
            let pair_len = u64::try_from(pair_bytes.len()).unwrap_or(u64::MAX);
            if self.has_data_records
                && self.config.max_file_size > 0
                && self.current_length.saturating_add(pair_len) > self.config.max_file_size
            {
                self.roll_over()?;
            }
            self.ensure_open()?;
            if let Err(error) = self
                .file
                .as_mut()
                .expect("invariant: ensure_open opened the WARC file")
                .write_all(&pair_bytes)
            {
                self.file = None;
                return Err(error);
            }
            self.current_length = self.current_length.saturating_add(pair_len);
            self.has_data_records = true;
            touched.insert(
                self.current_sequence,
                CommittedWarcFile {
                    sequence: self.current_sequence,
                    filename: self.current_filename.clone(),
                    committed_length: self.current_length,
                },
            );
        }
        if let Some(file) = &mut self.file
            && let Err(error) = file.flush()
        {
            self.file = None;
            return Err(error);
        }
        Ok(touched.into_values().collect())
    }

    fn roll_over(&mut self) -> io::Result<()> {
        if let Some(mut file) = self.file.take() {
            file.flush()?;
        }
        self.current_sequence = self.current_sequence.saturating_add(1);
        self.current_filename =
            warc_filename(&self.config.run_id, self.current_sequence, self.config.gzip);
        self.current_length = 0;
        self.has_data_records = false;
        self.file_tried = false;
        Ok(())
    }

    fn ensure_open(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        if self.folder_state != FolderState::Ready {
            let row = match self.folder_state {
                FolderState::Unchecked => Row::RunTraceRunFileOpens,
                FolderState::Tried | FolderState::Ready => Row::RunTraceFileOpens,
            };
            self.folder_state = FolderState::Tried;
            self.work.create_dir_all(row, &self.config.folder)?;
            self.folder_state = FolderState::Ready;
        }
        let path = self.config.folder.join(&self.current_filename);
        let row = opening(&mut self.file_tried);
        if self.current_length > 0 {
            let mut file = self
                .work
                .open_file(row, OpenOptions::new().write(true), &path)?;
            file.seek(SeekFrom::Start(self.current_length))?;
            self.file = Some(file);
        } else {
            let mut file = self.work.open_file(
                row,
                OpenOptions::new().create(true).write(true).truncate(true),
                &path,
            )?;
            let info_bytes = self.encode_warcinfo()?;
            file.write_all(&info_bytes)?;
            self.current_length = u64::try_from(info_bytes.len()).unwrap_or(u64::MAX);
            self.file = Some(file);
        }
        Ok(())
    }

    fn next_record_id(&mut self) -> String {
        self.record_counter = self.record_counter.wrapping_add(1);
        response_recording::format_uuid(self.config.id_seed, self.record_counter)
    }

    fn encode_warcinfo(&mut self) -> io::Result<Vec<u8>> {
        let record_id = self.next_record_id();
        let mut writer = Writer::new(Vec::new(), self.config.gzip);
        let date =
            jiff::Timestamp::try_from(self.config.now).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        writer.write_warcinfo(&WarcInfo {
            record_id,
            date,
            filename: Some(self.current_filename.clone()),
            software: self.config.software.clone(),
            run_id: Some(self.config.run_id.to_string()),
            mode: Some("warc".to_owned()),
            recorded_from: None,
            recorded_to: None,
            writer_version: WRITER_VERSION.to_owned(),
        })?;
        Ok(writer.into_inner())
    }

    fn encode_exchange(&mut self, exchange: &SanitizedExchange) -> io::Result<Vec<u8>> {
        let mut writer = Writer::new(Vec::new(), self.config.gzip);
        response_recording::write_exchange(&mut writer, exchange, || self.next_record_id())?;
        Ok(writer.into_inner())
    }
}

/// Deterministic filename for a Run's WARC file in its rollover sequence.
pub fn warc_filename(run_id: &RunId, sequence: u64, gzip: bool) -> String {
    let ext = if gzip { "warc.gz" } else { "warc" };
    format!("{run_id}-{sequence:05}.{ext}")
}

/// Whether `name` is a sequence WARC file belonging strictly to `run_id`
/// (`<run_id>-<digits>.warc[.gz]`), so a Run whose ID is a hyphen-prefix of
/// another Run (`crawl` vs `crawl-2`) never matches the other Run's files.
fn is_run_warc_file(run_id: &RunId, name: &str) -> bool {
    let Some(stem) = warc::strip_warc_extension(name) else {
        return false;
    };
    let Some(rest) = stem.strip_prefix(run_id.as_str()) else {
        return false;
    };
    let Some(seq) = rest.strip_prefix('-') else {
        return false;
    };
    !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit())
}

/// Truncates every committed WARC file back to its committed length and removes
/// any uncommitted WARC files belonging to `run_id` in `folder` (ADR 0122).
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the Run trace's dedicated blocking actor thread (ADR 0140)"
)]
fn cut_back_and_clean(
    folder: &Path,
    run_id: &RunId,
    committed: &[CommittedWarcFile],
    work: &CountedWork,
) -> io::Result<()> {
    if !folder.exists() {
        if let Some(missing) = committed.first() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "WARC folder `{}` is missing committed file `{}`",
                    folder.display(),
                    missing.filename
                ),
            ));
        }
        return Ok(());
    }
    let committed_names: BTreeSet<&str> = committed.iter().map(|f| f.filename.as_str()).collect();
    for entry in committed {
        let path = folder.join(&entry.filename);
        let current_len = std::fs::metadata(&path)?.len();
        if current_len < entry.committed_length {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "committed WARC file `{}` is shorter than recorded ({current_len} < {})",
                    entry.filename, entry.committed_length
                ),
            ));
        }
        if current_len > entry.committed_length {
            let file = work.open_file(
                Row::RunTraceRunFileOpens,
                OpenOptions::new().write(true),
                &path,
            )?;
            file.set_len(entry.committed_length)?;
        }
    }
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_run_warc_file(run_id, name_str) && !committed_names.contains(name_str) {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}
