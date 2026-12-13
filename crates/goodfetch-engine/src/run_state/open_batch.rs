//! The writer's open batch at a level that batches attempts (ADR 0142):
//! without `run_state.batch.per_attempt`, the writer keeps one transaction
//! open across its groups. A write that needs no sync before it is answered,
//! an attempt's ([`Syncing::Attempt`]) or a deferred one, rides it: it is
//! answered once its savepoint is released, and a reader sees it only once
//! the batch commits. A deferred write that charges before the file
//! declares its charges unsynced ([`super::Charges`]) declares it, a
//! barrier. Any other write is a barrier: the batch commits at the
//! end of its group, and the barrier is answered then. The batch also
//! commits once the attempts it ended reach `run_state.batch.pages`, its
//! writes' bytes `run_state.batch.bytes`, or its age
//! `run_state.batch.interval`, which a timer of its own checks while the
//! writer is idle, and as the writer ends. It is one transaction, synced as
//! `run_state.batch.sync` says: a crash before its commit loses it whole,
//! and the file stays at the batch before.

use std::time::Duration;

use goodfetch_counted_work::BatchSeal;
use goodfetch_protocol::ops::RUN_STATE_BATCH_ROWS;
use goodfetch_protocol::run::durability::BatchThreshold;
use opentelemetry::metrics::Histogram;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::{
    BatchSync, Completion, Job, Marks, OpenBatchTelemetry, Queued, RunStateError, RunStateOptions,
    SentSync, Syncing, WriteOutcome, Writer, begin, finish, roll_back,
};
use crate::clock::Clock;
use crate::metrics::Metrics;
use crate::tasks::TaskOwner;

/// The writer's batching: its thresholds and its open batch.
pub(super) struct Batching {
    pages: BatchThreshold,
    bytes: BatchThreshold,
    interval: Option<Duration>,
    clock: Clock,
    /// When the open batch began, which its timer watches.
    opened: watch::Sender<Option<Instant>>,
    open: Option<OpenBatch>,
    telemetry: std::sync::Arc<OpenBatchTelemetry>,
    /// `goodfetch.run_state.batch_rows`.
    rows: Histogram<u64>,
}

/// The batch whose transaction is open on the writer's connection.
struct OpenBatch {
    began: Instant,
    /// Whether it began on the connection that syncs.
    synced: bool,
    /// The attempts it ended.
    pages: u64,
    /// The bytes its attempts' writes wrote.
    bytes: u64,
    /// The writes it holds.
    rows: u64,
    /// The deferred/riding writes already answered in this open batch,
    /// lost if the batch rolls back (ADRs 0122 and 0142).
    riding: u64,
    /// The answers its barriers wait for, sent once it commits.
    owed: Vec<Completion>,
    /// Whether its writes ask its commit to declare how the Run's charges
    /// reach the file.
    declare: bool,
    /// Strongest barrier present in the open batch (`Early` dominates `OneOff`).
    barrier: BarrierState,
}

/// Strongest barrier queued inside an open batch transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BarrierState {
    #[default]
    None,
    OneOff,
    Early,
}

impl BarrierState {
    fn merge(&mut self, kind: BarrierKind) {
        *self = match (*self, kind) {
            (Self::Early, _) | (_, BarrierKind::Early { .. }) => Self::Early,
            (_, BarrierKind::OneOff) => Self::OneOff,
        };
    }

    fn merge_state(&mut self, other: Self) {
        *self = match (*self, other) {
            (Self::Early, _) | (_, Self::Early) => Self::Early,
            (Self::OneOff, _) | (_, Self::OneOff) => Self::OneOff,
            (Self::None, Self::None) => Self::None,
        };
    }
}

impl Batching {
    /// The writer's batching at `options`' Durability, with the timer that
    /// commits an idle writer's batch once `run_state.batch.interval` passed,
    /// one of `owner`'s tasks queuing ticks into `mailbox`: none when each
    /// attempt is a batch of its own.
    pub(super) fn of(
        options: &RunStateOptions,
        owner: &TaskOwner,
        mailbox: &mpsc::Sender<Queued>,
        telemetry: std::sync::Arc<OpenBatchTelemetry>,
    ) -> Option<Self> {
        let durability = options.durability;
        if durability.per_attempt {
            return None;
        }
        let interval = match durability.interval {
            BatchThreshold::At(milliseconds) => Some(Duration::from_millis(milliseconds.get())),
            BatchThreshold::Never => None,
        };
        let (opened, watched) = watch::channel(None);
        if let Some(every) = interval {
            batch_timer(owner, every, options.clock, mailbox, watched);
        }
        let metrics = options.metrics.clone().unwrap_or_else(Metrics::none);
        let rows = metrics
            .meter()
            .u64_histogram(RUN_STATE_BATCH_ROWS.name)
            .with_description(RUN_STATE_BATCH_ROWS.description)
            .with_unit(RUN_STATE_BATCH_ROWS.unit)
            .build();
        Some(Self {
            pages: durability.pages,
            bytes: durability.bytes,
            interval,
            clock: options.clock,
            opened,
            open: None,
            telemetry,
            rows,
        })
    }

    /// Whether a batch transaction is currently open.
    fn has_open(&self) -> bool {
        self.open.is_some()
    }

    /// Whether an open batch transaction is running on the unsynced connection.
    fn has_unsynced_open(&self) -> bool {
        self.open.as_ref().is_some_and(|open| !open.synced)
    }

    /// Whether the open batch holds any unrelated early barrier or pending
    /// charge declaration.
    fn has_early_barrier(&self) -> bool {
        self.open.as_ref().is_some_and(|open| {
            open.barrier == BarrierState::Early
                || open.declare
                || (!open.owed.is_empty() && open.barrier != BarrierState::OneOff)
        })
    }

    /// Whether the open batch holds only explicit program-level one-off barriers.
    fn has_one_off_barrier(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| open.barrier == BarrierState::OneOff)
    }

    /// Whether the open batch has reached any planned threshold (`pages`,
    /// `bytes`, or `interval`).
    fn reached_planned(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| self.is_planned_threshold_reached(open))
    }

    /// Starts tracking a newly opened SQLite transaction as the open batch
    /// and arms the interval timer with its start instant.
    fn begin_open(&mut self, synced: bool) {
        let began = self.clock.now();
        self.open = Some(OpenBatch {
            began,
            synced,
            pages: 0,
            bytes: 0,
            rows: 0,
            riding: 0,
            owed: Vec::new(),
            declare: false,
            barrier: BarrierState::None,
        });
        self.opened.send_replace(Some(began));
        self.telemetry.opened();
    }

    /// Runs `group`'s writes against the open batch, buffering riding
    /// completions until the entire group succeeds without ending the
    /// transaction; returns `Some(Err(error))` when any write ended the
    /// SQLite transaction, leaving every member of the failed group (including
    /// earlier riding writes and unrun tail writes) in `owed` for
    /// [`Self::abort_open`].
    fn run_group<'a>(
        &mut self,
        group: Vec<Queued>,
        owes: bool,
        running: impl FnOnce(bool) -> super::Running<'a>,
    ) -> Option<Result<GroupRiding, RunStateError>> {
        let open = self.open.as_mut()?;
        let running = running(open.synced);
        let mut jobs = group.into_iter();
        let mut riding = Vec::new();
        let mut riding_applied = 0_u64;
        let mut barriers = Vec::new();
        let mut pages = 0_u64;
        let mut bytes = 0_u64;
        let mut rows = 0_u64;
        let mut declare = false;
        let mut barrier = BarrierState::None;
        while let Some(queued) = jobs.next() {
            let answered = answered(&queued, owes);
            let (completion, outcome) = (queued.write)(Some(running));
            match outcome {
                WriteOutcome::EndedGroup(error) => {
                    open.owed.extend(riding);
                    open.owed.extend(barriers);
                    open.owed.push(completion);
                    // The rest of the group never runs: in a transaction SQLite
                    // ended, each of its statements would commit on its own.
                    let refused = jobs.by_ref().map(|queued| (queued.write)(None).0);
                    open.owed.extend(refused);
                    return Some(Err(error));
                }
                WriteOutcome::RolledBack => match answered {
                    Answered::Riding { .. } => riding.push(completion),
                    Answered::Barrier(kind) => {
                        barrier.merge(kind);
                        barriers.push(completion);
                    }
                },
                WriteOutcome::Applied { bytes: measured } => {
                    rows = rows.saturating_add(1);
                    match answered {
                        Answered::Riding {
                            ended,
                            bytes: written,
                        } => {
                            pages = pages.saturating_add(ended);
                            bytes = bytes.saturating_add(written).saturating_add(measured);
                            riding_applied = riding_applied.saturating_add(1);
                            riding.push(completion);
                        }
                        Answered::Barrier(kind) => {
                            if let BarrierKind::Early { declaring } = kind {
                                declare |= declaring;
                            }
                            barrier.merge(kind);
                            barriers.push(completion);
                        }
                    }
                }
            }
        }
        open.rows = open.rows.saturating_add(rows);
        open.pages = open.pages.saturating_add(pages);
        open.bytes = open.bytes.saturating_add(bytes);
        let total_bytes = open.bytes;
        open.declare |= declare;
        open.barrier.merge_state(barrier);
        open.owed.extend(barriers);
        self.telemetry.set_bytes(total_bytes);
        Some(Ok(GroupRiding {
            completions: riding,
            applied: riding_applied,
        }))
    }

    /// Holds `riding` completions until the imminent batch commit finishes, so
    /// a commit failure acknowledges no member of the group.
    fn defer_riding(&mut self, riding: GroupRiding) {
        if let Some(open) = &mut self.open {
            open.owed.extend(riding.completions);
        }
    }

    /// Answers `riding` completions now because the open batch stays open
    /// after the group succeeded.
    fn answer_riding(&mut self, riding: GroupRiding) {
        if let Some(open) = &mut self.open {
            open.riding = open.riding.saturating_add(riding.applied);
        }
        for completion in riding.completions {
            completion(Ok(()));
        }
    }

    /// Appends `seals` completions to the open batch when one is open,
    /// returning `true` when the caller should commit it; answers them
    /// immediately and returns `false` when no batch is open.
    fn attach_seals(&mut self, seals: Vec<super::QueuedWrite>) -> bool {
        let completions = seals.into_iter().map(|seal| seal(None).0);
        if let Some(open) = &mut self.open {
            open.owed.extend(completions);
            true
        } else {
            for completion in completions {
                completion(Ok(()));
            }
            false
        }
    }

    /// Takes the open batch, disarms the interval timer, runs `commit` against
    /// its `(synced, declare)` state, records the batch row histogram on
    /// success, and computes rollback counts on failure.
    fn commit_open(
        &mut self,
        last: bool,
        commit: impl FnOnce(bool, bool) -> Result<bool, RunStateError>,
    ) -> Option<BatchOutcome> {
        let open = self.open.take()?;
        self.opened.send_replace(None);
        self.telemetry.closed();
        let outcome = match commit(open.synced, open.declare) {
            Ok(declared) => {
                self.rows.record(open.rows, &[]);
                Ok(declared)
            }
            Err(error) => Err(RolledBack {
                error,
                attempts: rolled_back_attempts(open.owed.len(), last),
                riding: open.riding,
            }),
        };
        Some(BatchOutcome {
            synced: open.synced,
            outcome,
            owed: open.owed,
        })
    }

    /// Takes the open batch, disarms the interval timer, runs `on_rollback`
    /// with `(synced, attempts, riding)`, and fails every owed barrier with
    /// `error`.
    fn abort_open(
        &mut self,
        error: &RunStateError,
        last: bool,
        on_rollback: impl FnOnce(bool, u64, u64),
    ) {
        let Some(open) = self.open.take() else {
            return;
        };
        self.opened.send_replace(None);
        self.telemetry.closed();
        let attempts = rolled_back_attempts(open.owed.len(), last);
        on_rollback(open.synced, attempts, open.riding);
        for completion in open.owed {
            completion(Err(error.clone()));
        }
    }

    /// Whether `open` reached any planned threshold (`pages`, `bytes`, or
    /// `interval`): all three are planned triggers, and simultaneous triggers
    /// on the same batch count once as [`BatchSeal::Planned`] (ADR 0140,
    /// ADR 0142).
    fn is_planned_threshold_reached(&self, open: &OpenBatch) -> bool {
        let at = |threshold: BatchThreshold, count: u64| matches!(threshold, BatchThreshold::At(at) if count >= at.get());
        let aged = self
            .interval
            .is_some_and(|every| self.clock.now() >= open.began + every);
        at(self.pages, open.pages) || at(self.bytes, open.bytes) || aged
    }
}

/// Counts how many queued barrier attempts rolled back (zero on the writer's
/// final stop commit).
fn rolled_back_attempts(owed_len: usize, last: bool) -> u64 {
    if last {
        0
    } else {
        u64::try_from(owed_len).unwrap_or(u64::MAX)
    }
}

/// Riding writes executed in the current group, buffered until the group
/// finishes without ending the transaction.
struct GroupRiding {
    completions: Vec<Completion>,
    applied: u64,
}

/// Accounting returned when an open batch rolls back on commit.
struct RolledBack {
    error: RunStateError,
    attempts: u64,
    riding: u64,
}

/// The outcome of committing a taken open batch alongside its owed barriers.
struct BatchOutcome {
    synced: bool,
    outcome: Result<bool, RolledBack>,
    owed: Vec<Completion>,
}

/// Why a barrier write commits the open batch at the end of its group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarrierKind {
    /// An explicit program-level one-off call (`Syncing::OneOff`).
    OneOff,
    /// An unrelated early barrier (startup/shutdown, Effect sent mark,
    /// charge declaration, or an explicit `Syncing::Required` write).
    Early { declaring: bool },
}

/// How a write in the open batch is answered.
enum Answered {
    /// Once its savepoint is released, counting `ended` attempts and
    /// `bytes` towards the thresholds.
    Riding { ended: u64, bytes: u64 },
    /// Once the batch commits, which it commits at the end of its group.
    Barrier(BarrierKind),
}

/// How `queued` is answered in the open batch while the file `owes` the
/// writer's declaration of its charges or not.
fn answered(queued: &Queued, owes: bool) -> Answered {
    match (&queued.job, queued.syncing) {
        (Job::Write, Syncing::Attempt { ended, bytes }) => Answered::Riding { ended, bytes },
        (Job::Write, Syncing::Deferred { charged }) if charged > 0 && owes => {
            Answered::Barrier(BarrierKind::Early { declaring: true })
        }
        (Job::Write, Syncing::Deferred { .. }) => Answered::Riding { ended: 0, bytes: 0 },
        (Job::Write, Syncing::OneOff) => Answered::Barrier(BarrierKind::OneOff),
        (_, Syncing::Declaring) => Answered::Barrier(BarrierKind::Early { declaring: true }),
        _ => Answered::Barrier(BarrierKind::Early { declaring: false }),
    }
}

impl Writer {
    /// Runs `group` in the open batch, opening one when none is, and
    /// commits the batch when the group holds a barrier, a sync falls due,
    /// or a threshold is reached; a group that holds the writer's `last`
    /// write commits it synced at every level, and one that holds an
    /// Effect's sent mark (`sent`) at every level but `off`.
    pub(super) fn batch(
        &mut self,
        group: Vec<Queued>,
        ticked: bool,
        last: bool,
        sent: SentSync,
    ) -> Result<(), RunStateError> {
        let interval_due = self
            .interval
            .as_ref()
            .is_some_and(|interval| interval.plan(ticked, last).synced);
        let sync_due = interval_due || sent.needs_sync();
        let unsynced_stop =
            last && matches!(self.durability.sync, BatchSync::Never | BatchSync::Off);
        let open_unsynced = self
            .batching
            .as_ref()
            .is_some_and(Batching::has_unsynced_open);
        if unsynced_stop && open_unsynced {
            return self.stop_in_open_batch(group);
        }
        // A sync falls due: a batch open on a connection that does not sync
        // commits first, since a connection switches to syncing outside a
        // transaction only. If that commit fails, abort `group` rather than
        // running against rolled-back prior state.
        if sync_due && open_unsynced {
            let sealed = if interval_due {
                BatchSeal::Planned
            } else {
                BatchSeal::Early
            };
            if let Err(error) = self.commit_batch(sealed, false, false) {
                self.fail_group(group, last, &error);
                return Err(error);
            }
        }
        let synced_stop = match self.synced_stop(last, sent.already_full()) {
            Ok(synced) => synced,
            Err(error) => {
                self.fail_group(group, last, &error);
                return Err(error);
            }
        };
        let clean = self.marked && synced_stop;
        let synced = match self.durability.sync {
            BatchSync::Each => true,
            BatchSync::Interval(_) => sync_due,
            BatchSync::Never => synced_stop || sent.needs_sync(),
            BatchSync::Off => synced_stop,
        };
        let commit = sync_due || last;
        if group.is_empty() && !commit {
            return self.commit_reached();
        }
        if group.is_empty()
            && !last
            && !self.batching.as_ref().is_some_and(Batching::has_open)
            && !self.interval.as_ref().is_some_and(|interval| interval.owed)
        {
            return Ok(());
        }
        let Some(riding) = (if self.batching.as_ref().is_some_and(Batching::has_open) {
            self.run_in_batch(group, last)?
        } else {
            self.open(synced, group, last)?
        }) else {
            return Ok(());
        };
        // The open batch's writes ran: decide whether the batch commits now
        // and classify the single physical seal once across overlapping causes.
        let has_early = last
            || sent.needs_sync()
            || self
                .batching
                .as_ref()
                .is_some_and(Batching::has_early_barrier);
        let has_one_off = self
            .batching
            .as_ref()
            .is_some_and(Batching::has_one_off_barrier);
        let reached_planned = self
            .batching
            .as_ref()
            .is_some_and(Batching::reached_planned);
        let sealed = if has_early {
            Some(BatchSeal::Early)
        } else if interval_due || reached_planned {
            Some(BatchSeal::Planned)
        } else if has_one_off {
            Some(BatchSeal::OneOff)
        } else {
            None
        };
        if let Some(sealed) = sealed {
            if let Some(batching) = &mut self.batching {
                batching.defer_riding(riding);
            }
            return self.commit_batch(sealed, clean, last);
        } else if let Some(batching) = &mut self.batching {
            batching.answer_riding(riding);
        }
        Ok(())
    }

    /// Commits the open batch, if one is open, before an operation that needs
    /// the writer's connections outside a write transaction (switching to
    /// syncing, or [`WriterConnection::warm`]).
    pub(super) fn commit_open_batch(&mut self) -> Result<(), RunStateError> {
        self.commit_batch(BatchSeal::Early, false, false)
    }

    /// Opens a batch, `synced` or not, holding `group`'s writes: returns the
    /// buffered riding completions once every write of `group` ran cleanly.
    /// When it cannot open, every write of `group` is answered with the
    /// failure.
    fn open(
        &mut self,
        synced: bool,
        group: Vec<Queued>,
        last: bool,
    ) -> Result<Option<GroupRiding>, RunStateError> {
        if self.batching.is_none() {
            return Ok(None);
        }
        let connection = self.connection.for_group(synced);
        if let Err(error) = begin(connection, &self.path, self.epoch) {
            self.fail_group(group, last, &error);
            return Err(error);
        }
        if let Some(batching) = &mut self.batching {
            batching.begin_open(synced);
        }
        self.run_in_batch(group, last)
    }

    /// Runs `group`'s writes in the open batch: returns the buffered riding
    /// completions while the batch stays open, or `Err` when a write ended it
    /// on a storage error or premature transaction termination.
    fn run_in_batch(
        &mut self,
        group: Vec<Queued>,
        last: bool,
    ) -> Result<Option<GroupRiding>, RunStateError> {
        let owes = self.deferral.owes();
        let Some(result) = self.batching.as_mut().and_then(|batching| {
            batching.run_group(group, owes, |synced| super::Running {
                connection: self.connection.for_group(synced),
                path: &self.path,
                watch: self.signals.watch(),
            })
        }) else {
            return Ok(None);
        };
        match result {
            Ok(riding) => Ok(Some(riding)),
            Err(error) => {
                self.fail_batch(&error, last);
                Err(error)
            }
        }
    }

    /// Commits the open batch, if one is open, and answers each of `seals`
    /// once it is in the file; with none open, at once.
    pub(super) fn seal(&mut self, seals: Vec<super::QueuedWrite>) {
        if seals.is_empty() {
            return;
        }
        if let Some(batching) = &mut self.batching {
            if batching.attach_seals(seals) {
                let _ = self.commit_batch(BatchSeal::Early, false, false);
            }
        } else {
            for seal in seals {
                seal(None).0(Ok(()));
            }
        }
    }

    /// Commits the open batch when it reached a planned threshold.
    fn commit_reached(&mut self) -> Result<(), RunStateError> {
        if self
            .batching
            .as_ref()
            .is_some_and(Batching::reached_planned)
        {
            self.commit_batch(BatchSeal::Planned, false, false)
        } else {
            Ok(())
        }
    }

    /// Commits the open batch, `sealed` at its plan, for a one-off call, or
    /// early, clearing the "unclean" mark when `clean`, as the writer's `last`
    /// commit or not, then answers its barriers.
    fn commit_batch(
        &mut self,
        sealed: BatchSeal,
        clean: bool,
        last: bool,
    ) -> Result<(), RunStateError> {
        let Some((answer, owed)) = self.write_open(sealed, clean, last) else {
            return Ok(());
        };
        for completion in owed {
            completion(answer.clone());
        }
        answer
    }

    /// Stops the writer at a level that syncs no batch while a batch is
    /// open on a connection that does not sync: `group`, which holds the
    /// writer's last write, rides the open batch, which commits as the
    /// last batch; then [`Writer::sync_stop`] syncs it. The batch's
    /// barriers, the last write's among them, are answered once that sync
    /// is in the file.
    fn stop_in_open_batch(&mut self, group: Vec<Queued>) -> Result<(), RunStateError> {
        let Some(riding) = self.run_in_batch(group, true)? else {
            return Ok(());
        };
        if let Some(batching) = &mut self.batching {
            batching.defer_riding(riding);
        }
        let Some((answer, owed)) = self.write_open(BatchSeal::Early, false, false) else {
            return Ok(());
        };
        let answer = answer.and_then(|()| self.sync_stop());
        for completion in owed {
            completion(answer.clone());
        }
        answer
    }

    /// Syncs what the writer committed unsynced before it stops, in a
    /// commit of its own that writes no batch's rows and clears the
    /// "unclean" mark: a connection switches to syncing outside a
    /// transaction only, so the batch committed before the switch. If the
    /// switch fails, the stop returns the error and the unclean mark stays.
    fn sync_stop(&mut self) -> Result<(), RunStateError> {
        match self.synced_stop(true, false) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) => {
                self.signals.failed(&self.path, &error);
                return Err(error);
            }
        }
        let connection = &self.connection.connection;
        let marks = Marks {
            declare: self.deferral.declaring(false),
            clean: self.marked,
        };
        let committed = begin(connection, &self.path, self.epoch)
            .and_then(|()| finish(connection, &self.path, marks));
        match committed {
            Ok(declared) => {
                self.deferral.declared(declared);
                self.signals.commits.send_modify(|count| *count += 1);
                self.committed(true, true);
                Ok(())
            }
            Err(error) => {
                self.signals.failed(&self.path, &error);
                Err(error)
            }
        }
    }

    /// Commits the open batch, if one is open, as [`Writer::commit_batch`]
    /// does: what its barriers are owed, and those barriers, unanswered.
    fn write_open(
        &mut self,
        sealed: BatchSeal,
        clean: bool,
        last: bool,
    ) -> Option<(Result<(), RunStateError>, Vec<Completion>)> {
        let BatchOutcome {
            synced,
            outcome,
            owed,
        } = self
            .batching
            .as_mut()?
            .commit_open(last, |synced, declare| {
                let connection = self.connection.for_group(synced);
                let marks = Marks {
                    declare: self.deferral.declaring(declare),
                    clean,
                };
                let running = super::Running {
                    connection,
                    path: &self.path,
                    watch: self.signals.watch(),
                };
                match super::batch_end::end(running, self.signals.ending()) {
                    Some(error) => {
                        roll_back(connection);
                        Err(error)
                    }
                    None => finish(connection, &self.path, marks),
                }
            })?;
        let answer = match outcome {
            Ok(declared) => {
                self.deferral.declared(declared);
                self.signals.commits.send_modify(|count| *count += 1);
                self.signals.work.record_batch_seal(sealed);
                self.committed(synced, last);
                Ok(())
            }
            Err(RolledBack {
                error,
                attempts,
                riding,
            }) => {
                if matches!(error, RunStateError::Storage { .. }) {
                    self.signals.record_rolled_back(attempts, riding);
                }
                self.signals.failed(&self.path, &error);
                Err(error)
            }
        };
        Some((answer, owed))
    }

    /// Rolls the open batch back on `error`, which its barriers are
    /// answered with: the writes that rode it were answered already, and
    /// are lost as a crash would lose them.
    fn fail_batch(&mut self, error: &RunStateError, last: bool) {
        let Some(batching) = &mut self.batching else {
            return;
        };
        batching.abort_open(error, last, |synced, attempts, riding| {
            roll_back(self.connection.for_group(synced));
            if matches!(error, RunStateError::Storage { .. }) {
                self.signals.record_rolled_back(attempts, riding);
            }
            self.signals.failed(&self.path, error);
        });
    }
}

/// Starts the timer of the writer's open batch, one of `owner`'s tasks:
/// once `every` passed on `clock` since the batch `opened`, it queues a
/// tick into `mailbox`, so the writer commits a batch no later write
/// commits. It holds no handle on the writer, and ends with the writer's
/// batching or once `owner` is cancelled.
fn batch_timer(
    owner: &TaskOwner,
    every: Duration,
    clock: Clock,
    mailbox: &mpsc::Sender<Queued>,
    mut opened: watch::Receiver<Option<Instant>>,
) {
    let mailbox = mailbox.downgrade();
    let cancelled = owner.token().clone();
    owner.spawn(async move {
        loop {
            let began = *opened.borrow_and_update();
            if let Some(began) = began {
                tokio::select! {
                    biased;
                    () = cancelled.cancelled() => break,
                    changed = opened.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        continue;
                    }
                    () = clock.sleep_until(began + every) => {}
                }
                let Some(mailbox) = mailbox.upgrade() else {
                    break;
                };
                // A full mailbox holds a group already, which commits the
                // batch past its interval.
                let _ = mailbox.try_send(Queued::tick());
            }
            tokio::select! {
                biased;
                () = cancelled.cancelled() => break,
                changed = opened.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

impl Drop for Writer {
    /// A writer whose every handle is gone commits its open batch.
    fn drop(&mut self) {
        let _ = self.commit_batch(BatchSeal::Early, false, true);
    }
}
