//! A crawl's Run once started (ADRs 0093, 0109 and 0112): the [`CrawlRun`]
//! a crawl serves, the stream of its Crawl requests for a program that
//! answers them itself, each a [`CrawlCall`], and its Datasets' Records.

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use futures_util::Stream;
use goodfetch_collie_client::{
    Answer, BoxError, Call, ClientConnection, Error, EventStream, HandlerCall, Reply, Run,
};
use goodfetch_protocol::foxhound::error_code;
use goodfetch_protocol::foxhound::export::ExportFormat;
use goodfetch_protocol::foxhound::frontier::Enqueued;
use goodfetch_protocol::foxhound::progress::CrawlRunProgress;
use goodfetch_protocol::foxhound::report::{CrawlRunReport, RUN_REPORT_SO_FAR, RunReportSoFar};
use goodfetch_protocol::run::{RunFinishParams, RunId, RunParams, RunStopParams, StartedAs};
use serde_json::Value;

use super::export::{ExportDataset, ExportStatic};
use super::outcomes::{ReadFailedRequests, ReadOutcomes, RetryFailed};
use super::records::{Reach, ReadRecords, ReadRejectedRecords, RunReads};
use super::seeds::{AddSeed, AddSeeds};
use super::{CrawlContext, CrawlId, Dataset, Seed, delivered, params_unread, sent};
use crate::crawl_requests::{CrawlRequests, ReaderGuard};
use crate::sync::Mutex;

/// A crawl's Run, which [`Crawl::serve`](super::Crawl::serve) serves: the [`Run`] it is, and
/// the connection's Crawl requests its serve reads. Cloning it is cheap.
#[derive(Clone, Debug)]
pub struct CrawlRun {
    pub(super) run: Run,
    pub(super) connection: ClientConnection,
    pub(super) requests: Arc<CrawlRequests>,
    /// The crawl that started the Run, whose Labels its requests name.
    pub(super) crawl: CrawlId,
    pub(super) declared: Arc<[String]>,
    /// Each seed's original answer from `crawl.start`, read without a round trip.
    pub(super) seeds: Arc<[Enqueued]>,
    /// How many serving loops `Crawl::serve` runs for this crawl (ADR 0024).
    pub(super) workers: usize,
}

impl CrawlRun {
    fn reads(&self) -> RunReads {
        RunReads::new(&self.connection, self.id(), Reach::Follows)
    }

    /// The Run's ID.
    pub fn id(&self) -> &RunId {
        self.run.id()
    }

    /// Lists each seed's answer, in the order the crawl's start gave them, as
    /// the Frontier answered it when the Run began: added, with its crawl
    /// request's ID and its URL as parsed, or not added, with its reason
    /// (`duplicate`, `domain_policy`, `unsupported_scheme`, `invalid_url` or a
    /// cap's name). A relative seed is `invalid_url`, since nothing gives it a
    /// base. So a crawl that does nothing says why. Read from the Run's
    /// committed state, so it works on a Run no program holds.
    ///
    /// Read from `crawl.start`'s answer with no round trip, including after a
    /// resume (ADR 0102).
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn seeds(&self) -> &[Enqueued] {
        &self.seeds
    }

    /// Adds one seed to a running crawl, `run.addSeed`, admitted and answered
    /// as soon as the Run state accepts it (written with the next Run-state
    /// batch at the default durability, or committed before answering at
    /// `full`), and answers as an enqueue does: added, with its crawl request's
    /// ID and its URL as parsed, or not added, with its reason (`duplicate`,
    /// `unsupported_scheme`, `invalid_url` or a cap's name). A relative seed is
    /// `invalid_url`. An idle `crawl.keep_alive` crawl takes it and goes on.
    /// Through a handler's context, naming its `attempt`, it is staged with
    /// that attempt: once the attempt ended it fails with `attempt_ended`. A
    /// Run this engine does not run as a live crawl, or a crawl already ending
    /// its Run, fails with `run_not_found`.
    ///
    /// The seed carries the Label's typed Payload (`Seed::new` refuses a wrong
    /// Payload type or a Payload on a `Label<()>` at compile time, ADR 0082):
    ///
    /// ```compile_fail
    /// use goodfetch_foxhound::{Crawl, CrawlRun, Seed};
    /// use serde::{Deserialize, Serialize};
    ///
    /// #[derive(Serialize, Deserialize)]
    /// struct Shelf { number: u32 }
    ///
    /// fn wrong_payload(run: &CrawlRun, crawl: &mut Crawl<'_>) {
    ///     let shelf = crawl.label::<Shelf>("shelf").unwrap();
    ///     let _ = run.add_seed(Seed::new("https://shop.test/shelf/1", &shelf, ()));
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use goodfetch_foxhound::{Crawl, CrawlRun, Seed};
    /// use serde::{Deserialize, Serialize};
    ///
    /// #[derive(Serialize, Deserialize)]
    /// struct Shelf { number: u32 }
    ///
    /// fn payload_on_unit_label(run: &CrawlRun, crawl: &mut Crawl<'_>) {
    ///     let page = crawl.label::<()>("page").unwrap();
    ///     let _ = run.add_seed(Seed::new("https://shop.test/", &page, Shelf { number: 1 }));
    /// }
    /// ```
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn add_seed(&self, seed: Seed) -> AddSeed {
        AddSeed::new(
            self.connection.clone(),
            self.id().clone(),
            self.crawl,
            &self.declared,
            seed,
            None,
        )
    }

    /// Takes a stream of seeds for a running crawl, `run.addSeeds`, and answers
    /// each as `run.add_seed` does, in order, so a million seeds never sit in
    /// memory. The engine grants the call 256 credits with `$/credit`, one seed
    /// each; the Client sends seeds in `$/seeds {id, seeds, end?}` batches,
    /// never more than its credits, and the engine admits each batch (staged
    /// with `attempt` when named, or written with the next Run-state batch at
    /// default durability), sends its answers in one `$/enqueued {id, answers}`
    /// and grants as many credits again. Once it answered the batch marked
    /// `end`, the call answers how many seeds were added and how many were not.
    /// Cancelling it keeps the seeds already answered. A batch beyond the
    /// credits granted, or a seed that is no seed, fails the call with
    /// `invalid_params`; a Run this engine does not run as a live crawl, or a
    /// crawl already ending its Run, fails with `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn add_seeds<S>(&self, seeds: S) -> AddSeeds
    where
        S: Stream<Item = Seed> + Send + 'static,
    {
        AddSeeds::new(
            self.connection.clone(),
            self.id().clone(),
            self.crawl,
            Arc::clone(&self.declared),
            seeds,
            None,
        )
    }

    /// Answers whether the start that opened the Run's handle began the Run,
    /// `new`, resumed it, `resumed`, or found it ended, `ended` (ADR 0102).
    /// The handle answers it from that start's answer, without a message to
    /// the engine.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn started_as(&self) -> StartedAs {
        self.run.started_as()
    }

    /// The Run, with every member a Run has, such as `close`.
    pub fn run(&self) -> &Run {
        &self.run
    }

    /// Lets a Run finish and answers its Run report: a Run its program drives
    /// ends at once, `finished` and `complete`; a crawl ends once its work
    /// items are done, and a keep-alive crawl (`crawl.keep_alive`), which waits
    /// for new work while nothing is left, ends once this call lets it and its
    /// work items are done. A Run something stopped first answers its report
    /// saying `stopped`. A Run that ended `failed` fails the call with the
    /// error that failed it, and a write at its end that failed, such as its
    /// Plan file's, with that write's error. Cancelling the call, or its
    /// `timeout` passing, which fails it with `deadline_exceeded`, ends only
    /// the wait.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// As [`Run::finish`], with the report typed as a crawl's (ADRs 0102 and
    /// 0120): its request totals, its Records per Dataset and its
    /// Completeness, each reason naming the setting that capped it and the
    /// count it refused.
    ///
    /// # Errors
    ///
    /// Once sent, as [`Run::finish`]: a Run that ended `failed` fails with
    /// the error that failed it, and the call's timeout passing fails it
    /// with `deadline_exceeded`, ending only the wait.
    pub fn finish(&self) -> Call<Answer<CrawlRunReport>, RunFinishParams> {
        self.run.finish().typed()
    }

    /// Stops a Run at its next safe point with a Checkpoint, `stopped` and
    /// `incomplete` as an abort by its program, resumable by its Run ID, and
    /// answers its Run report; an ended Run's report is answered as it is. By
    /// default, waiting for the safe point is bounded by `timeout.close` and
    /// the safe point then waits up to `timeout.close` for any running Effect
    /// bodies to settle; an explicit `timeout` bounds the whole wait (or
    /// `null` for no bound). Past the bound, the call fails with
    /// `deadline_exceeded` and the Run still stops. A Run that ended `failed`
    /// fails the call as `run.finish` does.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// As [`Run::stop`], with the report typed as a crawl's.
    ///
    /// # Errors
    ///
    /// Once sent, as [`Run::stop`].
    pub fn stop(&self) -> Call<Answer<CrawlRunReport>, RunStopParams> {
        let run = self.clone();
        self.run
            .stop()
            .typed()
            .while_waiting(move || run.drain_unserved_on_stop())
    }

    /// Drains unserved Crawl requests for this Run while `run.stop` awaits its
    /// reply; shared with [`crate::blocking::CrawlRun::stop`].
    pub(crate) fn drain_unserved_on_stop(self) -> impl Future<Output = ()> + Send + 'static {
        let requests = Arc::clone(&self.requests);
        let run_id = self.id().clone();
        async move { requests.drain_while_unserved(&run_id).await }
    }

    /// Reads a Run's report: at once for a Run that ended, and at its end for a
    /// live one, which the read never ends. A Run another engine works is read
    /// through that engine, and one no engine works from its committed state,
    /// never taking its writer lock. A Run that has no live writer and has not
    /// ended fails with `run_interrupted`, whose `fix` names a start with its
    /// Run ID, and a Run ID the Run index does not list with `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// As [`Run::report`], with the report typed as a crawl's.
    ///
    /// # Errors
    ///
    /// Once sent, as [`Run::report`].
    pub fn report(&self) -> Call<Answer<CrawlRunReport>, RunParams> {
        self.run.report().typed()
    }

    /// Reads a Continuous crawl's report while it runs: its Lifecycle, Usage,
    /// Learned rules, Sinks, warnings and Freshness, built from the same parts
    /// as the Run report, with no Verdict and no Completeness. A Run another
    /// engine works is read through that engine, and one no engine works from
    /// its committed state, never taking its writer lock. On a Run that is not
    /// a Continuous crawl, fails with `run_not_continuous`; on a Run ID the Run
    /// index does not list, fails with `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// Once sent, fails with `run_not_continuous` on any Run that is not a
    /// Continuous crawl, or `run_not_found` if the Run does not exist.
    pub fn report_so_far(&self) -> Call<Answer<RunReportSoFar>> {
        self.connection.call(
            RUN_REPORT_SO_FAR.name,
            &RunParams {
                run_id: self.id().clone(),
            },
        )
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
    ///
    /// Follows it as [`Run::progress`] does, each value typed as a crawl's:
    /// its request counts, and whether a keep-alive crawl waits idle.
    ///
    /// # Errors
    ///
    /// An item fails as [`Run::progress`]'s do, and with `internal` when a
    /// value does not read as a crawl's progress.
    pub fn progress(&self) -> EventStream<Answer<CrawlRunProgress>> {
        self.run.progress().typed()
    }

    /// The Run's Crawl requests, for a program that answers them itself
    /// (ADRs 0093 and 0112): the stream beneath [`Crawl::serve`](super::Crawl::serve), for a
    /// crawl that attaches no handler, such as one whose state cannot be
    /// `Send`. Each item is a [`CrawlCall`], answered with
    /// [`CrawlCall::finish`]; the stream ends once the Run ends, as the
    /// serve returns then, or once the connection has ended, and the Run's
    /// `report` then reads how it ended. A request whose params do not
    /// read is answered with that error, which is the stream's item in its
    /// place.
    ///
    /// ```no_run
    /// use goodfetch_foxhound::{ConnectOptions, Crawl, Foxhound, Seed};
    ///
    /// # async fn crawl() -> Result<(), goodfetch_foxhound::Error> {
    /// let foxhound = Foxhound::connect(ConnectOptions::default()).await?;
    /// let mut crawl = Crawl::new();
    /// let page = crawl.label::<()>("page")?;
    /// let run = foxhound
    ///     .start_crawl(&crawl, [Seed::new("https://shop.test/", &page, ())])
    ///     .await?;
    /// let mut calls = run.crawl_requests();
    /// while let Some(call) = calls.next().await {
    ///     let call = call?;
    ///     let answered = if call.context().url().ends_with(".pdf") {
    ///         Err(call.context().skip("no PDF"))
    ///     } else {
    ///         Ok(())
    ///     };
    ///     call.finish(answered)?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Cancel safety
    ///
    /// Dropping the stream gives back each request of the Run the
    /// connection kept aside for it, as dropping a serve does; a
    /// [`CrawlCall`] it handed out is given back when it is dropped
    /// unanswered.
    pub fn crawl_requests(&self) -> EventStream<CrawlCall> {
        EventStream::from_items(Reading {
            next: None,
            ended: Some(Mutex::new(self.ended())),
            reader: Some(self.requests.enter(self.id())),
            connection: self.connection.clone(),
            run: self.run.clone(),
            crawl: self.crawl,
            declared: Arc::clone(&self.declared),
        })
    }

    /// Streams committed Records of a Dataset in number order from the start or
    /// after `after` via `$/record` paced by `$/credit`. Follows a live Run
    /// unless bounded by `through`, supports `wall` and `fresh` reads, never
    /// slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// Each Record is a [`DatasetRecord`](crate::DatasetRecord) whose value is the Dataset's own
    /// type `I`, which `I`'s `Deserialize` parses from the Record's JSON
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
        self.reads().records(dataset)
    }

    /// Reads the committed Records of `dataset` numbered past `after`
    /// (`run.records`, ADR 0103), shorthand for `self.records(dataset).after(after)`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// ```no_run
    /// # use goodfetch_foxhound::{CrawlRun, Dataset, Error};
    /// # async fn example(run: &CrawlRun, books: &Dataset<String>) -> Result<(), Error> {
    /// let mut more = run.records_after(books, 100);
    /// let next = more.next().await.transpose()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The stream has the same errors as [`Self::records`].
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
    /// Each entry is a [`RejectedRecord`](crate::RejectedRecord); the stream reads the table page
    /// after page and ends with the page that says it ended (ADR 0104).
    /// [`ReadRejectedRecords::after`] sets `after`; a handler reads through
    /// [`AttemptRun::rejected_records`](crate::AttemptRun::rejected_records),
    /// which sets `through`.
    ///
    /// ```no_run
    /// # use goodfetch_foxhound::{CrawlRun, Dataset, Error};
    /// # async fn example(run: &CrawlRun, books: &Dataset<String>) -> Result<(), Error> {
    /// let mut rejected = run.rejected_records(books);
    /// if let Some(row) = rejected.next().await.transpose()? {
    ///     println!("{}", row.request_id);
    /// }
    /// # Ok(())
    /// # }
    /// ```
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
        self.reads().rejected_records(dataset)
    }

    /// Reads `dataset`'s rejection table past entry `after`
    /// (`run.rejected_records`, ADRs 0103 and 0104), shorthand for
    /// `self.rejected_records(dataset).after(after)`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// ```no_run
    /// # use goodfetch_foxhound::{CrawlRun, Dataset, Error};
    /// # async fn example(run: &CrawlRun, books: &Dataset<String>) -> Result<(), Error> {
    /// let mut more = run.rejected_records_after(books, 5);
    /// let next_rejection = more.next().await.transpose()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The stream has the same errors as [`Self::rejected_records`].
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
    /// ```no_run
    /// # use goodfetch_foxhound::{CrawlRun, Dataset, Error};
    /// # async fn example(run: &CrawlRun, books: &Dataset<String>) -> Result<(), Error> {
    /// use goodfetch_foxhound::ExportFormat;
    ///
    /// let export = run.export(books, ExportFormat::Jsonl).await?;
    /// export.save_as(std::path::Path::new("books.jsonl")).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Once awaited: `dataset_unknown`, `setting_invalid`,
    /// `sheet_capacity_exceeded`, `file_write_failed`,
    /// `export_selection_changed`, `csv_header_collision`, `closed`, or the
    /// engine's error.
    pub fn export<I>(&self, dataset: &Dataset<I>, format: ExportFormat) -> ExportDataset {
        self.reads().export(dataset, format)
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
    /// ```no_run
    /// use std::path::Path;
    /// use goodfetch_foxhound::{ConnectOptions, Crawl, Foxhound, Seed};
    ///
    /// # async fn export_site() -> Result<(), goodfetch_foxhound::Error> {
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
    /// Once awaited: `recording_invalid` when the Run has no retained
    /// captures, `path_not_writable`, `file_write_failed`, `closed`, or the
    /// engine's error.
    pub fn export_static(&self) -> ExportStatic {
        self.reads().export_static()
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
    /// ```no_run
    /// # use goodfetch_foxhound::{CrawlRun, Error};
    /// # async fn example(run: &CrawlRun) -> Result<(), Error> {
    /// let mut changes = run.outcomes().after_now();
    /// let next = changes.next().await.transpose()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The read can fail with `run_not_found` or `run_busy` when the Run
    /// cannot be opened, or `closed` when the connection has ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the stream cancels the page being read and leaves the Run as
    /// it is.
    pub fn outcomes(&self) -> ReadOutcomes {
        self.reads().outcomes()
    }

    /// Reads from a crawl's committed state the requests whose latest outcome
    /// is `failed`, and with `blocked` also `blocked`, each with that outcome:
    /// exactly those `run.retry_failed` re-admits with the same option. A skip
    /// is a decision and is never listed.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// ```no_run
    /// # use goodfetch_foxhound::{CrawlRun, Error};
    /// # async fn example(run: &CrawlRun) -> Result<(), Error> {
    /// let failed = run.failed_requests().await?;
    /// for outcome in failed {
    ///     println!("{}", outcome.request.id);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The read can fail with `run_not_found` or `run_busy` when the Run
    /// cannot be opened, or `closed` when the connection has ended.
    pub fn failed_requests(&self) -> ReadFailedRequests {
        self.reads().failed_requests()
    }

    /// Re-admits every crawl request whose latest outcome is `failed` (and
    /// `blocked` when `blocked: true`) in the same Run, preserving ID, Label,
    /// Payload, and depth with fresh retries; skips are never re-admitted.
    /// Reopens an ended Run under `settings`. Fails with `run_interrupted` or
    /// `label_unknown`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn retry_failed(&self) -> RetryFailed {
        RetryFailed::new(self.connection.clone(), self.id().clone())
    }

    /// The Run's report, which the engine answers once the Run ends. Goes
    /// through `self.run.report()` so the Run's handle notes that it ended
    /// and does not warn on drop after a finished `serve()`.
    pub(super) fn ended(&self) -> Reply<Answer<CrawlRunReport>> {
        self.run.report().typed().no_timeout().into_future()
    }
}

/// The next Crawl request of a Run, or `None` once the connection ended.
type NextRequest = Pin<Box<dyn Future<Output = Option<HandlerCall>> + Send + Sync>>;

/// The stream of a Run's Crawl requests, which ends with the Run.
struct Reading {
    /// The read of the Run's next request, once one was asked for: dropped
    /// before `reader`, so no request it read stays kept for the Run.
    next: Option<NextRequest>,
    /// The Run's report, whose answer ends the stream, or `None` once the
    /// stream ended. The lock only makes the stream `Sync`: the report is
    /// polled through `get_mut`, never locked.
    ended: Option<Mutex<Reply<Answer<CrawlRunReport>>>>,
    /// Active reader guard, released when the stream reaches EOF or drops so
    /// an exhausted stream kept in scope does not hold `readers[run_id] > 0`.
    reader: Option<ReaderGuard>,
    connection: ClientConnection,
    run: Run,
    crawl: CrawlId,
    declared: Arc<[String]>,
}

impl Stream for Reading {
    type Item = Result<CrawlCall, Error>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let reading = self.get_mut();
        let Some(ended) = reading.ended.as_mut() else {
            return Poll::Ready(None);
        };
        let report = ended.get_mut();
        if report.as_mut().poll(context).is_ready() {
            reading.next = None;
            reading.ended = None;
            reading.reader = None;
            return Poll::Ready(None);
        }
        let Some(reader) = reading.reader.as_ref() else {
            return Poll::Ready(None);
        };
        let next = reading.next.get_or_insert_with(|| {
            let requests = Arc::clone(reader.requests());
            let run_id = reader.run_id().clone();
            Box::pin(async move { requests.next(&run_id).await })
        });
        let call = ready!(next.as_mut().poll(context));
        reading.next = None;
        let Some(call) = call else {
            reading.ended = None;
            reading.reader = None;
            return Poll::Ready(None);
        };
        Poll::Ready(Some(reading.call_of(call)))
    }
}

impl Reading {
    /// The [`CrawlCall`] of `call`, or the refusal of params that do not
    /// read, which answers it.
    fn call_of(&self, call: HandlerCall) -> Result<CrawlCall, Error> {
        match delivered(
            &call,
            &self.connection,
            &self.run,
            self.crawl,
            &self.declared,
        ) {
            Ok(delivered) => Ok(CrawlCall {
                call,
                context: delivered.into_json_context(),
            }),
            Err(error) => {
                sent(call.fail(Box::new(params_unread(&error)), error_code::HANDLER_FAILED));
                Err(params_unread(&error))
            }
        }
    }
}

/// One Crawl request of a Run that the program answers itself, read from
/// [`CrawlRun::crawl_requests`] (ADRs 0093 and 0109): its attempt's
/// context, whose Payload is the request's JSON, and the answer
/// [`CrawlCall::finish`] gives. Dropped unanswered, it is given back to
/// the engine: the request returns to pending without counting an
/// attempt, and the Run delivers it again.
#[derive(Debug)]
pub struct CrawlCall {
    call: HandlerCall,
    context: CrawlContext<Value>,
}

impl CrawlCall {
    /// The attempt's context, as a handler is given it, with the request's
    /// Payload as JSON.
    pub fn context(&self) -> &CrawlContext<Value> {
        &self.context
    }

    /// Answers the attempt with `result`, as a handler's return does: `Ok`
    /// commits what the attempt pushed; an `Err` fails it with
    /// `handler_failed`, a Goodfetch [`Error`] keeping its own code; a
    /// [`CrawlContext::skip`] or [`CrawlContext::retry`] called on the
    /// context ends it as it asked, whatever `result` is (ADR 0109).
    ///
    /// # Errors
    ///
    /// `closed` once the connection has ended.
    pub fn finish(self, result: Result<(), BoxError>) -> Result<(), Error> {
        self.context.answer(self.call, result)
    }
}
