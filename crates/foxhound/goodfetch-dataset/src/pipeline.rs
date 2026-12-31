//! An Export's pipeline (ADRs 0103 and 0119): a table format's column pass
//! over its Records, then their encoding, compressed, a page at a time,
//! each committed Record as the encoder takes it, its Wall marker
//! included. `run.export` drives it over the Run reader, and
//! [`write_export`] over a run file's connection, for the Compatibility
//! corpus and the benchmarks, so both write the bytes a user's Export holds.

use goodfetch_engine::CallError;
use goodfetch_protocol::foxhound::export::{
    CSV_HEADER_COLLISION, CsvHeaderCollisionDetails, ExportCompression, ExportFormat,
    SHEET_CAPACITY_EXCEEDED, SheetCapacityExceededDetails,
};
use rusqlite::Connection;

use crate::encoding::{
    Columns, Compressor, CsvHeaderCollision, EncodingError, ExportEncoder, ExportOptions, Exported,
    SheetCapacityExceeded, sheet_fits,
};
use crate::records::{CommittedText, Pages, last_number};

/// One Export's pipeline before it encodes: its format, its options, its
/// compression and, for a table, the columns seen so far.
#[derive(Debug)]
pub(crate) struct Pipeline {
    format: ExportFormat,
    options: ExportOptions,
    compression: ExportCompression,
    columns: Columns,
}

impl Pipeline {
    /// The pipeline of an Export in `format` with `options`, compressed as
    /// `compression` says, which has seen no Record yet.
    pub(crate) fn new(
        format: ExportFormat,
        options: ExportOptions,
        compression: ExportCompression,
    ) -> Self {
        let columns = Columns::new(options.nested(format));
        Self {
            format,
            options,
            compression,
            columns,
        }
    }

    /// Whether it reads the Records once for their columns before it
    /// encodes them: a table format does (pitfall D07).
    pub(crate) fn reads_columns(&self) -> bool {
        self.format.is_table()
    }

    /// Sees the fields of `page`'s Records, each with its Wall marker, for
    /// a table's columns.
    ///
    /// # Errors
    ///
    /// [`EncodingError`] when a committed Record's value or Wall marker is
    /// not valid JSON.
    pub(crate) fn see(&mut self, page: &[CommittedText]) -> Result<(), EncodingError> {
        for record in page {
            let marked = exported(record).marked()?;
            self.columns.see(&marked)?;
        }
        Ok(())
    }

    /// Its encoding of the Dataset `dataset`, with the Export's first bytes
    /// written.
    ///
    /// # Errors
    ///
    /// `sheet_capacity_exceeded`, before any byte is written, for an XLSX
    /// Export whose sheet would pass what Excel opens.
    pub(crate) fn encoding(self, dataset: &str) -> Result<Encoding, CallError> {
        Encoding::begin(
            dataset,
            self.format,
            &self.options,
            self.columns,
            self.compression,
        )
    }
}

/// One Export's encoding, Record by Record, into compressed bytes.
#[derive(Debug)]
pub(crate) struct Encoding {
    encoder: ExportEncoder,
    compressor: Compressor,
}

impl Encoding {
    /// Starts an Export encoding for `dataset` in `format` with `options`,
    /// `columns`, and `compression`, writing the format header.
    ///
    /// # Errors
    ///
    /// `sheet_capacity_exceeded`, before any byte is written, for an XLSX
    /// Export whose sheet would pass what Excel opens.
    fn begin(
        dataset: &str,
        format: ExportFormat,
        options: &ExportOptions,
        columns: Columns,
        compression: ExportCompression,
    ) -> Result<Self, CallError> {
        if format == ExportFormat::Xlsx {
            sheet_fits(&columns).map_err(|refused| sheet_refused(dataset, refused))?;
        }
        let mut encoder = ExportEncoder::new(format, options, columns);
        let mut compressor = Compressor::new(compression);
        encoder.begin(compressor.input());
        Ok(Self {
            encoder,
            compressor,
        })
    }

    /// Encodes one [`Exported`] Record into the stream.
    ///
    /// # Errors
    ///
    /// [`EncodingError`] when the Record's value or Wall marker cannot be
    /// parsed or formatted as JSON.
    fn write_exported(&mut self, record: &Exported<'_>) -> Result<(), EncodingError> {
        self.encoder.value(record, self.compressor.input())
    }

    /// Encodes `page`'s Records, after those before.
    ///
    /// # Errors
    ///
    /// [`EncodingError`] when a committed Record's value or Wall marker
    /// cannot be parsed or formatted as JSON.
    pub(crate) fn write(&mut self, page: &[CommittedText]) -> Result<(), EncodingError> {
        for record in page {
            self.write_exported(&exported(record))?;
        }
        Ok(())
    }

    /// Number of uncompressed bytes currently buffered for the compressor.
    fn buffered_input_len(&mut self) -> usize {
        self.compressor.input().len()
    }

    /// Compresses what it encoded since it last did, after the file's
    /// bytes so far.
    pub(crate) fn compress(&mut self) {
        self.compressor.compress();
    }

    /// The compressed bytes of what it encoded since it last answered them.
    pub(crate) fn take(&mut self) -> Vec<u8> {
        self.compressor.take()
    }

    /// How many Records it encoded.
    pub(crate) fn records(&self) -> u64 {
        self.encoder.values()
    }

    /// Writes the Export's end, and answers the file's last bytes: what it
    /// encoded since it last answered, the end, and the compression's end.
    ///
    /// # Errors
    ///
    /// [`EncodingError`] when flushing buffered typed columns at the end fails.
    pub(crate) fn finish(mut self) -> Result<Vec<u8>, EncodingError> {
        self.encoder.end(self.compressor.input())?;
        Ok(self.compressor.finish())
    }
}

/// A committed Record as the encoder takes it.
fn exported(record: &CommittedText) -> Exported<'_> {
    Exported {
        number: record.number,
        value: &record.value,
        wall: record.wall.as_deref(),
        committed_at: &record.committed_at,
    }
}

/// `sheet_capacity_exceeded` for the XLSX Export of `dataset` that
/// `refused` names, of which nothing was written.
fn sheet_refused(dataset: &str, refused: SheetCapacityExceeded) -> CallError {
    let fix = format!(
        "Export `{dataset}` as `csv`, `jsonl` or `parquet`, which hold any number of rows, columns and characters."
    );
    CallError::new(
        &SHEET_CAPACITY_EXCEEDED,
        format!("The XLSX Export of `{dataset}` was refused: {refused}. {fix}"),
        &SheetCapacityExceededDetails {
            dataset: dataset.to_owned(),
            capacity: refused.capacity,
            figure: refused.figure,
            maximum: refused.capacity.maximum(),
            fix,
        },
    )
}

/// `csv_header_collision` for the flattened CSV Export of `dataset` whose
/// source paths collided, without leaking any cell values.
pub(crate) fn csv_collision_refused(dataset: &str, collision: CsvHeaderCollision) -> CallError {
    let fix = format!(
        "Export `{dataset}` with the default `export.csv.nested: json` so nested objects stay in their own column as JSON text."
    );
    CallError::new(
        &CSV_HEADER_COLLISION,
        format!("The flattened CSV Export of `{dataset}` was refused: {collision}. {fix}"),
        &CsvHeaderCollisionDetails {
            dataset: dataset.to_owned(),
            header: collision.header,
            paths: vec![collision.first, collision.second],
            fix,
        },
    )
}

/// Why [`write_export`] wrote no Export.
#[derive(Debug, thiserror::Error)]
pub enum WriteExportError {
    /// The run file could not be read.
    #[error("the run file could not be read: {0}")]
    Read(#[from] rusqlite::Error),
    /// A committed Record's JSON or Wall marker could not be decoded or encoded.
    #[error(transparent)]
    Encode(#[from] EncodingError),
    /// The Export was refused, as `run.export` refuses it:
    /// `sheet_capacity_exceeded` for an XLSX sheet past what Excel opens, or
    /// `csv_header_collision` for colliding flattened CSV headers.
    #[error(transparent)]
    Refused(#[from] CallError),
}

impl WriteExportError {
    /// Maps an [`EncodingError`] for `dataset` into [`WriteExportError`],
    /// turning flattened CSV header collisions into a typed refusal.
    #[must_use]
    pub fn from_encoding(dataset: &str, error: EncodingError) -> Self {
        match error {
            EncodingError::CsvHeaderCollision(collision) => {
                Self::Refused(csv_collision_refused(dataset, collision))
            }
            other => Self::Encode(other),
        }
    }
}

/// The Export of the Dataset `dataset`'s Records in the run file
/// `connection`, through the last one committed when it begins, in
/// `format` with `options`, compressed as `compression` says: the file
/// `run.export` writes of them, read and encoded the same way, a page at a
/// time.
///
/// # Errors
///
/// The run file's, when it cannot be read, [`WriteExportError::Encode`] when a
/// committed Record's value or Wall marker is not valid JSON, and an XLSX
/// Export's whose sheet would pass what Excel opens.
pub fn write_export(
    connection: &Connection,
    dataset: &str,
    format: ExportFormat,
    options: ExportOptions,
    compression: ExportCompression,
) -> Result<Vec<u8>, WriteExportError> {
    let through = Some(last_number(connection, dataset)?);
    let mut pipeline = Pipeline::new(format, options, compression);
    if pipeline.reads_columns() {
        let mut pages = Pages::new(dataset, 0, through, None);
        loop {
            let (page, full) = pages.values(connection)?;
            pipeline
                .see(&page)
                .map_err(|error| WriteExportError::from_encoding(dataset, error))?;
            if !full {
                break;
            }
        }
    }
    let mut encoding = pipeline.encoding(dataset)?;
    let mut pages = Pages::new(dataset, 0, through, None);
    loop {
        let (page, full) = pages.values(connection)?;
        encoding.write(&page)?;
        if !full {
            break;
        }
        encoding.compress();
    }
    Ok(encoding.finish()?)
}

/// One Record handed to [`PartColumns::encode`] for a Files-mode Sink Export
/// part (ADR 0026).
#[derive(Clone, Debug)]
pub struct PartRecord<'a> {
    /// Its number in its Dataset.
    pub number: u64,
    /// Its JSON value, serialized as JSON text.
    pub value: &'a str,
    /// When it was committed, RFC 3339 in UTC.
    pub committed_at: &'a str,
}

/// Union of table columns seen across all parts of a Files-mode Sink Dataset
/// (ADR 0026: every part carries the union of all fields seen so far).
#[derive(Clone, Debug)]
pub struct PartColumns {
    columns: Columns,
}

/// Threshold at which [`PartEncoder::take_chunk`] flushes uncompressed input
/// into the active compressor when encoding a streaming part.
const PART_COMPRESS_THRESHOLD: usize = 64 * 1024;

/// Streaming encoder for a single Files-mode Sink Export part (ADR 0026).
///
/// Encodes Records incrementally and drains bounded compressed chunks so
/// callers never accumulate a full contiguous uncompressed copy in RAM.
#[derive(Debug)]
pub struct PartEncoder(Encoding);

impl PartEncoder {
    /// Encodes one Record into the active part stream.
    ///
    /// # Errors
    ///
    /// [`EncodingError`] when the Record's value is not valid JSON.
    pub fn write_record(&mut self, record: &PartRecord<'_>) -> Result<(), EncodingError> {
        let exported = Exported {
            number: record.number,
            value: record.value,
            wall: None,
            committed_at: record.committed_at,
        };
        self.0.write_exported(&exported)
    }

    /// Compresses buffered input and drains any ready output bytes once
    /// buffered uncompressed input reaches `min_input_bytes`.
    pub fn take_chunk(&mut self, min_input_bytes: usize) -> Option<Vec<u8>> {
        if self.0.buffered_input_len() < min_input_bytes {
            return None;
        }
        let chunk = self.0.take();
        (!chunk.is_empty()).then_some(chunk)
    }

    /// Writes the format trailer and flushes the final compressed bytes.
    ///
    /// # Errors
    ///
    /// [`EncodingError`] when flushing buffered typed columns fails.
    pub fn finish(self) -> Result<Vec<u8>, EncodingError> {
        self.0.finish()
    }
}

impl PartColumns {
    /// Creates an empty column union for `format` and `options`.
    #[must_use]
    pub fn new(format: ExportFormat, options: &ExportOptions) -> Self {
        Self {
            columns: Columns::new(options.nested(format)),
        }
    }

    /// Incorporates every Record's fields from `records` into the union
    /// atomically: on any error, the previously accepted column state is
    /// left unchanged.
    ///
    /// # Errors
    ///
    /// [`EncodingError`] when any Record's value is not valid JSON or two
    /// flattened CSV paths collide on one header.
    pub fn see(&mut self, records: &[PartRecord<'_>]) -> Result<(), EncodingError> {
        if records.is_empty() {
            return Ok(());
        }
        self.columns
            .see_batch(records.iter().map(|record| record.value))
    }

    /// Starts a streaming [`PartEncoder`] for one Export part in `format` with
    /// `options` and `compression`, using the union of columns seen so far.
    ///
    /// # Errors
    ///
    /// [`WriteExportError::Refused`] for an XLSX part exceeding Excel limits.
    pub fn begin_part(
        &self,
        dataset: &str,
        format: ExportFormat,
        options: &ExportOptions,
        compression: ExportCompression,
    ) -> Result<PartEncoder, WriteExportError> {
        Ok(PartEncoder(Encoding::begin(
            dataset,
            format,
            options,
            self.columns.clone(),
            compression,
        )?))
    }

    /// Encodes `records` as one complete, valid Export part in `format` with
    /// `options` and `compression`, using the union of columns seen so far.
    ///
    /// # Errors
    ///
    /// [`WriteExportError::Refused`] for an XLSX part exceeding Excel limits,
    /// or [`WriteExportError::Encode`] when a Record's value is not valid JSON.
    pub fn encode(
        &self,
        dataset: &str,
        format: ExportFormat,
        options: &ExportOptions,
        compression: ExportCompression,
        records: &[PartRecord<'_>],
    ) -> Result<Vec<u8>, WriteExportError> {
        let mut part = self.begin_part(dataset, format, options, compression)?;
        for record in records {
            part.write_record(record)?;
            if part.0.buffered_input_len() >= PART_COMPRESS_THRESHOLD {
                part.0.compress();
            }
        }
        Ok(part.finish()?)
    }
}

#[cfg(test)]
mod tests;
