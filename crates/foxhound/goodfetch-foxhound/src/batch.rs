//! Indexed batch execution and delivery-cursor resume (`batch.start`,
//! `batch.append`, `batch.deliver`, `batch.snapshot`, `batch.retry`; ADR 0103,
//! spec #4753, #4819, #4820).
//!
//! [`StartBatch`] opens a [`BatchRun`] with an immutable [`InputPosition`] per
//! accepted input. [`BatchRun`] and the read-only [`BatchView`] read committed
//! outcomes in delivery order via [`ReadBatchDeliveries`] (`batch.deliver`) and
//! pinned position-ordered views via [`ReadBatchSnapshot`] (`batch.snapshot`).

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_collie_client::settings::{RunTimeout, wire_timeout};
use goodfetch_collie_client::{
    Answer, Call, ClientConnection, Error, EventStream, Limits, Reply, Run, RunView,
};
use goodfetch_protocol::catalog::{Product, SettingScope};
use goodfetch_protocol::foxhound::batch::{
    BATCH_APPEND, BATCH_DELIVER, BATCH_RETRY, BATCH_SNAPSHOT, BATCH_START, BatchAppendParams,
    BatchAppended, BatchDeliverParams, BatchDeliveriesPage, BatchInput, BatchInputReceipt,
    BatchRetried, BatchRetryParams, BatchSnapshotPage, BatchSnapshotParams, BatchStartParams,
    BatchStarted, DeliveryCursor, InputPosition,
};
use goodfetch_protocol::foxhound::crawl::CrawlExtraction;
use goodfetch_protocol::foxhound::progress::CrawlRunProgress;
use goodfetch_protocol::foxhound::report::CrawlRunReport;
use goodfetch_protocol::run::{
    Lifecycle, Recording, RunFinishParams, RunId, RunParams, RunStarted, RunStopParams, StartedAs,
    Tags,
};
use serde_json::Map;

use crate::settings::Settings;

/// Starts an indexed batch Run (`batch.start`), which awaiting sends. Nothing
/// is sent until it is awaited.
#[must_use = "a batch is started only when it is awaited"]
#[derive(Debug)]
pub struct StartBatch {
    connection: ClientConnection,
    params: BatchStartParams,
    settings: Settings,
    timeout: RunTimeout,
}

impl StartBatch {
    /// Builds a `batch.start` call for `inputs` on `connection`.
    pub(crate) fn new(connection: &ClientConnection, inputs: Vec<BatchInput>) -> Self {
        Self {
            connection: connection.clone(),
            params: BatchStartParams {
                inputs,
                run_id: None,
                checkpoint: None,
                tags: Tags::default(),
                extraction: None,
                labels: BTreeMap::new(),
                datasets: Vec::new(),
                hooks: Vec::new(),
                settings: Map::new(),
                project: None,
                limits: Vec::new(),
                timeout: None,
                recording: None,
                recording_bytes: None,
                detached: false,
            },
            settings: Settings::new(),
            timeout: RunTimeout::Setting,
        }
    }

    /// Lets an eligible autonomous batch outlive this Connection on a Daemon;
    /// any unsupported target fails with `detach_unsupported` (ADR 0102).
    pub fn detached(mut self) -> Self {
        self.params.detached = true;
        self
    }

    /// Names the Run for good (ADR 0102).
    pub fn run_id(mut self, run_id: &RunId) -> Self {
        self.params.run_id = Some(run_id.as_str().to_owned());
        self
    }

    /// Resumes the batch from the Checkpoint at `path` (requires [`Self::run_id`]).
    pub fn checkpoint(mut self, path: impl Into<String>) -> Self {
        self.params.checkpoint = Some(path.into());
        self
    }

    /// Tags the Run, in place of any tags given before.
    pub fn tags(mut self, tags: Tags) -> Self {
        self.params.tags = tags;
        self
    }

    /// Sets code-free extraction options in place of the default Markdown-only
    /// read without link following.
    pub fn extraction(mut self, extraction: CrawlExtraction) -> Self {
        self.params.extraction = Some(extraction);
        self
    }

    /// Sets the Run's own `limits`, in place of any given before (ADR 0080).
    pub fn limits(mut self, limits: Limits) -> Self {
        self.params.limits = limits.into();
        self
    }

    /// Bounds how long the Run may last, in place of `timeout.run` (ADR 0080).
    /// A zero duration fails with `setting_invalid` before anything is sent.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = RunTimeout::After(timeout);
        self
    }

    /// Lets the Run last as long as it takes, whatever `timeout.run` says.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = RunTimeout::Unbounded;
        self
    }

    /// Sets the Run's own settings, in place of any given before (ADR 0083).
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Sets the Response recording the batch replays or records (ADR 0105).
    pub fn recording(mut self, recording: Recording) -> Self {
        self.params.recording = Some(recording);
        self
    }
}

impl IntoFuture for StartBatch {
    type Output = Result<BatchRun, Error>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<BatchRun, Error>> + Send + 'static>>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            connection,
            mut params,
            settings,
            timeout,
        } = self;
        let prepared = (|| {
            params.settings = settings.within(SettingScope::Run)?;
            params.timeout = wire_timeout(timeout)?;
            params.project = connection.project().cloned();
            let detached = params.detached;
            let recording = params.recording.take();
            Ok(connection.start_held_with_recording(
                BATCH_START.name,
                recording,
                detached,
                move |recording, recording_bytes| {
                    params.recording = recording;
                    params.recording_bytes = recording_bytes;
                    params
                },
                |started: BatchStarted| {
                    let run = RunStarted {
                        run_id: started.run_id.clone(),
                        started_as: StartedAs::New,
                        lifecycle: Lifecycle::Running,
                        needs: Product::Foxhound,
                    };
                    (run, started)
                },
            ))
        })();
        Box::pin(async move {
            let (run, started) = prepared?.await?;
            Ok(BatchRun {
                run,
                connection,
                started: Arc::new(started),
            })
        })
    }
}

/// A live or ended indexed batch Run returned by [`Foxhound::start_batch`](crate::Foxhound::start_batch).
/// Cloning it is cheap and shares the same underlying [`Run`] handle.
#[derive(Clone, Debug)]
pub struct BatchRun {
    run: Run,
    connection: ClientConnection,
    started: Arc<BatchStarted>,
}

impl BatchRun {
    /// The batch Run's ID.
    pub fn id(&self) -> &RunId {
        self.run.id()
    }

    /// Writer epoch returned when the batch started or resumed.
    pub fn run_epoch(&self) -> u64 {
        self.started.run_epoch
    }

    /// Number of inputs assigned immutable positions at start.
    pub fn accepted_positions(&self) -> u64 {
        self.started.accepted_positions
    }

    /// Highest committed delivery sequence staged when the batch started.
    pub fn initial_upper_bound(&self) -> u64 {
        self.started.initial_upper_bound
    }

    /// Per-input admission receipts in ascending [`InputPosition`] order from
    /// `batch.start`.
    pub fn positions(&self) -> &[BatchInputReceipt] {
        &self.started.positions
    }

    /// The underlying [`Run`] handle.
    pub fn run(&self) -> &Run {
        &self.run
    }

    /// Appends additional inputs to an open live batch Run while intake is
    /// open, assigning contiguous immutable input positions without creating
    /// orphaned positions on intake closure.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn append(&self, inputs: impl IntoIterator<Item = BatchInput>) -> AppendBatch {
        AppendBatch::new(
            self.connection.clone(),
            self.id().clone(),
            inputs.into_iter().collect(),
        )
    }

    /// Reads committed batch deliveries in delivery order after an optional
    /// cursor, bounded by count and byte limits.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn deliveries(&self) -> ReadBatchDeliveries {
        ReadBatchDeliveries::new(self.connection.clone(), self.id().clone())
    }

    /// Reads a bounded position-ordered snapshot of a batch Run pinned to page
    /// 1's delivery upper bound.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn snapshot(&self) -> ReadBatchSnapshot {
        ReadBatchSnapshot::new(self.connection.clone(), self.id().clone())
    }

    /// Retries failed or blocked requests in a batch Run, updating existing
    /// input positions without adding new ones.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn retry(&self) -> RetryBatch {
        RetryBatch::new(self.connection.clone(), self.id().clone())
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
    pub fn stop(&self) -> Call<Answer<CrawlRunReport>, RunStopParams> {
        self.run.stop().typed()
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
        self.run.report().typed()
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
        self.run.progress().typed()
    }
}

/// Read-only view of an indexed batch Run opened by [`Foxhound::open_batch`](crate::Foxhound::open_batch)
/// with no round trip and no writer lock. Reads committed deliveries and pinned
/// snapshots without starting or resuming execution.
#[derive(Clone, Debug)]
#[must_use = "a view is the batch's ID; closing it frees only the view"]
pub struct BatchView {
    view: RunView,
    connection: ClientConnection,
}

impl BatchView {
    pub(crate) fn new(view: RunView, connection: ClientConnection) -> Self {
        Self { view, connection }
    }

    /// The batch Run's ID.
    pub fn id(&self) -> &RunId {
        self.view.id()
    }

    /// Reads committed batch deliveries in delivery order after an optional
    /// cursor, bounded by count and byte limits.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn deliveries(&self) -> ReadBatchDeliveries {
        ReadBatchDeliveries::new(self.connection.clone(), self.id().clone())
    }

    /// Reads a bounded position-ordered snapshot of a batch Run pinned to page
    /// 1's delivery upper bound.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn snapshot(&self) -> ReadBatchSnapshot {
        ReadBatchSnapshot::new(self.connection.clone(), self.id().clone())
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

    /// Closes the view, leaving the batch Run untouched.
    pub fn close(self) {
        self.view.close();
    }
}

/// Appends inputs to an open live batch Run (`batch.append`), sent when awaited.
#[must_use = "an append sends nothing until it is awaited"]
#[derive(Debug)]
pub struct AppendBatch {
    connection: ClientConnection,
    params: BatchAppendParams,
    timeout: Option<Duration>,
}

impl AppendBatch {
    pub(crate) fn new(
        connection: ClientConnection,
        run_id: RunId,
        inputs: Vec<BatchInput>,
    ) -> Self {
        Self {
            connection,
            params: BatchAppendParams { run_id, inputs },
            timeout: None,
        }
    }

    /// Bounds the wait for `batch.append` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl IntoFuture for AppendBatch {
    type Output = Result<BatchAppended, Error>;
    type IntoFuture = Reply<BatchAppended>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            connection,
            params,
            timeout,
        } = self;
        Box::pin(async move {
            let mut call = connection.call::<BatchAppended>(BATCH_APPEND.name, &params);
            if let Some(timeout) = timeout {
                call = call.timeout(timeout);
            }
            call.await
        })
    }
}

/// Reads one page of committed batch deliveries (`batch.deliver`), sent when
/// awaited.
#[must_use = "a deliveries read sends nothing until it is awaited"]
#[derive(Debug)]
pub struct ReadBatchDeliveries {
    connection: ClientConnection,
    params: BatchDeliverParams,
    timeout: Option<Duration>,
}

impl ReadBatchDeliveries {
    pub(crate) fn new(connection: ClientConnection, run_id: RunId) -> Self {
        Self {
            connection,
            params: BatchDeliverParams {
                run_id,
                after: None,
                limit: None,
                max_bytes: None,
                wait: false,
            },
            timeout: None,
        }
    }

    /// Resumes after `cursor`, an opaque [`DeliveryCursor`] returned by an
    /// earlier page or item.
    pub fn after(mut self, cursor: DeliveryCursor) -> Self {
        self.params.after = Some(cursor);
        self
    }

    /// Bounds the number of deliveries returned on this page.
    pub fn limit(mut self, limit: u32) -> Self {
        self.params.limit = Some(limit);
        self
    }

    /// Bounds the serialized bytes returned on this page.
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.params.max_bytes = Some(max_bytes);
        self
    }

    /// Waits for the next committed delivery while the batch is live.
    pub fn wait(mut self, wait: bool) -> Self {
        self.params.wait = wait;
        self
    }

    /// Bounds the wait for `batch.deliver` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl IntoFuture for ReadBatchDeliveries {
    type Output = Result<BatchDeliveriesPage, Error>;
    type IntoFuture = Reply<BatchDeliveriesPage>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            connection,
            params,
            timeout,
        } = self;
        Box::pin(async move {
            let mut call = connection.call::<BatchDeliveriesPage>(BATCH_DELIVER.name, &params);
            if let Some(timeout) = timeout {
                call = call.timeout(timeout);
            }
            call.await
        })
    }
}

/// Reads one page of a pinned position-ordered batch snapshot
/// (`batch.snapshot`), sent when awaited.
#[must_use = "a snapshot read sends nothing until it is awaited"]
#[derive(Debug)]
pub struct ReadBatchSnapshot {
    connection: ClientConnection,
    params: BatchSnapshotParams,
    timeout: Option<Duration>,
}

impl ReadBatchSnapshot {
    pub(crate) fn new(connection: ClientConnection, run_id: RunId) -> Self {
        Self {
            connection,
            params: BatchSnapshotParams {
                run_id,
                through_delivery: None,
                through_digest: None,
                through_positions: None,
                after_position: None,
                limit: None,
                max_bytes: None,
            },
            timeout: None,
        }
    }

    /// Pins the delivery upper bound from page 1 of a snapshot.
    pub fn through_delivery(mut self, delivery: u64) -> Self {
        self.params.through_delivery = Some(delivery);
        self
    }

    /// Supplies the continuity digest at `through_delivery` from page 1.
    pub fn through_digest(mut self, digest: impl Into<String>) -> Self {
        self.params.through_digest = Some(digest.into());
        self
    }

    /// Pins the visible position count from page 1 of a snapshot.
    pub fn through_positions(mut self, positions: u64) -> Self {
        self.params.through_positions = Some(positions);
        self
    }

    /// Continues after `position` within the pinned snapshot.
    pub fn after_position(mut self, position: InputPosition) -> Self {
        self.params.after_position = Some(position);
        self
    }

    /// Carries the pinned bounds and `next_after_position` forward from `page`.
    pub fn continue_from(mut self, page: &BatchSnapshotPage) -> Self {
        self.params.through_delivery = Some(page.through_delivery);
        self.params.through_digest.clone_from(&page.through_digest);
        self.params.through_positions = Some(page.total_positions);
        self.params.after_position = page.next_after_position;
        self
    }

    /// Bounds the number of snapshot entries returned on this page.
    pub fn limit(mut self, limit: u32) -> Self {
        self.params.limit = Some(limit);
        self
    }

    /// Bounds the serialized bytes returned on this page.
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.params.max_bytes = Some(max_bytes);
        self
    }

    /// Bounds the wait for `batch.snapshot` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl IntoFuture for ReadBatchSnapshot {
    type Output = Result<BatchSnapshotPage, Error>;
    type IntoFuture = Reply<BatchSnapshotPage>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            connection,
            params,
            timeout,
        } = self;
        Box::pin(async move {
            let mut call = connection.call::<BatchSnapshotPage>(BATCH_SNAPSHOT.name, &params);
            if let Some(timeout) = timeout {
                call = call.timeout(timeout);
            }
            call.await
        })
    }
}

/// Retries failed (and optionally blocked) requests in a batch Run
/// (`batch.retry`), sent when awaited.
#[must_use = "a retry sends nothing until it is awaited"]
#[derive(Debug)]
pub struct RetryBatch {
    connection: ClientConnection,
    params: BatchRetryParams,
    settings: Settings,
    timeout: Option<Duration>,
}

impl RetryBatch {
    pub(crate) fn new(connection: ClientConnection, run_id: RunId) -> Self {
        Self {
            connection,
            params: BatchRetryParams {
                run_id,
                positions: Vec::new(),
                blocked: false,
                settings: Map::new(),
                project: None,
            },
            settings: Settings::new(),
            timeout: None,
        }
    }

    /// Limits the retry to `positions`; omitted retries every failed request.
    pub fn positions(mut self, positions: impl IntoIterator<Item = InputPosition>) -> Self {
        self.params.positions = positions.into_iter().collect();
        self
    }

    /// When `true`, also retries requests whose latest outcome is `blocked`.
    pub fn blocked(mut self, blocked: bool) -> Self {
        self.params.blocked = blocked;
        self
    }

    /// Sets Run-layer settings when reopening an ended batch.
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Bounds the wait for `batch.retry` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl IntoFuture for RetryBatch {
    type Output = Result<BatchRetried, Error>;
    type IntoFuture = Reply<BatchRetried>;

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
            let mut call = connection.call::<BatchRetried>(BATCH_RETRY.name, &params);
            if let Some(timeout) = timeout {
                call = call.timeout(timeout);
            }
            call.await
        })
    }
}

const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<BatchRun>();
    send_sync_static::<BatchView>();
};
