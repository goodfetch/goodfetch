//! A crawl's Dataset Export for a program that does not use async (ADRs 0081,
//! 0103, 0116 and 0119; issue 1488): the blocking twins of
//! [`crate::ExportDataset`] and [`crate::Export`].

use std::future::IntoFuture as _;
use std::path::Path;
use std::time::Duration;

use goodfetch_collie_client::Error;
use goodfetch_collie_client::blocking::{self, EventIter, SaveFile};
use goodfetch_protocol::foxhound::export::{
    EXPORT_SAVE_AS, ExportCompression, ExportFormat, ExportId, ExportSaveAsParams, ExportSaved,
};
use goodfetch_protocol::foxhound::static_export::{
    STATIC_EXPORT_SAVE_AS, StaticExportSaveAsParams, StaticExportSaved, StaticExportedFile,
    StaticMissingResource,
};

use crate::settings::Settings;

/// A completed Export of one Dataset of a crawl's Run, as [`crate::Export`],
/// whose calls block the calling thread.
#[derive(Clone, Debug)]
pub struct Export {
    inner: crate::Export,
    connection: blocking::ClientConnection,
}

impl Export {
    /// Wraps an async [`crate::Export`] with its blocking connection.
    pub(super) fn new(inner: crate::Export, connection: blocking::ClientConnection) -> Self {
        Self { inner, connection }
    }

    /// Its Export ID.
    pub fn id(&self) -> &ExportId {
        self.inner.id()
    }

    /// Its format.
    pub fn format(&self) -> ExportFormat {
        self.inner.format()
    }

    /// Its compression.
    pub fn compression(&self) -> ExportCompression {
        self.inner.compression()
    }

    /// How many Records it holds.
    pub fn records(&self) -> u64 {
        self.inner.records()
    }

    /// The number of the last Record it holds, 0 when it holds none.
    pub fn last_number(&self) -> u64 {
        self.inner.last_number()
    }

    /// Its size in bytes.
    pub fn size(&self) -> u64 {
        self.inner.size()
    }

    /// The SHA-256 of its bytes, in lowercase hexadecimal.
    pub fn sha256(&self) -> &str {
        self.inner.sha256()
    }

    /// The run epoch of the Run's state it was written from (ADR 0003).
    pub fn run_epoch(&self) -> u64 {
        self.inner.run_epoch()
    }

    /// The Dataset's fields marked with `"x-goodfetch-personal": true` in its
    /// JSON Schema, sorted (ADR 0016); empty when none are marked.
    pub fn personal_columns(&self) -> &[String] {
        self.inner.personal_columns()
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
    /// The save of this Export's file to `path`, as [`crate::Export::save_as`],
    /// which `send()` sends.
    ///
    /// # Errors
    ///
    /// Once sent, as [`crate::Export::save_as`].
    pub fn save_as(&self, path: impl AsRef<Path>) -> SaveFile<ExportSaved> {
        self.connection.save_file(
            EXPORT_SAVE_AS.name,
            &ExportSaveAsParams {
                export_id: self.inner.id().clone(),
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
    /// The Export's bytes, as [`crate::Export::stream`], as an iterator that
    /// blocks the calling thread until the next chunk.
    ///
    /// # Errors
    ///
    /// An item fails as [`crate::Export::stream`]'s does, after which the
    /// iterator ends.
    pub fn stream(&self) -> EventIter<Vec<u8>> {
        self.connection.iter(self.inner.stream())
    }
}

/// The call that writes an Export of one Dataset of a crawl's Run, as
/// [`crate::ExportDataset`], which [`ExportDataset::send`] sends.
#[derive(Debug)]
#[must_use = "an export sends nothing until `send()` is called"]
pub struct ExportDataset {
    export: crate::ExportDataset,
    connection: blocking::ClientConnection,
}

impl ExportDataset {
    /// Wraps an async [`crate::ExportDataset`] with its blocking connection.
    pub(super) fn new(
        export: crate::ExportDataset,
        connection: blocking::ClientConnection,
    ) -> Self {
        Self { export, connection }
    }

    /// Compresses the whole Export file (`none`, `gzip` or `zstd`).
    pub fn compression(mut self, compression: ExportCompression) -> Self {
        self.export = self.export.compression(compression);
        self
    }

    /// Filters by Wall Provenance (ADR 0052).
    pub fn wall(mut self, wall: bool) -> Self {
        self.export = self.export.wall(wall);
        self
    }

    /// Sets the Export's own settings (such as `export.csv.bom`).
    pub fn settings(mut self, settings: Settings) -> Self {
        self.export = self.export.settings(settings);
        self
    }

    /// Bounds the wait for `run.export` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.export = self.export.timeout(timeout);
        self
    }

    /// Sends `run.export` and blocks until the Export's file is whole.
    ///
    /// # Errors
    ///
    /// As awaiting [`crate::ExportDataset`].
    pub fn send(self) -> Result<Export, Error> {
        let connection = self.connection;
        let inner = connection.wait(self.export.into_future())?;
        Ok(Export::new(inner, connection))
    }
}

/// A completed browsable static HTML folder Export of a crawl Run's retained
/// captures, as [`crate::StaticExport`], whose calls block the calling thread.
#[derive(Clone, Debug)]
pub struct StaticExport {
    inner: crate::StaticExport,
    connection: blocking::ClientConnection,
}

impl StaticExport {
    /// Wraps an async [`crate::StaticExport`] with its blocking connection.
    pub(super) fn new(inner: crate::StaticExport, connection: blocking::ClientConnection) -> Self {
        Self { inner, connection }
    }

    /// Its Export ID.
    pub fn id(&self) -> &ExportId {
        self.inner.id()
    }

    /// The run epoch of the Run's state it was written from (ADR 0003).
    pub fn run_epoch(&self) -> u64 {
        self.inner.run_epoch()
    }

    /// Highest committed WARC sequence included in the bounded snapshot.
    pub fn snapshot_sequence(&self) -> u64 {
        self.inner.snapshot_sequence()
    }

    /// Number of committed capture files read for the snapshot.
    pub fn captured_files(&self) -> u64 {
        self.inner.captured_files()
    }

    /// Relative path to the entry HTML document inside the folder.
    pub fn entry_point(&self) -> &str {
        self.inner.entry_point()
    }

    /// Lowercase hex SHA-256 of `manifest.json`.
    pub fn manifest_sha256(&self) -> &str {
        self.inner.manifest_sha256()
    }

    /// Total bytes across all files in the static folder.
    pub fn total_bytes(&self) -> u64 {
        self.inner.total_bytes()
    }

    /// Exported pages and assets with distinct source and rewritten hashes.
    pub fn files(&self) -> &[StaticExportedFile] {
        self.inner.files()
    }

    /// Missing or stripped dependencies reported without fetching.
    pub fn missing(&self) -> &[StaticMissingResource] {
        self.inner.missing()
    }

    /// Whether an Attached engine switched `path` directly during
    /// `run.export_static`.
    pub fn written(&self) -> bool {
        self.inner.written()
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
    /// Blocking wrapper around [`crate::StaticExport::save_as`], which `send()`
    /// sends.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use goodfetch_foxhound::blocking::{Crawl, CrawlContext, Foxhound};
    /// use goodfetch_foxhound::{ConnectOptions, Seed};
    ///
    /// # fn save_static() -> Result<(), goodfetch_foxhound::Error> {
    /// let foxhound = Foxhound::connect(ConnectOptions::default())?;
    /// let mut crawl = Crawl::new();
    /// let page = crawl.label::<()>("page")?;
    /// crawl.handle(&page, |_ctx: CrawlContext<()>| Ok(()))?;
    /// let run = foxhound
    ///     .start_crawl(&crawl, [Seed::new("https://shop.test/", &page, ())])
    ///     .send()?;
    /// crawl.serve(&run)?;
    /// let export = run.export_static().send()?;
    /// export.save_as(Path::new("out/site")).send()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Once sent, as [`crate::StaticExport::save_as`].
    pub fn save_as(&self, path: impl AsRef<Path>) -> SaveFile<StaticExportSaved> {
        self.connection.save_folder(
            STATIC_EXPORT_SAVE_AS.name,
            &StaticExportSaveAsParams {
                export_id: self.inner.id().clone(),
                path: None,
            },
            path.as_ref(),
            "save_as",
        )
    }
}

/// The call that builds a browsable static HTML folder Export of a crawl
/// Run's retained captures, as [`crate::ExportStatic`], which
/// [`ExportStatic::send`] sends.
#[derive(Debug)]
#[must_use = "a static export sends nothing until `send()` is called"]
pub struct ExportStatic {
    export: crate::ExportStatic,
    connection: blocking::ClientConnection,
}

impl ExportStatic {
    /// Wraps an async [`crate::ExportStatic`] with its blocking connection.
    pub(super) fn new(export: crate::ExportStatic, connection: blocking::ClientConnection) -> Self {
        Self { export, connection }
    }

    /// Sets a direct destination folder path for an Attached engine.
    pub fn path(mut self, path: impl AsRef<Path>) -> Self {
        self.export = self.export.path(path);
        self
    }

    /// Controls whether captured non-HTML assets are included (default `true`).
    pub fn include_assets(mut self, include_assets: bool) -> Self {
        self.export = self.export.include_assets(include_assets);
        self
    }

    /// Caps the number of HTML pages included in the static folder.
    pub fn max_pages(mut self, max_pages: u64) -> Self {
        self.export = self.export.max_pages(max_pages);
        self
    }

    /// Caps the total captured bytes included in the static folder.
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.export = self.export.max_bytes(max_bytes);
        self
    }

    /// Bounds the wait for `run.export_static` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.export = self.export.timeout(timeout);
        self
    }

    /// Sends `run.export_static` and blocks until the static Export is whole.
    ///
    /// # Errors
    ///
    /// As awaiting [`crate::ExportStatic`].
    pub fn send(self) -> Result<StaticExport, Error> {
        let connection = self.connection;
        let inner = connection.wait(self.export.into_future())?;
        Ok(StaticExport::new(inner, connection))
    }
}
