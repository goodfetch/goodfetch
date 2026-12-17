//! A Dataset's Export (ADRs 0103, 0116, 0119 and 0122): `run.export` reads
//! the number of the Dataset's last committed Record when the call is
//! made, then streams the Records up to it, in number order, a page at a
//! time on the Run reader's read-only connection, through the Export's
//! pipeline into the engine's keeping of an Export, which writes them whole
//! into the Run's folder or not at all; so it serves a live Run and one that
//! ended, and Records committed meanwhile are not in it. A table format reads the
//! same Records twice: once for the columns, the fields every Record holds
//! in first-seen order, then for the rows. Its `export.*` settings resolve
//! in the call's own scope: the machine's layers, the call's project
//! configuration and its run layer. `export.save_as` and `export.stream`
//! read that file back through the engine's saving and sending of a kept
//! file.

use std::io::{self, Read};
use std::path::PathBuf;

use goodfetch_engine::run::{run_error, settings_error, state_unavailable};
use goodfetch_engine::run_files::export_file;
use goodfetch_engine::run_files_operations::{keep_error, kept_size, save_kept, send_kept};
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::{RunError, RunReader};
use goodfetch_engine::settings::{Opening, Resolved};
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::foxhound::export::{
    EXPORT_CSV_BOM, EXPORT_CSV_DELIMITER, EXPORT_CSV_NESTED, EXPORT_FEED_LINK,
    EXPORT_FEED_PUBLISHED, EXPORT_FEED_SUMMARY, EXPORT_FEED_TITLE, EXPORT_JSON_INDENT,
    EXPORT_PARQUET_COMPRESSION, EXPORT_SAVE_AS, EXPORT_SELECTION_CHANGED, EXPORT_STREAM,
    EXPORT_XLSX_SHEET, EXPORT_XML_RECORD, EXPORT_XML_ROOT, Export, ExportFormat, ExportId,
    ExportSaveAsParams, ExportSaved, ExportSelectionChangeReason, ExportSelectionChangedDetails,
    ExportStreamParams, ExportStreamed, RUN_EXPORT, RunExportParams,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{
    RunOrigin, SETTING_INVALID, SettingInvalidDetails, SettingsLayer,
};
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;

use crate::declaration::Declarations;
use crate::encoding::{
    EncodingError, ExportOptions, Nested, ParquetCodec, csv_delimiter, feed_field, json_indent,
    sheet_name, xml_name,
};
use crate::open::open_run;
use crate::pipeline::{Encoding, Pipeline, csv_collision_refused};
use crate::records::{self, CommittedText, ExportPage, Pages, SelectionSnapshot};

/// How many encoded pages wait for the file's writer at most.
const QUEUED: usize = 4;

/// The handlers of `run.export`, `export.save_as` and `export.stream`.
pub(crate) fn handlers() -> [Handler; 3] {
    [
        Handler::new(&RUN_EXPORT, export),
        Handler::new(&EXPORT_SAVE_AS, save_as).streaming(),
        Handler::new(&EXPORT_STREAM, stream).streaming(),
    ]
}

/// What the Records' reader hands the file's writer.
enum Part {
    /// The next bytes.
    Bytes(Vec<u8>),
    /// Every byte was handed: the file is whole.
    End,
}

/// The bytes of an Export as the file's writer reads them, from the parts
/// the Records' reader sends. A reader that stopped before its end, as
/// when the call is cancelled or the run file fails, fails the read, so
/// the engine keeps no file of a part of an Export.
struct Parts {
    receiver: mpsc::Receiver<Part>,
    current: Vec<u8>,
    read: usize,
    ended: bool,
}

impl Read for Parts {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.read == self.current.len() {
            if self.ended {
                return Ok(0);
            }
            match self.receiver.blocking_recv() {
                Some(Part::Bytes(bytes)) => {
                    self.current = bytes;
                    self.read = 0;
                }
                Some(Part::End) => self.ended = true,
                None => {
                    return Err(io::Error::other(
                        "the Records' reader stopped before the Export's end",
                    ));
                }
            }
        }
        let taken = buffer.len().min(self.current.len() - self.read);
        buffer[..taken].copy_from_slice(&self.current[self.read..self.read + taken]);
        self.read += taken;
        Ok(taken)
    }
}

async fn export(params: RunExportParams, context: CallContext) -> Result<Export, CallError> {
    context.check_authority()?;
    let options = options(&params, &context).await?;
    let failed = |error: RunError| run_error(error, &context);
    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;
    let (snapshot, personal_columns) = capture_selection(&mut reader, &params, &context).await?;
    let (send, receiver) = mpsc::channel(QUEUED);
    let source = Parts {
        receiver,
        current: Vec::new(),
        read: 0,
        ended: false,
    };
    let compression = params.compression.unwrap_or_default();
    let mut pipeline = Pipeline::new(params.format, options, compression);
    let pass1_digest = if pipeline.reads_columns() {
        Some(discover_columns(&mut reader, &params, &context, snapshot, &mut pipeline).await?)
    } else {
        None
    };
    context.check_authority()?;
    let encoding = pipeline.encoding(&params.dataset)?;
    let pages = Pages::new(&params.dataset, 0, Some(snapshot.through), params.wall);
    let (kept, written) = tokio::join!(
        context
            .runs()
            .keep_export(params.run_id.clone(), snapshot.run_epoch, source),
        encode(
            &mut reader,
            &context,
            EncodeTarget {
                run_id: &params.run_id,
                dataset: &params.dataset,
                snapshot,
                pass1_digest,
            },
            pages,
            encoding,
            send,
        ),
    );
    let (records, last_number) = match written {
        Ok(written) => written,
        Err(EncodeFailure::Call(error)) => return Err(error),
        Err(EncodeFailure::Read(error)) => return Err(failed(error)),
        Err(EncodeFailure::Encode(error)) => {
            context.check_authority()?;
            return Err(encoding_error(&params.run_id, &params.dataset, &context, error).await);
        }
    };
    let kept = match kept {
        Ok(kept) => kept,
        Err(error) => {
            context.check_authority()?;
            let folder = context
                .runs()
                .folder(params.run_id.clone())
                .await
                .map_err(failed)?;
            return Err(keep_error(&params.run_id, &folder, error));
        }
    };
    context.check_authority()?;
    Ok(Export {
        export_id: ExportId::of(&params.run_id, snapshot.run_epoch, &kept.sha256),
        format: params.format,
        compression,
        records,
        last_number,
        size: kept.size,
        sha256: kept.sha256,
        run_epoch: snapshot.run_epoch,
        personal_columns,
    })
}

/// Captures the authorized Dataset declaration, Run history identity, upper
/// bound, and retained selection bounds atomically in one read transaction.
async fn capture_selection(
    reader: &mut RunReader,
    params: &RunExportParams,
    context: &CallContext,
) -> Result<(SelectionSnapshot, Vec<String>), CallError> {
    let dataset = params.dataset.clone();
    let wall = params.wall;
    reader
        .read(move |connection| {
            let read = connection.unchecked_transaction()?;
            let declarations = Declarations::read(&read)?;
            if let Err(error) = declarations.readable(&dataset) {
                read.finish()?;
                return Ok(Err(error));
            }
            let personal = declarations.personal_fields(&dataset);
            let run_epoch = run_row::epoch(&read)?;
            let run_instance = run_row::instance(&read)?;
            let through = records::last_number(&read, &dataset)?;
            let bounds = records::selection_bounds(&read, &dataset, through, wall)?;
            read.finish()?;
            Ok(Ok((
                SelectionSnapshot {
                    run_epoch,
                    run_instance,
                    through,
                    bounds,
                },
                personal,
            )))
        })
        .await
        .map_err(|error| run_error(error, context))?
}

/// Runs column discovery across the bounded selection, returning a SHA-256
/// digest of the observed Records so Pass 2 proves it encoded the exact same
/// selection.
async fn discover_columns(
    reader: &mut RunReader,
    params: &RunExportParams,
    context: &CallContext,
    snapshot: SelectionSnapshot,
    pipeline: &mut Pipeline,
) -> Result<[u8; 32], CallError> {
    let mut pages = Pages::new(&params.dataset, 0, Some(snapshot.through), params.wall);
    let mut seen = 0_u64;
    let mut hasher = Sha256::new();
    loop {
        context.check_authority()?;
        if context.is_cancelled() {
            return Err(call_cancelled());
        }
        let page = match pages.next_values_checked(reader, snapshot, false).await {
            Ok(ExportPage::Page { records, full }) => (records, full),
            Ok(ExportPage::Changed(reason)) => {
                context.check_authority()?;
                return Err(selection_changed(
                    &params.run_id,
                    &params.dataset,
                    reason,
                    snapshot.through,
                ));
            }
            Err(RunError::NotFound(_)) => {
                context.check_authority()?;
                return Err(selection_changed(
                    &params.run_id,
                    &params.dataset,
                    ExportSelectionChangeReason::HistoryReplaced,
                    snapshot.through,
                ));
            }
            Err(error) => return Err(run_error(error, context)),
        };
        let (records, full) = page;
        hash_page(&mut hasher, &records);
        seen = seen.saturating_add(u64::try_from(records.len()).unwrap_or(u64::MAX));
        if let Err(error) = pipeline.see(&records) {
            context.check_authority()?;
            return Err(encoding_error(&params.run_id, &params.dataset, context, error).await);
        }
        if !full {
            break;
        }
    }
    if seen != snapshot.bounds.count || pages.after() != snapshot.bounds.last_number {
        context.check_authority()?;
        return Err(selection_changed(
            &params.run_id,
            &params.dataset,
            ExportSelectionChangeReason::RecordsRemoved,
            snapshot.through,
        ));
    }
    Ok(hasher.finalize().into())
}

/// Feeds a page's committed Records into a streaming consistency digest.
fn hash_page(hasher: &mut Sha256, page: &[CommittedText]) {
    for record in page {
        hasher.update(record.number.to_le_bytes());
        hasher.update(
            u64::try_from(record.value.len())
                .unwrap_or(u64::MAX)
                .to_le_bytes(),
        );
        hasher.update(record.value.as_bytes());
        match &record.wall {
            Some(wall) => {
                hasher.update([1]);
                hasher.update(u64::try_from(wall.len()).unwrap_or(u64::MAX).to_le_bytes());
                hasher.update(wall.as_bytes());
            }
            None => hasher.update([0]),
        }
    }
}

/// Failure while reading or encoding Records during `run.export`.
#[derive(Debug)]
enum EncodeFailure {
    Call(CallError),
    Read(RunError),
    Encode(EncodingError),
}

fn call_cancelled() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        "The call was cancelled by its Client.",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
}

fn selection_changed(
    run_id: &RunId,
    dataset: &str,
    reason: ExportSelectionChangeReason,
    through: u64,
) -> CallError {
    let why = match reason {
        ExportSelectionChangeReason::RecordsRemoved => {
            "one or more selected Records expired or were erased before the Export finished"
        }
        ExportSelectionChangeReason::HistoryReplaced => {
            "the Run's source history changed or was replaced before the Export finished"
        }
    };
    let fix = "Request a new Export of the currently retained Records.".to_owned();
    CallError::new(
        &EXPORT_SELECTION_CHANGED,
        format!(
            "The Export of Dataset `{dataset}` in Run `{run_id}` failed because {why}; no file or Export handle was published from this attempt. {fix}"
        ),
        &ExportSelectionChangedDetails {
            run_id: run_id.clone(),
            dataset: dataset.to_owned(),
            reason,
            through,
            fix,
        },
    )
}

/// Maps an [`EncodingError`] encountered while reading committed Run records:
/// flattened CSV header collisions become `csv_header_collision`, and corrupt
/// stored JSON becomes `run_state_unavailable`, matching `run.records`.
async fn encoding_error(
    run_id: &RunId,
    dataset: &str,
    context: &CallContext,
    error: EncodingError,
) -> CallError {
    if let EncodingError::CsvHeaderCollision(collision) = error {
        return csv_collision_refused(dataset, collision);
    }
    match context.runs().folder(run_id.clone()).await {
        Ok(folder) => state_unavailable(run_id.clone(), &folder, &error.to_string()),
        Err(run_err) => run_error(run_err, context),
    }
}

/// Target selection and optional Pass-1 consistency digest for [`encode`].
#[derive(Clone, Copy, Debug)]
struct EncodeTarget<'a> {
    run_id: &'a RunId,
    dataset: &'a str,
    snapshot: SelectionSnapshot,
    pass1_digest: Option<[u8; 32]>,
}

/// Reads the Records `pages` takes, a page at a time, and sends their
/// compressed bytes as `encoding` writes them to `send`, then the end;
/// answers how many it encoded and the last one's number. It stops,
/// sending no end, when selection consistency fails, authority is revoked,
/// the call is cancelled, or the file's writer stops taking bytes.
async fn encode(
    reader: &mut RunReader,
    context: &CallContext,
    target: EncodeTarget<'_>,
    mut pages: Pages,
    mut encoding: Encoding,
    send: mpsc::Sender<Part>,
) -> Result<(u64, u64), EncodeFailure> {
    let EncodeTarget {
        run_id,
        dataset,
        snapshot,
        pass1_digest,
    } = target;
    let mut pass2_hasher = pass1_digest.map(|_| Sha256::new());
    loop {
        if let Err(error) = context.check_authority() {
            return Err(EncodeFailure::Call(error));
        }
        if context.is_cancelled() {
            return Err(EncodeFailure::Call(call_cancelled()));
        }
        let (page, full) = match pages.next_values_checked(reader, snapshot, true).await {
            Ok(ExportPage::Page { records, full }) => (records, full),
            Ok(ExportPage::Changed(reason)) => {
                if let Err(error) = context.check_authority() {
                    return Err(EncodeFailure::Call(error));
                }
                return Err(EncodeFailure::Call(selection_changed(
                    run_id,
                    dataset,
                    reason,
                    snapshot.through,
                )));
            }
            Err(RunError::NotFound(_)) => {
                if let Err(error) = context.check_authority() {
                    return Err(EncodeFailure::Call(error));
                }
                return Err(EncodeFailure::Call(selection_changed(
                    run_id,
                    dataset,
                    ExportSelectionChangeReason::HistoryReplaced,
                    snapshot.through,
                )));
            }
            Err(error) => return Err(EncodeFailure::Read(error)),
        };
        if let Some(hasher) = &mut pass2_hasher {
            hash_page(hasher, &page);
        }
        if let Err(error) = encoding.write(&page) {
            if matches!(error, EncodingError::ColumnKindMismatch) && pass1_digest.is_some() {
                if let Err(auth_error) = context.check_authority() {
                    return Err(EncodeFailure::Call(auth_error));
                }
                return Err(EncodeFailure::Call(selection_changed(
                    run_id,
                    dataset,
                    ExportSelectionChangeReason::HistoryReplaced,
                    snapshot.through,
                )));
            }
            return Err(EncodeFailure::Encode(error));
        }
        if !full {
            break;
        }
        if send.send(Part::Bytes(encoding.take())).await.is_err() {
            return Ok((encoding.records(), pages.after()));
        }
    }
    if let Err(error) = context.check_authority() {
        return Err(EncodeFailure::Call(error));
    }
    if context.is_cancelled() {
        return Err(EncodeFailure::Call(call_cancelled()));
    }
    let encoded = (encoding.records(), pages.after());
    if encoded.0 != snapshot.bounds.count || encoded.1 != snapshot.bounds.last_number {
        return Err(EncodeFailure::Call(selection_changed(
            run_id,
            dataset,
            ExportSelectionChangeReason::RecordsRemoved,
            snapshot.through,
        )));
    }
    if let (Some(expected_digest), Some(hasher)) = (pass1_digest, pass2_hasher) {
        let actual: [u8; 32] = hasher.finalize().into();
        if actual != expected_digest {
            return Err(EncodeFailure::Call(selection_changed(
                run_id,
                dataset,
                ExportSelectionChangeReason::HistoryReplaced,
                snapshot.through,
            )));
        }
    }
    let final_bytes = match encoding.finish() {
        Ok(bytes) => bytes,
        Err(EncodingError::ColumnKindMismatch) if pass1_digest.is_some() => {
            if let Err(auth_error) = context.check_authority() {
                return Err(EncodeFailure::Call(auth_error));
            }
            return Err(EncodeFailure::Call(selection_changed(
                run_id,
                dataset,
                ExportSelectionChangeReason::HistoryReplaced,
                snapshot.through,
            )));
        }
        Err(error) => return Err(EncodeFailure::Encode(error)),
    };
    if send.send(Part::Bytes(final_bytes)).await.is_ok() {
        let _ = send.send(Part::End).await;
    }
    Ok(encoded)
}

/// What the `export.*` settings of the call make of its format, resolved
/// in its own scope; refused before any Record is read.
async fn options(
    params: &RunExportParams,
    context: &CallContext,
) -> Result<ExportOptions, CallError> {
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: None,
            project: params.project.clone(),
            recipe: None,
            settings: params.settings.clone(),
            origin: Some(RunOrigin::Settings),
            // An export takes the call's own settings, never the
            // Connection's, and so none of its `registered` values.
            registered: serde_json::Map::new(),
            acting_for_model: context.surface().acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, context))?;
    let resolved = settings.resolved();
    let mut options = ExportOptions::of_run(params.run_id.as_str(), &params.dataset);
    match params.format {
        ExportFormat::Csv => {
            options.csv_bom = resolved.get(&EXPORT_CSV_BOM);
            let delimiter = csv_delimiter(resolved.get(&EXPORT_CSV_DELIMITER));
            options.csv_delimiter = checked(resolved, &EXPORT_CSV_DELIMITER, delimiter)?;
            options.csv_nested = Nested::of(resolved.get(&EXPORT_CSV_NESTED))
                .expect("invariant: the resolver lets only `export.csv.nested`'s choices through");
        }
        ExportFormat::Xlsx => {
            if let Some(text) = resolved.get::<Option<&str>>(&EXPORT_XLSX_SHEET) {
                options.xlsx_sheet = checked(resolved, &EXPORT_XLSX_SHEET, sheet_name(text))?;
            }
        }
        ExportFormat::Json => {
            let indent = json_indent(resolved.get(&EXPORT_JSON_INDENT));
            options.json_indent = checked(resolved, &EXPORT_JSON_INDENT, indent)?;
        }
        ExportFormat::Xml => {
            let root = xml_name(resolved.get(&EXPORT_XML_ROOT));
            options.xml_root = checked(resolved, &EXPORT_XML_ROOT, root)?;
            let record = xml_name(resolved.get(&EXPORT_XML_RECORD));
            options.xml_record = checked(resolved, &EXPORT_XML_RECORD, record)?;
        }
        ExportFormat::Parquet => {
            options.parquet_codec = ParquetCodec::of(resolved.get(&EXPORT_PARQUET_COMPRESSION))
                .expect(
                    "invariant: the resolver lets only `export.parquet.compression`'s choices through",
                );
        }
        ExportFormat::Rss | ExportFormat::Atom => {
            for (setting, field) in [
                (&EXPORT_FEED_TITLE, &mut options.feed.title),
                (&EXPORT_FEED_LINK, &mut options.feed.link),
                (&EXPORT_FEED_PUBLISHED, &mut options.feed.published),
                (&EXPORT_FEED_SUMMARY, &mut options.feed.summary),
            ] {
                *field = checked(resolved, setting, feed_field(resolved.get(setting)))?;
            }
        }
        ExportFormat::Jsonl
        | ExportFormat::HtmlTable
        | ExportFormat::Markdown
        | ExportFormat::Avro
        | ExportFormat::ArrowIpc => {}
    }
    Ok(options)
}

/// `value`, or `setting_invalid` naming `setting`, its value, the layer
/// that set it and what is wrong with it.
fn checked<T>(
    resolved: &Resolved,
    setting: &Setting,
    value: Result<T, impl std::fmt::Display>,
) -> Result<T, CallError> {
    value.map_err(|reason| {
        let given = resolved.value(setting);
        let layer = resolved
            .effective(setting)
            .map_or(SettingsLayer::Run, |effective| effective.layer);
        CallError::new(
            &SETTING_INVALID,
            format!(
                "`{}` is {given} in {}, which {reason}.",
                setting.name,
                layer.as_str()
            ),
            &SettingInvalidDetails {
                key: setting.name.to_owned(),
                layer: Some(layer),
                reason: format!("{given} {reason}"),
                limit: None,
                fix: None,
            },
        )
    })
}

/// An Export ID no Run's folder holds.
fn no_export(export_id: &ExportId) -> CallError {
    CallError::protocol(
        ProtocolFailure::InvalidParams,
        format!(
            "no Run keeps an Export `{}`: an Export ID is the one `run.export` answered",
            export_id.0
        ),
    )
}

/// An Export's file found in its Run's folder.
struct KeptFile {
    folder: PathBuf,
    file: PathBuf,
    size: u64,
    sha256: String,
    run_epoch: u64,
}

/// The file of the Export `export_id`, once its Run is found and caller
/// authority is confirmed.
async fn kept_export(export_id: &ExportId, context: &CallContext) -> Result<KeptFile, CallError> {
    context.check_authority()?;
    let Some((run_id, run_epoch, sha256)) = export_id.split() else {
        return Err(no_export(export_id));
    };
    let failed = |error: RunError| run_error(error, context);
    open_run(context, RunId::clone(&run_id)).await?;
    let folder = context
        .runs()
        .folder(RunId::clone(&run_id))
        .await
        .map_err(failed)?;
    let file = export_file(&folder, run_epoch, sha256).ok_or_else(|| no_export(export_id))?;
    let size = kept_size(context, &file)
        .await
        .map_err(|_| no_export(export_id))?;
    context.check_authority()?;
    Ok(KeptFile {
        folder,
        file,
        size,
        sha256: sha256.to_owned(),
        run_epoch,
    })
}

async fn save_as(
    params: ExportSaveAsParams,
    context: CallContext,
) -> Result<ExportSaved, CallError> {
    let kept = kept_export(&params.export_id, &context).await?;
    let written = save_kept(&context, &kept.folder, kept.file, params.path).await?;
    Ok(ExportSaved {
        size: kept.size,
        sha256: kept.sha256,
        written,
        run_epoch: kept.run_epoch,
    })
}

async fn stream(
    params: ExportStreamParams,
    context: CallContext,
) -> Result<ExportStreamed, CallError> {
    let kept = kept_export(&params.export_id, &context).await?;
    send_kept(&context, &kept.folder, &kept.file).await?;
    Ok(ExportStreamed {
        size: kept.size,
        sha256: kept.sha256,
        run_epoch: kept.run_epoch,
    })
}

#[cfg(test)]
mod tests;
