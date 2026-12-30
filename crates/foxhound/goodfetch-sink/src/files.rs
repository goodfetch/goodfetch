//! Files mode for Sinks (ADR 0026; issue 1152): buffers committed Records per
//! Dataset and writes numbered Export parts rolled by `max_records` (default
//! 100,000), `max_bytes` (default 256 MiB) or `max_age` (default 5 min), with
//! a final part written on [`Primitives::finish`]. Every part is a valid
//! Export in `files.format` and `files.compression`, carries the union of
//! fields seen so far for table formats, and its key carries the delivery ID
//! and run epoch.

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use goodfetch_dataset::{ExportOptions, PartColumns, PartEncoder, PartRecord, WriteExportError};
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use goodfetch_protocol::foxhound::sink::SinkFiles;
use tokio::time::Instant;

use crate::contract::{
    Batch, Delivered, DeliveryId, Failure, FailureKind, GuaranteeClass, Primitives, Probe,
    ProbeOutcome, RunCopy, Written,
};

/// Default maximum Records per part (100,000; ADR 0026).
pub const DEFAULT_MAX_RECORDS: usize = 100_000;

/// Default maximum bytes per part (256 MiB; ADR 0026).
pub const DEFAULT_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Default maximum age of an open part (5 minutes; ADR 0026).
pub const DEFAULT_MAX_AGE: Duration = Duration::from_mins(5);

/// Default maximum bytes per part in a Continuous crawl (`sink.files.rotate_size`, 1 GiB; ADR 0139).
pub const CONTINUOUS_DEFAULT_ROTATE_SIZE: usize = 1024 * 1024 * 1024;

/// Default maximum age of an open part in a Continuous crawl (`sink.files.rotate_after`, 24 hours; ADR 0139).
pub const CONTINUOUS_DEFAULT_ROTATE_AFTER: Duration = Duration::from_hours(24);

/// Configuration for Files-mode part rolling and Export encoding.
#[derive(Clone, Debug)]
pub struct FilesConfig {
    /// Export format of each part (`jsonl` by default).
    pub format: ExportFormat,
    /// Export compression of each part (`zstd` by default).
    pub compression: ExportCompression,
    /// Maximum Records per part (at least 1).
    pub max_records: usize,
    /// Maximum encoded/buffered bytes per part (at least 1).
    pub max_bytes: usize,
    /// Maximum age of an open part before rolling.
    pub max_age: Duration,
    /// Format-specific Export options.
    pub export_options: ExportOptions,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            format: ExportFormat::Jsonl,
            compression: ExportCompression::Zstd,
            max_records: DEFAULT_MAX_RECORDS,
            max_bytes: DEFAULT_MAX_BYTES,
            max_age: DEFAULT_MAX_AGE,
            export_options: ExportOptions::of("records"),
        }
    }
}

impl FilesConfig {
    /// Builds a [`FilesConfig`] from protocol [`SinkFiles`] settings.
    #[must_use]
    pub fn from_settings(files: Option<&SinkFiles>) -> Self {
        Self::from_settings_with_rotation(files, None)
    }

    /// Builds a [`FilesConfig`] from protocol [`SinkFiles`] settings, applying
    /// Continuous crawl rotation bounds (`sink.files.rotate_size` and
    /// `sink.files.rotate_after`, ADR 0139) as defaults when per-Sink
    /// `files.part.max_bytes` / `files.part.max_age` are not explicitly set.
    #[must_use]
    pub fn from_settings_with_rotation(
        files: Option<&SinkFiles>,
        rotation: Option<(usize, Duration)>,
    ) -> Self {
        let mut config = Self::default();
        if let Some((rotate_size, rotate_after)) = rotation {
            config.max_bytes = rotate_size.max(1);
            config.max_age = rotate_after.max(Duration::from_millis(1));
        }
        let Some(files) = files else {
            return config;
        };
        if let Some(format) = files.format {
            config.format = format;
        }
        if let Some(compression) = files.compression {
            config.compression = compression;
        }
        if let Some(part) = &files.part {
            if let Some(max_records) = part.max_records {
                config.max_records = usize::try_from(max_records).unwrap_or(usize::MAX).max(1);
            }
            if let Some(max_bytes) = part.max_bytes {
                config.max_bytes = usize::try_from(max_bytes).unwrap_or(usize::MAX).max(1);
            }
            if let Some(max_age_ms) = part.max_age {
                config.max_age = Duration::from_millis(max_age_ms.max(1));
            }
        }
        config
    }
}

/// Probe result returned by a [`FileDestination`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileProbe {
    /// Guarantee class proven by the destination.
    pub class: GuaranteeClass,
    /// Highest committed Record number already durable per Dataset for this
    /// `(run_id, run_epoch)`.
    pub delivered: BTreeMap<String, u64>,
    /// Next part ordinal per Dataset already present for this epoch (so new
    /// parts continue numbering without overwriting prior parts).
    pub next_parts: BTreeMap<String, u64>,
    /// If a newer copy superseded this Run, its epoch.
    pub superseded_by: Option<u64>,
}

impl FileProbe {
    pub(crate) const fn new(class: GuaranteeClass, superseded_by: Option<u64>) -> Self {
        Self {
            class,
            delivered: BTreeMap::new(),
            next_parts: BTreeMap::new(),
            superseded_by,
        }
    }

    pub(crate) fn observe_key(&mut self, root: &str, run_epoch: u64, key: &str) {
        let Some(part) = parse_listed_part(root, key) else {
            return;
        };
        if part.run_epoch != run_epoch {
            return;
        }
        let Some(next) = part.part_number.checked_add(1) else {
            return;
        };
        self.delivered
            .entry(part.dataset.clone())
            .and_modify(|max| *max = (*max).max(part.through))
            .or_insert(part.through);
        self.next_parts
            .entry(part.dataset)
            .and_modify(|max| *max = (*max).max(next))
            .or_insert(next);
    }
}

/// Outcome of writing one part to a [`FileDestination`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PutOutcome {
    /// The part is durable and atomically visible at its final key.
    Written,
    /// A newer copy of the Run superseded this copy; the part was not written.
    Superseded {
        /// The superseding run epoch.
        run_epoch: u64,
    },
}

/// Destination backend for [`FilesSink`] (object stores, SFTP, FTP).
pub trait FileDestination: Send {
    /// Destination-specific error type before translation.
    type Error: Send;

    /// Probes the destination for guarantee class, fence state and existing
    /// committed parts of `run`.
    ///
    /// # Errors
    ///
    /// Destination-specific probe error.
    fn probe(&mut self, run: &RunCopy) -> Result<FileProbe, Self::Error>;

    /// Atomically publishes one complete Export part at `key`. An interrupted
    /// upload must never leave a partial file visible at `key`.
    ///
    /// Delegates to [`FileDestination::put_part_chunks`].
    ///
    /// # Errors
    ///
    /// Destination-specific write error.
    fn put_part(
        &mut self,
        key: &str,
        bytes: Vec<u8>,
        run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error> {
        self.put_part_chunks(key, vec![Bytes::from(bytes)], run)
    }

    /// Atomically publishes one complete Export part at `key` from streamed,
    /// non-contiguous compressed chunks so destinations that support chunked
    /// or streaming writes never allocate a single contiguous part buffer.
    ///
    /// # Errors
    ///
    /// Destination-specific write error.
    fn put_part_chunks(
        &mut self,
        key: &str,
        chunks: Vec<Bytes>,
        run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error>;

    /// Translates a destination error into the driver's [`Failure`].
    fn map_failure(&self, error: Self::Error) -> Failure;
}

/// Error returned by [`FilesSink`] before translation.
#[derive(Debug)]
pub enum FilesError<E> {
    /// Publishing this part would leave no representable next part number.
    PartNumberExhausted,
    /// Encoding a part as an Export failed (e.g. XLSX sheet capacity).
    Encode(WriteExportError),
    /// The underlying destination returned an error.
    Destination(E),
}

/// Chunk size at which streaming part encoders compress and drain output
/// chunks so uncompressed batches are never buffered contiguously in RAM.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

struct BufferedTabularRow {
    number: u64,
    value_json: String,
    committed_at: String,
}

enum StreamingPart {
    Empty,
    Open {
        encoder: Box<PartEncoder>,
        chunks: Vec<Bytes>,
    },
    /// Finalized compressed chunks retained until [`PutOutcome::Written`]
    /// clears the open part so retries after transient upload failures
    /// re-upload the complete part instead of an empty payload.
    Finalized(Vec<Bytes>),
}

enum PartState {
    /// Non-table formats (`jsonl`, `json`, `xml`, `rss`, `atom`) encode and
    /// compress every Record directly into bounded chunks on arrival.
    Streaming(StreamingPart),
    /// Table formats (`csv`, `parquet`, `arrow_ipc`, `avro`, `xlsx`, etc.)
    /// require a column-union pass before encoding the part header, then
    /// stream-encode into bounded chunks on flush.
    Tabular(Vec<BufferedTabularRow>),
}

struct PartBuffer {
    state: PartState,
    record_count: usize,
    first_delivery_id: Option<DeliveryId>,
    first_number: Option<u64>,
    last_number: Option<u64>,
    opened_at: Option<Instant>,
    estimated_bytes: usize,
    next_part: u64,
    columns: PartColumns,
}

impl PartBuffer {
    fn new(config: &FilesConfig) -> Self {
        let state = if config.format.is_table() {
            PartState::Tabular(Vec::new())
        } else {
            PartState::Streaming(StreamingPart::Empty)
        };
        Self {
            state,
            record_count: 0,
            first_delivery_id: None,
            first_number: None,
            last_number: None,
            opened_at: None,
            estimated_bytes: 0,
            next_part: 1,
            columns: PartColumns::new(config.format, &config.export_options),
        }
    }

    fn is_empty(&self) -> bool {
        self.record_count == 0
    }

    fn clear_open_part(&mut self) {
        match &mut self.state {
            PartState::Streaming(streaming) => *streaming = StreamingPart::Empty,
            PartState::Tabular(rows) => rows.clear(),
        }
        self.record_count = 0;
        self.first_delivery_id = None;
        self.first_number = None;
        self.last_number = None;
        self.opened_at = None;
        self.estimated_bytes = 0;
    }

    fn is_expired(&self, now: Instant, max_age: Duration) -> bool {
        self.opened_at
            .is_some_and(|opened| now.saturating_duration_since(opened) >= max_age)
    }

    fn finalize_chunks(
        &mut self,
        dataset: &str,
        config: &FilesConfig,
    ) -> Result<Vec<Bytes>, WriteExportError> {
        match &mut self.state {
            PartState::Streaming(streaming) => match streaming {
                StreamingPart::Finalized(chunks) => Ok(chunks.clone()),
                StreamingPart::Open { .. } => {
                    let StreamingPart::Open {
                        encoder,
                        mut chunks,
                    } = std::mem::replace(streaming, StreamingPart::Empty)
                    else {
                        unreachable!("checked StreamingPart::Open above");
                    };
                    let tail = encoder.finish()?;
                    if !tail.is_empty() {
                        chunks.push(Bytes::from(tail));
                    }
                    let out = chunks.clone();
                    *streaming = StreamingPart::Finalized(chunks);
                    Ok(out)
                }
                StreamingPart::Empty => Ok(Vec::new()),
            },
            PartState::Tabular(rows) => {
                let part_records: Vec<PartRecord<'_>> = rows
                    .iter()
                    .map(|r| PartRecord {
                        number: r.number,
                        value: r.value_json.as_str(),
                        committed_at: r.committed_at.as_str(),
                    })
                    .collect();
                self.columns
                    .see(&part_records)
                    .map_err(|error| WriteExportError::from_encoding(dataset, error))?;
                let mut enc = self.columns.begin_part(
                    dataset,
                    config.format,
                    &config.export_options,
                    config.compression,
                )?;
                let mut out = Vec::new();
                for record in &part_records {
                    enc.write_record(record)?;
                    if let Some(chunk) = enc.take_chunk(STREAM_CHUNK_BYTES) {
                        out.push(Bytes::from(chunk));
                    }
                }
                let tail = enc.finish()?;
                if !tail.is_empty() {
                    out.push(Bytes::from(tail));
                }
                Ok(out)
            }
        }
    }

    fn push_record(
        &mut self,
        dataset: &str,
        config: &FilesConfig,
        record: &Delivered,
        value_json: String,
        approx: usize,
        now: Instant,
    ) -> Result<bool, WriteExportError> {
        if self.opened_at.is_none() {
            self.opened_at = Some(now);
            self.first_delivery_id = Some(record.delivery_id.clone());
            self.first_number = Some(record.number);
        }
        match &mut self.state {
            PartState::Streaming(streaming) => {
                if matches!(streaming, StreamingPart::Empty) {
                    let started = self.columns.begin_part(
                        dataset,
                        config.format,
                        &config.export_options,
                        config.compression,
                    )?;
                    *streaming = StreamingPart::Open {
                        encoder: Box::new(started),
                        chunks: Vec::new(),
                    };
                }
                let StreamingPart::Open { encoder, chunks } = streaming else {
                    unreachable!("invariant: finalized streaming part is flushed before appending");
                };
                encoder.write_record(&PartRecord {
                    number: record.number,
                    value: value_json.as_str(),
                    committed_at: record.committed_at.as_str(),
                })?;
                if let Some(chunk) = encoder.take_chunk(STREAM_CHUNK_BYTES) {
                    chunks.push(Bytes::from(chunk));
                }
            }
            PartState::Tabular(rows) => {
                rows.push(BufferedTabularRow {
                    number: record.number,
                    value_json,
                    committed_at: record.committed_at.clone(),
                });
            }
        }
        self.last_number = Some(record.number);
        self.record_count += 1;
        self.estimated_bytes += approx;
        Ok(self.record_count >= config.max_records || self.estimated_bytes >= config.max_bytes)
    }
}

/// Maximum published part keys retained in memory by [`FilesSink::written_keys`]
/// so long-running Continuous crawls keep bounded memory (ADR 0139).
const MAX_RETAINED_WRITTEN_KEYS: usize = 256;

/// A Files-mode Sink over any [`FileDestination`], implementing [`Primitives`].
pub struct FilesSink<D: FileDestination> {
    sink_name: String,
    prefix: String,
    config: FilesConfig,
    clock: Clock,
    destination: D,
    buffers: BTreeMap<String, PartBuffer>,
    published_records: u64,
    written_keys: Vec<String>,
}

impl<D: FileDestination> FilesSink<D> {
    /// Creates a new Files-mode Sink writing under `prefix` into `destination`.
    #[must_use]
    pub fn new(
        sink_name: impl Into<String>,
        prefix: impl Into<String>,
        config: FilesConfig,
        clock: Clock,
        destination: D,
    ) -> Self {
        Self {
            sink_name: sink_name.into(),
            prefix: prefix.into().trim_matches('/').to_owned(),
            config,
            clock,
            destination,
            buffers: BTreeMap::new(),
            published_records: 0,
            written_keys: Vec::new(),
        }
    }

    /// Returns the keys of all parts published so far in this process.
    #[must_use]
    pub fn written_keys(&self) -> &[String] {
        &self.written_keys
    }

    /// Returns a reference to the underlying destination.
    #[must_use]
    pub fn destination(&self) -> &D {
        &self.destination
    }

    /// Returns a mutable reference to the underlying destination.
    pub fn destination_mut(&mut self) -> &mut D {
        &mut self.destination
    }

    fn merge_next_parts(&mut self, next_parts: BTreeMap<String, u64>) {
        for (dataset, next_part) in next_parts {
            let buffer = self
                .buffers
                .entry(dataset)
                .or_insert_with(|| PartBuffer::new(&self.config));
            buffer.next_part = buffer.next_part.max(next_part);
        }
    }

    fn flush_dataset(
        &mut self,
        dataset: &str,
        run: &RunCopy,
    ) -> Result<Option<u64>, FilesError<D::Error>> {
        let Some(buffer) = self.buffers.get_mut(dataset) else {
            return Ok(None);
        };
        if buffer.is_empty() {
            return Ok(None);
        }
        let next_part = buffer
            .next_part
            .checked_add(1)
            .ok_or(FilesError::PartNumberExhausted)?;
        let first_delivery_id = buffer
            .first_delivery_id
            .as_ref()
            .expect("invariant: non-empty part has first_delivery_id")
            .as_str()
            .to_owned();
        let first_number = buffer
            .first_number
            .expect("invariant: non-empty part has first_number");
        let last_number = buffer
            .last_number
            .expect("invariant: non-empty part has last_number");
        let chunks = buffer
            .finalize_chunks(dataset, &self.config)
            .map_err(FilesError::Encode)?;
        let key = format_part_key(
            &self.prefix,
            &run.run_id,
            &self.sink_name,
            dataset,
            run.run_epoch,
            buffer.next_part,
            &first_delivery_id,
            first_number,
            last_number,
            self.config.format,
            self.config.compression,
        );
        match self
            .destination
            .put_part_chunks(&key, chunks, run)
            .map_err(FilesError::Destination)?
        {
            PutOutcome::Written => {
                self.published_records = self
                    .published_records
                    .saturating_add(u64::try_from(buffer.record_count).unwrap_or(u64::MAX));
                buffer.clear_open_part();
                buffer.next_part = next_part;
                if self.written_keys.len() >= MAX_RETAINED_WRITTEN_KEYS {
                    let drop_count = self.written_keys.len() - MAX_RETAINED_WRITTEN_KEYS + 1;
                    self.written_keys.drain(..drop_count);
                }
                self.written_keys.push(key);
                Ok(None)
            }
            PutOutcome::Superseded { run_epoch } => Ok(Some(run_epoch)),
        }
    }
    fn write_inner(&mut self, batch: &Batch) -> Result<Written, FilesError<D::Error>> {
        let now = self.clock.now();
        let config = self.config.clone();
        self.buffers
            .entry(batch.dataset.clone())
            .or_insert_with(|| PartBuffer::new(&config));

        if self.buffers[&batch.dataset].is_expired(now, self.config.max_age)
            && let Some(superseded) = self.flush_dataset(&batch.dataset, &batch.run)?
        {
            return Ok(Written::Superseded {
                run_epoch: superseded,
            });
        }

        for record in batch.records.iter() {
            if self.buffers[&batch.dataset]
                .last_number
                .is_some_and(|last| record.number <= last)
            {
                continue;
            }
            let value_json =
                serde_json::to_string(&record.value).unwrap_or_else(|_| "null".to_owned());
            let approx = value_json.len() + 1;
            let needs_flush = {
                let buf = &self.buffers[&batch.dataset];
                matches!(buf.state, PartState::Streaming(StreamingPart::Finalized(_)))
                    || (!buf.is_empty() && buf.estimated_bytes + approx > self.config.max_bytes)
            };
            if needs_flush
                && let Some(superseded) = self.flush_dataset(&batch.dataset, &batch.run)?
            {
                return Ok(Written::Superseded {
                    run_epoch: superseded,
                });
            }

            let should_roll = self
                .buffers
                .get_mut(&batch.dataset)
                .expect("invariant: buffer inserted above")
                .push_record(
                    &batch.dataset,
                    &self.config,
                    record,
                    value_json,
                    approx,
                    now,
                )
                .map_err(FilesError::Encode)?;
            if should_roll
                && let Some(superseded) = self.flush_dataset(&batch.dataset, &batch.run)?
            {
                return Ok(Written::Superseded {
                    run_epoch: superseded,
                });
            }
        }

        if self.buffers[&batch.dataset].is_expired(self.clock.now(), self.config.max_age)
            && let Some(superseded) = self.flush_dataset(&batch.dataset, &batch.run)?
        {
            return Ok(Written::Superseded {
                run_epoch: superseded,
            });
        }

        Ok(Written::Delivered)
    }

    fn map_files_error(&self, error: FilesError<D::Error>) -> Failure {
        match error {
            FilesError::PartNumberExhausted => Failure::new(
                FailureKind::Permanent,
                "the Files-mode Sink ran out of part numbers for this Dataset",
            ),
            FilesError::Encode(err) => Failure::new(FailureKind::Permanent, err.to_string()),
            FilesError::Destination(err) => self.destination.map_failure(err),
        }
    }
}

impl<D: FileDestination> Primitives for FilesSink<D> {
    fn probe(&mut self, run: &RunCopy) -> Result<Probe, Failure> {
        let probed = self
            .destination
            .probe(run)
            .map_err(|err| self.destination.map_failure(err))?;
        if let Some(run_epoch) = probed.superseded_by {
            return Ok(Probe {
                class: probed.class,
                delivered: BTreeMap::new(),
                superseded_by: Some(run_epoch),
            });
        }
        // A retry after a mid-batch failure will replay every unflushed Record.
        for buffer in self.buffers.values_mut() {
            buffer.clear_open_part();
        }
        self.merge_next_parts(probed.next_parts);
        Ok(Probe {
            class: probed.class,
            delivered: probed.delivered,
            superseded_by: None,
        })
    }

    fn reprobe(&mut self, run: &RunCopy) -> Result<ProbeOutcome, Failure> {
        let probed = self
            .destination
            .probe(run)
            .map_err(|err| self.destination.map_failure(err))?;
        if let Some(run_epoch) = probed.superseded_by {
            return Ok(ProbeOutcome::Superseded { run_epoch });
        }
        // Healthy reprobes must preserve open parts and their rotation deadlines.
        self.merge_next_parts(probed.next_parts);
        Ok(ProbeOutcome::Ready(probed.class))
    }

    fn unacknowledged_from(&self, dataset: &str) -> Option<u64> {
        self.buffers
            .get(dataset)
            .and_then(|buffer| buffer.first_number)
    }

    fn published_records(&self) -> Option<u64> {
        Some(self.published_records)
    }

    fn write(&mut self, batch: &Batch) -> Result<Written, Failure> {
        self.write_inner(batch)
            .map_err(|err| self.map_files_error(err))
    }

    fn flush_expired(&mut self, run: &RunCopy) -> Result<Written, Failure> {
        let now = self.clock.now();
        let expired: Vec<String> = self
            .buffers
            .iter()
            .filter(|(_, buf)| !buf.is_empty() && buf.is_expired(now, self.config.max_age))
            .map(|(ds, _)| ds.clone())
            .collect();
        for dataset in expired {
            if let Some(superseded) = self
                .flush_dataset(&dataset, run)
                .map_err(|err| self.map_files_error(err))?
            {
                return Ok(Written::Superseded {
                    run_epoch: superseded,
                });
            }
        }
        Ok(Written::Delivered)
    }

    fn next_flush_after(&self) -> Option<Duration> {
        let now = self.clock.now();
        self.buffers
            .values()
            .filter(|buf| !buf.is_empty())
            .filter_map(|buf| buf.opened_at)
            .map(|opened| {
                self.config
                    .max_age
                    .saturating_sub(now.saturating_duration_since(opened))
            })
            .min()
    }

    fn finish(&mut self, run: &RunCopy) -> Result<Written, Failure> {
        let datasets: Vec<String> = self.buffers.keys().cloned().collect();
        for dataset in datasets {
            if let Some(superseded) = self
                .flush_dataset(&dataset, run)
                .map_err(|err| self.map_files_error(err))?
            {
                return Ok(Written::Superseded {
                    run_epoch: superseded,
                });
            }
        }
        Ok(Written::Delivered)
    }
}

/// File extension for a `(format, compression)` Export part.
#[must_use]
pub fn part_extension(format: ExportFormat, compression: ExportCompression) -> String {
    let base = match format {
        ExportFormat::Json => "json",
        ExportFormat::Jsonl => "jsonl",
        ExportFormat::Csv => "csv",
        ExportFormat::Xlsx => "xlsx",
        ExportFormat::HtmlTable => "html",
        ExportFormat::Markdown => "md",
        ExportFormat::Xml => "xml",
        ExportFormat::Parquet => "parquet",
        ExportFormat::Avro => "avro",
        ExportFormat::ArrowIpc => "arrow",
        ExportFormat::Rss => "rss.xml",
        ExportFormat::Atom => "atom.xml",
    };
    match compression {
        ExportCompression::None => base.to_owned(),
        ExportCompression::Gzip => format!("{base}.gz"),
        ExportCompression::Zstd => format!("{base}.zst"),
    }
}

/// Formats a deterministic Files-mode part key carrying the delivery ID, run
/// epoch, dataset, part ordinal and record number range.
#[expect(
    clippy::too_many_arguments,
    reason = "part key combines prefix, run identity, dataset, ordinal, delivery range and Export format"
)]
#[must_use]
pub fn format_part_key(
    prefix: &str,
    run_id: &str,
    sink_name: &str,
    dataset: &str,
    run_epoch: u64,
    part_number: u64,
    first_delivery_id: &str,
    from: u64,
    through: u64,
    format: ExportFormat,
    compression: ExportCompression,
) -> String {
    let delivery_safe = first_delivery_id.replace('/', "_");
    let ext = part_extension(format, compression);
    let rel = format!(
        "{run_id}/{sink_name}/{dataset}/epoch-{run_epoch}/part-{part_number:05}-{delivery_safe}-r{from:010}-{through:010}.{ext}"
    );
    if prefix.is_empty() {
        rel
    } else {
        format!("{prefix}/{rel}")
    }
}

/// Parsed metadata from a part key produced by [`format_part_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPartKey {
    /// Dataset name.
    pub dataset: String,
    /// Run epoch.
    pub run_epoch: u64,
    /// 1-based part ordinal.
    pub part_number: u64,
    /// Last Record number included in this part.
    pub through: u64,
}

/// Parses a part key under `{prefix}/{run_id}/{sink_name}/`, returning its
/// dataset, epoch, part ordinal and `through` record number.
#[must_use]
pub fn parse_part_key(
    prefix: &str,
    run_id: &str,
    sink_name: &str,
    key: &str,
) -> Option<ParsedPartKey> {
    parse_listed_part(&relative_run_root(prefix, run_id, sink_name), key)
}

fn parse_listed_part(root: &str, key: &str) -> Option<ParsedPartKey> {
    let rest = key
        .trim_start_matches('/')
        .strip_prefix(root)?
        .strip_prefix('/')?;
    let mut segments = rest.split('/');
    let dataset = segments.next()?;
    let epoch_seg = segments.next()?;
    let run_epoch: u64 = epoch_seg.strip_prefix("epoch-")?.parse().ok()?;
    let filename = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let stem = filename.split('.').next()?;
    let after_part = stem.strip_prefix("part-")?;
    let (part_str, tail) = after_part.split_once('-')?;
    let part_number: u64 = part_str.parse().ok()?;
    let range = tail.rsplit_once("-r")?.1;
    let (_from_str, through_str) = range.split_once('-')?;
    let through: u64 = through_str.parse().ok()?;
    Some(ParsedPartKey {
        dataset: dataset.to_owned(),
        run_epoch,
        part_number,
        through,
    })
}

/// Builds the relative root `{prefix}/{run_id}/{sink_name}` (or
/// `{run_id}/{sink_name}` when `prefix` is empty) shared by remote file Sinks.
#[must_use]
pub(crate) fn relative_run_root(prefix: &str, run_id: &str, sink_name: &str) -> String {
    if prefix.is_empty() {
        format!("{run_id}/{sink_name}")
    } else {
        format!("{}/{run_id}/{sink_name}", prefix.trim_matches('/'))
    }
}

/// Resolves a relative part `key` beneath `base_dir` for remote directory-tree
/// Sinks (`ftp`, `sftp`).
#[must_use]
pub(crate) fn remote_path(base_dir: &str, key: &str) -> String {
    let trimmed = key.trim_start_matches('/');
    if base_dir.is_empty() {
        trimmed.to_owned()
    } else {
        format!("{base_dir}/{trimmed}")
    }
}

/// Splits `final_path` into its parent directory and constructs a sibling
/// `.tmp-<filename>-<nonce>` staging path for atomic upload-then-rename.
#[must_use]
pub(crate) fn temp_upload_path(final_path: &str, nonce: u64) -> (&str, String) {
    let (parent, filename) = final_path
        .rsplit_once('/')
        .map_or(("", final_path), |(parent, file)| (parent, file));
    let tmp_path = if parent.is_empty() {
        format!(".tmp-{filename}-{nonce}")
    } else {
        format!("{parent}/.tmp-{filename}-{nonce}")
    };
    (parent, tmp_path)
}

/// Builds a [`GuaranteeClass::Keyed`] [`FileProbe`] from the keys beneath the listed root.
#[must_use]
pub(crate) fn probe_from_keys(
    root: &str,
    run_epoch: u64,
    keys: impl IntoIterator<Item = String>,
) -> FileProbe {
    let mut probe = FileProbe::new(GuaranteeClass::Keyed, None);
    for key in keys {
        probe.observe_key(root, run_epoch, &key);
    }
    probe
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::no_prefix("", "/run/sink/a/epoch-2/part-00003-id-r11-16.jsonl")]
    #[case::trimmed_prefix("/p/", "//p/run/sink/a/epoch-2/part-00003-id-r11-16.jsonl")]
    fn part_keys_accept_leading_slashes(#[case] prefix: &str, #[case] key: &str) {
        assert_eq!(
            parse_part_key(prefix, "run", "sink", key),
            Some(ParsedPartKey {
                dataset: "a".to_owned(),
                run_epoch: 2,
                part_number: 3,
                through: 16,
            })
        );
    }

    #[test]
    fn a_part_key_must_match_the_entire_sink_name() {
        let key = "p/run/sink2/a/epoch-2/part-00003-id-r11-16.jsonl";
        assert_eq!(parse_part_key("p", "run", "sink", key), None);
    }

    #[test]
    fn files_sink_primitives_translate_destination_failures_directly() {
        struct AuthFailingDestination;

        impl FileDestination for AuthFailingDestination {
            type Error = &'static str;

            fn probe(&mut self, _run: &RunCopy) -> Result<FileProbe, Self::Error> {
                Err("denied")
            }

            fn put_part_chunks(
                &mut self,
                _key: &str,
                _chunks: Vec<Bytes>,
                _run: &RunCopy,
            ) -> Result<PutOutcome, Self::Error> {
                Err("denied")
            }

            fn map_failure(&self, error: Self::Error) -> Failure {
                Failure::new(FailureKind::Auth, error)
            }
        }

        let mut sink = FilesSink::new(
            "out",
            "p",
            FilesConfig::default(),
            Clock::system(),
            AuthFailingDestination,
        );
        let run = RunCopy {
            run_id: "r1".to_owned(),
            run_epoch: 1,
        };

        let failure: Failure = sink.probe(&run).unwrap_err();
        assert_eq!(failure.kind(), FailureKind::Auth);
    }
}
