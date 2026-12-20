//! Post-Run delivery outliving the Run (ADR 0026): Daemon backlog delivery
//! after a Run finishes, and `sink.deliver` (`redeliver`, `recover`, `replay`
//! and `backfill`) against past Runs and Sinks configured later.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::run::run_error;
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::{RunError, RunFileOpener, RunReader};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_engine::{CallContext, CallError, named};
use goodfetch_protocol::foxhound::report::SinkStatus;
use goodfetch_protocol::foxhound::sink::{
    SINKS, SinkDeliver, SinkDeliverAction, SinkDeliverParams,
};
use goodfetch_protocol::point_in_time;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails};
use goodfetch_sync::{AtomicBool, Ordering};
use rusqlite::Connection;

use crate::contract::{DeliveryId, GuaranteeClass, RunCopy};
use crate::dead_letters::{self, DeadLetter};
use crate::driver::{Driver, Status};
use crate::report::{self, SinkStateRow};
use crate::schedule::SinkNotification;
use crate::sync::Mutex;

use super::built_in::{BuiltInSink, Destination};
use super::ops::open_settings;
use super::{Next, Sink, deliverable, entries, layer, sink_write_timeout};

#[cfg(test)]
mod tests;

/// One delivery result, sampled only after all destination writes.
pub(super) struct PassOutput {
    pub(super) next: Next,
    pub(super) failure_cause: Option<String>,
    pub(super) rejected: Vec<DeadLetter>,
    pub(super) notifications: Vec<SinkNotification>,
    pub(super) state_row: SinkStateRow,
    pub(super) acknowledged: BTreeMap<String, u64>,
}

/// Fence verified inside [`conclude`]'s blocking closure immediately before
/// calling `Driver::finish()` (e.g., `WriteMode::Replace` staging swap).
pub(super) enum FinishFence {
    /// Live Run: abort finish if the Run's end was decided.
    Live(Arc<super::notify::Activation>),
    /// Post-Run Daemon backlog: open a fresh read-only connection right before
    /// `Driver::finish()`, verify `(instance_id, live_epoch, Finished)` and
    /// `!owner.is_cancelled()`, then drop the connection before running
    /// destination I/O so WAL truncation is never blocked.
    Backlog {
        opener: RunFileOpener,
        expected: run_row::RunInstance,
        owner: Arc<TaskOwner>,
    },
    /// Explicit operator RPC (`sink.deliver`): no automatic live/backlog fence.
    None,
}

impl FinishFence {
    fn allows(&self) -> bool {
        match self {
            Self::Live(activation) => activation.ensure_live().is_ok(),
            Self::Backlog {
                opener,
                expected,
                owner,
            } => !owner.is_cancelled() && backlog_fence_on_disk(opener, *expected),
            Self::None => true,
        }
    }
}

/// Called after releasing the Run reader, while still owning the delivery
/// turn. A superseded or fenced-out copy stops without publishing any state.
pub(super) async fn conclude(
    driver: &Arc<Mutex<Driver<BuiltInSink>>>,
    sink_name: &str,
    status: Status,
    finished: bool,
    owner: &TaskStarter,
    fence: FinishFence,
) -> Option<PassOutput> {
    let status = if finished && matches!(status, Status::Complete | Status::CompleteWithRejections)
    {
        let driver = Arc::clone(driver);
        owner
            .blocking(move || {
                // Verify the fence (and drop any read connection) before destination I/O / swap.
                if !fence.allows() {
                    return None;
                }
                Some(driver.lock().finish())
            })
            .await?
    } else {
        status
    };
    let (next, failure_cause) = match status {
        Status::Complete | Status::CompleteWithRejections => (Next::Wait, None),
        Status::Behind {
            failure, retry_in, ..
        } => {
            tracing::info!(sink = %sink_name, %failure, ?retry_in, "a Sink's delivery is behind");
            (Next::Retry(retry_in), None)
        }
        Status::Paused { reason, failure } => {
            tracing::warn!(sink = %sink_name, ?reason, %failure, "a Sink was paused");
            (Next::Stop, Some(failure.to_string()))
        }
        Status::Failed(failure) => {
            tracing::warn!(sink = %sink_name, %failure, "a Sink failed: it delivers nothing more");
            (Next::Stop, Some(failure.to_string()))
        }
        Status::Superseded { run_epoch } => {
            tracing::info!(sink = %sink_name, run_epoch, "a later copy of the Run delivers to this Sink: this copy stops");
            return None;
        }
    };
    let mut guard = driver.lock();
    let side_effects = guard.drain_side_effects();
    let rejected = side_effects.dead_letters;
    let notifications = side_effects.notifications;
    let acknowledged = guard.acknowledged();
    let state_row = SinkStateRow {
        sink: sink_name.to_owned(),
        guarantee_class: guard.class().unwrap_or(GuaranteeClass::AtLeastOnce),
        status: guard.report_status(),
        paused_reason: guard.paused_reason(),
        outside_dedup_window: guard.outside_dedup_window(),
        undeclared_datasets: Vec::new(),
    };
    Some(PassOutput {
        next,
        failure_cause,
        rejected,
        notifications,
        state_row,
        acknowledged,
    })
}

/// Maximum retries of `Runs::update_ended_if` on transient `RunError::InUse`
/// contention after the initial attempt (each attempt also retries `run.lock`
/// internally for `run_lock_retry_total`, 1 s at catalog defaults).
const PERSIST_IN_USE_RETRIES: u32 = 8;
const PERSIST_IN_USE_BASE: Duration = Duration::from_millis(250);
const PERSIST_IN_USE_CAP: Duration = Duration::from_secs(5);

fn persist_in_use_delay(attempt: u32) -> Duration {
    let shift = attempt.min(5);
    let factor = 1_u32 << shift;
    PERSIST_IN_USE_BASE
        .saturating_mul(factor)
        .min(PERSIST_IN_USE_CAP)
}

/// Whether `connection` still holds the originating finished Run instance at
/// the same `live_epoch` (rejecting discarded+reused Runs and same-folder
/// reopens via `run.resume` / `run.retry_failed`).
fn backlog_fence_matches(
    connection: &Connection,
    expected: run_row::RunInstance,
) -> rusqlite::Result<bool> {
    Ok(run_row::instance(connection)? == Some(expected)
        && run_row::lifecycle(connection)? == Lifecycle::Finished)
}

/// Reopens the Run file by path read-only (catching unlinked inodes after
/// `run.discard` as well as in-place `live_epoch`/lifecycle changes), verifies
/// [`backlog_fence_matches`], and drops the transient connection immediately.
fn backlog_fence_on_disk(opener: &RunFileOpener, expected: run_row::RunInstance) -> bool {
    matches!(
        opener.open(),
        Ok(Some(conn)) if backlog_fence_matches(&conn, expected).unwrap_or(false)
    )
}

/// Captures a live [`RunReader`] and the Run's immutable [`run_row::RunInstance`]
/// while the Run is still live, then spawns a task on `engine_owner` (the
/// Daemon's task owner, which outlives the Run) to keep retrying a behind
/// Sink's backlog after its Run finishes (ADR 0026).
pub(super) async fn spawn_backlog(
    sink: Arc<Sink>,
    engine_owner: &Arc<TaskOwner>,
    initial_wait: Duration,
) {
    if sink.notifier.activation.ensure_live().is_err() {
        return;
    }
    let run_id = sink.identity.id().clone();
    let Ok(run_reader) = sink.runs.reader(run_id).await else {
        return;
    };
    let Ok(Some(expected)) = sink.state.read(run_row::instance).await else {
        return;
    };
    if expected.live_epoch != sink.state.epoch() || sink.notifier.activation.ensure_live().is_err()
    {
        return;
    }
    let owner = Arc::clone(engine_owner);
    engine_owner.spawn(async move {
        deliver_backlog(sink, owner, initial_wait, run_reader, expected).await;
    });
}

/// Retries `sink`'s backlog against the originating ended Run's file until
/// every Record lands, the Sink pauses/fails/is superseded, the Run is
/// discarded, replaced, or reopened, or the Daemon shuts down.
async fn deliver_backlog(
    sink: Arc<Sink>,
    engine_owner: Arc<TaskOwner>,
    mut wait: Duration,
    mut run_reader: RunReader,
    expected: run_row::RunInstance,
) {
    let Some(Ok(driver)) = sink.driver.get().cloned() else {
        return;
    };
    let clock = sink.identity.clock();
    let masks = sink.keys.secrets().mask().masks().clone();
    loop {
        tokio::select! {
            biased;
            () = engine_owner.cancelled() => break,
            () = clock.sleep(wait) => {}
        }
        let mut cancelled = false;
        while run_reader.is_live().await {
            tokio::select! {
                biased;
                () = engine_owner.cancelled() => {
                    cancelled = true;
                    break;
                }
                () = run_reader.changed() => {}
            }
        }
        if cancelled {
            break;
        }
        let driver_for_read = Arc::clone(&driver);
        let owner_for_read = Arc::clone(&engine_owner);
        let opener = run_reader.opener();
        let delivered = run_reader
            .blocking(move || {
                driver_for_read.lock().deliver_pass_fenced(true, || {
                    if owner_for_read.is_cancelled() {
                        return Ok(None);
                    }
                    let Some(conn) = opener.open()? else {
                        return Ok(None);
                    };
                    if !backlog_fence_matches(&conn, expected)? {
                        return Ok(None);
                    }
                    Ok(Some(conn))
                })
            })
            .await;
        let Ok(Some(status)) = delivered else {
            break;
        };
        let fence = FinishFence::Backlog {
            opener: run_reader.opener(),
            expected,
            owner: Arc::clone(&engine_owner),
        };
        let Some(output) = conclude(&driver, &sink.name, status, true, &engine_owner, fence).await
        else {
            break;
        };
        match persist_backlog_pass(
            &sink,
            expected,
            &mut run_reader,
            &engine_owner,
            &masks,
            output,
        )
        .await
        {
            Some(Next::Retry(after)) => wait = after,
            Some(Next::Wait | Next::Stop) | None => break,
        }
    }
}

fn write_backlog_state(
    connection: &Connection,
    sink_name: &str,
    masks: &goodfetch_engine::mask::Masks,
    rejected: &[DeadLetter],
    notifications: &[SinkNotification],
    acknowledged: &BTreeMap<String, u64>,
    state_row: &SinkStateRow,
) -> rusqlite::Result<()> {
    for entry in rejected {
        dead_letters::record(connection, entry, masks)?;
    }
    for notification in notifications {
        let _ = report::record_notification(connection, notification, masks)?;
    }
    for (dataset, number) in acknowledged {
        goodfetch_dataset::acknowledge_sink(connection, dataset, sink_name, *number)?;
    }
    report::record_state(connection, state_row)?;
    report::refresh_stored_report(connection)
}

/// Persists one Daemon backlog delivery pass into the originating ended Run's
/// file under `Runs::update_ended_if`, retrying transient `RunError::InUse`
/// contention in place without dropping `PassOutput`. Returns `None` when the
/// originating Run is gone, replaced, reopened, or no longer `Finished`, or
/// when the Daemon shuts down.
async fn persist_backlog_pass(
    sink: &Sink,
    expected: run_row::RunInstance,
    run_reader: &mut RunReader,
    engine_owner: &TaskOwner,
    masks: &goodfetch_engine::mask::Masks,
    output: PassOutput,
) -> Option<Next> {
    let PassOutput {
        next,
        rejected,
        notifications,
        state_row,
        acknowledged,
        ..
    } = output;
    let run_id = sink.identity.id().clone();
    let sink_name = sink.name.clone();
    let clock = sink.identity.clock();

    for attempt in 0..=PERSIST_IN_USE_RETRIES {
        if engine_owner.is_cancelled() {
            return None;
        }
        let sink_name_for_write = sink_name.clone();
        let masks_for_write = masks.clone();
        let rejected_for_write = rejected.clone();
        let notifications_for_write = notifications.clone();
        let state_row_for_write = state_row.clone();
        let acknowledged_for_write = acknowledged.clone();
        let write_ran = Arc::new(AtomicBool::new(false));
        let write_ran_for_write = Arc::clone(&write_ran);

        // Share the ended writer only for bookkeeping, never for a send, in
        // strict lock order `ended_edit < notifier.reader < run.lock`.
        let result = {
            let _sink_edit = sink.ended_edit.lock().await;
            let _notifier_edit = match sink.notifier.reader.get() {
                Some(reader) => Some(reader.lock().await),
                None => None,
            };
            sink.runs
                .update_ended_if(
                    run_id.clone(),
                    move |connection| backlog_fence_matches(connection, expected),
                    move |connection| {
                        write_backlog_state(
                            connection,
                            &sink_name_for_write,
                            &masks_for_write,
                            &rejected_for_write,
                            &notifications_for_write,
                            &acknowledged_for_write,
                            &state_row_for_write,
                        )?;
                        write_ran_for_write.store(true, Ordering::Release);
                        Ok(())
                    },
                )
                .await
        };

        match result {
            Ok(Some(())) => return Some(next),
            Ok(None)
            | Err(RunError::NotFound(_) | RunError::Live(_) | RunError::Discarding { .. }) => {
                return None;
            }
            Err(RunError::InUse { .. }) => {
                if write_ran.load(Ordering::Acquire) {
                    // `state.write` already committed `write_backlog_state`
                    // before `Editing::truncate_with_retry` timed out against
                    // an active reader snapshot; never re-run non-idempotent
                    // dead-letter or notification inserts.
                    tracing::warn!(
                        sink = %sink_name,
                        %run_id,
                        "Daemon backlog delivery persisted updated Sink state, but WAL truncation was busy against an active reader"
                    );
                    return Some(next);
                }
                let still_ours = run_reader
                    .read(move |connection| backlog_fence_matches(connection, expected))
                    .await;
                if !matches!(still_ours, Ok(true)) {
                    return None;
                }
                if attempt == PERSIST_IN_USE_RETRIES {
                    tracing::warn!(
                        sink = %sink_name,
                        %run_id,
                        retries = PERSIST_IN_USE_RETRIES,
                        "Daemon backlog delivery could not persist updated Sink state after lock retries"
                    );
                    return Some(next);
                }
                let delay = persist_in_use_delay(attempt);
                tokio::select! {
                    biased;
                    () = engine_owner.cancelled() => return None,
                    () = clock.sleep(delay) => {}
                }
            }
            Err(error) => {
                tracing::warn!(
                    sink = %sink_name,
                    %run_id,
                    %error,
                    "Daemon backlog delivery could not persist updated Sink state"
                );
                return Some(next);
            }
        }
    }
    Some(next)
}

/// What one `sink.deliver` execution against a read connection produced,
/// before persisting dead-letter and state updates to the ended run file.
struct ActionOutput {
    redelivered: Vec<DeliveryId>,
    recorded_dead_letters: Vec<DeadLetter>,
}

/// Resolves `params`'s Sink entry and verifies it is deliverable by this
/// engine.
async fn resolve_deliverable_sink(
    params: &mut SinkDeliverParams,
    context: &CallContext,
) -> Result<
    (
        goodfetch_protocol::foxhound::sink::SinkSettings,
        goodfetch_protocol::settings::SettingsLayer,
        Resolved,
    ),
    CallError,
> {
    let settings = open_settings(&params.settings, params.project.take(), context).await?;
    let layer = layer(&settings);
    let sink_name = &params.sink;
    let Some((_, entry)) = entries(&settings).find(|(name, _)| name == sink_name) else {
        let key = format!("{}.{sink_name}", SINKS.name);
        let reason = format!("the settings name no Sink `{sink_name}`");
        let fix = format!("configure `sinks.{sink_name}` in settings or project configuration");
        return Err(CallError::new(
            &SETTING_INVALID,
            format!(
                "`{}` is invalid: {reason}; {fix}.",
                named::setting_in(&key, layer)
            ),
            &SettingInvalidDetails {
                key,
                layer: Some(layer),
                reason,
                limit: None,
                fix: Some(fix),
            },
        ));
    };
    deliverable(sink_name, &entry, layer)?;
    Ok((entry, layer, settings))
}

async fn open_deliver_driver(
    sink_name: &str,
    entry: &goodfetch_protocol::foxhound::sink::SinkSettings,
    layer: goodfetch_protocol::settings::SettingsLayer,
    resolved: &Resolved,
    run_id: &goodfetch_protocol::run::RunId,
    run_epoch: u64,
    context: &CallContext,
) -> Result<
    (
        Arc<Mutex<Driver<BuiltInSink>>>,
        goodfetch_engine::mask::Masks,
        super::ops::ScopedOwner,
    ),
    super::OpenError,
> {
    let (_, secrets) = context.runs().outside_a_run();
    let masks = secrets.mask().masks().clone();
    let endpoint = NotificationEndpoint::of(
        resolved,
        context.engine().clock(),
        context.engine().owner().blocking_threads(),
    );
    let (scope_owner, plugins) = super::ops::scoped_plugins(context, run_id.clone());
    let destination = Destination {
        name: sink_name,
        settings: entry,
        layer,
        write_timeout: sink_write_timeout(resolved),
        run_id: Some(run_id),
        endpoint: &endpoint,
        http_listener_origin: context.engine().http_listener_origin(),
        files_rotation: None,
        plugins: &plugins,
        resolved_settings: resolved,
        accounts: None,
        bridge_dir: context.engine().home().root().join("bridge-sinks"),
        sink_process_cache_dir: context.engine().home().root().join("cache/sink-processes"),
    };
    let run_copy = RunCopy {
        run_id: run_id.as_str().to_owned(),
        run_epoch,
    };
    let driver = match destination
        .open_with_epoch(
            &secrets,
            context.engine().owner(),
            context.engine().clock(),
            run_copy,
            true,
        )
        .await
    {
        Ok(driver) => driver,
        Err(error) => {
            scope_owner.stop().await;
            return Err(error);
        }
    };
    Ok((Arc::new(Mutex::new(driver)), masks, scope_owner))
}

/// `sink.deliver`: redelivers one delivery, recovers failed deliveries since a
/// timestamp, replays undelivered Records, or backfills a past Run to any Sink
/// (ADRs 0026 and 0099).
pub(super) async fn deliver_op(
    mut params: SinkDeliverParams,
    context: CallContext,
) -> Result<SinkDeliver, CallError> {
    let (entry, layer, resolved) = resolve_deliverable_sink(&mut params, &context).await?;
    let sink_name = params.sink.clone();

    let failed = |error: RunError| run_error(error, &context);
    let mut reader = context
        .runs()
        .reader(params.run_id.clone())
        .await
        .map_err(failed)?;
    let (run_epoch, run_lifecycle, initial_dead_letters) = reader
        .read({
            let sink_name = sink_name.clone();
            move |connection| {
                let epoch = run_row::epoch(connection)?;
                let lifecycle = run_row::lifecycle(connection)?;
                let count = u64::try_from(dead_letters::list(connection, &sink_name)?.len())
                    .unwrap_or(u64::MAX);
                Ok((epoch, lifecycle, count))
            }
        })
        .await
        .map_err(failed)?;

    let failed_delivery = |run_id, sink| SinkDeliver {
        run_id,
        sink,
        delivered: 0,
        dead_letters: initial_dead_letters,
        status: SinkStatus::Failed,
    };
    let (driver, masks, scope_owner) = match open_deliver_driver(
        &sink_name,
        &entry,
        layer,
        &resolved,
        &params.run_id,
        run_epoch,
        &context,
    )
    .await
    {
        Ok(opened) => opened,
        Err(super::OpenError::Refused(error)) => return Err(error),
        Err(super::OpenError::Failed(cause)) => {
            tracing::warn!(sink = %sink_name, run_id = %params.run_id, %cause, "`sink.deliver` could not open destination");
            return Ok(failed_delivery(params.run_id, sink_name));
        }
    };

    let delivers_records = matches!(
        params.action,
        SinkDeliverAction::Replay | SinkDeliverAction::Backfill
    );
    let should_finish = delivers_records && run_lifecycle == Lifecycle::Finished;
    let action = params.action;
    let driver_for_read = Arc::clone(&driver);
    let sink_for_read = sink_name.clone();
    let (status, output) = match reader
        .read(move |run_file| run_action(run_file, &sink_for_read, &driver_for_read, action))
        .await
    {
        Ok(output) => output,
        Err(error) => {
            scope_owner.stop().await;
            return Err(failed(error));
        }
    };
    drop(reader);

    let pass = conclude(
        &driver,
        &sink_name,
        status,
        should_finish,
        context.engine().owner(),
        FinishFence::None,
    )
    .await;
    scope_owner.stop().await;
    let Some(pass) = pass else {
        return Ok(failed_delivery(params.run_id, sink_name));
    };

    let delivered = if delivers_records {
        driver.lock().delivered_count()
    } else {
        u64::try_from(output.redelivered.len()).unwrap_or(u64::MAX)
    };
    let (remaining_dead_letters, final_status) =
        persist_action_output(&context, &params.run_id, output, pass, masks).await?;

    Ok(SinkDeliver {
        run_id: params.run_id,
        sink: sink_name,
        delivered,
        dead_letters: remaining_dead_letters,
        status: final_status,
    })
}

/// Persists `output`'s dead-letter updates, Notifications, Sink state and
/// refreshed stored Run report into the ended Run's file, returning the
/// remaining dead-letter count and final [`SinkStatus`].
async fn persist_action_output(
    context: &CallContext,
    run_id: &goodfetch_protocol::run::RunId,
    output: ActionOutput,
    pass: PassOutput,
    masks: goodfetch_engine::mask::Masks,
) -> Result<(u64, SinkStatus), CallError> {
    let sink_for_write = pass.state_row.sink.clone();
    context
        .runs()
        .update_ended(run_id.clone(), move |connection| {
            for id in &output.redelivered {
                dead_letters::remove(connection, &sink_for_write, id)?;
            }
            for entry in output.recorded_dead_letters.iter().chain(&pass.rejected) {
                dead_letters::record(connection, entry, &masks)?;
            }
            for notification in &pass.notifications {
                let _ = report::record_notification(connection, notification, &masks)?;
            }
            let remaining = u64::try_from(dead_letters::list(connection, &sink_for_write)?.len())
                .unwrap_or(u64::MAX);
            let final_status = match pass.state_row.status {
                SinkStatus::Failed | SinkStatus::Behind | SinkStatus::Inactive => {
                    pass.state_row.status
                }
                SinkStatus::Complete | SinkStatus::CompleteWithRejections => {
                    if remaining > 0 {
                        SinkStatus::CompleteWithRejections
                    } else {
                        SinkStatus::Complete
                    }
                }
            };
            let mut row = pass.state_row;
            row.status = final_status;
            report::record_state(connection, &row)?;
            report::refresh_stored_report(connection)?;
            Ok((remaining, final_status))
        })
        .await
        .map_err(|error| run_error(error, context))
}

/// Executes one `SinkDeliverAction` against `run_file` using `driver`.
fn run_action(
    run_file: &Connection,
    sink_name: &str,
    driver: &Mutex<Driver<BuiltInSink>>,
    action: SinkDeliverAction,
) -> rusqlite::Result<(Status, ActionOutput)> {
    let mut guard = driver.lock();
    let (redelivered, recorded_dead_letters, status) = match action {
        SinkDeliverAction::Redeliver { delivery_id } => {
            let outcome = guard.redeliver(run_file, &delivery_id)?;
            let removed = outcome
                .delivered
                .then(|| DeliveryId::from_stored(delivery_id))
                .into_iter()
                .collect();
            let recorded = outcome.still_rejected.into_iter().collect();
            (removed, recorded, outcome.status)
        }
        SinkDeliverAction::Recover { since } => {
            let matching = dead_letters_since(run_file, sink_name, since)?;
            let outcome = guard.retry_dead_letters(run_file, &matching)?;
            (outcome.delivered, outcome.still_rejected, outcome.status)
        }
        SinkDeliverAction::Replay => (Vec::new(), Vec::new(), guard.deliver(run_file)?),
        SinkDeliverAction::Backfill => (Vec::new(), Vec::new(), guard.backfill(run_file)?),
    };
    Ok((
        status,
        ActionOutput {
            redelivered,
            recorded_dead_letters,
        },
    ))
}

/// Lists dead letters for `sink_name` in `run_file` committed at or after
/// `since` (inclusive).
fn dead_letters_since(
    run_file: &Connection,
    sink_name: &str,
    since: SystemTime,
) -> rusqlite::Result<Vec<DeadLetter>> {
    Ok(dead_letters::list(run_file, sink_name)?
        .into_iter()
        .filter(|entry| {
            point_in_time::from_rfc3339(&entry.committed_at)
                .is_ok_and(|committed| committed >= since)
        })
        .collect())
}
