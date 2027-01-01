//! Browsable static HTML folder Export (`run.export_static` and
//! `static_export.save_as`, ADRs 0003, 0095, 0103, 0116 and 0122; spec #4758,
//! ticket #4867).
//!
//! Reads a bounded snapshot of authorized committed captures from the Run's
//! `warc_files` (honoring exact `committed_length` bytes) or
//! `recorded_responses`, rewrites links into a collision-safe local namespace,
//! strips active code and automatic network references, records distinct
//! `source_sha256` and `rewritten_sha256` digests plus `missing.json` and
//! `manifest.json`, keeps the `GFSE` framed bundle in the Run's `exports/`
//! folder via `keep_export`, and either switches `path` atomically on an
//! Attached engine or streams the bundle via `static_export.save_as`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Cursor, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::call_error::cancelled_by_client;
use goodfetch_engine::response_limits::Decoding;
use goodfetch_engine::run::{run_error, state_unavailable, through_owner};
use goodfetch_engine::run_files::export_file;
use goodfetch_engine::run_files_operations::{keep_error, send_kept};
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::run_trace::CommittedWarcFile;
use goodfetch_engine::runs::RunError;
use goodfetch_engine::warc::{self, HttpRequest, HttpResponse, Record, RecordType};
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_protocol::foxhound::export::ExportId;
use goodfetch_protocol::foxhound::static_export::{
    RUN_EXPORT_STATIC, RunExportStaticParams, STATIC_EXPORT_SAVE_AS, StaticExport,
    StaticExportSaveAsParams, StaticExportSaved, StaticExportedFile, StaticMissingResource,
};
use goodfetch_protocol::foxhound::warc::WARC_FOLDER;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::response_limits::DEFAULT_MAX_DECOMPRESSION_RATIO;
use goodfetch_protocol::run::{RECORDING_INVALID, RecordingInvalidDetails, RunId};
use goodfetch_saved_file::{write_bundle_entry, write_bundle_header, write_bundle_trailer};
use rusqlite::Connection;
use serde::Serialize;

mod namespace;
mod rewrite;
mod switch;

use namespace::{Namespace, ResourceSpec, canonical_url, resolve_url, sha256_hex};
use rewrite::{DocumentKind, HtmlSanitizer, MissingCollector, rewrite_css_text};

/// The handlers of `run.export_static` and `static_export.save_as`.
pub(crate) fn handlers() -> [Handler; 2] {
    [
        Handler::new(&RUN_EXPORT_STATIC, export_static),
        Handler::new(&STATIC_EXPORT_SAVE_AS, static_export_save_as).streaming(),
    ]
}

/// Snapshot metadata read atomically from a single read transaction.
struct SnapshotPlan {
    run_epoch: u64,
    warc_folder: PathBuf,
    warc_files: Vec<CommittedWarcFile>,
    recorded: Vec<RecordedRow>,
}

/// One row read from `recorded_responses`.
struct RecordedRow {
    position: u64,
    method: String,
    url: String,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    truncated: bool,
}

/// One decoded capture eligible for static export.
struct CapturedItem {
    url: String,
    content_type: String,
    kind: CaptureKind,
    raw_body: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureKind {
    Document(DocumentKind),
    Stylesheet,
    Verbatim,
}

impl CaptureKind {
    fn from_content_type(content_type: &str) -> Self {
        let mime = content_type.split(';').next().unwrap_or_default().trim();
        if mime.eq_ignore_ascii_case("text/html")
            || mime.eq_ignore_ascii_case("application/xhtml+xml")
        {
            Self::Document(DocumentKind::Html)
        } else if mime.eq_ignore_ascii_case("image/svg+xml") {
            Self::Document(DocumentKind::Svg)
        } else if mime.eq_ignore_ascii_case("text/css") {
            Self::Stylesheet
        } else {
            Self::Verbatim
        }
    }

    fn is_html(self) -> bool {
        self == Self::Document(DocumentKind::Html)
    }
}

/// Extracted captures, redirects, and excluded URLs from the bounded snapshot.
struct SnapshotData {
    run_epoch: u64,
    snapshot_sequence: u64,
    captured_files: u64,
    items: Vec<CapturedItem>,
    redirects: BTreeMap<String, String>,
    excluded: BTreeSet<String>,
}

/// Caller-supplied bounds for building a static export.
#[derive(Clone, Copy)]
struct BuildOptions {
    include_assets: bool,
    max_pages: Option<u64>,
    max_bytes: Option<u64>,
}

/// Complete built static export ready to keep and optionally switch.
struct BuiltExport {
    run_epoch: u64,
    snapshot_sequence: u64,
    captured_files: u64,
    entry_point: String,
    manifest_sha256: String,
    total_bytes: u64,
    files: Vec<StaticExportedFile>,
    missing: Vec<StaticMissingResource>,
    bundle_bytes: Vec<u8>,
}

#[derive(Debug)]
enum BuildFailure {
    Cancelled,
    Empty,
    Unreadable(String),
}

#[derive(Serialize)]
struct StaticManifest<'a> {
    version: u32,
    run_id: &'a RunId,
    run_epoch: u64,
    snapshot_sequence: u64,
    captured_files: u64,
    entry_point: &'a str,
    files: &'a [StaticExportedFile],
    missing: &'a [StaticMissingResource],
}

async fn export_static(
    params: RunExportStaticParams,
    context: CallContext,
) -> Result<StaticExport, CallError> {
    if let Some(answer) =
        through_owner(&context, &RUN_EXPORT_STATIC, &params.run_id, &params).await?
    {
        return Ok(answer);
    }
    context.check_cancelled()?;

    let failed = |error: RunError| run_error(error, &context);
    let run_folder = context
        .runs()
        .folder(params.run_id.clone())
        .await
        .map_err(failed)?;

    let attached_path = params.path.as_deref().filter(|_| !context.is_daemon());
    if let Some(target_path) = attached_path {
        switch::precheck_destination(&context, target_path, &run_folder).await?;
    }

    flush_live_recorder(&params.run_id, &context).await?;

    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;
    let run_folder_for_read = run_folder.clone();
    let plan = reader
        .read(move |connection| read_snapshot_plan(connection, &run_folder_for_read))
        .await
        .map_err(failed)?;

    context.check_cancelled()?;

    let token = context.child_cancellation();
    let work = context.runs().counted_work();
    let run_id = params.run_id.clone();
    let options = BuildOptions {
        include_assets: params.include_assets.unwrap_or(true),
        max_pages: params.max_pages,
        max_bytes: params.max_bytes,
    };
    let owner = Arc::clone(context.engine().owner());

    let built = owner
        .blocking(move || {
            let snapshot = load_snapshot(plan, &|| token.is_cancelled())?;
            build_export(&run_id, snapshot, options, &work, &|| token.is_cancelled())
        })
        .await
        .map_err(|failure| build_failure_to_call_error(failure, &params.run_id))?;

    context.check_cancelled()?;

    let kept = context
        .runs()
        .keep_export(
            params.run_id.clone(),
            built.run_epoch,
            Cursor::new(built.bundle_bytes),
        )
        .await
        .map_err(|error| keep_error(&params.run_id, &run_folder, error))?;

    let export_id = ExportId::of(&params.run_id, built.run_epoch, &kept.sha256);
    let written = if let Some(target_path) = attached_path {
        let bundle_path =
            export_file(&run_folder, built.run_epoch, &kept.sha256).ok_or_else(|| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("kept static export digest `{}` is invalid", kept.sha256),
                )
            })?;
        switch::switch_bundle_to_path(&context, bundle_path, target_path, &run_folder).await?;
        true
    } else {
        false
    };

    Ok(StaticExport {
        export_id,
        run_epoch: built.run_epoch,
        snapshot_sequence: built.snapshot_sequence,
        captured_files: built.captured_files,
        entry_point: built.entry_point,
        manifest_sha256: built.manifest_sha256,
        total_bytes: built.total_bytes,
        files: built.files,
        missing: built.missing,
        written,
    })
}

async fn static_export_save_as(
    params: StaticExportSaveAsParams,
    context: CallContext,
) -> Result<StaticExportSaved, CallError> {
    let Some((run_id, run_epoch, sha256)) = params.export_id.split() else {
        return Err(no_static_export(&params.export_id));
    };
    let failed = |error: RunError| run_error(error, &context);
    let mut reader = context
        .runs()
        .reader(run_id.clone())
        .await
        .map_err(failed)?;
    reader.read(|_| Ok(())).await.map_err(failed)?;
    let run_folder = context
        .runs()
        .folder(run_id.clone())
        .await
        .map_err(failed)?;
    let bundle_path = export_file(&run_folder, run_epoch, sha256)
        .ok_or_else(|| no_static_export(&params.export_id))?;
    let summary = switch::summarize_bundle(&context, bundle_path.clone())
        .await
        .ok()
        .flatten()
        .ok_or_else(|| no_static_export(&params.export_id))?;

    let written = match params.path {
        Some(target_path) if !context.is_daemon() => {
            switch::switch_bundle_to_path(&context, bundle_path, &target_path, &run_folder).await?;
            true
        }
        _ => {
            send_kept(&context, &run_folder, &bundle_path).await?;
            false
        }
    };

    Ok(StaticExportSaved {
        size: summary.total_bytes,
        manifest_sha256: summary.manifest_sha256,
        files: summary.file_count,
        written,
        run_epoch,
    })
}

async fn flush_live_recorder(run_id: &RunId, context: &CallContext) -> Result<(), CallError> {
    let live_recorder = context.engine().recordings().recorder(run_id);
    if let (Some(recorder), Ok(live)) = (live_recorder, context.runs().live(run_id.clone()).await) {
        live.state
            .write(move |connection| recorder.flush_staged(connection))
            .await
            .map_err(|error| {
                state_unavailable(
                    live.identity.id().clone(),
                    live.identity.folder(),
                    &error.to_string(),
                )
            })?;
    }
    Ok(())
}

fn read_snapshot_plan(
    connection: &Connection,
    run_folder: &Path,
) -> rusqlite::Result<SnapshotPlan> {
    let tx = connection.unchecked_transaction()?;
    let run_epoch = run_row::epoch(&tx)?;
    let configured = run_row::fixed_setting(&tx, WARC_FOLDER.name)?;
    let warc_folder = crate::warc::resolve_folder(
        run_folder,
        configured.as_ref().and_then(serde_json::Value::as_str),
    );
    let warc_files = crate::warc::read_committed(&tx)?;
    let recorded = if warc_files.is_empty() {
        read_recorded_responses(&tx)?
    } else {
        Vec::new()
    };
    Ok(SnapshotPlan {
        run_epoch,
        warc_folder,
        warc_files,
        recorded,
    })
}

fn read_recorded_responses(connection: &Connection) -> rusqlite::Result<Vec<RecordedRow>> {
    let mut stmt = connection.prepare_cached(
        "SELECT position, method, url, status, response_headers, response_body, truncated \
         FROM recorded_responses ORDER BY position ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        let position: i64 = row.get(0)?;
        let status: i64 = row.get(3)?;
        let headers_json: String = row.get(4)?;
        let headers: Vec<(String, String)> = serde_json::from_str(&headers_json)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let truncated: i64 = row.get(6)?;
        Ok(RecordedRow {
            position: u64::try_from(position).unwrap_or(0),
            method: row.get(1)?,
            url: row.get(2)?,
            status: u16::try_from(status).unwrap_or(200),
            headers,
            body: row.get(5)?,
            truncated: truncated != 0,
        })
    })?;
    rows.collect()
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs inside TaskOwner::blocking to read committed WARC bytes up to committed_length"
)]
fn load_snapshot(
    plan: SnapshotPlan,
    cancelled: &dyn Fn() -> bool,
) -> Result<SnapshotData, BuildFailure> {
    if cancelled() {
        return Err(BuildFailure::Cancelled);
    }
    let mut builder = SnapshotAccumulator::default();
    let (snapshot_sequence, captured_files) = if !plan.warc_files.is_empty() {
        let mut index = WarcIndex::default();
        let mut max_seq = 0_u64;
        let mut count = 0_u64;
        for committed in &plan.warc_files {
            if cancelled() {
                return Err(BuildFailure::Cancelled);
            }
            if committed.committed_length == 0 {
                continue;
            }
            let file_path = plan.warc_folder.join(&committed.filename);
            let file = File::open(&file_path).map_err(|error| {
                BuildFailure::Unreadable(format!(
                    "could not open committed WARC `{}`: {error}",
                    committed.filename
                ))
            })?;
            let mut raw = Vec::new();
            file.take(committed.committed_length)
                .read_to_end(&mut raw)
                .map_err(|error| {
                    BuildFailure::Unreadable(format!(
                        "could not read committed WARC `{}`: {error}",
                        committed.filename
                    ))
                })?;
            let records = warc::read(&Bytes::from(raw), DEFAULT_MAX_DECOMPRESSION_RATIO).map_err(
                |error| {
                    BuildFailure::Unreadable(format!(
                        "committed WARC `{}` could not be parsed: {error}",
                        committed.filename
                    ))
                },
            )?;
            index.ingest(&mut builder, &records);
            max_seq = max_seq.max(committed.sequence);
            count += 1;
        }
        (max_seq, count)
    } else if !plan.recorded.is_empty() {
        let max_pos = plan.recorded.iter().map(|r| r.position).max().unwrap_or(0);
        for row in plan.recorded {
            if cancelled() {
                return Err(BuildFailure::Cancelled);
            }
            builder.ingest_exchange(
                &row.method,
                &row.url,
                row.status,
                &row.headers,
                Cow::Owned(row.body),
                row.truncated,
            );
        }
        (max_pos, 1)
    } else {
        return Err(BuildFailure::Empty);
    };

    Ok(builder.finish(plan.run_epoch, snapshot_sequence, captured_files))
}

struct StoredResponse {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    truncated: bool,
}

#[derive(Default)]
struct SnapshotAccumulator {
    order: Vec<String>,
    captures: BTreeMap<String, CapturedItem>,
    redirects: BTreeMap<String, String>,
    excluded: BTreeSet<String>,
}

/// Record references can span the Run's WARC files.
#[derive(Default)]
struct WarcIndex {
    request_methods: BTreeMap<String, String>,
    by_record_id: BTreeMap<String, StoredResponse>,
}

impl WarcIndex {
    fn ingest(&mut self, snapshot: &mut SnapshotAccumulator, records: &[Record]) {
        for record in records {
            if !record.holds_http() {
                continue;
            }
            match record.record_type() {
                RecordType::Request => {
                    if let (Some(id), Ok(req)) =
                        (record.record_id(), HttpRequest::parse(record.block()))
                    {
                        self.request_methods.insert(id.to_owned(), req.method);
                    }
                }
                RecordType::Response => {
                    self.response(snapshot, record);
                }
                RecordType::Revisit => {
                    self.revisit(snapshot, record);
                }
                RecordType::Warcinfo | RecordType::Other(_) => {}
            }
        }
    }

    fn method(&self, record: &Record) -> &str {
        record
            .header("WARC-Concurrent-To")
            .and_then(|id| self.request_methods.get(id))
            .map_or("GET", String::as_str)
    }

    fn response(&mut self, snapshot: &mut SnapshotAccumulator, record: &Record) {
        let Some(target_uri) = record.target_uri() else {
            return;
        };
        let Ok(resp) = HttpResponse::parse(record.block()) else {
            return;
        };
        let truncated = resp.cut || record.header("WARC-Truncated").is_some();
        snapshot.ingest_exchange(
            self.method(record),
            target_uri,
            resp.status,
            &resp.headers,
            Cow::Borrowed(&resp.body),
            truncated,
        );
        if let Some(id) = record.record_id() {
            self.by_record_id.insert(
                id.to_owned(),
                StoredResponse {
                    headers: resp.headers,
                    body: resp.body.to_vec(),
                    truncated,
                },
            );
        }
    }

    fn revisit(&self, snapshot: &mut SnapshotAccumulator, record: &Record) {
        let Some(target_uri) = record.target_uri() else {
            return;
        };
        let Some(refers_to) = record.header("WARC-Refers-To") else {
            return;
        };
        let Some(orig) = self.by_record_id.get(refers_to) else {
            return;
        };
        let truncated = orig.truncated || record.header("WARC-Truncated").is_some();
        snapshot.ingest_exchange(
            self.method(record),
            target_uri,
            200,
            &orig.headers,
            Cow::Borrowed(&orig.body),
            truncated,
        );
    }
}

impl SnapshotAccumulator {
    fn ingest_exchange(
        &mut self,
        method: &str,
        raw_url: &str,
        status: u16,
        headers: &[(String, String)],
        body: Cow<'_, [u8]>,
        truncated: bool,
    ) {
        if !method.eq_ignore_ascii_case("GET") {
            return;
        }
        let Some((canon, _)) = canonical_url(raw_url) else {
            return;
        };

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some((_, location)) = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("location"))
                && let Some((dest, _)) = resolve_url(&canon, location)
            {
                self.redirects.insert(canon, dest);
            }
            return;
        }

        if matches!(status, 401 | 403 | 407) {
            self.excluded.insert(canon);
            return;
        }

        if !(200..=299).contains(&status) || truncated {
            if truncated && !self.captures.contains_key(&canon) {
                self.excluded.insert(canon);
            }
            return;
        }

        let decoded_body =
            Decoding::decode_body_from_headers(headers, &body).unwrap_or_else(|| body.into_owned());
        let content_type = detect_content_type(headers, &decoded_body);
        let kind = CaptureKind::from_content_type(&content_type);

        if !self.captures.contains_key(&canon) {
            self.order.push(canon.clone());
        }
        self.excluded.remove(&canon);
        self.captures.insert(
            canon.clone(),
            CapturedItem {
                url: canon,
                content_type,
                kind,
                raw_body: decoded_body,
            },
        );
    }

    fn finish(
        mut self,
        run_epoch: u64,
        snapshot_sequence: u64,
        captured_files: u64,
    ) -> SnapshotData {
        let mut items = Vec::with_capacity(self.order.len());
        for url in self.order {
            if let Some(item) = self.captures.remove(&url) {
                items.push(item);
            }
        }
        SnapshotData {
            run_epoch,
            snapshot_sequence,
            captured_files,
            items,
            redirects: self.redirects,
            excluded: self.excluded,
        }
    }
}

fn detect_content_type(headers: &[(String, String)], body: &[u8]) -> String {
    if let Some((_, value)) = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let probe = std::str::from_utf8(&body[..body.len().min(64)])
        .unwrap_or("")
        .trim_start();
    if probe.starts_with("<!") || probe.to_ascii_lowercase().starts_with("<html") {
        "text/html; charset=utf-8".to_owned()
    } else {
        "application/octet-stream".to_owned()
    }
}

fn select_bounded_items(
    items: Vec<CapturedItem>,
    options: BuildOptions,
    excluded: &mut BTreeSet<String>,
) -> Vec<CapturedItem> {
    let mut selected = Vec::new();
    let mut page_count = 0_u64;
    let mut byte_count = 0_u64;
    let (pages, assets): (Vec<_>, Vec<_>) = items.into_iter().partition(|item| item.kind.is_html());

    for item in pages.into_iter().chain(assets) {
        let page = item.kind.is_html();
        let wanted = if page {
            options.max_pages.is_none_or(|cap| page_count < cap)
        } else {
            options.include_assets
        };
        let len = u64::try_from(item.raw_body.len()).unwrap_or(u64::MAX);
        let next_bytes = byte_count.saturating_add(len);
        if !wanted || options.max_bytes.is_some_and(|cap| next_bytes > cap) {
            excluded.insert(item.url);
            continue;
        }
        page_count += u64::from(page);
        byte_count = next_bytes;
        selected.push(item);
    }
    selected
}

fn build_export(
    run_id: &RunId,
    mut snapshot: SnapshotData,
    options: BuildOptions,
    work: &CountedWork,
    cancelled: &dyn Fn() -> bool,
) -> Result<BuiltExport, BuildFailure> {
    let selected = select_bounded_items(snapshot.items, options, &mut snapshot.excluded);
    if selected.is_empty() {
        return Err(BuildFailure::Empty);
    }

    let specs: Vec<_> = selected
        .iter()
        .map(|item| ResourceSpec {
            url: &item.url,
            content_type: &item.content_type,
            is_html: item.kind.is_html(),
        })
        .collect();
    let ns = Arc::new(Namespace::build(
        &specs,
        snapshot.redirects,
        snapshot.excluded,
    ));
    let sanitizer = HtmlSanitizer::new(work);
    let mut missing_collector = MissingCollector::default();
    let mut exported_files = Vec::with_capacity(selected.len());
    let mut disk_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    for item in selected {
        if cancelled() {
            return Err(BuildFailure::Cancelled);
        }
        let Some(local_path) = ns.local_path_for(&item.url).map(str::to_owned) else {
            continue;
        };
        let source_sha256 = sha256_hex(&item.raw_body);
        let rewritten =
            rewrite_snapshot_item(&item, &local_path, &ns, &sanitizer, &mut missing_collector)?;
        let rewritten_sha256 = rewritten
            .as_deref()
            .map_or_else(|| source_sha256.clone(), sha256_hex);
        let redirect_from = ns.redirect_sources_for(&item.url);

        exported_files.push(StaticExportedFile {
            url: item.url,
            local_path: local_path.clone(),
            content_type: item.content_type,
            source_sha256,
            rewritten_sha256,
            redirect_from,
        });
        disk_files.insert(local_path, rewritten.unwrap_or(item.raw_body));
    }

    if cancelled() {
        return Err(BuildFailure::Cancelled);
    }

    let missing = missing_collector.into_vec();
    let missing_json = serde_json::to_vec_pretty(&missing).map_err(|error| {
        BuildFailure::Unreadable(format!("could not encode missing.json: {error}"))
    })?;
    let manifest = StaticManifest {
        version: 1,
        run_id,
        run_epoch: snapshot.run_epoch,
        snapshot_sequence: snapshot.snapshot_sequence,
        captured_files: snapshot.captured_files,
        entry_point: &ns.entry_point,
        files: &exported_files,
        missing: &missing,
    };
    let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|error| {
        BuildFailure::Unreadable(format!("could not encode manifest.json: {error}"))
    })?;
    let manifest_sha256 = sha256_hex(&manifest_json);

    disk_files.insert("missing.json".to_owned(), missing_json);
    disk_files.insert("manifest.json".to_owned(), manifest_json);

    let total_bytes: u64 = disk_files
        .values()
        .map(|bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX))
        .fold(0_u64, u64::saturating_add);
    let bundle_bytes = encode_static_bundle(&disk_files)?;

    Ok(BuiltExport {
        run_epoch: snapshot.run_epoch,
        snapshot_sequence: snapshot.snapshot_sequence,
        captured_files: snapshot.captured_files,
        entry_point: ns.entry_point.clone(),
        manifest_sha256,
        total_bytes,
        files: exported_files,
        missing,
        bundle_bytes,
    })
}

fn rewrite_snapshot_item(
    item: &CapturedItem,
    local_path: &str,
    ns: &Arc<Namespace>,
    sanitizer: &HtmlSanitizer,
    missing: &mut MissingCollector,
) -> Result<Option<Vec<u8>>, BuildFailure> {
    match item.kind {
        CaptureKind::Document(kind) => sanitizer
            .rewrite_document(&item.raw_body, &item.url, local_path, ns, kind, missing)
            .map(Some),
        CaptureKind::Stylesheet => {
            let css = String::from_utf8_lossy(&item.raw_body);
            Ok(Some(
                rewrite_css_text(&css, &item.url, local_path, ns, missing).into_bytes(),
            ))
        }
        CaptureKind::Verbatim => Ok(None),
    }
}

fn encode_static_bundle(disk_files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, BuildFailure> {
    let mut bundle_bytes = Vec::new();
    write_bundle_header(&mut bundle_bytes)
        .map_err(|error| BuildFailure::Unreadable(error.to_string()))?;
    for (rel_path, bytes) in disk_files {
        write_bundle_entry(&mut bundle_bytes, rel_path, bytes)
            .map_err(|error| BuildFailure::Unreadable(error.to_string()))?;
    }
    write_bundle_trailer(&mut bundle_bytes)
        .map_err(|error| BuildFailure::Unreadable(error.to_string()))?;
    Ok(bundle_bytes)
}

fn no_static_export(export_id: &ExportId) -> CallError {
    CallError::protocol(
        ProtocolFailure::InvalidParams,
        format!(
            "no Run keeps a static Export `{}`: an Export ID is the one `run.export_static` answered",
            export_id.0
        ),
    )
}

fn build_failure_to_call_error(failure: BuildFailure, run_id: &RunId) -> CallError {
    match failure {
        BuildFailure::Cancelled => cancelled_by_client(),
        BuildFailure::Empty => CallError::new(
            &RECORDING_INVALID,
            format!(
                "The Run `{run_id}` holds no authorized retained captures to export as a static folder; enable `warc.enabled` or record responses first."
            ),
            &RecordingInvalidDetails {
                recording: run_id.to_string(),
                reason: "the Run holds no retained captures to export".to_owned(),
            },
        ),
        BuildFailure::Unreadable(reason) => CallError::new(
            &RECORDING_INVALID,
            format!("The retained captures of Run `{run_id}` could not be read: {reason}"),
            &RecordingInvalidDetails {
                recording: run_id.to_string(),
                reason,
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::run_trace::CommittedWarcFile;
    use goodfetch_engine::warc;
    use goodfetch_protocol::foxhound::static_export::StaticExport;
    use goodfetch_test_support::TestEnv;
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};

    use crate::start::tests::{Reply, crawl, default_dependencies, run_file, run_folder, seeds};
    use crate::warc::record_committed;

    const RUN: &str = "static-export";

    fn captures(responses: &[(&str, u16, &str, &[u8])]) -> warc::Writer<Vec<u8>> {
        let mut writer = warc::Writer::new(Vec::new(), false);
        let date = "2026-01-01T00:00:00Z".parse().unwrap();
        for (index, &(path, status, mime, body)) in responses.iter().enumerate() {
            writer
                .write_response(&warc::ResponseRecord {
                    record_id: &format!("urn:capture-{index}"),
                    concurrent_to: None,
                    target_uri: &format!("https://example.test/{path}"),
                    date,
                    status,
                    headers: &[("content-type".to_owned(), mime.to_owned())],
                    body,
                    truncated: None,
                })
                .unwrap();
        }
        writer
    }

    /// Install the captures on a finished Run before a fresh engine takes the snapshot.
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous fixture setup between two in-memory engine sessions"
    )]
    fn export(
        env: &TestEnv,
        captures: impl IntoIterator<Item = warc::Writer<Vec<u8>>>,
        mut params: Value,
    ) -> StaticExport {
        let dependencies = || default_dependencies(env, RunStateOptions::default());
        crawl(dependencies, async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({"run_id": RUN, "seeds": seeds(1), "labels": {"page": {}}}),
                    &mut |_| Reply::Records(Vec::new()),
                )
                .await;
            assert_eq!(started["result"]["run_id"], RUN, "{started}");
            let finished = client
                .call("run.finish", json!({"run_id": RUN}), &mut |_| {
                    Reply::Records(Vec::new())
                })
                .await;
            assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
        });

        let dir = run_folder(env, RUN).join("warc");
        std::fs::create_dir_all(&dir).unwrap();
        let files: Vec<_> = captures
            .into_iter()
            .enumerate()
            .map(|(index, writer)| {
                let sequence = u64::try_from(index).unwrap() + 1;
                let filename = format!("captures-{sequence}.warc");
                let bytes = writer.into_inner();
                std::fs::write(dir.join(&filename), &bytes).unwrap();
                CommittedWarcFile {
                    sequence,
                    filename,
                    committed_length: u64::try_from(bytes.len()).unwrap(),
                }
            })
            .collect();
        record_committed(&run_file(env, RUN), &files).unwrap();

        params["run_id"] = json!(RUN);
        let mut reply = crawl(dependencies, async |client| {
            client
                .call("run.export_static", params, &mut |_| Reply::Silent)
                .await
        });
        assert!(reply.get("error").is_none(), "{reply}");
        serde_json::from_value(reply["result"].take()).unwrap()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous unit test reading unpacked test directory"
    )]
    #[test]
    fn build_export_reports_separate_source_and_rewritten_hashes_and_unpacks_bundle() {
        let html = b"<html><body><script>alert(1)</script><img src=\"/logo.png\"><img src=\"/gone.png\"></body></html>";
        let png = b"\x89PNG\r\n\x1a\nBODY";
        let env = TestEnv::new();
        let out = env.folder().join("published");
        let archive = captures(&[
            ("", 200, "text/html", html),
            ("logo.png", 200, "image/png", png),
            ("secret", 403, "text/html", b"forbidden"),
        ]);
        let built = export(&env, [archive], json!({"path": out}));
        assert!(built.written);
        assert_eq!(built.entry_point, "index.html");
        assert_eq!(built.files.len(), 2);
        let page = built
            .files
            .iter()
            .find(|f| f.local_path == "index.html")
            .unwrap();
        assert_eq!(
            page.source_sha256,
            "016caedd6aabecd3f33528f083095445065901cadff9153a7f3152597a62fa9c"
        );
        assert_ne!(page.source_sha256, page.rewritten_sha256);
        let logo = built
            .files
            .iter()
            .find(|f| f.url == "https://example.test/logo.png")
            .unwrap();
        assert_eq!(
            logo.source_sha256,
            "c20afeb8f0757cbb43ad0b3b46deda23f9c1337f1006a0221e62af2ddc8d6b55"
        );
        assert_eq!(logo.source_sha256, logo.rewritten_sha256);

        let manifest = std::fs::read(out.join("manifest.json")).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(manifest)),
            built.manifest_sha256
        );
        let index_html = std::fs::read_to_string(out.join("index.html")).unwrap();
        assert_eq!(
            page.rewritten_sha256,
            format!("{:x}", Sha256::digest(index_html.as_bytes()))
        );
        assert_eq!(std::fs::read(out.join(&logo.local_path)).unwrap(), png);
        assert!(!index_html.contains("<script"));
        assert!(index_html.contains("assets/example.test/logo.png"));
        assert!(index_html.contains("data-goodfetch-missing=\"https://example.test/gone.png\""));
    }

    #[test]
    fn static_export_reserves_room_for_pages_and_skips_assets_that_do_not_fit() {
        let archive = captures(&[
            ("large.png", 200, "image/png", b"abc"),
            ("first", 200, "text/html", b"<p>A</p>"),
            ("second", 200, "text/html", b"B"),
            ("small.png", 200, "image/png", b"xy"),
        ]);
        let built = export(
            &TestEnv::new(),
            [archive],
            json!({"max_pages": 1, "max_bytes": 10}),
        );
        let urls: Vec<_> = built.files.iter().map(|file| file.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://example.test/first",
                "https://example.test/small.png"
            ]
        );
    }

    #[test]
    fn head_response_after_get_does_not_overwrite_captured_body() {
        let date = "2026-01-01T00:00:00Z".parse().unwrap();
        let target_uri = "https://example.test/";
        let response = warc::ResponseRecord {
            record_id: "urn:original",
            concurrent_to: None,
            target_uri,
            date,
            status: 200,
            headers: &[("content-type".to_owned(), "text/html".to_owned())],
            body: b"<html><body><h1>Full Body</h1></body></html>",
            truncated: None,
        };
        let mut first = warc::Writer::new(Vec::new(), false);
        first.write_response(&response).unwrap();
        first
            .write_request(&warc::RequestRecord {
                record_id: "urn:head",
                concurrent_to: Some("urn:empty"),
                target_uri,
                date,
                method: "HEAD",
                headers: &[],
                body: &[],
            })
            .unwrap();

        let mut second = warc::Writer::new(Vec::new(), false);
        second
            .write_response(&warc::ResponseRecord {
                record_id: "urn:empty",
                concurrent_to: Some("urn:head"),
                body: &[],
                ..response
            })
            .unwrap();
        let revisit = warc::RevisitRecord {
            record_id: "urn:copy",
            concurrent_to: None,
            target_uri: "https://example.test/copy",
            date,
            refers_to: response.record_id,
            refers_to_target_uri: Some(target_uri),
            refers_to_date: Some(date),
            payload_digest: &warc::sha256_digest(response.body),
            status: 304,
            headers: &[],
        };
        second.write_revisit(&revisit).unwrap();

        let result = export(&TestEnv::new(), [first, second], json!({}));
        assert_eq!(result.captured_files, 2);
        assert_eq!(result.snapshot_sequence, 2);
        let full_body = "0881b2725398359d6b3d468b6873eaff9dcb1b16166f4d8ab1af16d6c4c7e430";
        let sources: Vec<_> = result
            .files
            .iter()
            .map(|file| (file.url.as_str(), file.source_sha256.as_str()))
            .collect();
        assert_eq!(
            sources,
            [(target_uri, full_body), (revisit.target_uri, full_body)]
        );
    }
}
