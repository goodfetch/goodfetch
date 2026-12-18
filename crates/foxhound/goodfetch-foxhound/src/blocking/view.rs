//! Blocking twin of [`crate::CrawlRunView`] (ADRs 0081, 0102 and 0103;
//! issue 1489): opened by [`super::Foxhound::open_crawl_run`] with no round
//! trip and no writer lock.

use std::path::Path;

use goodfetch_collie_client::Answer;
use goodfetch_collie_client::blocking::{
    self, Call, EventIter, KeyValueStoreView, RunTrace, RunView, SaveFile,
};
use goodfetch_protocol::foxhound::export::ExportFormat;
use goodfetch_protocol::foxhound::progress::CrawlRunProgress;
use goodfetch_protocol::foxhound::report::CrawlRunReport;
use goodfetch_protocol::run::{RecordingSaved, RunId, RunParams};

use super::crawl::{ReadRecords, ReadRejectedRecords};
use super::export::{ExportDataset, ExportStatic};
use super::outcomes::{ReadFailedRequests, ReadOutcomes};
use crate::Dataset;

/// A read-only view of a crawl's Run for a program that does not use async,
/// as [`crate::CrawlRunView`]. Cloning it is cheap.
#[derive(Clone, Debug)]
#[must_use = "a view is the Run's ID; closing it frees only the view"]
pub struct CrawlRunView {
    inner: crate::CrawlRunView,
    view: RunView,
    connection: blocking::ClientConnection,
}

impl CrawlRunView {
    pub(super) fn new(
        inner: crate::CrawlRunView,
        view: RunView,
        connection: blocking::ClientConnection,
    ) -> Self {
        Self {
            inner,
            view,
            connection,
        }
    }

    /// The Run's ID, which names it for good. Read without a round trip.
    pub fn id(&self) -> &RunId {
        self.inner.id()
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
    pub fn progress(&self) -> EventIter<Answer<CrawlRunProgress>> {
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

    // Blocking `CrawlRunView` façade intentionally mirrors async `crate::CrawlRunView`
    // (`crawl/view.rs`, ADRs 0095, 0099, 0102, and 0103).
    // jscpd:ignore-start
    /// Read-only view of the Run's Key-value store, as
    /// [`crate::CrawlRunView::key_value_store`].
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

    /// Streams committed Records of a Dataset in number order from the start or
    /// after `after` via `$/record` paced by `$/credit`. Follows a live Run
    /// unless bounded by `through`, supports `wall` and `fresh` reads, never
    /// slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn records<I>(&self, dataset: &Dataset<I>) -> ReadRecords<I> {
        ReadRecords::new(self.inner.records(dataset), self.connection.clone())
    }
    // jscpd:ignore-end

    /// Reads the committed Records of `dataset` numbered past `after`, as
    /// [`crate::CrawlRunView::records_after`].
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn records_after<I>(&self, dataset: &Dataset<I>, after: u64) -> ReadRecords<I> {
        ReadRecords::new(
            self.inner.records_after(dataset, after),
            self.connection.clone(),
        )
    }

    /// Reads a crawl Dataset's rejected Records in commit order from the start
    /// or after `after`, with rejection reason, paths, Hook, and request
    /// metadata. Follows a live Run unless bounded by `through`, never slows
    /// the Run, and fails with `dataset_unknown`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn rejected_records<I>(&self, dataset: &Dataset<I>) -> ReadRejectedRecords {
        ReadRejectedRecords::new(
            self.inner.rejected_records(dataset),
            self.connection.clone(),
        )
    }

    /// Reads `dataset`'s rejection table past entry `after`, as
    /// [`crate::CrawlRunView::rejected_records_after`].
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn rejected_records_after<I>(
        &self,
        dataset: &Dataset<I>,
        after: u64,
    ) -> ReadRejectedRecords {
        ReadRejectedRecords::new(
            self.inner.rejected_records_after(dataset, after),
            self.connection.clone(),
        )
    }

    /// Writes a Dataset Export of committed Records in number order to the
    /// Run's folder (`export.save_as` / `export.stream` read it). Supports
    /// table, JSON/XML/feed, and typed formats, `gzip`/`zstd` compression, and
    /// `wall` filtering. Fails with `dataset_unknown`, `setting_invalid`,
    /// `file_write_failed`, `sheet_capacity_exceeded`,
    /// `export_selection_changed`, or `csv_header_collision`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn export<I>(&self, dataset: &Dataset<I>, format: ExportFormat) -> ExportDataset {
        ExportDataset::new(self.inner.export(dataset, format), self.connection.clone())
    }

    /// Export a crawl Run's captures to a sanitized offline static HTML folder
    /// with hashes and missing report.
    ///
    /// Blocking wrapper around [`crate::CrawlRunView::export_static`].
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use goodfetch_foxhound::blocking::Foxhound;
    /// use goodfetch_foxhound::{ConnectOptions, RunId};
    ///
    /// # fn export_from_view(run_id: &RunId) -> Result<(), goodfetch_foxhound::Error> {
    /// let foxhound = Foxhound::connect(ConnectOptions::default())?;
    /// let view = foxhound.open_crawl_run(run_id)?;
    /// let export = view.export_static().send()?;
    /// export.save_as(Path::new("out/site")).send()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Once sent, as [`crate::CrawlRunView::export_static`].
    pub fn export_static(&self) -> ExportStatic {
        ExportStatic::new(self.inner.export_static(), self.connection.clone())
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
    pub fn outcomes(&self) -> ReadOutcomes {
        ReadOutcomes::new(self.inner.outcomes(), self.connection.clone())
    }

    /// Reads from a crawl's committed state the requests whose latest outcome
    /// is `failed`, and with `blocked` also `blocked`, each with that outcome:
    /// exactly those `run.retry_failed` re-admits with the same option. A skip
    /// is a decision and is never listed.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn failed_requests(&self) -> ReadFailedRequests {
        ReadFailedRequests::new(self.inner.failed_requests(), self.connection.clone())
    }

    /// Closes the view. Frees only the view: the Run goes on.
    pub fn close(self) {
        self.view.close();
    }
}

/// C-SEND-SYNC: a blocking crawl view moves between threads and is shared
/// between them (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<CrawlRunView>();
};
