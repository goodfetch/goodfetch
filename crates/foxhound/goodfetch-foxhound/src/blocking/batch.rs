//! Blocking indexed batch handles and builders (ADR 0081; spec #4753, #4819,
//! #4820): thin synchronous twins of [`crate::StartBatch`], [`crate::BatchRun`],
//! [`crate::BatchView`], [`crate::AppendBatch`], [`crate::ReadBatchDeliveries`],
//! [`crate::ReadBatchSnapshot`], and [`crate::RetryBatch`].

use std::future::IntoFuture as _;
use std::time::Duration;

use goodfetch_collie_client::blocking::{self, Call, EventIter, Run, RunView};
use goodfetch_collie_client::{Answer, Error, Limits};
use goodfetch_protocol::foxhound::batch::{
    BatchAppended, BatchDeliveriesPage, BatchInput, BatchInputReceipt, BatchRetried,
    BatchSnapshotPage, DeliveryCursor, InputPosition,
};
use goodfetch_protocol::foxhound::crawl::CrawlExtraction;
use goodfetch_protocol::foxhound::progress::CrawlRunProgress;
use goodfetch_protocol::foxhound::report::CrawlRunReport;
use goodfetch_protocol::run::{Recording, RunFinishParams, RunId, RunParams, RunStopParams, Tags};

use crate::settings::Settings;

/// Blocking twin of [`crate::StartBatch`]; sends `batch.start` on [`Self::send`].
#[must_use = "a batch is started only when `send()` is called"]
#[derive(Debug)]
pub struct StartBatch {
    inner: crate::StartBatch,
    connection: blocking::ClientConnection,
}

impl StartBatch {
    pub(super) fn new(inner: crate::StartBatch, connection: blocking::ClientConnection) -> Self {
        Self { inner, connection }
    }

    /// Detaches an eligible autonomous batch on a Daemon.
    pub fn detached(mut self) -> Self {
        self.inner = self.inner.detached();
        self
    }

    /// Names the Run for good.
    pub fn run_id(mut self, run_id: &RunId) -> Self {
        self.inner = self.inner.run_id(run_id);
        self
    }

    /// Resumes from the Checkpoint at `path`.
    pub fn checkpoint(mut self, path: impl Into<String>) -> Self {
        self.inner = self.inner.checkpoint(path);
        self
    }

    /// Tags the Run.
    pub fn tags(mut self, tags: Tags) -> Self {
        self.inner = self.inner.tags(tags);
        self
    }

    /// Sets code-free extraction options.
    pub fn extraction(mut self, extraction: CrawlExtraction) -> Self {
        self.inner = self.inner.extraction(extraction);
        self
    }

    /// Sets the Run's own `limits`.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.inner = self.inner.limits(limits);
        self
    }

    /// Bounds the Run lifetime (`timeout.run`).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Removes the Run lifetime timeout.
    pub fn no_timeout(mut self) -> Self {
        self.inner = self.inner.no_timeout();
        self
    }

    /// Sets Run-scoped settings.
    pub fn settings(mut self, settings: Settings) -> Self {
        self.inner = self.inner.settings(settings);
        self
    }

    /// Sets the Response recording to replay or record.
    pub fn recording(mut self, recording: Recording) -> Self {
        self.inner = self.inner.recording(recording);
        self
    }

    /// Sends `batch.start` and blocks until answered.
    ///
    /// # Errors
    ///
    /// As [`crate::StartBatch`].
    pub fn send(self) -> Result<BatchRun, Error> {
        let inner = self.connection.wait(self.inner.into_future())?;
        Ok(BatchRun {
            run: Run::from(inner.run().clone()),
            inner,
            connection: self.connection,
        })
    }
}

/// Blocking twin of [`crate::BatchRun`].
#[derive(Clone, Debug)]
pub struct BatchRun {
    inner: crate::BatchRun,
    run: Run,
    connection: blocking::ClientConnection,
}

impl BatchRun {
    /// The batch Run's ID.
    pub fn id(&self) -> &RunId {
        self.inner.id()
    }

    /// Writer epoch returned when the batch started or resumed.
    pub fn run_epoch(&self) -> u64 {
        self.inner.run_epoch()
    }

    /// Number of inputs assigned immutable positions at start.
    pub fn accepted_positions(&self) -> u64 {
        self.inner.accepted_positions()
    }

    /// Highest committed delivery sequence staged at start.
    pub fn initial_upper_bound(&self) -> u64 {
        self.inner.initial_upper_bound()
    }

    /// Per-input admission receipts from `batch.start`.
    pub fn positions(&self) -> &[BatchInputReceipt] {
        self.inner.positions()
    }

    /// Appends additional inputs to an open live batch Run while intake is
    /// open, assigning contiguous immutable input positions without creating
    /// orphaned positions on intake closure.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn append(&self, inputs: impl IntoIterator<Item = BatchInput>) -> AppendBatch {
        AppendBatch {
            inner: self.inner.append(inputs),
            connection: self.connection.clone(),
        }
    }

    /// Reads committed batch deliveries in delivery order after an optional
    /// cursor, bounded by count and byte limits.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn deliveries(&self) -> ReadBatchDeliveries {
        ReadBatchDeliveries {
            inner: self.inner.deliveries(),
            connection: self.connection.clone(),
        }
    }

    /// Reads a bounded position-ordered snapshot of a batch Run pinned to page
    /// 1's delivery upper bound.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn snapshot(&self) -> ReadBatchSnapshot {
        ReadBatchSnapshot {
            inner: self.inner.snapshot(),
            connection: self.connection.clone(),
        }
    }

    /// Retries failed or blocked requests in a batch Run, updating existing
    /// input positions without adding new ones.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn retry(&self) -> RetryBatch {
        RetryBatch {
            inner: self.inner.retry(),
            connection: self.connection.clone(),
        }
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
    pub fn progress(&self) -> EventIter<Answer<CrawlRunProgress>> {
        self.run.progress().typed()
    }
}

/// Blocking twin of [`crate::BatchView`].
#[derive(Clone, Debug)]
#[must_use = "a view is the batch's ID; closing it frees only the view"]
pub struct BatchView {
    inner: crate::BatchView,
    view: RunView,
    connection: blocking::ClientConnection,
}

impl BatchView {
    pub(super) fn new(
        inner: crate::BatchView,
        view: RunView,
        connection: blocking::ClientConnection,
    ) -> Self {
        Self {
            inner,
            view,
            connection,
        }
    }

    /// The batch Run's ID.
    pub fn id(&self) -> &RunId {
        self.inner.id()
    }

    /// Reads committed batch deliveries in delivery order after an optional
    /// cursor, bounded by count and byte limits.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn deliveries(&self) -> ReadBatchDeliveries {
        ReadBatchDeliveries {
            inner: self.inner.deliveries(),
            connection: self.connection.clone(),
        }
    }

    /// Reads a bounded position-ordered snapshot of a batch Run pinned to page
    /// 1's delivery upper bound.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn snapshot(&self) -> ReadBatchSnapshot {
        ReadBatchSnapshot {
            inner: self.inner.snapshot(),
            connection: self.connection.clone(),
        }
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
    pub fn progress(&self) -> EventIter<Answer<CrawlRunProgress>> {
        self.view.progress().typed()
    }

    /// Closes the view, leaving the batch Run untouched.
    pub fn close(self) {
        self.view.close();
    }
}

/// Blocking twin of [`crate::AppendBatch`].
#[must_use = "an append sends nothing until `send()` is called"]
#[derive(Debug)]
pub struct AppendBatch {
    inner: crate::AppendBatch,
    connection: blocking::ClientConnection,
}

impl AppendBatch {
    /// Bounds the wait for `batch.append` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Sends `batch.append` and blocks until answered.
    ///
    /// # Errors
    ///
    /// As [`crate::AppendBatch`].
    pub fn send(self) -> Result<BatchAppended, Error> {
        self.connection.wait(self.inner.into_future())
    }
}

/// Blocking twin of [`crate::ReadBatchDeliveries`].
#[must_use = "a deliveries read sends nothing until `send()` is called"]
#[derive(Debug)]
pub struct ReadBatchDeliveries {
    inner: crate::ReadBatchDeliveries,
    connection: blocking::ClientConnection,
}

impl ReadBatchDeliveries {
    /// Resumes after `cursor`.
    pub fn after(mut self, cursor: DeliveryCursor) -> Self {
        self.inner = self.inner.after(cursor);
        self
    }

    /// Bounds the number of deliveries on this page.
    pub fn limit(mut self, limit: u32) -> Self {
        self.inner = self.inner.limit(limit);
        self
    }

    /// Bounds the serialized bytes on this page.
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.inner = self.inner.max_bytes(max_bytes);
        self
    }

    /// Waits for the next committed delivery while the batch is live.
    pub fn wait(mut self, wait: bool) -> Self {
        self.inner = self.inner.wait(wait);
        self
    }

    /// Bounds the wait for `batch.deliver` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Sends `batch.deliver` and blocks until answered.
    ///
    /// # Errors
    ///
    /// As [`crate::ReadBatchDeliveries`].
    pub fn send(self) -> Result<BatchDeliveriesPage, Error> {
        self.connection.wait(self.inner.into_future())
    }
}

/// Blocking twin of [`crate::ReadBatchSnapshot`].
#[must_use = "a snapshot read sends nothing until `send()` is called"]
#[derive(Debug)]
pub struct ReadBatchSnapshot {
    inner: crate::ReadBatchSnapshot,
    connection: blocking::ClientConnection,
}

impl ReadBatchSnapshot {
    /// Pins the delivery upper bound from page 1.
    pub fn through_delivery(mut self, delivery: u64) -> Self {
        self.inner = self.inner.through_delivery(delivery);
        self
    }

    /// Supplies the continuity digest from page 1.
    pub fn through_digest(mut self, digest: impl Into<String>) -> Self {
        self.inner = self.inner.through_digest(digest);
        self
    }

    /// Pins the visible position count from page 1.
    pub fn through_positions(mut self, positions: u64) -> Self {
        self.inner = self.inner.through_positions(positions);
        self
    }

    /// Continues after `position`.
    pub fn after_position(mut self, position: InputPosition) -> Self {
        self.inner = self.inner.after_position(position);
        self
    }

    /// Carries the pinned bounds and next cursor forward from `page`.
    pub fn continue_from(mut self, page: &BatchSnapshotPage) -> Self {
        self.inner = self.inner.continue_from(page);
        self
    }

    /// Bounds the number of entries on this page.
    pub fn limit(mut self, limit: u32) -> Self {
        self.inner = self.inner.limit(limit);
        self
    }

    /// Bounds the serialized bytes on this page.
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.inner = self.inner.max_bytes(max_bytes);
        self
    }

    /// Bounds the wait for `batch.snapshot` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Sends `batch.snapshot` and blocks until answered.
    ///
    /// # Errors
    ///
    /// As [`crate::ReadBatchSnapshot`].
    pub fn send(self) -> Result<BatchSnapshotPage, Error> {
        self.connection.wait(self.inner.into_future())
    }
}

/// Blocking twin of [`crate::RetryBatch`].
#[must_use = "a retry sends nothing until `send()` is called"]
#[derive(Debug)]
pub struct RetryBatch {
    inner: crate::RetryBatch,
    connection: blocking::ClientConnection,
}

impl RetryBatch {
    /// Limits the retry to `positions`.
    pub fn positions(mut self, positions: impl IntoIterator<Item = InputPosition>) -> Self {
        self.inner = self.inner.positions(positions);
        self
    }

    /// When `true`, also retries blocked requests.
    pub fn blocked(mut self, blocked: bool) -> Self {
        self.inner = self.inner.blocked(blocked);
        self
    }

    /// Sets Run-layer settings when reopening an ended batch.
    pub fn settings(mut self, settings: Settings) -> Self {
        self.inner = self.inner.settings(settings);
        self
    }

    /// Bounds the wait for `batch.retry` to answer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Sends `batch.retry` and blocks until answered.
    ///
    /// # Errors
    ///
    /// As [`crate::RetryBatch`].
    pub fn send(self) -> Result<BatchRetried, Error> {
        self.connection.wait(self.inner.into_future())
    }
}

const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<BatchRun>();
    send_sync_static::<BatchView>();
};
