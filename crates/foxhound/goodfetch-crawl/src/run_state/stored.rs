//! The run file behind the crawl's Run state (ADR 0142; #2167): the
//! visited set, the pending work items, the claims and the outcomes are
//! still the run file's, so each operation of the Run state that needs
//! them is a job of the Run's run-state writer, or a read on its readers,
//! and every one of those jobs and reads of a running crawl is here. The
//! delivery loop, the actor that owns the Run state, queues them in its
//! own order and names no run file; #2168 and #2169 move what they read
//! into memory behind the same operations.
//!
//! Each write goes out through the writer as a sealed batch where its rows
//! are already decided (the domain keys, the tier choices' counts, the
//! per-domain queues' journal), and as a job where it still reads the
//! file to decide (an admission, a claim, an outcome).
//!
//! Each job that changes the crawl's requests by state answers what it
//! changed ([`Changed`]), which the Run state counts in memory: once the
//! crawl opened, no count is read from the run file (#2167).
//!
//! Size: one concern, the single-writer run-file jobs and reads behind a
//! crawl's Run state (including Partition handoff), kept together so every
//! admission, claim and outcome queues in one actor order.

use crate::sync::{AtomicBool, Ordering};
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::CallError;
use goodfetch_engine::admission::{Journal, Keys, Waiting};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::egress::Policy;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::ledger::{ChargeError, RunCharging, UnjournaledCharges};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::{
    BatchRows as _, BatchWriter, RunStateError, SealedBatch, Syncing,
};
use goodfetch_engine::runs::CompletenessReason;
use goodfetch_fetch_tier::ChainHop;
use goodfetch_frontier::queue_position::QueuePosition;
use goodfetch_frontier::revisit::{self, DueKey, DueWindow};
use goodfetch_frontier::{Lookup, SharedBudget, queue_position};
use goodfetch_protocol::foxhound::batch::InputPosition;
use goodfetch_protocol::foxhound::crawl::Seed;
use goodfetch_protocol::foxhound::frontier::{Enqueued, SeedAttempt};
use goodfetch_protocol::foxhound::outcomes::OutcomeKind;
use goodfetch_protocol::run::RunId;
use goodfetch_session_pool::SessionPool;
use rusqlite::Connection;

/// An attempt-staged admission answer (`None` once the attempt ended).
type StagedAnswer<T> = Option<Result<T, CallError>>;

/// What a links batch's job answers.
type Linked = asks::Staged<goodfetch_protocol::foxhound::frontier::EnqueuedLinks>;

use super::admission::{self, AdmissionContext, Enqueue, EnqueueInput, Link, LinksBatch};
use super::asks::{self, Answering, Ask, BatchRetryOutcome, HopAsk, Queued};
use super::kept::Whole;
use super::revisits::{OpenedRevisits, Refusal};
use super::tally::Tally;
use super::teacher::{Taught, Teacher};
use super::{Claim, Counted, StateError};
use crate::attempt_outcome::{self, Ended, Ending, Outcome, Written};
use crate::batch_ledger::{self as batch, CallerAuthority};
use crate::completeness;
use crate::intake::Intake;
use crate::invariants::Invariants;
use crate::staging::Staging;
use crate::work_items::{
    self, Again, AttemptKey, Changed, EndWrite, Failure, Leased, Positions, Unsuccessful,
};

#[derive(Default)]
pub(super) struct RefusedItems {
    pub(super) ended: Vec<String>,
    pub(super) visits: Vec<(Leased, revisit::RevisitRow, work_items::CountedAs)>,
    pub(super) changed: Changed,
}

/// How many unkeyed work items each round keys at once.
const KEYED_AT_ONCE: usize = 1024;

/// What an outcome's job answers: how its work item ended and what it
/// changed of the crawl's requests by state, with the commits the writer
/// had acknowledged when it ran.
pub(crate) type EndWritten = Result<Ran<Written>, StateError>;

/// What a job of the run file's writer answered, with how many commits
/// the writer had acknowledged when it ran: what it wrote is in the commit
/// after them, which a read sees once that many and one more are
/// acknowledged (ADR 0142). The loop may hear the answer after that commit,
/// so the count it reads then could be one too many (#2679).
#[derive(Debug)]
pub(crate) struct Ran<T> {
    pub(crate) answer: T,
    pub(crate) commits: u64,
}

/// What a write the loop waited for gave the crawl: the work items it
/// added, each keyed as it was added and as its first lease takes it, for
/// the loop to offer their domains' queues, and what it changed of the crawl's requests by state,
/// for the Run state to count.
pub(crate) type Given = (Vec<Leased>, Changed);

/// What the crawl's Run state opens with beside its Session pool: its
/// requests by state, its pending work items whole when they fit within
/// the Run's memory budget (#2169), and its Continuous crawl revisit
/// schedule (disabled on batch crawls, ADR 0139).
pub(crate) type Opening = (Tally, Option<Whole>, OpenedRevisits);

/// An outcome's job, queued, which answers once it is written.
pub(crate) type QueuedEnd = Pin<Box<dyn Future<Output = EndWritten> + Send>>;

/// How an attempt's outcome is written: it ends one attempt. Accepted row bytes
/// written by its job are reported dynamically from its savepoint via
/// [`goodfetch_engine::run_state::ReservedWrite::write_counting`].
const ATTEMPT_ENDED: Syncing = Syncing::Attempt { ended: 1, bytes: 0 };

/// How a handler's call staged with its attempt is written: as part of the
/// attempt, which ends none, in its batch, and synced where each attempt's
/// writes are a batch of their own.
const STAGED: Syncing = Syncing::Attempt { ended: 0, bytes: 0 };

/// The run file of a running crawl, as its Run state reads and writes it:
/// the Run's run-state writer, with what each admission is judged within,
/// the Run's domain policy and its invariants, built once (#1896), where
/// its attempts stage, its intake, how the per-domain queues key a work
/// item, and what the end of each batch teaches the Frontier (#2169).
#[derive(Clone)]
pub(crate) struct Stored {
    writer: goodfetch_engine::run_state::RunState,
    egress: Arc<Policy>,
    invariants: Invariants,
    staging: Staging,
    intake: Intake,
    keys: Keys,
    work: CountedWork,
    teacher: Arc<Teacher>,
    recorder: Option<Arc<goodfetch_engine::response_recording::Recorder>>,
    /// Whether this Run is an indexed batch Run (`batch_meta` populated);
    /// read once in [`Stored::open`] so non-batch crawls pay zero SQL or
    /// allocation cost on attempt outcomes.
    batch_enabled: Arc<AtomicBool>,
}

/// When the delivery loop found work items with no domain key.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Unkeyed {
    /// As the crawl opens: the seeds a start with no gate wrote, which
    /// it could not key. A start with a gate keys each seed in the write
    /// that adds it (#2168).
    Opening,
    /// While the crawl runs, once it is idle. Every admission keys the
    /// work items it adds, in the write that adds them (#2167), so none
    /// is expected: one found is a work item an admission left out of
    /// every domain's queue, which would hold the crawl for ever. A
    /// sitemap's read was the last admission to leave any, so the write
    /// of their keys counts on its row, `F3.transactions.sitemap`.
    Running,
}

/// What a crawl's admissions are judged within and staged in: its domain
/// policy, its invariants, its staging, its intake, and its optional response
/// recorder (`mode: "record"`, ADR 0140).
pub(crate) struct Within {
    pub(crate) egress: Arc<Policy>,
    pub(crate) invariants: Invariants,
    pub(crate) staging: Staging,
    pub(crate) intake: Intake,
    pub(crate) recorder: Option<Arc<goodfetch_engine::response_recording::Recorder>>,
}

impl Stored {
    /// Commit the pool row under the Run's configured sync policy before
    /// publication. A caller lost before the job starts changes nothing.
    pub(super) async fn commit_lend(
        &self,
        changes: goodfetch_session_pool::Changes,
        request: std::sync::Weak<asks::LendRequest>,
    ) -> Result<(), RunStateError> {
        self.writer
            .write_one_off(move |file| {
                let Some(caller) = request.upgrade() else {
                    return Ok(false);
                };
                if caller.lease.check().is_err() {
                    return Ok(false);
                }
                changes.write(file)?;
                Ok(true)
            })
            .await?
            .then_some(())
            .ok_or(RunStateError::Closed)
    }

    /// The run file `writer` writes, admitting `within`, each work item it
    /// adds with no attempt keyed as `keys` key it, measured on `metrics`,
    /// whose counted work it counts on, a request a learned rule merges
    /// ended at `clock`'s time.
    pub(crate) fn new(
        writer: goodfetch_engine::run_state::RunState,
        within: Within,
        (keys, clock, entropy): (Keys, Clock, Entropy),
        metrics: &Metrics,
    ) -> Self {
        let work = metrics.counted_work().clone();
        let Within {
            egress,
            invariants,
            staging,
            intake,
            recorder,
        } = within;
        // Every admission of the Run, on any task, counts the evidence it
        // reads and writes on the Run's counted work (#2169).
        invariants.frontier().count_on(work.clone());
        // Neither a page nor an admission reads or writes the run file for
        // learning: what they note is taught at the end of each batch the
        // writer commits (#2169).
        invariants.frontier().learn_behind();
        if !writer.per_attempt() {
            // A batch's visits are in the file only once it commits: the
            // Frontier holds them until then, so a redirect hop is judged
            // on a reader (#2168), and keeps those written within the
            // memory budget, told of each write that fails (#2169).
            // The pending work items share the budget (#2169).
            let commits = writer.commits();
            let _unwritten = invariants.frontier().hold_unwritten(
                SharedBudget::new(writer.memory_budget()),
                move || *commits.borrow(),
                metrics,
                entropy,
            );
        }
        // One watch tells both what learning noted and the visits held of
        // each write that fails.
        if let Some(watch) = invariants.frontier().watch() {
            writer.watch_writes(watch);
        }
        let teacher = Arc::new(Teacher::new(
            invariants.shared_frontier(),
            (clock, writer.commits()),
            work.clone(),
        ));
        writer.end_batches_with(Arc::clone(&teacher) as _);
        Self {
            writer,
            egress,
            invariants,
            staging,
            intake,
            keys,
            work,
            teacher,
            recorder,
            batch_enabled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Where the delivery loop hears what the end of a batch moved of the
    /// crawl's pending requests.
    pub(super) fn taught(&self) -> Arc<Taught> {
        self.teacher.taught()
    }

    /// The Frontier's invariants, where the crawl's pages note what they
    /// teach.
    pub(super) fn frontier(&self) -> Arc<goodfetch_frontier::Invariants> {
        self.invariants.shared_frontier()
    }

    /// Answers `ask`. What an attempt stages, and a redirect hop's
    /// question, is answered with its job, queued with the run-state
    /// writer now, in the loop's order, which its task waits for: `None`.
    /// What gives the crawl work with no attempt, a seed, a batch of seeds
    /// or a re-admission, is written first and then answered: the work
    /// items it added, each keyed as it was added, for the loop to offer
    /// their domains' queues, and what it changed of the crawl's requests
    /// by state.
    pub(super) async fn answer(&self, ask: Ask, continuous: bool) -> Option<Given> {
        // A program's links batch and a redirect hop promise nothing
        // outside: their attempt's outcome syncs them. A handler's enqueue
        // is synced as it was; #2168 answers it from memory.
        let unsynced = Syncing::Deferred { charged: 0 };
        let this = self.clone();
        match ask {
            Ask::Seed { seed, answer } => {
                let written = self
                    .writer
                    .write_one_off(move |connection| this.admit_seed(connection, &seed));
                return Some(answered(answer, written.await));
            }
            Ask::Seeds { seeds, answer } => {
                let written = self
                    .writer
                    .write_one_off(move |connection| this.admit_seeds(connection, seeds));
                return Some(answered(answer, written.await));
            }
            Ask::Forwarded { requests, answer } => {
                let written = self
                    .writer
                    .write_one_off(move |connection| this.admit_forwarded(connection, requests));
                return Some(answered(answer, written.await));
            }
            Ask::Readmit { blocked, answer } => {
                let written = self
                    .writer
                    .write_one_off(move |connection| this.readmit(connection, blocked, continuous));
                return Some(answered(answer, written.await));
            }
            Ask::BatchAppend {
                run_id,
                inputs,
                caller,
                answer,
            } => {
                let written = self.writer.write_one_off(move |connection| {
                    this.batch_append(connection, &run_id, &inputs, &caller)
                });
                return Some(answered(answer, written.await));
            }
            Ask::BatchRetry {
                run_id,
                positions,
                blocked,
                caller,
                answer,
            } => {
                let written = self.writer.write_one_off(move |connection| {
                    this.batch_retry(connection, &run_id, &positions, blocked, &caller)
                });
                return Some(answered(answer, written.await));
            }
            Ask::StagedSeed {
                seed,
                attempt,
                answer,
            } => {
                // Made inside a handler, it rides its attempt's batch: a
                // crash that takes it takes the outcome after it, so the
                // page makes it again (ADR 0142; synced at `full`).
                self.stage_seed(seed, attempt, answer).await;
            }
            Ask::StagedSeeds {
                seeds,
                attempt,
                answer,
            } => self.stage_seeds(seeds, attempt, answer).await,
            Ask::Enqueue { enqueue, answer } => {
                self.queue(answer, STAGED, move |connection| {
                    this.enqueue(connection, &enqueue)
                })
                .await;
            }
            Ask::Links { links, answer } => {
                // The write of its own a program's batch asks the writer
                // for; a code-free page's batch rides its outcome's
                // (#2245).
                self.work.count(Row::BatchTransactions);
                if let Some(lookup) = self.look_up(&links) {
                    self.waited(1);
                    drop(answer.send(self.links_after_lookup(links, lookup, unsynced)));
                    return None;
                }
                self.queue(answer, unsynced, move |connection| {
                    this.links(connection, &links)
                })
                .await;
            }
            Ask::Hop { hop, asks, answer } => {
                if self.invariants.frontier().unwritten().is_some() {
                    drop(answer.send(self.hop_on_reader(hop, asks)));
                    return None;
                }
                if matches!(asks, HopAsk::Check | HopAsk::Rewrite) {
                    self.work.count(Row::HopTransactions);
                }
                self.queue(answer, unsynced, move |connection| {
                    this.hop(connection, &hop, asks)
                })
                .await;
            }
        }
        None
    }

    /// Queues `job` with the run-state writer now, synced as `syncing`
    /// says, and answers `answer` with it; a task that is gone, its Run's
    /// cancellation having taken it, is answered nothing.
    async fn queue<T, F>(&self, answer: Answering<T>, syncing: Syncing, job: F)
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        // The asking page's task waits for the writer's answer.
        self.waited(1);
        let queued: Queued<T> = match self.writer.reserve().await {
            Ok(place) => {
                let written = place.write_with(syncing, job);
                Box::pin(async move { written.await.map_err(StateError::from) })
            }
            Err(error) => Box::pin(std::future::ready(Err(error.into()))),
        };
        drop(answer.send(queued));
    }

    /// Queues an attempt-staged single seed admission while intake is open.
    async fn stage_seed(
        &self,
        seed: Seed,
        attempt: SeedAttempt,
        answer: Answering<Option<StagedAnswer<Enqueued>>>,
    ) {
        self.queue_staged(
            answer,
            attempt,
            move |connection, positions, state, attempt| {
                admission::seed(
                    connection,
                    positions,
                    AdmissionContext {
                        egress: &state.egress,
                        invariants: &state.invariants,
                        work: &state.work,
                    },
                    &seed,
                    Some(attempt),
                )
            },
        )
        .await;
    }

    /// Queues an attempt-staged batch of seeds while intake is open.
    async fn stage_seeds(
        &self,
        seeds: Vec<Seed>,
        attempt: SeedAttempt,
        answer: Answering<Option<StagedAnswer<Vec<Enqueued>>>>,
    ) {
        self.queue_staged(
            answer,
            attempt,
            move |connection, positions, state, attempt| {
                admission::staged_seeds(
                    connection,
                    positions,
                    AdmissionContext {
                        egress: &state.egress,
                        invariants: &state.invariants,
                        work: &state.work,
                    },
                    seeds,
                    attempt,
                )
            },
        )
        .await;
    }

    /// Queues an attempt-staged admission job while intake is open.
    async fn queue_staged<T, F>(
        &self,
        answer: Answering<Option<StagedAnswer<T>>>,
        attempt: SeedAttempt,
        admit: F,
    ) where
        T: Send + 'static,
        F: FnOnce(
                &Connection,
                &mut crate::work_items::Positions,
                &Self,
                &SeedAttempt,
            ) -> crate::staging::Answered<T>
            + Send
            + 'static,
    {
        let this = self.clone();
        self.queue(answer, STAGED, move |connection| {
            this.intake.admitting(|| {
                this.staging.admit(
                    connection,
                    &attempt.crawl_request_id,
                    attempt.lease_epoch,
                    |connection, positions| admit(connection, positions, &this, &attempt),
                )
            })
        })
        .await;
    }

    /// Counts `pages` waits of a page for the run file's writer
    /// (`F2.page_waits`).
    fn waited(&self, pages: usize) {
        self.work
            .count_many(Row::RunPageWaits, u64::try_from(pages).unwrap_or(u64::MAX));
    }

    /// The lookups of the URLs of `links` that memory does not hold:
    /// none while it holds every visit, or the writer does not batch.
    fn look_up(&self, links: &LinksBatch) -> Option<Lookup> {
        let unwritten = self.invariants.frontier().unwritten()?;
        unwritten.look_up(links.links.iter().filter_map(|link| match link {
            Link::Keyed { keyed, .. } => keyed.plain(),
            Link::NoHref | Link::Trap { .. } | Link::Skipped { .. } => None,
        }))
    }

    /// The job of `links`, queued with the run-state writer, synced as
    /// `syncing` says, once `lookup` read the URLs it reads, on a reader
    /// in one transaction, and the other batches' reads it waits for
    /// answered: its job reads none of them. The lookup's answers stand
    /// until the job is written.
    fn links_after_lookup(
        &self,
        links: LinksBatch,
        mut lookup: Lookup,
        syncing: Syncing,
    ) -> Queued<Linked> {
        let this = self.clone();
        Box::pin(async move {
            if lookup.reads() {
                let reading = this.clone();
                lookup = this
                    .writer
                    .read(move |connection| {
                        let unwritten = reading.invariants.frontier().unwritten().expect(
                            "invariant: a links batch looks its URLs up only beside the unwritten visits",
                        );
                        goodfetch_frontier::VisitedStore::new(connection)
                            .read_lookup(unwritten, &lookup)?;
                        Ok(lookup)
                    })
                    .await?;
            }
            lookup.wait().await;
            let place = this.writer.reserve().await?;
            let writing = this.clone();
            let written = place
                .write_with(syncing, move |connection| writing.links(connection, &links))
                .await
                .map_err(StateError::from);
            drop(lookup);
            written
        })
    }

    /// Re-admits the failures, the blocked ones too when `blocked`, unless
    /// the intake closed: how many, `None` then, with their rows, each
    /// under the domain key its queue takes it by, as its next lease does,
    /// and what that changed of the crawl's requests by state. None is
    /// re-admitted, with `label_unknown`, when one names a Label the crawl
    /// no longer declares (ADR 0093).
    fn readmit(
        &self,
        connection: &Connection,
        blocked: bool,
        continuous: bool,
    ) -> rusqlite::Result<(Option<Result<u64, CallError>>, Given)> {
        let mut changed = Changed::default();
        let readmitted = self.intake.admitting(|| {
            let retried = work_items::readmitted_labels(connection, blocked)?;
            if let Err(refused) = self.invariants.payloads().readmits(&retried) {
                return Ok(Err(refused));
            }
            work_items::readmit(connection, blocked, &mut changed).map(Ok)
        })?;
        let rows = match &readmitted {
            Some(Ok(ids)) => work_items::pending_leases(connection, ids, &self.work, continuous)?,
            Some(Err(_)) | None => Vec::new(),
        };
        let count = readmitted
            .map(|readmitted| readmitted.map(|ids| u64::try_from(ids.len()).unwrap_or(u64::MAX)));
        Ok((count, (rows, changed)))
    }

    fn admit_seed(
        &self,
        connection: &Connection,
        seed: &Seed,
    ) -> rusqlite::Result<(StagedAnswer<Enqueued>, Given)> {
        let mut positions = Positions::keying(connection, self.keys.clone())?;
        let admitted = self.intake.admitting(|| {
            admission::seed(
                connection,
                &mut positions,
                AdmissionContext {
                    egress: &self.egress,
                    invariants: &self.invariants,
                    work: &self.work,
                },
                seed,
                None,
            )
        })?;
        // With no attempt, none ended: it always answers.
        Ok((admitted.flatten(), given(connection, &mut positions)?))
    }

    fn admit_seeds(
        &self,
        connection: &Connection,
        seeds: Vec<Seed>,
    ) -> rusqlite::Result<(StagedAnswer<Vec<Enqueued>>, Given)> {
        let mut positions = Positions::keying(connection, self.keys.clone())?;
        let admitted = self.intake.admitting(|| {
            admission::seeds(
                connection,
                &mut positions,
                AdmissionContext {
                    egress: &self.egress,
                    invariants: &self.invariants,
                    work: &self.work,
                },
                seeds,
            )
        })?;
        Ok((admitted, given(connection, &mut positions)?))
    }

    fn admit_forwarded(
        &self,
        connection: &Connection,
        requests: Vec<crate::partition::TransferredCrawlRequest>,
    ) -> rusqlite::Result<(StagedAnswer<Vec<Enqueued>>, Given)> {
        let mut positions = Positions::keying(connection, self.keys.clone())?;
        let admitted = self.intake.admitting(|| {
            admission::transferred(
                connection,
                &mut positions,
                AdmissionContext {
                    egress: &self.egress,
                    invariants: &self.invariants,
                    work: &self.work,
                },
                requests,
            )
        })?;
        Ok((admitted, given(connection, &mut positions)?))
    }

    /// Appends inputs to a live batch Run inside `Intake::admitting`.
    fn batch_append(
        &self,
        connection: &Connection,
        run_id: &RunId,
        inputs: &[goodfetch_protocol::foxhound::batch::BatchInput],
        caller: &CallerAuthority,
    ) -> rusqlite::Result<(Option<Result<batch::BatchAdmitResult, CallError>>, Given)> {
        let mut positions = Positions::keying(connection, self.keys.clone())?;
        let admitted = self.intake.admitting(|| {
            let meta = batch::read_meta(connection)?;
            if let Err(err) = batch::authorize_batch(run_id, meta.as_ref(), caller) {
                return Ok(Err(err));
            }
            let default_label = meta
                .as_ref()
                .map_or(goodfetch_protocol::foxhound::crawl::CODE_FREE_LABEL, |m| {
                    m.default_label.as_str()
                });
            batch::admit_inputs(
                connection,
                &mut positions,
                &self.invariants,
                &self.egress,
                &self.work,
                inputs,
                default_label,
            )
            .map(Ok)
        })?;
        Ok((admitted, given(connection, &mut positions)?))
    }

    /// Re-admits failed (and with `blocked`, blocked) work items for the
    /// requested batch positions while intake is open, without allocating new
    /// `InputPosition` rows.
    fn batch_retry(
        &self,
        connection: &Connection,
        run_id: &RunId,
        positions: &[InputPosition],
        blocked: bool,
        caller: &CallerAuthority,
    ) -> rusqlite::Result<(Option<BatchRetryOutcome>, Given)> {
        let mut changed = Changed::default();
        let readmitted = self.intake.admitting(|| {
            let meta = batch::read_meta(connection)?;
            if let Err(err) = batch::authorize_batch(run_id, meta.as_ref(), caller) {
                return Ok(Err(err));
            }
            let candidates = batch::work_item_ids_for_positions(connection, positions)?;
            if candidates.is_empty() {
                return Ok(Ok((Vec::new(), Vec::new())));
            }
            let eligible = work_items::filter_readmittable_ids(connection, &candidates, blocked)?;
            if eligible.is_empty() {
                return Ok(Ok((Vec::new(), Vec::new())));
            }
            let retried_labels =
                work_items::readmitted_labels_for_ids(connection, &eligible, blocked)?;
            if let Err(refused) = self.invariants.payloads().readmits(&retried_labels) {
                return Ok(Err(refused));
            }
            let ids = work_items::readmit_ids(connection, &eligible, blocked, &mut changed)?;
            let retried_positions = batch::positions_for_work_items(connection, &ids)?;
            Ok(Ok((ids, retried_positions)))
        })?;
        let rows = match &readmitted {
            Some(Ok((ids, _))) if !ids.is_empty() => {
                work_items::leasable(connection, ids, &self.work)?
            }
            _ => Vec::new(),
        };
        let result = readmitted.map(|res| {
            res.map(|(ids, retried_positions)| {
                (
                    u64::try_from(ids.len()).unwrap_or(u64::MAX),
                    retried_positions,
                )
            })
        });
        Ok((result, (rows, changed)))
    }

    /// Stages `enqueue` with its attempt.
    fn enqueue(
        &self,
        connection: &Connection,
        enqueue: &Enqueue,
    ) -> crate::staging::Answered<goodfetch_protocol::foxhound::frontier::Enqueued> {
        let request = &enqueue.request;
        self.staging.admit(
            connection,
            &request.crawl_request_id,
            request.lease_epoch,
            |connection, positions| {
                admission::enqueue(
                    connection,
                    positions,
                    AdmissionContext {
                        egress: &self.egress,
                        invariants: &self.invariants,
                        work: &self.work,
                    },
                    EnqueueInput {
                        params: request,
                        payload: enqueue.payload.as_ref(),
                        document: enqueue.document.as_ref(),
                        known_from: enqueue.from.as_ref(),
                    },
                )
            },
        )
    }

    /// Stages the batch `links` with its attempt, and notes with it the
    /// requests it added through links suspected traps: their Provenance
    /// entries wait for the attempt's commit, which writes those of the
    /// marks it committed (ADR 0035).
    fn links(
        &self,
        connection: &Connection,
        links: &LinksBatch,
    ) -> crate::staging::Answered<goodfetch_protocol::foxhound::frontier::EnqueuedLinks> {
        let (work_item, lease_epoch) = (
            links.request.crawl_request_id.as_str(),
            links.request.lease_epoch,
        );
        let answered = self.staging.admit(
            connection,
            work_item,
            lease_epoch,
            |connection, positions| admission::links(connection, positions, links),
        )?;
        Ok(answered.map(|answered| {
            answered.map(|admitted| {
                self.staging
                    .suspected(AttemptKey::new(work_item, lease_epoch), admitted.suspected);
                admitted.links
            })
        }))
    }

    /// A redirect hop's check against the visited set, or the record of
    /// its chain's end.
    fn hop(
        &self,
        connection: &Connection,
        hop: &ChainHop,
        asks: HopAsk,
    ) -> rusqlite::Result<goodfetch_frontier::Hop> {
        let request = goodfetch_frontier::HopRequest {
            url: &hop.url,
            method: &hop.method,
            body: hop.body.as_deref(),
        };
        match asks {
            HopAsk::Check => self.invariants.frontier().admit_hop(
                connection,
                &self.egress,
                &hop.crawl_request,
                request,
            ),
            HopAsk::Rewrite => match self.invariants.frontier().admit_rewrite(
                connection,
                &self.egress,
                &hop.url,
            )? {
                Some(goodfetch_protocol::foxhound::outcomes::SkipReason::OutOfScope) => {
                    Ok(goodfetch_frontier::Hop::OutOfScope)
                }
                Some(_) => Ok(goodfetch_frontier::Hop::DomainPolicy),
                None => Ok(goodfetch_frontier::Hop::Follow),
            },
            HopAsk::Reached => goodfetch_frontier::VisitedStore::new(connection)
                .with_unwritten(self.invariants.frontier().unwritten())
                .admit_reached(&hop.crawl_request, request),
        }
    }

    /// A redirect hop's question, answered on a reader while the writer
    /// batches, beside the visits it has not committed (#2168): the page
    /// waits for no write. A check that a reader finds out of the scope,
    /// while a seed widened it in a batch the reader may not see, asks the
    /// writer again. A chain's end held as pending queues its visit before
    /// it answers, so its page's outcome is queued after it.
    fn hop_on_reader(&self, hop: ChainHop, asks: HopAsk) -> Queued<goodfetch_frontier::Hop> {
        let this = self.clone();
        Box::pin(async move {
            let hop = Arc::new(hop);
            let unsynced = Syncing::Deferred { charged: 0 };
            match asks {
                HopAsk::Check | HopAsk::Rewrite => {
                    let before = this.commits();
                    let (reading, asked) = (this.clone(), Arc::clone(&hop));
                    let answer = this
                        .writer
                        .read(move |connection| reading.hop(connection, &asked, asks))
                        .await?;
                    let widened = this
                        .invariants
                        .frontier()
                        .unwritten()
                        .is_some_and(|unwritten| unwritten.widened_since(before));
                    if answer != goodfetch_frontier::Hop::OutOfScope || !widened {
                        return Ok(answer);
                    }
                    this.waited(1);
                    this.work.count(Row::HopTransactions);
                    let place = this.writer.reserve().await?;
                    let writing = this.clone();
                    Ok(place
                        .write_with(unsynced, move |connection| {
                            writing.hop(connection, &hop, asks)
                        })
                        .await?)
                }
                HopAsk::Reached => {
                    let invariants = this.invariants.clone();
                    let reached = this
                        .writer
                        .read(move |connection| {
                            let unwritten = invariants.frontier().unwritten().expect(
                                "invariant: a hop is read only beside the unwritten visits",
                            );
                            goodfetch_frontier::VisitedStore::new(connection).hold_reached(
                                unwritten,
                                &hop.crawl_request,
                                goodfetch_frontier::HopRequest {
                                    url: &hop.url,
                                    method: &hop.method,
                                    body: hop.body.as_deref(),
                                },
                            )
                        })
                        .await?;
                    let pending = match reached {
                        goodfetch_frontier::Reached::Duplicate => {
                            return Ok(goodfetch_frontier::Hop::Duplicate);
                        }
                        goodfetch_frontier::Reached::Follow(pending) => pending,
                    };
                    let place = this.writer.reserve().await?;
                    let invariants = this.invariants.clone();
                    // Queued now, in the page's order: the answer does not
                    // wait for its batch, and dropping the future does not
                    // withdraw the visit.
                    drop(place.write_with(unsynced, move |connection| {
                        goodfetch_frontier::VisitedStore::new(connection)
                            .with_unwritten(invariants.frontier().unwritten())
                            .visit_pending(pending)
                    }));
                    Ok(goodfetch_frontier::Hop::Follow)
                }
            }
        })
    }

    /// What the crawl's Run state starts from as it opens: fills Frontier
    /// memory first so [`SharedBudget`] reflects Frontier's share, then reads
    /// the Session pool, the requests by state, the pending work items whole
    /// when they fit within the Run's memory budget (#2169), and the
    /// Continuous crawl revisit schedule.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn open(
        &self,
        entropy: Entropy,
        continuous: bool,
    ) -> Result<(SessionPool, Opening), StateError> {
        self.fill_memory().await?;
        let budget = self.shared_budget();
        let batch_enabled = Arc::clone(&self.batch_enabled);
        let work = self.work.clone();
        Ok(self
            .writer
            .read(move |connection| {
                batch_enabled.store(batch::is_batch_run(connection)?, Ordering::Relaxed);
                let whole = match budget.as_ref() {
                    Some(budget) => Whole::read(connection, budget, &work, continuous)?,
                    None => None,
                };
                let revisits = if continuous {
                    OpenedRevisits::read(connection, budget.as_ref())?
                } else {
                    OpenedRevisits::disabled()
                };
                Ok((
                    SessionPool::open(connection, entropy)?,
                    (Tally::read(connection)?, whole, revisits),
                ))
            })
            .await?)
    }

    /// The Run's memory budget, which the Frontier's visits share with the
    /// pending work items and scheduled revisits, at a level that batches
    /// attempts.
    pub(super) fn shared_budget(&self) -> Option<SharedBudget> {
        self.invariants
            .frontier()
            .unwritten()
            .map(goodfetch_frontier::UnwrittenVisits::budget)
    }

    /// Whether each attempt commits in a batch of its own (`per_attempt`).
    pub(super) fn per_attempt(&self) -> bool {
        self.writer.per_attempt()
    }

    /// Highest commit counter durably synced to disk (`synced == true`).
    pub(super) fn synced_commits(&self) -> tokio::sync::watch::Receiver<u64> {
        self.writer.synced_commits()
    }

    /// Whether the writer's `run_state.batch.sync` policy produces synced
    /// batches that can prove durable consumption without forcing a flush.
    pub(super) fn can_prove_durable_batch(&self) -> bool {
        self.writer.can_prove_durable_batch()
    }

    /// How long to wait for natural durable batch proof before withholding a
    /// staged `crawl.retry.rate_limit` recovery.
    pub(super) fn durable_proof_wait(&self) -> std::time::Duration {
        self.writer.durable_proof_wait()
    }

    /// Finalizes a staged `crawl.retry.rate_limit` retry back to terminal
    /// `Blocked(RateLimit)` when durable batch proof did not arrive in time.
    pub(super) async fn finalize_unproved_rate_limit_block(
        &self,
        id: String,
        ended_at: SystemTime,
    ) -> Result<Ran<Changed>, StateError> {
        let batch_enabled = self.batch_enabled.load(Ordering::Relaxed);
        Ok(self
            .writer
            .write_deferred(self.ran(move |connection| {
                let mut changed = Changed::default();
                if work_items::finalize_unproved_rate_limit_block(
                    connection,
                    &id,
                    ended_at,
                    &mut changed,
                )? && batch_enabled
                {
                    batch::record_work_item_outcome(connection, &id)?;
                }
                changed.with_sitemaps(connection)
            }))
            .await?)
    }

    /// Whether at least one batch threshold (`pages`, `interval`, `bytes`) is
    /// active on the batched path.
    pub(super) fn has_batch_threshold(&self) -> bool {
        self.writer.has_batch_threshold()
    }

    /// The Run's configured `run_state.memory.budget`.
    pub(super) fn memory_budget(&self) -> u64 {
        self.writer.memory_budget()
    }

    /// Whether the writer holds an uncommitted open batch transaction.
    pub(super) fn has_open_batch(&self) -> bool {
        self.writer.has_open_batch()
    }

    /// Accepted row bytes accumulated in the currently open uncommitted batch.
    pub(super) fn open_batch_bytes(&self) -> u64 {
        self.writer.open_batch_bytes()
    }

    /// Sets whether the governor currently reports memory pressure on the
    /// Frontier's shared budget.
    pub(super) fn set_memory_pressure(&self, under_pressure: bool) {
        if let Some(budget) = self.shared_budget() {
            budget.set_pressure(under_pressure);
        }
    }

    /// Whether memory pressure is currently active on the shared budget.
    pub(super) fn under_memory_pressure(&self) -> bool {
        self.shared_budget()
            .is_some_and(|budget| budget.under_pressure())
    }

    /// Evicts committed Frontier entries while keeping uncommitted pending
    /// entries intact.
    pub(super) fn evict_committed(&self) {
        if let Some(unwritten) = self.invariants.frontier().unwritten() {
            unwritten.evict_committed();
        }
    }

    /// Prunes newly committed Frontier entries and evicts committed entries
    /// down to the configured memory budget.
    pub(super) fn prune_frontier(&self) {
        if let Some(unwritten) = self.invariants.frontier().unwritten() {
            unwritten.prune_to_budget();
        }
    }

    /// The first `at_once` work items not keyed yet, in order: each one's
    /// URL, and how it waits once keyed, its key still empty.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn unkeyed(
        &self,
        at_once: usize,
    ) -> Result<Vec<(String, Waiting)>, StateError> {
        Ok(self
            .writer
            .read(move |connection| queue_position::unkeyed(connection, at_once))
            .await?)
    }

    /// Writes `keys`, each work item's ID with the domain key the loop
    /// keyed it under, `found` as the crawl opens or while it runs, where
    /// the write counts as `F3.transactions.sitemap` ([`Unkeyed`]). Keys
    /// promise nothing outside (#2117): the outcome
    /// of the attempt that claims the item syncs them, and a power cut
    /// that takes them leaves the items unkeyed, which the next look keys
    /// again.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn key(
        &self,
        keys: Vec<(String, String)>,
        found: Unkeyed,
    ) -> Result<(), StateError> {
        if matches!(found, Unkeyed::Running) {
            self.work.count(Row::SitemapTransactions);
        }
        Ok(self
            .writer
            .write_batch(
                Syncing::Deferred { charged: 0 },
                SealedBatch::of(work_items::DomainKeys(keys)),
            )
            .await?)
    }

    /// Keys up to `KEYED_AT_ONCE` unkeyed pending work items using this Run's
    /// gate keying function, writes the domain keys, seals the round, and
    /// returns the keyed items plus whether another round may remain (ADR 0142).
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn key_unkeyed_round(
        &self,
        found: Unkeyed,
    ) -> Result<(Vec<Waiting>, bool), StateError> {
        let unkeyed = self.unkeyed(KEYED_AT_ONCE).await?;
        let read = unkeyed.len();
        if read == 0 {
            return Ok((Vec::new(), false));
        }
        let items: Vec<Waiting> = unkeyed
            .into_iter()
            .map(|(url, waiting)| Waiting {
                key: self.keys.key(&url),
                ..waiting
            })
            .collect();
        let keys: Vec<(String, String)> = items
            .iter()
            .map(|waiting| (waiting.id.clone(), waiting.key.clone()))
            .collect();
        self.key(keys, found).await?;
        self.seal().await?;
        Ok((items, read == KEYED_AT_ONCE))
    }

    /// Keys every unkeyed pending work item in sealed rounds of
    /// `KEYED_AT_ONCE` without offering them to `Admission` (used before
    /// opening in-memory caches on crawl start/resume). Returns whether any
    /// item was keyed.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn key_all_unkeyed(&self, found: Unkeyed) -> Result<bool, StateError> {
        let mut keyed = false;
        loop {
            let (items, more) = self.key_unkeyed_round(found).await?;
            if !items.is_empty() {
                keyed = true;
            }
            if !more {
                return Ok(keyed);
            }
        }
    }

    /// Has the Frontier's memory read the Scope's seeds and the visits the
    /// run file holds, then, on the writer, the learned rules and
    /// identities, the Bounds' counts and whether a trap mark is held, as
    /// the crawl opens, within the memory budget, when it holds the
    /// batches' visits: a lookup it then answers reads nothing (#2169).
    ///
    /// # Errors
    ///
    /// The run file's.
    async fn fill_memory(&self) -> Result<(), StateError> {
        if self.invariants.frontier().unwritten().is_none() {
            return Ok(());
        }
        let invariants = self.invariants.clone();
        self.writer
            .read(move |connection| invariants.frontier().fill_memory(connection))
            .await?;
        let invariants = self.invariants.clone();
        Ok(self
            .writer
            .write_deferred(move |connection| {
                goodfetch_frontier::keep_memory(invariants.frontier(), connection)
            })
            .await?)
    }

    /// The pending work items of `key`, or of every key when `None`, at
    /// most `bound` from each queue. Counts one `F3.lease_reads` when
    /// `for_lease` is true.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn waiting(
        &self,
        key: Option<String>,
        bound: queue_position::PendingBound,
        for_lease: bool,
    ) -> Result<Vec<Waiting>, StateError> {
        if for_lease {
            self.work.count(Row::LeaseReads);
        }
        Ok(self
            .writer
            .read(move |connection| queue_position::waiting(connection, key.as_deref(), bound))
            .await?)
    }

    /// Writes the open batch, at a level that batches attempts, and
    /// answers once it is in the file, so a read that follows sees every
    /// write answered before it (ADR 0142); with none open it writes
    /// nothing.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn seal(&self) -> Result<(), StateError> {
        Ok(self.writer.seal().await?)
    }

    /// How many commits the run file's writer acknowledged: a read that
    /// starts after sees them all.
    pub(super) fn commits(&self) -> u64 {
        *self.writer.commits().borrow()
    }

    /// The IDs of at most `limit` pending work items, counting one
    /// `F3.lease_reads`.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn pending(&self, limit: usize) -> Result<Vec<String>, StateError> {
        self.work.count(Row::LeaseReads);
        Ok(self
            .writer
            .read(move |connection| work_items::pending(connection, limit))
            .await?)
    }

    /// Each pending work item of `ids`, in that order, as its next lease
    /// takes it, read in one read transaction beside the writer, counting one
    /// `F3.lease_reads`: what the run file's committed state holds of it.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn leasable(
        &self,
        ids: Vec<String>,
        continuous: bool,
    ) -> Result<Vec<Leased>, StateError> {
        self.work.count(Row::LeaseReads);
        let work = self.work.clone();
        Ok(self
            .writer
            .read(move |connection| work_items::pending_leases(connection, &ids, &work, continuous))
            .await?)
    }

    /// Each due revisit work item of `ids`, read on a reader without mutating
    /// the run file (used when revisit state spilled from memory, ADR 0139).
    pub(super) async fn leasable_revisits(
        &self,
        ids: Vec<String>,
    ) -> Result<Vec<Leased>, StateError> {
        let work = self.work.clone();
        Ok(self
            .writer
            .read(move |connection| {
                work_items::leasable_revisits(connection, ids.iter().map(String::as_str), &work)
            })
            .await?)
    }

    /// One checkout per bounded schedule window after a spill (ADR 0139).
    pub(super) async fn revisit_due_window(
        &self,
        from: DueKey,
        now_ms: u64,
    ) -> Result<DueWindow, StateError> {
        self.work.count(Row::RevisitsDueWindowReads);
        Ok(self
            .writer
            .read(move |connection| {
                revisit::due_window(connection, None, &from, now_ms, revisit::DUE_WINDOW_LIMIT)
            })
            .await?)
    }

    pub(super) async fn revisit_refill(
        &self,
        key: String,
        from: QueuePosition,
        now_ms: u64,
    ) -> Result<DueWindow<QueuePosition>, StateError> {
        self.work.count(Row::RevisitsDueWindowReads);
        Ok(self
            .writer
            .read(move |connection| revisit::refill_window(connection, &key, from, now_ms))
            .await?)
    }

    /// Queues a claim job for `count` leased work items (journaling `charges`
    /// through `charging` when provided, or deferred on the run-state writer
    /// otherwise); at `run_state.batch.per_attempt` levels (`full`, `fast`,
    /// `periodic`), waits for the claim to land before returning and counts
    /// `F2.page_waits` (ADR 0142).
    pub(super) async fn queue_claim(
        &self,
        charging: Option<(&RunCharging, UnjournaledCharges)>,
        count: usize,
        job: impl FnOnce(&Connection) -> rusqlite::Result<Vec<String>> + Send + 'static,
    ) -> Result<Claim, StateError> {
        let claim: Claim = if let Some((charging, charges)) = charging {
            Box::pin(charging.queue_charged(charges, job).await?)
        } else {
            let place = self.writer.reserve().await?;
            let future = place.write_with(Syncing::Deferred { charged: 0 }, job);
            Box::pin(async move { future.await.map_err(ChargeError::from) })
        };
        if self.writer.per_attempt() {
            // Each claim is in the file before its fetch, as each attempt's
            // own batch promises: one page wait (`F2.page_waits.full`).
            self.waited(count);
            let answered = claim.await;
            Ok(Box::pin(std::future::ready(answered)))
        } else {
            Ok(claim)
        }
    }

    /// Builds a [`crate::attempt_outcome::DiscoveredFeeds`] bundle for feeds
    /// discovered via `<link rel="alternate">` on a committed page, or `None`
    /// when none were discovered.
    pub(super) fn discovered_feeds(
        &self,
        feeds: Vec<String>,
        label: String,
    ) -> Option<crate::attempt_outcome::DiscoveredFeeds> {
        (!feeds.is_empty()).then(|| crate::attempt_outcome::DiscoveredFeeds {
            feeds,
            label,
            egress: Arc::clone(&self.egress),
            invariants: self.invariants.shared_frontier(),
            keys: self.keys.clone(),
        })
    }

    /// How the sitemap's fetch `attempt` ends once its `document` is read:
    /// its entries admitted under the Run's domain policy and within its
    /// invariants (ADR 0093), each keyed as it is added, in its outcome's
    /// one job, so its read asks the writer for no write of its own.
    pub(super) fn source_read(
        &self,
        attempt: AttemptKey<String>,
        document: crate::attempt_outcome::SourceDocument,
        options: crate::attempt_outcome::SourceReadOptions,
    ) -> Ending {
        Ending::Source {
            attempt,
            egress: Arc::clone(&self.egress),
            invariants: self.invariants.shared_frontier(),
            document,
            options: Box::new(options),
            keys: self.keys.clone(),
            work: self.work.clone(),
        }
    }

    /// Queues `outcome`, an ended attempt's, as one job of the run-state
    /// writer (ADR 0138), now, in the loop's order, and answers the job,
    /// which the loop waits for with the others it queued beside it. At a
    /// level that batches attempts, it rides the open batch and is
    /// answered once in it (ADR 0142).
    pub(super) async fn end(&self, outcome: Outcome) -> QueuedEnd {
        let recorder = self.recorder.clone();
        let batch_enabled = self.batch_enabled.load(Ordering::Relaxed);
        match self.writer.reserve().await {
            Ok(place) => {
                let commits = self.writer.commits();
                let written = place.write_counting(ATTEMPT_ENDED, move |connection| {
                    let commits = *commits.borrow();
                    if let Some(recorder) = recorder.as_ref() {
                        recorder.flush_staged(connection)?;
                    }
                    let written = outcome.write_with_batch(connection, batch_enabled)?;
                    let bytes = written.bytes;
                    Ok((
                        Ran {
                            answer: written,
                            commits,
                        },
                        bytes,
                    ))
                });
                Box::pin(async move { written.await.map_err(StateError::from) })
            }
            Err(error) => Box::pin(std::future::ready(Err(error.into()))),
        }
    }

    /// Ends `attempt` `unsuccessful` at `ended_at`, in a job of its own:
    /// one whose outcome's job failed. It rides as an outcome does. Answers
    /// how it ended, and what that changed of the crawl's requests by
    /// state.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn end_lost(
        &self,
        attempt: AttemptKey<String>,
        unsuccessful: Unsuccessful,
        ended_at: SystemTime,
    ) -> Result<Ran<(Ended, Changed)>, StateError> {
        let batch_enabled = self.batch_enabled.load(Ordering::Relaxed);
        Ok(self
            .writer
            .write_with(
                ATTEMPT_ENDED,
                self.ran(move |connection| {
                    let mut changed = Changed::default();
                    let ended = attempt_outcome::end(
                        &mut EndWrite {
                            connection,
                            ended_at,
                            changed: &mut changed,
                        },
                        attempt.borrowed(),
                        unsuccessful,
                    )?;
                    if batch_enabled
                        && matches!(
                            ended,
                            Ended::Unsuccessful {
                                ended: true,
                                again: Again::Not,
                                ..
                            }
                        )
                    {
                        batch::record_work_item_outcome(connection, &attempt.work_item)?;
                    }
                    Ok((ended, changed.with_sitemaps(connection)?))
                }),
            )
            .await?)
    }

    /// A refusal claims and ends the admission in one job. A pending
    /// retry may still have the previous visit in the writer's open batch.
    pub(super) async fn end_unsent(
        &self,
        unsent: Vec<Refusal>,
        ended_at: SystemTime,
        on_error: Option<impl Fn(&str) -> Option<u64> + Send + 'static>,
    ) -> Result<Ran<RefusedItems>, StateError> {
        let ended = Syncing::Attempt {
            ended: u64::try_from(unsent.len()).unwrap_or(u64::MAX),
            bytes: 0,
        };
        let batch_enabled = self.batch_enabled.load(Ordering::Relaxed);
        let work = self.work.clone();
        let now_ms = revisit::timestamp_ms(ended_at);
        Ok(self
            .writer
            .write_with(
                ended,
                self.ran(move |connection| {
                    let mut result = RefusedItems::default();
                    let mut previous = on_error
                        .as_ref()
                        .map(|_| revisit::previous_visits(connection))
                        .transpose()?;
                    for Refusal {
                        id,
                        failure,
                        scheduled,
                        until,
                    } in unsent
                    {
                        let mut leased = if scheduled {
                            let Some(mut item) =
                                work_items::lease_due(connection, &id, now_ms, &work)?
                            else {
                                continue;
                            };
                            item.reopen(&mut result.changed);
                            item
                        } else {
                            let Some(mut item) =
                                work_items::lease(connection, std::slice::from_ref(&id))?.pop()
                            else {
                                continue;
                            };
                            if let Some(read) = &mut previous {
                                item.revisit_row = read(&id)?;
                            }
                            item
                        };
                        let code = failure.code.clone();
                        if !work_items::end(
                            connection,
                            &id,
                            leased.lease_epoch,
                            Unsuccessful::Failed(failure),
                            ended_at,
                            &mut result.changed,
                        )? {
                            continue;
                        }
                        if batch_enabled {
                            batch::record_work_item_outcome(connection, &id)?;
                        }
                        if let (Some(mut row), Some(delay)) = (leased.revisit_row.take(), &on_error)
                        {
                            if let Some(ms) = delay(&leased.crawl_request.label) {
                                row.after_error(now_ms, ms, Some(revisit::timestamp_ms(until)));
                            } else {
                                row.next_visit_at = None;
                            }
                            attempt_outcome::write_revisit(connection, &row)?;
                            result
                                .visits
                                .push((leased, row, (OutcomeKind::Failed, code)));
                        }
                        result.ended.push(id);
                    }
                    result.changed = result.changed.with_sitemaps(connection)?;
                    Ok(result)
                }),
            )
            .await?)
    }

    /// `job`, answering with how many commits the writer had acknowledged
    /// as it began to run (#2679).
    fn ran<T>(
        &self,
        job: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> impl FnOnce(&Connection) -> rusqlite::Result<Ran<T>> + Send + 'static {
        let commits = self.writer.commits();
        move |connection| {
            let commits = *commits.borrow();
            Ok(Ran {
                answer: job(connection)?,
                commits,
            })
        }
    }

    /// Writes `counted`, the tier choices' counts the run file has not
    /// heard of, in a batch of their own: no lease follows the last draws
    /// to carry them.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn count(&self, counted: Counted) -> Result<(), StateError> {
        Ok(self
            .writer
            .write_batch(Syncing::Deferred { charged: 0 }, SealedBatch::of(counted))
            .await?)
    }

    /// Closes the crawl's intake when no work item is pending or leased,
    /// and answers, once it closed, what cut the crawl short of its scope,
    /// its bounds and caps as its Completeness reasons, in one job that
    /// first writes `counted` and gives back each work item still leased,
    /// whose attempt ended with its outcome unwritten: retried while it
    /// has retries left of `retry_max`, else failed with `unwritten`, at
    /// `ended_at`, which it answers as what it changed of the crawl's
    /// requests by state. The job first teaches what the crawl noted for
    /// the Frontier, in a savepoint of its own, so a rule it stops gives
    /// back its requests before the crawl is judged drained; the loop hears
    /// of them as of any batch end's. The job reads what cut the crawl on
    /// the writer's connection, which holds every batch, so the crawl's
    /// end needs no seal (ADR 0142). Its answer promises nothing outside
    /// (#2117): the Run's end, which follows it, syncs.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn close_if_drained(
        &self,
        counted: Counted,
        (unwritten, retry_max): (Failure, u32),
        ended_at: SystemTime,
    ) -> Result<(Option<Vec<CompletenessReason>>, Changed), StateError> {
        let (intake, teacher) = (self.intake.clone(), Arc::clone(&self.teacher));
        let batch_enabled = self.batch_enabled.load(Ordering::Relaxed);
        Ok(self
            .writer
            .write_deferred(move |connection| {
                teacher.teach_apart(connection)?;
                counted.write(&BatchWriter::over(connection))?;
                // No attempt is in flight: a work item still leased is
                // one whose attempt ended with its outcome unwritten. It
                // is retried or fails before the crawl may finish.
                let mut changed = Changed::default();
                let recovered = work_items::recover_drained_leases(
                    connection,
                    &unwritten,
                    retry_max,
                    ended_at,
                    &mut changed,
                )?;
                if batch_enabled && recovered > 0 {
                    batch::record_missing_outcomes(connection)?;
                }
                let short = if intake.close_if_drained(connection)? {
                    Some(completeness::short_of_scope(connection)?)
                } else {
                    None
                };
                Ok((short, changed.with_sitemaps(connection)?))
            })
            .await?)
    }

    /// Returns the leased work items to pending, without counting them.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn release(&self) -> Result<(), StateError> {
        Ok(self.writer.write(work_items::release_leases).await?)
    }

    /// Writes `journal`, what the per-domain queues changed. A domain's
    /// hold or backoff joins the next group that syncs (ADR 0138's note of
    /// #1926).
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(super) async fn journal(&self, journal: Journal) -> Result<(), StateError> {
        Ok(self
            .writer
            .write_batch(Syncing::Deferred { charged: 0 }, journal)
            .await?)
    }

    /// Exports moving `domains` from the sealed run file without deleting
    /// source rows pre-RPC and reads the current [`Tally`] (ADR 0054, ADR 0142,
    /// #4475). Source rows are removed post-ack by
    /// [`crate::CrawlRuntime::commit_drained_domain`].
    pub(super) async fn export_and_remove_domains(
        &self,
        domains: Vec<String>,
    ) -> Result<(Vec<crate::partition::DomainHandoffSnapshot>, Tally), StateError> {
        Ok(self
            .writer
            .write(move |connection| {
                let snapshots = work_items::export_domains(connection, &domains)?;
                let tally = Tally::read(connection)?;
                Ok((snapshots, tally))
            })
            .await?)
    }

    /// Persists durable `__goodfetch_held_incoming` sentinels for `domains`.
    pub(super) async fn mark_held_incoming_domains(
        &self,
        domains: Vec<String>,
    ) -> Result<(), StateError> {
        Ok(self
            .writer
            .write(move |connection| {
                crate::partition::mark_held_incoming_domains(
                    connection,
                    domains.iter().map(String::as_str),
                )
            })
            .await?)
    }

    /// Clears durable `__goodfetch_held_incoming` sentinels for `domains`.
    pub(super) async fn clear_held_incoming_domains(
        &self,
        domains: Vec<String>,
    ) -> Result<(), StateError> {
        Ok(self
            .writer
            .write(move |connection| {
                crate::partition::clear_held_incoming_domains(connection, &domains)
            })
            .await?)
    }

    /// Atomically clears both `__goodfetch_held_incoming` and stale
    /// `__goodfetch_draining_out` sentinels for `domain_key` in one SQLite write.
    pub(super) async fn activate_domain_sentinels(
        &self,
        domain_key: String,
    ) -> Result<(), StateError> {
        Ok(self
            .writer
            .write(move |connection| {
                let slice = std::slice::from_ref(&domain_key);
                crate::partition::clear_held_incoming_domains(connection, slice)?;
                crate::partition::clear_draining_out_domains(connection, slice)
            })
            .await?)
    }

    /// Persists the durable `__goodfetch_draining_out` sentinel for `domain_key`.
    pub(super) async fn mark_draining_out_domain(
        &self,
        domain_key: String,
    ) -> Result<(), StateError> {
        Ok(self
            .writer
            .write(move |connection| {
                crate::partition::mark_draining_out_domain(connection, &domain_key)
            })
            .await?)
    }

    /// Clears durable `__goodfetch_draining_out` sentinels for `domains`.
    pub(super) async fn clear_draining_out_domains(
        &self,
        domains: Vec<String>,
    ) -> Result<(), StateError> {
        Ok(self
            .writer
            .write(move |connection| {
                crate::partition::clear_draining_out_domains(connection, &domains)
            })
            .await?)
    }

    /// Deletes source rows for post-ack drained `domain_key`, preserving any
    /// newer-epoch `__goodfetch_held_incoming` sentinel when requested.
    pub(super) async fn remove_drained_domain(
        &self,
        domain_key: String,
        preserve_held_incoming: bool,
    ) -> Result<work_items::DrainedDomain, StateError> {
        Ok(self
            .writer
            .write(move |connection| {
                if preserve_held_incoming {
                    work_items::remove_drained_domain_preserving_held(connection, &domain_key)
                } else {
                    work_items::remove_drained_domain(connection, &domain_key)
                }
            })
            .await?)
    }

    /// The crawl's shared [`Invariants`].
    pub(super) fn invariants(&self) -> &Invariants {
        &self.invariants
    }

    /// How this crawl keys request URLs into per-domain queues.
    pub(super) fn keys(&self) -> &Keys {
        &self.keys
    }

    /// Lists every distinct domain key persisted in the sealed run file
    /// (ADR 0054 and ADR 0142).
    pub(super) async fn distinct_domains(&self) -> Result<Vec<String>, StateError> {
        Ok(self.writer.write(work_items::distinct_domains).await?)
    }

    /// The [`PartitionRouter`] attached to this crawl's invariants, if this Run
    /// is a Partition of a Partitioned crawl (ADR 0054).
    pub(super) fn partition_router(
        &self,
    ) -> Option<&std::sync::Arc<dyn crate::partition::PartitionRouter>> {
        self.invariants.partition_router()
    }

    /// Installs a handed-off domain's seen fingerprints, pending URLs, and
    /// per-domain state into this Partition's run file (ADR 0054).
    pub(super) async fn install_domain_handoff(
        &self,
        snapshot: crate::partition::DomainHandoffSnapshot,
    ) -> Result<work_items::InstalledHandoff, StateError> {
        let keys = self.keys.clone();
        let invariants = self.invariants.clone();
        Ok(self
            .writer
            .write(move |connection| {
                let mut positions = Positions::keying(connection, keys)?;
                work_items::install_domain_handoff(
                    connection,
                    &mut positions,
                    &invariants,
                    &snapshot,
                )
            })
            .await?)
    }
}

/// What the admission that ran with `positions` in `connection`'s
/// transaction gave the crawl: the work items it added, keyed, and what
/// adding them changed of the crawl's requests by state.
fn given(connection: &Connection, positions: &mut Positions) -> rusqlite::Result<Given> {
    let mut changed = Changed::default();
    let added = work_items::leasable_added(connection, &changed.adds(positions))?;
    Ok((added, changed.with_sitemaps(connection)?))
}

/// Answers `answer` with what its job `written` answered, and gives what
/// the job gave the crawl, nothing when it failed; a task that is gone is
/// answered nothing.
fn answered<T>(answer: asks::Written<T>, written: Result<(T, Given), RunStateError>) -> Given {
    let (answered, given) = match written {
        Ok((answered, given)) => (Ok(answered), given),
        Err(error) => (Err(error.into()), Given::default()),
    };
    drop(answer.send(answered));
    given
}
