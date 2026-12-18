//! A crawl's Dataset Export (ADRs 0103, 0116 and 0119; issue 1488):
//! [`CrawlRun::export`](crate::CrawlRun::export) returns an [`ExportDataset`]
//! builder that calls `run.export` and resolves to an [`Export`] only once
//! the engine's file is whole. [`Export::save_as`] writes that file to a path
//! on the program's machine whole or not at all through a hidden temporary
//! file, and [`Export::stream`] yields its bytes in order.

use std::future::IntoFuture;
use std::path::Path;
use std::time::Duration;

use goodfetch_collie_client::{ClientConnection, Error, EventStream, Reply, SaveFile};
use goodfetch_protocol::catalog::SettingScope;
use goodfetch_protocol::foxhound::export::{
    EXPORT_SAVE_AS, EXPORT_STREAM, Export as WireExport, ExportCompression, ExportFormat, ExportId,
    ExportSaveAsParams, ExportSaved, ExportStreamParams, RUN_EXPORT, RunExportParams,
};
use goodfetch_protocol::foxhound::static_export::{
    RUN_EXPORT_STATIC, RunExportStaticParams, STATIC_EXPORT_SAVE_AS,
    StaticExport as WireStaticExport, StaticExportSaveAsParams, StaticExportSaved,
    StaticExportedFile, StaticMissingResource,
};
use goodfetch_protocol::run::RunId;
use serde_json::Map;

use crate::settings::Settings;

/// A completed Export of one Dataset of a crawl's Run (ADRs 0103 and 0116):
/// its descriptor, whose `size`, `records`, `last_number` and `sha256` match
/// the whole file the engine keeps in the Run's folder, with
/// [`Export::save_as`] to place the file on the program's machine whole or
/// not at all and [`Export::stream`] to read its bytes in order.
#[derive(Clone, Debug)]
pub struct Export {
    connection: ClientConnection,
    descriptor: WireExport,
}

impl Export {
    /// Wraps a completed wire descriptor with the connection that serves its
    /// `export.save_as` and `export.stream` calls.
    pub(crate) fn new(connection: ClientConnection, descriptor: WireExport) -> Self {
        Self {
            connection,
            descriptor,
        }
    }

    /// Its Export ID.
    pub fn id(&self) -> &ExportId {
        &self.descriptor.export_id
    }

    /// Its format.
    pub fn format(&self) -> ExportFormat {
        self.descriptor.format
    }

    /// Its compression.
    pub fn compression(&self) -> ExportCompression {
        self.descriptor.compression
    }

    /// How many Records it holds.
    pub fn records(&self) -> u64 {
        self.descriptor.records
    }

    /// The number of the last Record it holds, 0 when it holds none.
    pub fn last_number(&self) -> u64 {
        self.descriptor.last_number
    }

    /// Its size in bytes.
    pub fn size(&self) -> u64 {
        self.descriptor.size
    }

    /// The SHA-256 of its bytes, in lowercase hexadecimal.
    pub fn sha256(&self) -> &str {
        &self.descriptor.sha256
    }

    /// The run epoch of the Run's state it was written from (ADR 0003).
    pub fn run_epoch(&self) -> u64 {
        self.descriptor.run_epoch
    }

    /// The Dataset's fields marked with `"x-goodfetch-personal": true` in its
    /// JSON Schema, sorted (ADR 0016); empty when none are marked.
    pub fn personal_columns(&self) -> &[String] {
        &self.descriptor.personal_columns
    }

    /// Saves an Export's file, which the engine keeps in its Run's folder,
    /// whole or not at all. An Attached engine given the program's path
    /// writes it through a hidden temporary file beside it, synced and
    /// renamed over it, creating missing folders and replacing a file there;
    /// any other engine writes nothing on its own machine and sends the file
    /// in `$/chunk` notifications of at most 64 KiB, one per credit granted
    /// with `$/credit`, for the SDK to write. Answers the file's size, its
    /// SHA-256 and the run epoch the Export was written under. Before
    /// replacement, a path that cannot be written raises `path_not_writable`
    /// and full or failing storage `file_write_failed`, leaving the path as
    /// it was; if folder synchronization fails after replacement, raises
    /// `file_write_failed` with `replaced: true` and `durability: "uncertain"`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use goodfetch_foxhound::error_code;
    /// use goodfetch_foxhound::settings::{self, Settings};
    /// use goodfetch_foxhound::{ConnectOptions, Crawl, ExportFormat, Foxhound, Seed};
    ///
    /// # async fn export_books() -> Result<(), goodfetch_foxhound::Error> {
    /// let foxhound = Foxhound::connect(ConnectOptions::default()).await?;
    /// let mut crawl = Crawl::new();
    /// let page = crawl.label::<()>("page")?;
    /// let books = crawl.dataset::<serde_json::Value>("books")?;
    /// crawl.handle(&page, |_ctx| async { Ok(()) })?;
    /// let run = foxhound
    ///     .start_crawl(&crawl, [Seed::new("https://shop.test/", &page, ())])
    ///     .await?;
    /// crawl.serve(&run).await?;
    /// // Opt-in CSV flattening refuses colliding paths (`csv_header_collision`)
    /// // without writing anything; fall back to default `export.csv.nested: json`.
    /// let flatten = Settings::new().set(
    ///     settings::export::csv::NESTED,
    ///     settings::export::csv::Nested::Flatten,
    /// );
    /// let export = match run.export(&books, ExportFormat::Csv).settings(flatten).await {
    ///     Ok(export) => export,
    ///     Err(err) if err.code() == error_code::CSV_HEADER_COLLISION => {
    ///         run.export(&books, ExportFormat::Csv).await?
    ///     }
    ///     Err(err) if err.code() == error_code::EXPORT_SELECTION_CHANGED => {
    ///         // Non-retryable: inspect retained state before requesting a fresh Export.
    ///         return Err(err);
    ///     }
    ///     Err(err) => return Err(err),
    /// };
    /// export.save_as(Path::new("out/books.csv")).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Once awaited: `path_not_writable` when `path` cannot hold a file,
    /// `file_write_failed` when storage fails, `closed` once the connection
    /// has ended, or the engine's error.
    pub fn save_as(&self, path: impl AsRef<Path>) -> SaveFile<ExportSaved> {
        self.connection.save_file(
            EXPORT_SAVE_AS.name,
            &ExportSaveAsParams {
                export_id: self.descriptor.export_id.clone(),
                path: None,
            },
            path.as_ref(),
            "save_as",
        )
    }

    /// Sends an Export's bytes, which the engine keeps in its Run's folder,
    /// in order, in `$/chunk` notifications of at most 64 KiB, one per credit
    /// granted with `$/credit`, and answers its size, its SHA-256 and the run
    /// epoch it was written under once every byte is sent. Nothing is written
    /// on either machine: a program that writes the bytes itself meets its
    /// own language's file errors.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// Each item is a decoded byte chunk; an item fails with `closed` once
    /// the connection has ended or the engine's error, after which the stream
    /// ends.
    ///
    /// # Cancel safety
    ///
    /// Dropping the stream cancels `export.stream`, leaving the Export's file
    /// in the Run's folder intact.
    pub fn stream(&self) -> EventStream<Vec<u8>> {
        self.connection.stream_chunks(
            EXPORT_STREAM.name,
            &ExportStreamParams {
                export_id: self.descriptor.export_id.clone(),
            },
        )
    }
}

/// The call that writes an Export of one Dataset of a crawl's Run, built by
/// [`CrawlRun::export`](crate::CrawlRun::export): nothing is sent until it is
/// awaited.
#[derive(Debug)]
#[must_use = "an export sends nothing until it is awaited"]
pub struct ExportDataset {
    connection: ClientConnection,
    params: RunExportParams,
    settings: Settings,
    timeout: Option<Duration>,
}

impl ExportDataset {
    /// Prepares an export of `dataset` in `run_id` in `format`.
    pub(crate) fn new(
        connection: ClientConnection,
        run_id: RunId,
        dataset: &str,
        format: ExportFormat,
    ) -> Self {
        Self {
            connection,
            params: RunExportParams {
                run_id,
                dataset: dataset.to_owned(),
                format,
                compression: None,
                wall: None,
                settings: Map::new(),
                project: None,
            },
            settings: Settings::new(),
            timeout: None,
        }
    }

    /// Compresses the whole Export file (`none`, `gzip` or `zstd`).
    pub fn compression(mut self, compression: ExportCompression) -> Self {
        self.params.compression = Some(compression);
        self
    }

    /// Filters by Wall Provenance (ADR 0052): `true` writes only Records read
    /// past a Wall, `false` only the others.
    pub fn wall(mut self, wall: bool) -> Self {
        self.params.wall = Some(wall);
        self
    }

    /// Sets the Export's own settings (such as `export.csv.bom`), over the
    /// connection's and project's settings (ADR 0083).
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Bounds the wait for `run.export` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl IntoFuture for ExportDataset {
    type Output = Result<Export, Error>;
    type IntoFuture = Reply<Export>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            connection,
            mut params,
            settings,
            timeout,
        } = self;
        Box::pin(async move {
            params.settings = settings.within(SettingScope::Run)?;
            params.project = connection.project().cloned();
            let mut call = connection.call::<WireExport>(RUN_EXPORT.name, &params);
            if let Some(timeout) = timeout {
                call = call.timeout(timeout);
            }
            let descriptor = call.await?;
            Ok(Export::new(connection, descriptor))
        })
    }
}

/// A completed browsable static HTML folder Export of a crawl Run's retained
/// captures (ADRs 0003, 0095, 0103 and 0116; spec #4758): carries its
/// bounded snapshot summary, distinct `source_sha256` and `rewritten_sha256`
/// file entries, missing-resource report, and [`StaticExport::save_as`] to
/// place the complete folder at a path on the program's machine whole or not
/// at all.
#[derive(Clone, Debug)]
pub struct StaticExport {
    connection: ClientConnection,
    descriptor: WireStaticExport,
}

impl StaticExport {
    /// Wraps a completed wire descriptor with the connection that serves its
    /// `static_export.save_as` calls.
    pub(crate) fn new(connection: ClientConnection, descriptor: WireStaticExport) -> Self {
        Self {
            connection,
            descriptor,
        }
    }

    /// Its Export ID.
    pub fn id(&self) -> &ExportId {
        &self.descriptor.export_id
    }

    /// The run epoch of the Run's state it was written from (ADR 0003).
    pub fn run_epoch(&self) -> u64 {
        self.descriptor.run_epoch
    }

    /// Highest committed WARC sequence included in the bounded snapshot.
    pub fn snapshot_sequence(&self) -> u64 {
        self.descriptor.snapshot_sequence
    }

    /// Number of committed capture files read for the snapshot.
    pub fn captured_files(&self) -> u64 {
        self.descriptor.captured_files
    }

    /// Relative path to the entry HTML document inside the folder.
    pub fn entry_point(&self) -> &str {
        &self.descriptor.entry_point
    }

    /// Lowercase hex SHA-256 of `manifest.json`.
    pub fn manifest_sha256(&self) -> &str {
        &self.descriptor.manifest_sha256
    }

    /// Total bytes across all files in the static folder.
    pub fn total_bytes(&self) -> u64 {
        self.descriptor.total_bytes
    }

    /// Exported pages and assets with distinct source and rewritten hashes.
    pub fn files(&self) -> &[StaticExportedFile] {
        &self.descriptor.files
    }

    /// Missing or stripped dependencies reported without fetching.
    pub fn missing(&self) -> &[StaticMissingResource] {
        &self.descriptor.missing
    }

    /// Whether an Attached engine switched `path` directly during
    /// `run.export_static`.
    pub fn written(&self) -> bool {
        self.descriptor.written
    }

    /// Publishes a staged static HTML Export folder whole or not at all
    /// (ADR 0116). An Attached engine stages a complete sibling folder and
    /// switches `path` directly; any other engine streams a framed bundle in
    /// `$/chunk` notifications of at most 64 KiB under `$/credit` for the SDK
    /// to stage and switch. Before replacement, bad paths raise
    /// `path_not_writable` and storage failures `file_write_failed` with prior
    /// output intact; a parent-folder sync failure after switch raises
    /// `file_write_failed` with `replaced: true` and `durability: "uncertain"`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use goodfetch_foxhound::{ConnectOptions, Crawl, Foxhound, Seed};
    ///
    /// # async fn save_static() -> Result<(), goodfetch_foxhound::Error> {
    /// let foxhound = Foxhound::connect(ConnectOptions::default()).await?;
    /// let mut crawl = Crawl::new();
    /// let page = crawl.label::<()>("page")?;
    /// crawl.handle(&page, |_ctx| async { Ok(()) })?;
    /// let run = foxhound
    ///     .start_crawl(&crawl, [Seed::new("https://shop.test/", &page, ())])
    ///     .await?;
    /// crawl.serve(&run).await?;
    /// let export = run.export_static().await?;
    /// export.save_as(Path::new("out/site")).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Once awaited: `path_not_writable` when `path` cannot hold a folder,
    /// `file_write_failed` when storage fails, `closed` once the connection
    /// has ended, or the engine's error.
    pub fn save_as(&self, path: impl AsRef<Path>) -> SaveFile<StaticExportSaved> {
        self.connection.save_folder(
            STATIC_EXPORT_SAVE_AS.name,
            &StaticExportSaveAsParams {
                export_id: self.descriptor.export_id.clone(),
                path: None,
            },
            path.as_ref(),
            "save_as",
        )
    }
}

/// The call that builds a browsable static HTML folder Export of a crawl
/// Run's retained captures, built by
/// [`CrawlRun::export_static`](crate::CrawlRun::export_static): nothing is
/// sent until it is awaited.
#[derive(Debug)]
#[must_use = "a static export sends nothing until it is awaited"]
pub struct ExportStatic {
    connection: ClientConnection,
    params: RunExportStaticParams,
    timeout: Option<Duration>,
}

impl ExportStatic {
    /// Prepares a static HTML folder export of `run_id`.
    pub(crate) fn new(connection: ClientConnection, run_id: RunId) -> Self {
        Self {
            connection,
            params: RunExportStaticParams {
                run_id,
                path: None,
                include_assets: None,
                max_pages: None,
                max_bytes: None,
            },
            timeout: None,
        }
    }

    /// Sets a direct destination folder path for an Attached engine; omitted
    /// by default so the bundle is staged for [`StaticExport::save_as`].
    pub fn path(mut self, path: impl AsRef<Path>) -> Self {
        self.params.path = Some(path.as_ref().to_string_lossy().into_owned());
        self
    }

    /// Controls whether captured non-HTML assets are included (default `true`).
    pub fn include_assets(mut self, include_assets: bool) -> Self {
        self.params.include_assets = Some(include_assets);
        self
    }

    /// Caps the number of HTML pages included in the static folder.
    pub fn max_pages(mut self, max_pages: u64) -> Self {
        self.params.max_pages = Some(max_pages);
        self
    }

    /// Caps the total captured bytes included in the static folder.
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.params.max_bytes = Some(max_bytes);
        self
    }

    /// Bounds the wait for `run.export_static` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl IntoFuture for ExportStatic {
    type Output = Result<StaticExport, Error>;
    type IntoFuture = Reply<StaticExport>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            connection,
            params,
            timeout,
        } = self;
        Box::pin(async move {
            let mut call = connection.call::<WireStaticExport>(RUN_EXPORT_STATIC.name, &params);
            if let Some(timeout) = timeout {
                call = call.timeout(timeout);
            }
            let descriptor = call.await?;
            Ok(StaticExport::new(connection, descriptor))
        })
    }
}
