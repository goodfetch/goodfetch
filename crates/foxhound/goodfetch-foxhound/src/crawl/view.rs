//! A read-only view of a crawl's Run another program started (ADRs 0102 and
//! 0103; issue 1489): opened by [`crate::Foxhound::open_crawl_run`] with no
//! round trip and no writer lock. Reads its progress, report, trace,
//! Key-value store, outcomes, failed requests, Records, rejected Records and
//! Exports, typed by the program's own [`Dataset`] handles. Closing it frees
//! only the view: the Run goes on.

use std::path::Path;

use goodfetch_collie_client::{
    Answer, Call, ClientConnection, Error, EventStream, KeyValueStoreView, RunTrace, RunView,
    SaveFile,
};
use goodfetch_protocol::foxhound::export::ExportFormat;
use goodfetch_protocol::foxhound::progress::CrawlRunProgress;
use goodfetch_protocol::foxhound::report::CrawlRunReport;
use goodfetch_protocol::run::{RecordingSaved, RunId, RunParams};

use super::export::{ExportDataset, ExportStatic};
use super::outcomes::{ReadFailedRequests, ReadOutcomes};
use super::records::{Reach, ReadRecords, ReadRejectedRecords};
use super::{CrawlRun, Dataset};

/// A read-only view of a crawl's Run named by its Run ID, opened by
/// [`crate::Foxhound::open_crawl_run`] with no round trip (ADRs 0102 and
/// 0103). It takes no writer lock and never resumes the Run; closing it frees
/// only the view.
///
/// On a Run with no live writer, its sequences (`progress`, `outcomes`,
/// `records`, `rejected_records`) end after what is committed, and `report()`
/// fails with `run_interrupted` whose `fix` names a start with the Run's ID.
///
/// Export the Run's captures to a static site with [`Self::export_static`].
///
/// ```no_run
/// use std::path::Path;
/// use goodfetch_foxhound::{ConnectOptions, Foxhound, RunId};
///
/// # async fn export_from_view(run_id: &RunId) -> Result<(), goodfetch_foxhound::Error> {
/// let foxhound = Foxhound::connect(ConnectOptions::default()).await?;
/// let view = foxhound.open_crawl_run(run_id)?;
/// let export = view.export_static().await?;
/// export.save_as(Path::new("out/site")).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
#[must_use = "a view is the Run's ID; closing it frees only the view"]
pub struct CrawlRunView {
    view: RunView,
    connection: ClientConnection,
}

impl CrawlRunView {
    /// Opens a crawl view over `view` and `connection`.
    pub(crate) fn new(view: RunView, connection: ClientConnection) -> Self {
        Self { view, connection }
    }

    /// The Run's ID, which names it for good. Read without a round trip.
    pub fn id(&self) -> &RunId {
        self.view.id()
    }

    /// Reads a Run's progress: what it does and why it waits. Without `after`,
    /// it answers at once; given `after`, the position of the value the reader
    /// last read, it waits for a change and answers the latest value, so values
    /// in between are coalesced. The value whose `last` is true ends the
    /// sequence: the Run ended, and its `lifecycle` and `stop_reason` say how,
    /// or no engine works it (`writer: none`) until a start with its Run ID
    /// resumes it. A Run another engine works is read through that engine, the
    /// owner the Run index names, and one no engine works from its committed
    /// state; a read never takes the Run's writer lock. A Run ID the Run index
    /// does not list fails with `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn progress(&self) -> EventStream<Answer<CrawlRunProgress>> {
        self.view.progress().typed()
    }

    /// Reads a Run's report: at once for a Run that ended, and at its end for a
    /// live one, which the read never ends. A Run another engine works is read
    /// through that engine, and one no engine works from its committed state,
    /// never taking its writer lock. A Run that has no live writer and has not
    /// ended fails with `run_interrupted`, whose `fix` names a start with its
    /// Run ID, and a Run ID the Run index does not list with `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn report(&self) -> Call<Answer<CrawlRunReport>, RunParams> {
        self.view.report().typed()
    }

    /// Reads a Run's trace copy as recorded so far, or null when the Run keeps
    /// no trace (ADRs 0102 and 0116). Returns only once the copy is whole,
    /// with its size and SHA-256 digest; a write the engine cannot make fails
    /// with `file_write_failed`, side `engine`, and leaves no unfinished file.
    /// Takes no writer lock, so a view reads a Run no program holds without
    /// resuming it. A Run ID the Run index does not list fails with
    /// `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn trace(&self) -> Call<Option<RunTrace>, RunParams> {
        self.view.trace()
    }

    /// Read-only view of the Run's Key-value store (ADRs 0102 and 0103):
    /// `get`, `get_with`, `get_bytes` and `keys`, taking no writer lock.
    #[must_use]
    pub fn key_value_store(&self) -> KeyValueStoreView {
        self.view.key_value_store()
    }

    /// Saves a Run's recorded Response recording as a WARC 1.1 file, whole or
    /// not at all (ADRs 0105 and 0116). An Attached engine given the program's
    /// path writes it through a hidden temporary file beside it, synced and
    /// renamed over it, creating missing folders and replacing a file there;
    /// any other engine writes nothing on its own machine and sends the file
    /// in `$/chunk` notifications of at most 64 KiB, one per credit granted
    /// with `$/credit`, for the SDK to write. A Run that recorded no responses
    /// raises `recording_invalid`. Before replacement, a path that cannot be
    /// written raises `path_not_writable` and full or failing storage
    /// `file_write_failed`, leaving the path as it was; if folder
    /// synchronization fails after replacement, raises `file_write_failed`
    /// with `replaced: true` and `durability: "uncertain"`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn save_recording(&self, path: impl AsRef<Path>) -> SaveFile<RecordingSaved> {
        self.view.save_recording(path)
    }

    /// Closes the view. Frees only the view: the Run goes on.
    pub fn close(self) {
        self.view.close();
    }
}

// Both Run handles expose these reads as inherent methods (ADRs 0102–0104).
macro_rules! impl_crawl_reads {
    ($handle:ty) => {
        impl $handle {
            /// Streams committed Records of a Dataset in number order from the start or
            /// after `after` via `$/record` paced by `$/credit`. Follows a live Run
            /// unless bounded by `through`, supports `wall` and `fresh` reads, never
            /// slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// Each [`DatasetRecord`](crate::DatasetRecord) holds a value of the Dataset's
            /// type `I`. Its `Deserialize` implementation parses the Record's JSON
            /// (ADR 0103). A field `I` does not declare is kept as `I` keeps it: a
            /// `#[serde(flatten)]` map holds each one, and a Dataset of
            /// [`serde_json::Value`] of the same name, from any [`Crawl`](super::Crawl),
            /// reads each Record's JSON whole. A Record `I` refuses ends the stream
            /// with `record_invalid`, whose details name the Dataset and the
            /// Record's number, with one issue at the root that carries serde's
            /// message; [`ReadRecords::after`] resumes past it.
            ///
            /// ```no_run
            /// use goodfetch_foxhound::{ConnectOptions, Crawl, Foxhound, Seed};
            ///
            /// # async fn crawl() -> Result<(), goodfetch_foxhound::Error> {
            /// let foxhound = Foxhound::connect(ConnectOptions::default()).await?;
            /// let mut crawl = Crawl::new();
            /// let page = crawl.label::<()>("page")?;
            /// let titles = crawl.dataset::<String>("titles")?;
            /// crawl.handle(&page, |_ctx| async { Ok(()) })?;
            /// let run = foxhound
            ///     .start_crawl(&crawl, [Seed::new("https://shop.test/", &page, ())])
            ///     .await?;
            /// crawl.serve(&run).await?;
            /// let mut records = run.records(&titles);
            /// while let Some(record) = records.next().await {
            ///     let record = record?;
            ///     println!("{}: {}", record.number, record.value);
            /// }
            /// # Ok(())
            /// # }
            /// ```
            ///
            /// # Errors
            ///
            /// An item is `dataset_unknown` for a Dataset the crawl does not
            /// declare, `record_invalid` for a Record `I` refuses, `closed` once
            /// the connection has ended, and the engine's error when the read
            /// fails, after which the stream ends.
            ///
            /// # Cancel safety
            ///
            /// Dropping the stream cancels the read, and leaves the Run as it is.
            pub fn records<I>(&self, dataset: &Dataset<I>) -> ReadRecords<I> {
                ReadRecords::new(
                    self.connection.clone(),
                    self.id().clone(),
                    &dataset.name,
                    Reach::Follows,
                )
            }

            /// Reads the committed Records of `dataset` numbered past `after`
            /// (`run.records`, ADR 0103), shorthand for `self.records(dataset).after(after)`.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            pub fn records_after<I>(&self, dataset: &Dataset<I>, after: u64) -> ReadRecords<I> {
                self.records(dataset).after(after)
            }

            /// Reads a crawl Dataset's rejected Records in commit order from the start
            /// or after `after`, with rejection reason, paths, Hook, and request
            /// metadata. Follows a live Run unless bounded by `through`, never slows
            /// the Run, and fails with `dataset_unknown`.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// The stream reads [`RejectedRecord`](crate::RejectedRecord) entries one page
            /// at a time through the page marked as the end (ADR 0104).
            /// [`ReadRejectedRecords::after`] sets `after`. A handler reads through
            /// [`AttemptRun::rejected_records`](crate::AttemptRun::rejected_records),
            /// which sets `through`.
            ///
            /// # Errors
            ///
            /// An item is `dataset_unknown` for a Dataset the crawl does not
            /// declare, `closed` once the connection has ended, and the engine's
            /// error when a page's read fails, after which the stream ends.
            ///
            /// # Cancel safety
            ///
            /// Dropping the stream cancels the page being read, and leaves the Run
            /// as it is.
            pub fn rejected_records<I>(&self, dataset: &Dataset<I>) -> ReadRejectedRecords {
                ReadRejectedRecords::new(
                    self.connection.clone(),
                    self.id().clone(),
                    &dataset.name,
                    Reach::Follows,
                )
            }

            /// Reads `dataset`'s rejection table past entry `after`
            /// (`run.rejected_records`, ADRs 0103 and 0104), shorthand for
            /// `self.rejected_records(dataset).after(after)`.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            pub fn rejected_records_after<I>(
                &self,
                dataset: &Dataset<I>,
                after: u64,
            ) -> ReadRejectedRecords {
                self.rejected_records(dataset).after(after)
            }

            /// Writes a Dataset Export of committed Records in number order to the
            /// Run's folder (`export.save_as` / `export.stream` read it). Supports
            /// table, JSON/XML/feed, and typed formats, `gzip`/`zstd` compression, and
            /// `wall` filtering. Fails with `dataset_unknown`, `setting_invalid`,
            /// `file_write_failed`, `sheet_capacity_exceeded`,
            /// `export_selection_changed`, or `csv_header_collision`.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// Returns an [`ExportDataset`] builder that resolves to an
            /// [`Export`](crate::Export) only once the engine's file is whole
            /// (ADRs 0103 and 0116).
            ///
            /// # Errors
            ///
            /// Once awaited: `dataset_unknown`, `setting_invalid`,
            /// `sheet_capacity_exceeded`, `file_write_failed`,
            /// `export_selection_changed`, `csv_header_collision`, `closed`, or the
            /// engine's error.
            pub fn export<I>(&self, dataset: &Dataset<I>, format: ExportFormat) -> ExportDataset {
                ExportDataset::new(
                    self.connection.clone(),
                    self.id().clone(),
                    &dataset.name,
                    format,
                )
            }

            /// Export a crawl Run's captures to a sanitized offline static HTML folder
            /// with hashes and missing report.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// Returns an [`ExportStatic`] builder that resolves to a
            /// [`StaticExport`](crate::StaticExport) once the staged folder bundle is
            /// whole.
            ///
            /// # Errors
            ///
            /// Once awaited: `recording_invalid` when the Run has no retained
            /// captures, `path_not_writable`, `file_write_failed`, `closed`, or the
            /// engine's error.
            pub fn export_static(&self) -> ExportStatic {
                ExportStatic::new(self.connection.clone(), self.id().clone())
            }

            /// A log of endings, not current state: a re-admitted request's new
            /// outcome supersedes the old by `request.id` (ADRs 0102 and 0117).
            ///
            /// Reads a crawl's outcomes from its committed state, in commit order:
            /// from the first, after a position, or with `after: "now"` from the next
            /// commit. Its filters, `kinds`, `labels` and `codes` (an Error code any
            /// of the request's failed attempts failed with), run in the engine.
            /// While the Run is live and nothing new matches, it waits for the next
            /// commit; a page says `ended` once the Run has ended, or has no live
            /// writer, and nothing more matches. A reader never slows the Run. A
            /// request `run.retry_failed` re-admits ends again, and its later outcome
            /// supersedes the earlier one by `request.id`.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// # Cancel safety
            ///
            /// Dropping the stream cancels the page being read and leaves the Run as
            /// it is.
            pub fn outcomes(&self) -> ReadOutcomes {
                ReadOutcomes::new(self.connection.clone(), self.id().clone())
            }

            /// Reads from a crawl's committed state the requests whose latest outcome
            /// is `failed`, and with `blocked` also `blocked`, each with that outcome:
            /// exactly those `run.retry_failed` re-admits with the same option. A skip
            /// is a decision and is never listed.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            pub fn failed_requests(&self) -> ReadFailedRequests {
                ReadFailedRequests::new(self.connection.clone(), self.id().clone())
            }
        }
    };
}

impl_crawl_reads!(CrawlRun);
impl_crawl_reads!(CrawlRunView);

impl crate::Foxhound {
    /// Opens a read-only view of the crawl Run `run_id` names, one another
    /// program started, with no round trip (ADRs 0102 and 0103). The view
    /// takes no writer lock and never resumes the Run; closing it frees only
    /// the view.
    ///
    /// # Errors
    ///
    /// `closed` once the connection is closed, and `connection_forked` in
    /// another process than the one that opened it.
    pub fn open_crawl_run(&self, run_id: &RunId) -> Result<CrawlRunView, Error> {
        let connection: &ClientConnection = self.as_ref();
        let view = connection.open_run(run_id)?;
        Ok(CrawlRunView::new(view, connection.clone()))
    }
}

/// C-SEND-SYNC: a crawl view moves between threads, is shared between them
/// and outlives the borrow that made it (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<CrawlRunView>();
};
