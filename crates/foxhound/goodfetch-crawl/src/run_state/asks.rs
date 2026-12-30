//! What other tasks ask of the crawl's Run state (ADR 0142). The delivery
//! loop is the actor that owns it and its only caller, so every other task
//! reaches it in one message on the loop's bounded mailbox: a seed added
//! to the running crawl, a handler's enqueue, a program's links batch, a
//! re-admission of the failures, and a redirect hop's check against the
//! visited set with the record of its chain's end. None of them queues a
//! job with the run-state writer itself.
//!
//! The visited set and the pending work items are still the run file's
//! (#2167), so the loop answers from the file, in a job of the run-state
//! writer it queues in its own order among the claims and the outcomes.
//!
//! - What an attempt stages, a handler's enqueue, a program's links batch
//!   or a seed its attempt adds, and a redirect hop's question give the
//!   crawl no work item yet: the loop takes the job's place in the
//!   writer's queue and answers with the job, which the asking task waits
//!   for and the loop does not.
//! - What gives the crawl work with no attempt, a seed or a batch of
//!   seeds added to the running crawl and a re-admission, the loop waits
//!   for itself, as it waited for the keys it wrote of them before: each
//!   work item is keyed as it is added, so the loop offers it to its
//!   domain's queue as soon as it is written, writes no key apart, and
//!   then answers. The call is answered once its change is written.
//!
//! A redirect hop costs its page's task one round trip, counted as
//! `F3.hop_round_trips`, and its chain's end one more, counted as
//! `F3.hop_round_trips.end` (#2246). The end's record does not fold into
//! the attempt's outcome: it is made before the handler runs, which a
//! chain that reached another request's page never does (ADR 0120).
//! Neither promises anything outside, so neither is synced: the attempt's
//! outcome syncs them (ADR 0138's note of #1926).
//!
//! An attempt that escalates from a Session's own transport asks the loop
//! for a Session whose client is its browser, to run again in (#2416):
//! memory answers it, with a draw of the pool as a lease's are, and no job
//! of the run-state writer. It costs its attempt one round trip, counted
//! as `F3.actor_round_trips`; an attempt that does not escalate across
//! clients asks nothing.
//!
//! In a crawl with a before-request Hook, each attempt also asks the loop
//! for its request's Permit once those Hooks returned (#2905): the loop
//! answers from the crawl's admission, with no job of the run-state
//! writer, at one more round trip counted as `F3.actor_round_trips`. A
//! crawl with no such Hook takes each Permit as it leases and asks
//! nothing.

use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::CallError;
use goodfetch_engine::admission::PermitAnswer;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::run_state::RunStateError;
use goodfetch_fetch_tier::{ChainHop, Gating, HopAnswer, HopChecks};
use goodfetch_frontier::Hop;
use goodfetch_protocol::foxhound::batch::{BatchInput, InputPosition};
use goodfetch_protocol::foxhound::crawl::Seed;
use goodfetch_protocol::foxhound::frontier::{Enqueued, EnqueuedLinks, SeedAttempt};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::run::RunId;
use goodfetch_session_pool::{PoolKey, PoolSettings};
use tokio::sync::{mpsc, oneshot};

use super::admission::{Enqueue, LinksBatch};
use super::{DrawnSession, StateError};
use crate::batch_ledger::{BatchAdmitResult, CallerAuthority};
use crate::labels;
use crate::partition::{DomainHandoffSnapshot, TransferredCrawlRequest};
use crate::work_items::AttemptKey;

/// How many questions wait in the loop's mailbox before the next task
/// waits to send its own.
const MAILBOX: usize = 64;

/// The job the loop queued for a question, which the asking task waits
/// for.
pub(super) type Queued<T> = Pin<Box<dyn Future<Output = Result<T, StateError>> + Send>>;

/// Where the loop answers a question with its job.
pub(super) type Answering<T> = oneshot::Sender<Queued<T>>;

/// Where the loop answers a question whose job it waited for itself.
pub(super) type Written<T> = oneshot::Sender<Result<T, StateError>>;

/// What an admission staged with an attempt answers: `None` once the
/// attempt ended, else its answer or the call's own refusal.
pub(crate) type Staged<T> = Option<Result<T, CallError>>;

/// What a page's task asks of a redirect hop.
#[derive(Clone, Copy)]
pub(crate) enum HopAsk {
    /// Where the hop leads its request.
    Check,
    /// Where a route or Hook rewrite leads its request (scope and domain
    /// policy only, no duplicate check).
    Rewrite,
    /// That its chain ended on it.
    Reached,
}

/// One message to the loop: a question its Run state answers, a request's
/// Permit, or a Partition handoff control command (ADR 0054).
pub(crate) enum Message {
    /// A question its Run state answers.
    Question(Question),
    /// The Permit of a request admitted with none, asked for once its
    /// before-request Hooks returned (#2905).
    Permit(PermitAsk),
    /// Releases the lead Permit of a request on hop 0 redirect before hop 1
    /// acquires its own Permit (ADR 0118; #4851).
    ReleaseLeadPermit {
        id: String,
        key: String,
        answer: oneshot::Sender<()>,
    },
    /// A Partition handoff command (fence/drain, hold incoming, install, or
    /// unfence domains, ADR 0054).
    Partition(PartitionCommand),
}

/// Partition handoff commands executed directly by the delivery loop that owns
/// the crawl's Run state and Admission gate (ADR 0054 and ADR 0142).
pub(crate) enum PartitionCommand {
    /// Synchronously fences `domains` in the Admission gate so no new fetch
    /// can start for them (ADR 0054).
    FenceDomains {
        domains: Vec<String>,
        answer: oneshot::Sender<Result<(), StateError>>,
    },
    /// Stops admitting `domains`, waits for their in-flight requests to end,
    /// seals the open Run-state batch, extracts pending URLs, seen
    /// fingerprints, and per-domain state, and removes them from this
    /// Partition.
    FenceAndDrain {
        domains: Vec<String>,
        answer: oneshot::Sender<Result<Vec<DomainHandoffSnapshot>, StateError>>,
    },
    /// Fences `domains` on a receiving Partition before handoff completes so
    /// no request for them is admitted before acknowledgement.
    HoldIncoming {
        domains: Vec<String>,
        answer: oneshot::Sender<Result<(), StateError>>,
    },
    /// Installs one moving domain's seen fingerprints, pending URLs, and
    /// per-domain state into this Partition's Run state while keeping the
    /// domain fenced until unfenced after acknowledgement.
    InstallHandoff {
        snapshot: Box<DomainHandoffSnapshot>,
        answer: oneshot::Sender<Result<usize, StateError>>,
    },
    /// Lifts the handoff fence on `domains` after acknowledgement: clears
    /// durable `__goodfetch_held_incoming` sentinels, lifts in-memory holds,
    /// restores queued prefixes, and unfences `Admission` in one actor turn
    /// (ADR 0054, #5204).
    Unfence {
        domains: Vec<String>,
        answer: oneshot::Sender<Result<(), StateError>>,
    },
    /// Activates `domain_key` after handoff or `runs adopt`: atomically clears
    /// both durable `__goodfetch_held_incoming` and stale `__goodfetch_draining_out`
    /// sentinels, lifts both in-memory fences, restores queued prefixes, and
    /// unfences `Admission` in one actor turn (#4512, #5204).
    ActivateDomain {
        domain_key: String,
        answer: oneshot::Sender<Result<(), StateError>>,
    },
    /// Clears a stale `draining_out` fence for `domain_key` without deleting
    /// live domain rows, optionally preserving a newer-epoch `held_incoming`
    /// fence across SQLite, `Invariants`, `PartitionHandoffs`, and `Admission`
    /// (#4512, #5204).
    ClearDrainingOut {
        domain_key: String,
        preserve_held_incoming: bool,
        answer: oneshot::Sender<Result<(), StateError>>,
    },
    /// Persists the durable `__goodfetch_draining_out` sentinel and marks
    /// `domain_key` draining out in `Invariants` and `Admission` in one actor
    /// turn (#4475, #4502, #5204).
    MarkDrainingOutDurable {
        domain_key: String,
        answer: oneshot::Sender<Result<(), StateError>>,
    },
    /// Rolls back `draining_out` on a surviving source Partition: attempts to
    /// clear durable `__goodfetch_draining_out` sentinels and lifts in-memory
    /// and `Admission` fences even if the SQLite clear fails, returning any
    /// SQLite error to the caller (#4475, #5204).
    RollbackDrained {
        domains: Vec<String>,
        answer: oneshot::Sender<Result<(), StateError>>,
    },
    /// Commits a post-ack drained domain's source-side deletion in one actor
    /// turn: deletes pending rows and sentinels in SQLite (preserving
    /// `__goodfetch_held_incoming` when `preserve_held_incoming` is true),
    /// evicts deleted pending visits from `UnwrittenVisits`, updates
    /// `Invariants`, drops gate and pending caches, applies tally deltas, and
    /// wakes the delivery loop (#4475, #4512, #5204).
    CommitDrained {
        domain_key: String,
        preserve_held_incoming: bool,
        answer: oneshot::Sender<Result<(), StateError>>,
    },
    /// Seals the open Run-state batch and lists every distinct domain key known
    /// in memory (`Admission`, undrawn items) or in `run.sqlite` (`work_items`,
    /// `partition_domain_state`) so membership changes never miss dynamically
    /// discovered or unsealed domains (ADRs 0054 and 0142).
    SealAndListDomains {
        answer: oneshot::Sender<Result<Vec<String>, StateError>>,
    },
    /// Admits forwarded Crawl requests on the delivery loop only when none of
    /// their domains are fenced (`held_incoming`, `draining_out`, or in
    /// `pending_drains`), refusing fenced domains with retryable `RUN_BUSY`
    /// (ADRs 0054 and 0093, #4478).
    AdmitForwarded {
        requests: Vec<TransferredCrawlRequest>,
        answer: oneshot::Sender<Result<Result<usize, CallError>, StateError>>,
    },
}

/// The Permit of the request `id` of `key`, which the loop answers from
/// the crawl's admission ([`goodfetch_engine::admission::Admission::permit`]).
pub(crate) struct PermitAsk {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) answer: oneshot::Sender<PermitAnswer>,
}

/// A question the crawl's Run state answers: one the run file answers, or
/// an escalated attempt's draw, which memory answers. A stored question is
/// boxed: it is the larger variant, more than twice the other on Windows.
pub(crate) enum Question {
    /// Only the calling future owns the reservation. A dropped caller
    /// invalidates even a message that the mailbox has yet to deliver.
    Lend {
        request: Weak<LendRequest>,
        phase: LendPhase,
    },
    /// A question the run file answers.
    Stored(Box<Ask>),
    /// The draw of a Session for an escalated attempt.
    Escalated {
        escalated: Escalated,
        answer: oneshot::Sender<DrawnSession>,
    },
}

pub(crate) struct LendRequest {
    pub(crate) session: Option<SessionId>,
    pub(crate) attempt: AttemptKey<String>,
    pub(crate) lease: Arc<dyn LeaseCheck>,
}

pub(crate) enum LendPhase {
    Reserve(oneshot::Sender<()>),
    Bound(oneshot::Sender<Result<(), RunStateError>>),
}

/// The draw of a Session whose client is its browser, for an attempt that
/// escalated from a Session's own transport (#2416): from the pool `pool`
/// of the crawl's `labels`, for a request on `domain_key` to `host`, under
/// the Run's pool `settings` at `now`, holding `place`, the browser-page
/// place its page takes (#2178).
pub(crate) struct Escalated {
    pub(crate) attempt: AttemptKey<String>,
    pub(crate) labels: std::sync::Arc<labels::Declared>,
    pub(crate) pool: PoolKey,
    pub(crate) domain_key: String,
    pub(crate) host: String,
    pub(crate) settings: PoolSettings,
    pub(crate) now: SystemTime,
    pub(crate) place: goodfetch_fetch_tier::HeldPlace,
}

/// A question the run file answers.
pub(crate) enum Ask {
    /// A seed added to the running crawl with no attempt. `None` once the
    /// crawl closed its intake.
    Seed {
        seed: Seed,
        answer: Written<Option<Result<Enqueued, CallError>>>,
    },
    /// A seed a handler's attempt adds, staged with it. `None` once the
    /// crawl closed its intake.
    StagedSeed {
        seed: Seed,
        attempt: SeedAttempt,
        answer: Answering<Option<Staged<Enqueued>>>,
    },
    /// A batch of seeds added to the running crawl, admitted together.
    /// `None` once the crawl closed its intake.
    Seeds {
        seeds: Vec<Seed>,
        answer: Written<Option<Result<Vec<Enqueued>, CallError>>>,
    },
    /// A batch of transferred Crawl requests forwarded from another Partition,
    /// admitted through Frontier scope/bounds/dedup on their owning Partition.
    /// `None` once the crawl closed its intake.
    Forwarded {
        requests: Vec<TransferredCrawlRequest>,
        answer: Written<Option<Result<Vec<Enqueued>, CallError>>>,
    },
    /// A batch of seeds a handler's attempt adds, staged with it. `None`
    /// once the crawl closed its intake.
    StagedSeeds {
        seeds: Vec<Seed>,
        attempt: SeedAttempt,
        answer: Answering<Option<Staged<Vec<Enqueued>>>>,
    },
    /// A handler's enqueue, staged with its attempt.
    Enqueue {
        enqueue: Enqueue,
        answer: Answering<Staged<Enqueued>>,
    },
    /// A program's links batch, staged with its attempt.
    Links {
        links: LinksBatch,
        answer: Answering<Staged<EnqueuedLinks>>,
    },
    /// The re-admission of every failure, and with `blocked` of every
    /// blocked request. `None` once the crawl closed its intake.
    Readmit {
        blocked: bool,
        answer: Written<Option<Result<u64, CallError>>>,
    },
    /// Appends inputs to an open live batch Run, linearized through
    /// `Intake::admitting`. `None` once intake closed.
    BatchAppend {
        run_id: RunId,
        inputs: Vec<BatchInput>,
        caller: CallerAuthority,
        answer: Written<Option<Result<BatchAdmitResult, CallError>>>,
    },
    /// Re-admits failed (and optionally blocked) work items for specific batch
    /// positions while live, linearized through `Intake::admitting`.
    BatchRetry {
        run_id: RunId,
        positions: Vec<InputPosition>,
        blocked: bool,
        caller: CallerAuthority,
        answer: Written<Option<BatchRetryOutcome>>,
    },
    /// A redirect hop's question.
    Hop {
        hop: ChainHop,
        asks: HopAsk,
        answer: Answering<Hop>,
    },
}

/// Outcome of a live `batch.retry` job: `(retried_requests, retried_positions)`.
pub(crate) type BatchRetryOutcome = Result<(u64, Vec<InputPosition>), CallError>;

/// The other tasks' side of the mailbox: what a live crawl's calls, and
/// its pages' redirect chains, ask its Run state through.
#[derive(Clone)]
pub(crate) struct Asking {
    work: CountedWork,
    mailbox: mpsc::Sender<Message>,
}

/// The loop's side of the mailbox.
pub(crate) struct Asked(mpsc::Receiver<Message>);

/// The mailbox of a crawl whose counted work `work` counts: the handle
/// other tasks ask through, and the loop's side.
pub(crate) fn mailbox(work: CountedWork) -> (Asking, Asked) {
    let (mailbox, asked) = mpsc::channel(MAILBOX);
    (Asking { work, mailbox }, Asked(asked))
}

impl Asked {
    /// The next question a task asks; none once no task can ask.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future takes no question out of the mailbox.
    pub(crate) async fn next(&mut self) -> Option<Message> {
        self.0.recv().await
    }
}

impl Question {
    /// Whether this question admits new seeds directly (`run.add_seed` / `run.add_seeds`).
    pub(crate) fn is_seeding(&self) -> bool {
        matches!(
            self,
            Self::Stored(ask) if matches!(ask.as_ref(), Ask::Seed { .. } | Ask::Seeds { .. })
        )
    }
}

impl Asking {
    /// Only a loan needs a second message, once binding actually succeeded.
    async fn lend(
        &self,
        request: &Arc<LendRequest>,
        phase: LendPhase,
    ) -> Result<(), RunStateError> {
        self.work.count(Row::ActorRoundTrips);
        self.mailbox
            .send(Message::Question(Question::Lend {
                request: Arc::downgrade(request),
                phase,
            }))
            .await
            .map_err(|_| RunStateError::Closed)
    }

    /// Sends the loop the question `ask`; `Closed` once the loop ended.
    async fn send(&self, ask: Ask) -> Result<(), StateError> {
        self.mailbox
            .send(Message::Question(Question::Stored(Box::new(ask))))
            .await
            .map_err(|_| StateError::Closed)
    }

    /// Asks the loop the question `ask` makes of where it is answered,
    /// and waits for the job the loop queued for it. `Closed` once the
    /// loop ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future once the question is sent does not withdraw its
    /// job.
    async fn staged<T>(&self, ask: impl FnOnce(Answering<T>) -> Ask) -> Result<T, StateError> {
        let (answer, answered) = oneshot::channel();
        self.send(ask(answer)).await?;
        answered.await.map_err(|_| StateError::Closed)?.await
    }

    /// Asks the loop the question `ask` makes of where it is answered,
    /// and waits for its answer, which the loop gives once the question's
    /// job is written. `Closed` once the loop ended.
    ///
    /// # Cancel safety
    ///
    /// As [`Asking::staged`]'s.
    async fn written<T>(&self, ask: impl FnOnce(Written<T>) -> Ask) -> Result<T, StateError> {
        let (answer, answered) = oneshot::channel();
        self.send(ask(answer)).await?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Adds `seed` to the running crawl, staged with `attempt` when a
    /// handler's attempt adds it; `None` once the crawl closed its intake.
    ///
    /// # Errors
    ///
    /// `Closed` once the crawl ended, else the run file's.
    pub(crate) async fn seed(
        &self,
        seed: Seed,
        attempt: Option<SeedAttempt>,
    ) -> Result<Option<Staged<Enqueued>>, StateError> {
        match attempt {
            Some(attempt) => {
                self.staged(|answer| Ask::StagedSeed {
                    seed,
                    attempt,
                    answer,
                })
                .await
            }
            None => Ok(self
                .written(|answer| Ask::Seed { seed, answer })
                .await?
                .map(Some)),
        }
    }

    /// Adds `seeds` to the running crawl in one job (staged with `attempt`
    /// when named); `None` once the crawl closed its intake.
    ///
    /// # Errors
    ///
    /// As [`Asking::seed`]'s.
    pub(crate) async fn seeds(
        &self,
        seeds: Vec<Seed>,
        attempt: Option<SeedAttempt>,
    ) -> Result<Option<Staged<Vec<Enqueued>>>, StateError> {
        match attempt {
            Some(attempt) => {
                self.staged(|answer| Ask::StagedSeeds {
                    seeds,
                    attempt,
                    answer,
                })
                .await
            }
            None => Ok(self
                .written(|answer| Ask::Seeds { seeds, answer })
                .await?
                .map(Some)),
        }
    }

    /// Stages `enqueue` with its attempt.
    ///
    /// # Errors
    ///
    /// As [`Asking::seed`]'s.
    pub(crate) async fn enqueue(&self, enqueue: Enqueue) -> Result<Staged<Enqueued>, StateError> {
        self.staged(|answer| Ask::Enqueue { enqueue, answer }).await
    }

    /// Stages the batch `links` with its attempt.
    ///
    /// # Errors
    ///
    /// As [`Asking::seed`]'s.
    pub(crate) async fn links(
        &self,
        links: LinksBatch,
    ) -> Result<Staged<EnqueuedLinks>, StateError> {
        self.staged(|answer| Ask::Links { links, answer }).await
    }

    /// Re-admits every failure, and with `blocked` every blocked request,
    /// and answers how many; `None` once the crawl closed its intake. None
    /// is re-admitted, with `label_unknown`, when one names a Label the
    /// crawl no longer declares.
    ///
    /// # Errors
    ///
    /// As [`Asking::seed`]'s.
    pub(crate) async fn readmit(
        &self,
        blocked: bool,
    ) -> Result<Option<Result<u64, CallError>>, StateError> {
        self.written(|answer| Ask::Readmit { blocked, answer })
            .await
    }

    /// Appends `inputs` to a live batch Run while intake is open; `None` once
    /// the crawl closed its intake.
    ///
    /// # Errors
    ///
    /// As [`Asking::seed`]'s.
    pub(crate) async fn batch_append(
        &self,
        run_id: RunId,
        inputs: Vec<BatchInput>,
        caller: CallerAuthority,
    ) -> Result<Option<Result<BatchAdmitResult, CallError>>, StateError> {
        self.written(|answer| Ask::BatchAppend {
            run_id,
            inputs,
            caller,
            answer,
        })
        .await
    }

    /// Re-admits failed (and with `blocked`, blocked) batch positions on a live
    /// batch Run; `None` once the crawl closed its intake.
    ///
    /// # Errors
    ///
    /// As [`Asking::seed`]'s.
    pub(crate) async fn batch_retry(
        &self,
        run_id: RunId,
        positions: Vec<InputPosition>,
        blocked: bool,
        caller: CallerAuthority,
    ) -> Result<Option<Result<(u64, Vec<InputPosition>), CallError>>, StateError> {
        self.written(|answer| Ask::BatchRetry {
            run_id,
            positions,
            blocked,
            caller,
            answer,
        })
        .await
    }

    /// Asks the loop for a Session whose client is its browser, drawn as
    /// `escalated` says, for an attempt that escalated from a Session's own
    /// transport, and waits for it: one round trip. `Closed` once the loop
    /// ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before the loop answers leaves its Session with
    /// the loop, which settles it as it finds no one waits for it.
    pub(crate) async fn escalated(&self, escalated: Escalated) -> Result<DrawnSession, StateError> {
        self.work.count(Row::ActorRoundTrips);
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Question(Question::Escalated { escalated, answer }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)
    }

    /// Asks the loop for the Permit of the request `id` of `key`, admitted
    /// with none, once its before-request Hooks returned, and waits for its
    /// answer: one round trip (#2905). `Closed` once the loop ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before the loop answers may leave a Permit
    /// taken, which the request's end gives back.
    pub(crate) async fn permit(&self, id: String, key: String) -> Result<PermitAnswer, StateError> {
        self.work.count(Row::ActorRoundTrips);
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Permit(PermitAsk { id, key, answer }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)
    }

    /// Asks the loop `asks` of `hop` and waits for its answer: one round
    /// trip. The fetch tier's own error: `Closed` once the loop ended.
    async fn hop(&self, hop: ChainHop, asks: HopAsk) -> Result<Hop, RunStateError> {
        self.work.count(match asks {
            HopAsk::Check | HopAsk::Rewrite => Row::HopRoundTrips,
            HopAsk::Reached => Row::HopEndRoundTrips,
        });
        self.staged(|answer| Ask::Hop { hop, asks, answer })
            .await
            .map_err(StateError::run_file)
    }

    /// Synchronously fences `domains` in the Admission gate so no new fetch can
    /// start for them while in-flight fetches drain (ADR 0054).
    pub(crate) async fn fence_domains(&self, domains: Vec<String>) -> Result<(), StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::FenceDomains {
                domains,
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Fences `domains`, waits for in-flight requests to end, seals the open
    /// Run-state batch, extracts pending URLs, seen fingerprints and
    /// per-domain state, and removes them from this Partition (ADR 0054).
    pub(crate) async fn fence_and_drain_domains(
        &self,
        domains: Vec<String>,
    ) -> Result<Vec<DomainHandoffSnapshot>, StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::FenceAndDrain {
                domains,
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Reserves room for the incoming hold before a Partition map is written.
    pub(crate) async fn reserve_incoming_hold(
        &self,
    ) -> Result<mpsc::OwnedPermit<Message>, StateError> {
        self.mailbox
            .clone()
            .reserve_owned()
            .await
            .map_err(|_| StateError::Closed)
    }

    /// Queues the hold immediately, leaving only the acknowledgement to await.
    pub(crate) fn hold_incoming_domains(
        permit: mpsc::OwnedPermit<Message>,
        domains: Vec<String>,
    ) -> impl Future<Output = Result<(), StateError>> + Send + 'static {
        let (answer, answered) = oneshot::channel();
        permit.send(Message::Partition(PartitionCommand::HoldIncoming {
            domains,
            answer,
        }));
        async move { answered.await.map_err(|_| StateError::Closed)? }
    }

    /// Installs one moving domain's pending URLs, seen fingerprints and
    /// per-domain state while keeping it fenced (ADR 0054).
    pub(crate) async fn install_domain_handoff(
        &self,
        snapshot: DomainHandoffSnapshot,
    ) -> Result<usize, StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::InstallHandoff {
                snapshot: Box::new(snapshot),
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Unfences `domains` on this Partition once handoff is acknowledged
    /// (ADR 0054, #5204).
    pub(crate) async fn unfence_domains(&self, domains: Vec<String>) -> Result<(), StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::Unfence {
                domains,
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Activates `domain_key` atomically across SQLite sentinels, `Invariants`,
    /// `PartitionHandoffs`, and `Admission` (#4512, #5204).
    pub(crate) async fn activate_domain(&self, domain_key: String) -> Result<(), StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::ActivateDomain {
                domain_key,
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Clears a stale `draining_out` fence for `domain_key` atomically in the
    /// delivery actor, optionally preserving `held_incoming` (#4512, #5204).
    pub(crate) async fn clear_draining_out_domain(
        &self,
        domain_key: String,
        preserve_held_incoming: bool,
    ) -> Result<(), StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::ClearDrainingOut {
                domain_key,
                preserve_held_incoming,
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Persists durable `__goodfetch_draining_out` and updates `Invariants`
    /// and `Admission` atomically in the delivery actor (#4475, #5204).
    pub(crate) async fn mark_draining_out_durable(
        &self,
        domain_key: String,
    ) -> Result<(), StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(
                PartitionCommand::MarkDrainingOutDurable { domain_key, answer },
            ))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Rolls back `draining_out` on a surviving source Partition atomically in
    /// the delivery actor while preserving liveness on SQLite failure (#4475,
    /// #5204).
    pub(crate) async fn rollback_drained_domains(
        &self,
        domains: Vec<String>,
    ) -> Result<(), StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::RollbackDrained {
                domains,
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Commits a post-ack drained domain's source-side deletion atomically in
    /// the delivery actor (#4475, #4512, #5204).
    pub(crate) async fn commit_drained_domain(
        &self,
        domain_key: String,
        preserve_held_incoming: bool,
    ) -> Result<(), StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::CommitDrained {
                domain_key,
                preserve_held_incoming,
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Seals the open Run-state batch and enumerates all distinct domains
    /// currently held in memory or persisted in `run.sqlite` (ADRs 0054 and 0142).
    pub(crate) async fn seal_and_list_domains(&self) -> Result<Vec<String>, StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::SealAndListDomains {
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }

    /// Admits forwarded `requests` through the delivery loop while refusing
    /// any domain fenced as `held_incoming`, `draining_out`, or in
    /// `pending_drains` with retryable `RUN_BUSY` (ADRs 0054 and 0093, #4478).
    pub(crate) async fn admit_forwarded(
        &self,
        requests: Vec<TransferredCrawlRequest>,
    ) -> Result<Result<usize, CallError>, StateError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(Message::Partition(PartitionCommand::AdmitForwarded {
                requests,
                answer,
            }))
            .await
            .map_err(|_| StateError::Closed)?;
        answered.await.map_err(|_| StateError::Closed)?
    }
    /// Reserves a browser Session in the crawl's Session pool for a raw CDP
    /// attach (`page.lend()`, ADR 0003), waiting until no other work item
    /// holds it and returning a durable [`LendPhase::Bound`] commit future.
    ///
    /// When `session` is `None`, resolves the attempt's current browser hold
    /// (covering both initial browser draws and HTTP-to-browser escalations).
    pub(crate) async fn reserve_for_lend_commit(
        &self,
        session: Option<SessionId>,
        lease: Arc<dyn LeaseCheck>,
    ) -> Option<goodfetch_engine::lease::LendCommitFuture> {
        let attempt = lease.effect_attempt()?;
        let request = Arc::new(LendRequest {
            session,
            attempt: AttemptKey::new(attempt.crawl_request_id, attempt.lease_epoch),
            lease,
        });
        let (ready, waiting) = oneshot::channel();
        self.lend(&request, LendPhase::Reserve(ready)).await.ok()?;
        waiting.await.ok()?;
        let asking = self.clone();
        let commit: goodfetch_engine::lease::LendCommitFuture = Box::pin(async move {
            let (answer, committed) = oneshot::channel();
            asking.lend(&request, LendPhase::Bound(answer)).await?;
            let result = committed.await.map_err(|_| RunStateError::Closed)?;
            drop(request);
            result
        });
        Some(commit)
    }
}

impl HopChecks for Asking {
    fn reserve_for_lend(
        &self,
        session: SessionId,
        lease: Arc<dyn LeaseCheck>,
    ) -> Gating<'_, Option<Gating<'static, Result<(), RunStateError>>>> {
        Box::pin(self.reserve_for_lend_commit(Some(session), lease))
    }

    fn check(&self, hop: ChainHop) -> HopAnswer<'_> {
        Box::pin(self.hop(hop, HopAsk::Check))
    }

    fn rewrite(&self, hop: ChainHop) -> HopAnswer<'_> {
        Box::pin(self.hop(hop, HopAsk::Rewrite))
    }

    fn reached(&self, hop: ChainHop) -> HopAnswer<'_> {
        Box::pin(self.hop(hop, HopAsk::Reached))
    }

    fn release_lead_permit<'a>(
        &'a self,
        crawl_request: &'a str,
        domain_key: &'a str,
    ) -> Gating<'a, ()> {
        let id = crawl_request.to_owned();
        let key = domain_key.to_owned();
        Box::pin(async move {
            let (answer, answered) = oneshot::channel();
            if self
                .mailbox
                .send(Message::ReleaseLeadPermit { id, key, answer })
                .await
                .is_ok()
            {
                let _ = answered.await;
            }
        })
    }
}
