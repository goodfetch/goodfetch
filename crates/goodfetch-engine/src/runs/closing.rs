//! Off-loop Run closing teardown and end recording (ADRs 0027, 0042, 0099,
//! 0102, 0106, 0122, 0145 and 0148): stops a Run's tasks, settles Effects,
//! returns Slices, writes the end record and Run report, notifies observers,
//! writes any stop Checkpoint, drains late raw ending trace entries, releases
//! the writer lock, updates the Run index, publishes final axes, and informs
//! the registry loop.

use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_protocol::audit::{Actor, CERTIFICATE_EXCEPTIONS_USED};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{ENGINE_PANICKED, EnginePanickedDetails, PanicEnded};
use goodfetch_protocol::run::{
    Checkpoint, EndingError, Lifecycle, RedoneReport, RunAxes, RunId, RunIndexRow, RunKind,
    RunReport, Tags,
};
use goodfetch_protocol::secrets::RUN_STATE_KEY_REFERENCE;
use goodfetch_protocol::settings::{ExplainedSetting, SettingsLayer, WeakenedSetting};
use goodfetch_protocol::storage::StorageLevel;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::checkpoint::{CheckpointTo, Taking};
use super::folder::write_end;
use super::report::{self, EndFacts, ReportPart};
use super::{
    ClosingEnding, Command, End, Ended, LiveRun, RunEndCheck, RunEndObserver, RunEndedContext,
    StorageExhausted, replay_cache_mode,
};
use crate::audit::Origin;
use crate::clock::Clock;
use crate::engine_context::EngineContext;
use crate::events::Events;
use crate::governor::{Filesystem, Governor};
use crate::metrics::Metrics;
use crate::plugin_kinds::SdkHandlers;
use crate::run_index::RunIndex;
use crate::run_state::{RunState, RunStateError};
use crate::run_trace::{self, CallLog, RunTrace};
use crate::secrets::RunSecrets;
use crate::settings::Resolved;
use crate::tasks::TaskOwner;

/// Records the certificate exceptions `run` used in the Audit log, once as
/// it ends, by host and kind with the key each presented (ADR 0042):
/// nothing when it reached no host through one. A failure to record is
/// logged, and the Run ends all the same.
async fn exceptions_used(run: &LiveRun, clock: Clock) {
    let used = run.shared.keys.secrets().exception_hosts().used().await;
    if used.is_empty() {
        return;
    }
    let hosts: Vec<Value> = used
        .into_iter()
        .map(|(host, key, kind)| {
            json!({ "host": host, "kind": kind.as_str(), "spki_sha256": key.to_string() })
        })
        .collect();
    let origin = Origin {
        actor: Actor::Engine,
        surface: None,
        layer: None,
        run_id: Some(run.identity.id().clone()),
    };
    let recorded = run
        .engine
        .audit()
        .record(
            &origin,
            &CERTIFICATE_EXCEPTIONS_USED,
            json!({ "hosts": hosts }),
            clock.timestamp(),
        )
        .await;
    if let Err(error) = recorded {
        tracing::warn!(run_id = %run.identity.id(), %error, "the Audit log cannot record the certificate exceptions the Run used");
    }
}

/// What a stop of the Run `run_id` in `folder` that its run file could not
/// record answers its waiting call with (ADR 0122): its folder's filesystem
/// as `governor` reads it now, under `writer`'s blocking work, or a full one
/// when it cannot be read.
async fn unrecorded(
    run_id: RunId,
    folder: PathBuf,
    governor: &Governor,
    writer: &TaskOwner,
) -> Box<StorageExhausted> {
    let (governor, probed) = (governor.clone(), folder.clone());
    let filesystem = writer
        .blocking(move || governor.storage_at(&probed))
        .await
        .unwrap_or_else(|| Filesystem {
            folders: vec![folder.clone()],
            level: StorageLevel::Critical,
            free: 0,
            free_inodes: None,
            limit: None,
        });
    Box::new(StorageExhausted {
        run_id,
        folder,
        filesystem,
    })
}

/// Where a Run's end is recorded beside its run file: its Run index row,
/// its axes on the event stream, its Notification (ADR 0027 and 0122), and
/// the registry.
pub(super) struct Recording {
    pub(super) index: RunIndex,
    pub(super) row: RunIndexRow,
    pub(super) events: Events,
    pub(super) registry: mpsc::WeakSender<Command>,
    pub(super) engine: EngineContext,
    pub(super) product: Product,
    pub(super) epoch: u64,
    pub(super) clock: Clock,
}

impl Recording {
    /// Ends `closing`'s Run, then records its end; a stop its run file could
    /// not record goes to the registry alone, its Run index row left as it
    /// was, as after a crash (ADR 0122). Recorded stops deliver ADR 0027's
    /// `run_stopped` / `run_incomplete` Notifications through the Run-end
    /// observers and delivery ledger inside `closing.end()`; only an
    /// unrecorded critical storage stop (where observers did not run)
    /// dispatches `storage_critical_stop_notification` directly.
    pub(super) async fn end(self, closing: Closing) {
        let run_id = closing.run.identity.id().clone();
        let ended = Box::pin(closing.end()).await;
        if let Ended::Unrecorded(exhausted, _) = &ended {
            let folder = exhausted.folder.display().to_string();
            let notification = crate::notification::storage_critical_stop_notification(
                &run_id,
                self.epoch,
                self.product,
                Some(folder.as_str()),
                self.clock.point_in_time(),
            );
            self.engine.dispatch_notification(notification).await;
        }
        let Some(report) = ended.report() else {
            if matches!(ended, Ended::Interrupted(_)) {
                let row = RunIndexRow {
                    owner: None,
                    ..self.row
                };
                if let Err(error) = self.index.write(row).await {
                    tracing::warn!(%error, "the Run index row was not updated; `runs reindex` restores it");
                }
            }
            if let Some(registry) = self.registry.upgrade() {
                let _ = registry.send(Command::Ended(run_id, Box::new(ended))).await;
            }
            return;
        };
        let row = RunIndexRow {
            lifecycle: report.lifecycle,
            verdict: Some(report.verdict.clone()),
            completeness: Some(report.completeness),
            ended_at: Some(report.ended_at),
            owner: None,
            stop_reason: report.stop_reason.clone(),
            replayed: report.replayed(),
            ..self.row
        };
        if let Err(error) = self.index.write(row).await {
            tracing::warn!(%error, "the Run index row was not written; `runs reindex` restores it");
        }
        self.events
            .publish_axes(RunAxes {
                run_id: run_id.clone(),
                lifecycle: report.lifecycle,
                verdict: Some(report.verdict.clone()),
                completeness: Some(report.completeness),
            })
            .await;
        if let Some(registry) = self.registry.upgrade() {
            let _ = registry.send(Command::Ended(run_id, Box::new(ended))).await;
        }
    }
}

/// The settings `run`'s report keeps, explained. The host's default of
/// `run_state.key_reference` shows only once the Run holds its data key,
/// when the host has answered it; before, the catalog's shows, since
/// asking for it here would open the OS keychain (issue 2204).
fn kept_settings(run: &LiveRun) -> Option<Vec<ExplainedSetting>> {
    let mut settings = run
        .identity
        .settings()?
        .resolved()
        .explain(&[], Vec::new())
        .settings;
    if run.shared.keys.holds_key()
        && let Some(known) = run.engine.settings().known_host_defaults()
        && let Some(default) = settings.iter_mut().find(|explained| {
            explained.key == RUN_STATE_KEY_REFERENCE.name
                && explained.layer == SettingsLayer::Default
        })
    {
        default.value = known.of(&RUN_STATE_KEY_REFERENCE);
    }
    Some(settings)
}

/// A Run on its way to its end.
pub(super) struct Closing {
    pub(super) run: LiveRun,
    pub(super) kind: RunKind,
    pub(super) tags: Tags,
    pub(super) writer: Arc<TaskOwner>,
    pub(super) lock: Arc<File>,
    pub(super) started_at: SystemTime,
    pub(super) policy_version: Option<String>,
    pub(super) weakened: Vec<WeakenedSetting>,
    pub(super) clock: Clock,
    pub(super) end: End,
    /// The Lifecycle the Run's table gave its end.
    pub(super) lifecycle: Lifecycle,
    /// A stop's Checkpoint, written once its end is.
    pub(super) checkpoint_to: Option<CheckpointTo>,
    /// The last Checkpoint written before.
    pub(super) last_checkpoint: Option<Checkpoint>,
    /// What the composition's areas add to its report.
    pub(super) parts: Vec<Arc<dyn ReportPart>>,
    /// What reads the filesystem of a stop its run file could not record.
    pub(super) governor: Governor,
    /// Observers notified once the Run's end is recorded, while its run state
    /// is still open (ADR 0027).
    pub(super) run_end_observers: Vec<RunEndObserver>,
    /// Shared engine context handed to `run_end_observers`.
    pub(super) engine: EngineContext,
    /// Product running this engine.
    pub(super) product: Product,
    /// The engine's metrics, for counting a writer panic that happens during
    /// the Run's end.
    pub(super) metrics: Metrics,
    /// Whether this Run's panic was already counted on `metrics`.
    pub(super) panic_counted: bool,
    /// Concurrent raw ending entries arriving after the Run's end was decided,
    /// drained before the Run trace writer stops (ADR 0099, issue 3183).
    pub(super) raw_endings: mpsc::Receiver<ClosingEnding>,
}

/// The `engine_panicked` error that fails a Run whose own task panicked
/// (ADR 0148): names the Run and the crash report, never the panic's own text.
pub(super) fn run_panicked_error(run_id: &RunId, crash_report: Option<String>) -> EndingError {
    let details = EnginePanickedDetails {
        ended: PanicEnded::Run,
        id: Some(run_id.to_string()),
        crash_report,
    };
    let Value::Object(details) =
        serde_json::to_value(details).expect("invariant: `EnginePanickedDetails` serializes")
    else {
        unreachable!("invariant: `EnginePanickedDetails` serializes as a JSON object");
    };
    EndingError {
        code: ENGINE_PANICKED.name.to_owned(),
        message: format!(
            "The engine hit a bug in Goodfetch while it served the Run `{run_id}`, which ended the Run; resume it with its Run ID"
        ),
        details,
    }
}

/// Finishes teardown for a Run whose run-file writer panicked: counts the
/// panic once if not yet counted, stops the trace and writer owners, drops
/// its lock, and leaves the Run interrupted (ADR 0148).
async fn finish_writer_panicked(
    run_id: RunId,
    state: RunState,
    writer: Arc<TaskOwner>,
    trace_owner: &TaskOwner,
    lock: Arc<File>,
    metrics: &Metrics,
    panic_counted: bool,
) -> Ended {
    if !panic_counted {
        metrics.panicked(PanicEnded::Run);
    }
    drop(state);
    trace_owner.stop().await;
    writer.stop().await;
    drop(lock);
    Ended::Interrupted(run_id)
}

/// Finishes teardown for a Run whose end could not be masked because the
/// engine's masks were interrupted by an earlier panic (ADR 0148): stops the
/// trace and writer cleanly, drops the lock, and leaves the Run interrupted
/// without counting a separate Run panic.
async fn finish_masks_interrupted(
    run_id: RunId,
    state: RunState,
    writer: Arc<TaskOwner>,
    trace_owner: &TaskOwner,
    lock: Arc<File>,
) -> Ended {
    drop(state);
    trace_owner.stop().await;
    writer.stop().await;
    drop(lock);
    Ended::Interrupted(run_id)
}

impl Closing {
    /// Stops the Run's tasks, judges each declared Effect's body still
    /// running as cut short, gives back its Slices, writes its end into
    /// run state with its report, assembled there (ADR 0102), as its
    /// writer's last write, a stop's Checkpoint after it, waits for its
    /// writer and frees its lock. An end whose commit meets a full disk or
    /// an I/O error is unrecorded (ADR 0122); one whose run-file writer
    /// panicked leaves the Run interrupted (ADR 0148).
    ///
    /// The end waits for the Run's tasks and for the writes queued before
    /// its record, never for the handles on the Run left anywhere else: its
    /// record closes the writer, which then refuses each of their later
    /// writes as `Closed`, so none can keep the Run from ending or reach
    /// the run file after its end (#1763, #1736).
    async fn end(self) -> Ended {
        let trace_owner = Arc::clone(&self.run.trace_owner);
        if let End::Stopped(reason) = &self.end {
            // Kept, unless one was asked before, as what a call in flight
            // reads once the Run's tasks are cancelled (ADR 0113), waking
            // nothing that waits for a safe point: the Run ends now.
            self.run.shared.stop.at_once(reason.clone());
        }
        self.run.owner.stop().await;
        // Release any Politeness waiters and Delegations (such as proxy limits
        // on Collie Runs without an Admission) once all Run tasks—including
        // spawned `ProxyPermit::drop` give-backs—have finished (ADR 0142).
        self.run
            .shared
            .politeness
            .stop_waiting(self.clock.wall())
            .await;
        if matches!(self.end, End::WriterPanicked) || self.writer.has_panicked() {
            tracing::warn!(
                run_id = %self.run.identity.id(),
                "the Run's run-file writer panicked; its end cannot be written and it is left interrupted"
            );
            let _ = self.run.shared.charging.give_back(&self.writer).await;
            let (run_id, folder, state) = (
                self.run.identity.id().clone(),
                self.run.identity.folder().to_owned(),
                self.run.state.clone(),
            );
            drop(self.run);
            self.writer
                .blocking(move || crate::run_files::clear_downloads_staging(&folder))
                .await;
            return finish_writer_panicked(
                run_id,
                state,
                self.writer,
                &trace_owner,
                self.lock,
                &self.metrics,
                self.panic_counted,
            )
            .await;
        }
        if self
            .run
            .shared
            .keys
            .secrets()
            .mask()
            .masks()
            .is_interrupted()
        {
            tracing::warn!(
                run_id = %self.run.identity.id(),
                "the engine's masks were interrupted; the Run's end cannot be masked and it is left interrupted"
            );
            let _ = self.run.shared.charging.give_back(&self.writer).await;
            let (run_id, folder, state) = (
                self.run.identity.id().clone(),
                self.run.identity.folder().to_owned(),
                self.run.state.clone(),
            );
            drop(self.run);
            self.writer
                .blocking(move || crate::run_files::clear_downloads_staging(&folder))
                .await;
            return finish_masks_interrupted(run_id, state, self.writer, &trace_owner, self.lock)
                .await;
        }
        Box::pin(self.record_and_finish()).await
    }

    async fn build_end_facts(&mut self, no_trace: Option<run_trace::TraceStopped>) -> EndFacts {
        // Each declared Effect's body still running is cut short now, its
        // judgement in the report (ADR 0106).
        self.run
            .shared
            .send_window
            .settle(Some(self.clock.now()))
            .await;
        let end = std::mem::replace(&mut self.end, End::WriterPanicked);
        let (stop_reason, error, finished) = match end {
            End::Finished(reasons) => (None, None, reasons),
            End::Failed(error) => (None, Some(error), Vec::new()),
            End::Stopped(reason) => (Some(reason), None, Vec::new()),
            End::WriterPanicked => unreachable!("invariant: handled in `end`"),
        };
        let limits = self.run.shared.charging.give_back(&self.writer).await;
        exceptions_used(&self.run, self.clock).await;
        EndFacts {
            run_id: self.run.identity.id().clone(),
            kind: self.kind,
            lifecycle: self.lifecycle,
            stop_reason,
            started_at: self.started_at,
            ended_at: self.clock.point_in_time(),
            policy_version: self.policy_version.take(),
            weakened: std::mem::take(&mut self.weakened),
            settings: kept_settings(&self.run),
            checkpoint: None,
            limits,
            error,
            finished,
            no_trace,
            cache_mode: replay_cache_mode(&self.run.identity),
        }
    }

    /// Settles effects, gives back charging, writes the Run's end and report,
    /// notifies observers, takes any stop Checkpoint, drains the Run trace,
    /// and releases the lock.
    async fn record_and_finish(mut self) -> Ended {
        let trace_owner = Arc::clone(&self.run.trace_owner);
        let trace = self.run.shared.trace.clone();
        let (run_id, folder) = (
            self.run.identity.id().clone(),
            self.run.identity.folder().to_owned(),
        );
        let no_trace = trace.stopped_info().cloned().or_else(|| {
            trace
                .is_stopped()
                .then(|| run_trace::TraceStopped::storage_critical_fallback(&folder.join("trace")))
        });
        let closed_segments = trace.flush_segments_snapshot().await.unwrap_or_default();
        let trace_end = TraceEndIndex {
            segments: closed_segments,
            keep: trace.keep(),
            no_trace: no_trace
                .as_ref()
                .map(run_trace::TraceStopped::to_no_trace_mark),
        };
        let facts = self.build_end_facts(no_trace).await;
        let state = self.run.state.clone();
        let rolled_back = state.rolled_back();
        // Keep the Run's resolved settings, Secrets (and its Mask), and SDK
        // handlers alive through report masking and run-end observers (ADR 0027).
        let run_settings = self.run.identity.settings().map(|s| s.resolved().clone());
        let secrets = self.run.shared.keys.secrets().clone();
        let sdk_handlers = self.run.shared.plugins.sdk_handlers().cloned();
        let mask = secrets.mask().clone();
        drop(self.run);
        let staging_folder = folder.clone();
        self.writer
            .blocking(move || crate::run_files::clear_downloads_staging(&staging_folder))
            .await;
        let Some(unwritten) =
            report::masked_if_live(report::unwritten(&facts, &self.parts), mask.masks())
        else {
            tracing::warn!(
                run_id = %run_id,
                "the engine's masks were interrupted while recording the Run's end; it is left interrupted"
            );
            return finish_masks_interrupted(run_id, state, self.writer, &trace_owner, self.lock)
                .await;
        };
        let ended = write_end_and_notify(
            &state,
            facts,
            trace_end,
            self.parts,
            mask,
            (!rolled_back.is_empty()).then_some(rolled_back),
            &self.run_end_observers,
            RunEndNotificationInputs {
                trace: &trace,
                engine: &self.engine,
                product: self.product,
                tags: &self.tags,
                settings: run_settings.as_ref(),
                secrets: &secrets,
                sdk_handlers: sdk_handlers.as_ref(),
            },
            &run_id,
        )
        .await;
        Box::pin(finish_written_end(WrittenEndArgs {
            ended,
            unwritten,
            rolled_back,
            run_id,
            folder,
            state,
            trace,
            trace_owner,
            last_checkpoint: self.last_checkpoint,
            checkpoint_to: self.checkpoint_to,
            clock: self.clock,
            governor: self.governor,
            raw_endings: self.raw_endings,
            writer: self.writer,
            lock: self.lock,
            metrics: self.metrics,
            panic_counted: self.panic_counted,
        }))
        .await
    }
}

struct WrittenEndArgs {
    ended: WriteEnd,
    unwritten: RunReport,
    rolled_back: RedoneReport,
    run_id: RunId,
    folder: PathBuf,
    state: RunState,
    trace: RunTrace,
    trace_owner: Arc<TaskOwner>,
    last_checkpoint: Option<Checkpoint>,
    checkpoint_to: Option<CheckpointTo>,
    clock: Clock,
    governor: Governor,
    raw_endings: mpsc::Receiver<ClosingEnding>,
    writer: Arc<TaskOwner>,
    lock: Arc<File>,
    metrics: Metrics,
    panic_counted: bool,
}

async fn finish_written_end(args: WrittenEndArgs) -> Ended {
    let WrittenEndArgs {
        ended,
        unwritten,
        rolled_back,
        run_id,
        folder,
        state,
        trace,
        trace_owner,
        last_checkpoint,
        checkpoint_to,
        clock,
        governor,
        raw_endings,
        writer,
        lock,
        metrics,
        panic_counted,
    } = args;
    let written = matches!(ended, WriteEnd::Written(_));
    // A report its run file holds, or the unwritten one, the only one there is.
    let (mut report, kept): (_, fn(Box<RunReport>) -> Ended) = match ended {
        WriteEnd::Written(report) => (report, Ended::Report),
        WriteEnd::MasksInterrupted => {
            tracing::warn!(run_id = %run_id, "the engine's masks were interrupted while writing the Run's end; it is left interrupted");
            return finish_masks_interrupted(run_id, state, writer, &trace_owner, lock).await;
        }
        WriteEnd::Failed(error) if writer.has_panicked() => {
            tracing::warn!(%error, run_id = %run_id, "the Run's run-file writer panicked while recording its end; it is left interrupted");
            return finish_writer_panicked(
                run_id,
                state,
                writer,
                &trace_owner,
                lock,
                &metrics,
                panic_counted,
            )
            .await;
        }
        WriteEnd::Failed(RunStateError::Storage { message, .. }) => {
            tracing::warn!(%message, run_id = %run_id, "the Run's stop was not recorded: its run file met a full disk or an I/O error, and it is left interrupted");
            drop(state);
            let exhausted = unrecorded(run_id, folder, &governor, &writer).await;
            finish_trace_and_unlock(raw_endings, &trace, &trace_owner, &writer, lock).await;
            return Ended::Unrecorded(exhausted, rolled_back);
        }
        WriteEnd::Failed(error) => {
            tracing::warn!(%error, "the Run's end was not written to its run state");
            (Box::new(unwritten), Ended::Unwritten)
        }
    };
    report.checkpoint = last_checkpoint;
    if let Some(to) = checkpoint_to
        && written
    {
        take_closing_checkpoint(
            &mut report,
            run_id,
            folder,
            to,
            clock,
            &writer,
            state.epoch(),
        )
        .await;
    }
    drop(state);
    finish_trace_and_unlock(raw_endings, &trace, &trace_owner, &writer, lock).await;
    kept(report)
}

async fn finish_trace_and_unlock(
    raw_endings: mpsc::Receiver<ClosingEnding>,
    trace: &RunTrace,
    trace_owner: &TaskOwner,
    writer: &TaskOwner,
    lock: Arc<File>,
) {
    finish_trace(raw_endings, trace, trace_owner).await;
    writer.wait().await;
    drop(lock);
}

/// Drains late-arriving concurrent raw ending entries into the Run trace before
/// stopping the trace writer (ADR 0099, issue 3183).
async fn finish_trace(
    mut raw_endings: mpsc::Receiver<ClosingEnding>,
    trace: &RunTrace,
    trace_owner: &TaskOwner,
) {
    raw_endings.close();
    let mut calls_log: Option<CallLog> = None;
    while let Ok(ending) = raw_endings.try_recv() {
        match ending {
            ClosingEnding::Line(line) => line.write(Ok(())),
            ClosingEnding::Meta(meta) => {
                if calls_log.is_none() {
                    match trace.calls().await {
                        Ok(log) => calls_log = Some(log),
                        Err(error) => tracing::warn!(
                            %error,
                            operation = meta.operation,
                            "a late raw ending call is not in the Run trace"
                        ),
                    }
                }
                if let Some(log) = &calls_log {
                    log.raw_call(meta.operation, meta.arrived_at, Ok(()));
                }
            }
        }
    }
    trace_owner.stop().await;
}

async fn take_closing_checkpoint(
    report: &mut RunReport,
    run_id: RunId,
    folder: PathBuf,
    to: CheckpointTo,
    clock: Clock,
    writer: &Arc<TaskOwner>,
    epoch: u64,
) {
    let taking = Taking {
        run_id,
        destination: to.destination,
        vfs: to.vfs,
        nonce: to.nonce,
        clock,
        events: to.events,
        tasks: Arc::clone(writer),
        folder,
        governor: to.governor,
        sealing: None,
        object_storage: to.object_storage,
    };
    match taking.take(Some(epoch)).await {
        Ok(checkpoint) => report.checkpoint = Some(checkpoint),
        Err(error) => {
            tracing::warn!(%error, "the stopping Run's Checkpoint was not written; its run file resumes it");
        }
    }
}

enum WriteEnd {
    Written(Box<RunReport>),
    MasksInterrupted,
    Failed(RunStateError),
}

struct TraceEndIndex {
    segments: Vec<run_trace::SegmentMeta>,
    keep: goodfetch_protocol::run_trace::TraceKeep,
    no_trace: Option<goodfetch_protocol::run_trace::NoTraceMark>,
}

struct RunEndNotificationInputs<'a> {
    trace: &'a RunTrace,
    engine: &'a EngineContext,
    product: Product,
    tags: &'a Tags,
    settings: Option<&'a Resolved>,
    secrets: &'a RunSecrets,
    sdk_handlers: Option<&'a SdkHandlers>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper splitting `end()` so run-end observation stays readable"
)]
async fn write_end_and_notify(
    state: &RunState,
    facts: EndFacts,
    trace_end: TraceEndIndex,
    parts: Vec<Arc<dyn ReportPart>>,
    mask: crate::mask::Mask,
    pending_redone: Option<RedoneReport>,
    observers: &[RunEndObserver],
    inputs: RunEndNotificationInputs<'_>,
    run_id: &RunId,
) -> WriteEnd {
    let check = RunEndCheck {
        engine: inputs.engine,
        product: inputs.product,
        tags: inputs.tags,
        lifecycle: facts.lifecycle,
        settings: inputs.settings,
    };
    let mut active_observers = Vec::new();
    for observer in observers {
        if observer.has_work(&check).await {
            active_observers.push(observer);
        }
    }
    let commit = move |connection: &rusqlite::Connection| {
        let assembled = report::assemble(connection, &facts, &parts)?;
        let Some(report) = report::masked_if_live(assembled, mask.masks()) else {
            return Ok(None);
        };
        write_end(connection, &report)?;
        run_trace::index::write_run_end_index(
            connection,
            &trace_end.segments,
            trace_end.keep,
            trace_end.no_trace.as_ref(),
        )?;
        if let Some(pending) = pending_redone {
            crate::run_warnings::add_redone(connection, pending)?;
        }
        Ok(Some(report))
    };
    let result = if active_observers.is_empty() {
        state.write_last(commit).await
    } else {
        state.write(commit).await
    };
    let written = match result {
        Ok(Some(report)) => WriteEnd::Written(Box::new(report)),
        Ok(None) => return WriteEnd::MasksInterrupted,
        Err(error) => WriteEnd::Failed(error),
    };
    if active_observers.is_empty() {
        return written;
    }
    if let WriteEnd::Written(ref report) = written {
        let context = RunEndedContext {
            report,
            state,
            trace: inputs.trace,
            engine: inputs.engine,
            product: inputs.product,
            tags: inputs.tags,
            settings: inputs.settings,
            secrets: inputs.secrets,
            sdk_handlers: inputs.sdk_handlers,
        };
        for observer in active_observers {
            observer.on_run_end(&context).await;
        }
    }
    if let Err(error) = state.write_last(|_| Ok(())).await {
        tracing::warn!(%error, run_id = %run_id, "the Run's state writer did not close cleanly after run-end observers");
    }
    written
}
