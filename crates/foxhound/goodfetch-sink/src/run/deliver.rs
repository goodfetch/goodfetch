//! Post-Run delivery outliving the Run (ADR 0026): Daemon backlog delivery
//! after a Run finishes, and `sink.deliver` (`redeliver`, `recover`, `replay`
//! and `backfill`) against past Runs and Sinks configured later.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::run::run_error;
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::RunError;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_engine::{CallContext, CallError, named};
use goodfetch_protocol::foxhound::report::SinkStatus;
use goodfetch_protocol::foxhound::sink::{
    SINKS, SinkDeliver, SinkDeliverAction, SinkDeliverParams,
};
use goodfetch_protocol::point_in_time;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails};
use rusqlite::Connection;

use crate::contract::{DeliveryId, GuaranteeClass, RunCopy};
use crate::dead_letters::{self, DeadLetter};
use crate::driver::{Driver, Status};
use crate::report::{self, SinkStateRow};
use crate::schedule::SinkNotification;
use crate::sync::Mutex;

use super::built_in::{BuiltInSink, Destination};
use super::ops::open_settings;
use super::{Sink, deliverable, entries, layer, sink_write_timeout};

/// Output of one synchronous delivery pass against a run file.
pub(super) struct PassOutput {
    pub(super) status: Status,
    pub(super) rejected: Vec<DeadLetter>,
    pub(super) notifications: Vec<SinkNotification>,
    pub(super) state_row: SinkStateRow,
    pub(super) acknowledged: BTreeMap<String, u64>,
}

/// Runs one delivery pass on `driver` against `run_file` and drains the
/// resulting dead letters, Notifications and state snapshot.
pub(super) fn deliver_pass(
    driver: &Mutex<Driver<BuiltInSink>>,
    sink_name: &str,
    run_file: &Connection,
) -> rusqlite::Result<PassOutput> {
    let mut guard = driver.lock();
    let status = guard.deliver(run_file)?;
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
    Ok(PassOutput {
        status,
        rejected,
        notifications,
        state_row,
        acknowledged,
    })
}

/// Spawns a task on `engine_owner` (the Daemon's task owner, which outlives
/// the Run) to keep retrying a behind Sink's backlog after its Run finishes
/// (ADR 0026).
pub(super) fn spawn_backlog(
    sink: Arc<Sink>,
    engine_owner: &Arc<TaskOwner>,
    initial_wait: Duration,
    finished: bool,
) {
    let owner = Arc::clone(engine_owner);
    engine_owner.spawn(async move {
        deliver_backlog(sink, owner, initial_wait, finished).await;
    });
}

/// Retries `sink`'s backlog against the ended Run's file until every Record
/// lands, the Sink pauses/fails/is superseded, or the Daemon shuts down.
fn apply_finish_status(
    sink_name: &str,
    finish_status: Status,
    state_row: &mut SinkStateRow,
) -> Option<Status> {
    match finish_status {
        Status::Complete | Status::CompleteWithRejections => None,
        Status::Behind {
            retry_in,
            next_at,
            failure,
        } => {
            tracing::warn!(sink = %sink_name, ?retry_in, ?failure, "Sink finish behind; retrying");
            state_row.status = goodfetch_protocol::foxhound::report::SinkStatus::Behind;
            Some(Status::Behind {
                retry_in,
                next_at,
                failure,
            })
        }
        Status::Paused { reason, failure } => {
            tracing::warn!(sink = %sink_name, ?reason, ?failure, "Sink finish paused");
            state_row.status = goodfetch_protocol::foxhound::report::SinkStatus::Behind;
            Some(Status::Paused { reason, failure })
        }
        Status::Failed(failure) => {
            tracing::warn!(sink = %sink_name, ?failure, "Sink finish failed");
            state_row.status = goodfetch_protocol::foxhound::report::SinkStatus::Failed;
            Some(Status::Failed(failure))
        }
        Status::Superseded { run_epoch } => {
            tracing::warn!(sink = %sink_name, run_epoch, "Sink finish superseded");
            Some(Status::Superseded { run_epoch })
        }
    }
}

async fn deliver_backlog(
    sink: Arc<Sink>,
    engine_owner: Arc<TaskOwner>,
    mut wait: Duration,
    finished: bool,
) {
    let Some(Ok(driver)) = sink.driver.get().cloned() else {
        return;
    };
    let run_id = sink.identity.id().clone();
    let clock = sink.identity.clock();
    let masks = sink.keys.secrets().mask().masks().clone();
    loop {
        tokio::select! {
            biased;
            () = engine_owner.cancelled() => return,
            () = clock.sleep(wait) => {}
        }
        let Ok(mut reader) = sink.runs.reader(run_id.clone()).await else {
            return;
        };
        let driver_for_read = Arc::clone(&driver);
        let sink_name = sink.name.clone();
        let delivered = reader
            .read(move |run_file| deliver_pass(&driver_for_read, &sink_name, run_file))
            .await;
        drop(reader);
        let Ok(PassOutput {
            mut status,
            rejected,
            notifications,
            mut state_row,
            acknowledged,
        }) = delivered
        else {
            return;
        };
        if finished && matches!(status, Status::Complete | Status::CompleteWithRejections) {
            let driver_for_finish = Arc::clone(&driver);
            let finish_status = engine_owner
                .blocking(move || driver_for_finish.lock().finish())
                .await;
            if let Some(updated) = apply_finish_status(&sink.name, finish_status, &mut state_row) {
                status = updated;
            }
        }
        let sink_name = sink.name.clone();
        let sink_name_for_write = sink_name.clone();
        let masks_for_write = masks.clone();
        if let Err(error) = sink
            .runs
            .update_ended(run_id.clone(), move |connection| {
                for entry in &rejected {
                    dead_letters::record(connection, entry, &masks_for_write)?;
                }
                for notification in &notifications {
                    let _ =
                        report::record_notification(connection, notification, &masks_for_write)?;
                }
                for (dataset, number) in &acknowledged {
                    goodfetch_dataset::acknowledge_sink(
                        connection,
                        dataset,
                        &sink_name_for_write,
                        *number,
                    )?;
                }
                report::record_state(connection, &state_row)?;
                report::refresh_stored_report(connection)
            })
            .await
        {
            tracing::warn!(
                sink = %sink_name,
                %run_id,
                %error,
                "Daemon backlog delivery could not persist updated Sink state"
            );
        }
        match status {
            Status::Behind { retry_in, .. } => {
                wait = retry_in;
            }
            Status::Complete
            | Status::CompleteWithRejections
            | Status::Paused { .. }
            | Status::Failed(_)
            | Status::Superseded { .. } => return,
        }
    }
}

/// What one `sink.deliver` execution against a read connection produced,
/// before persisting dead-letter and state updates to the ended run file.
struct ActionOutput {
    delivered: u64,
    removed_dead_letters: Vec<DeliveryId>,
    recorded_dead_letters: Vec<DeadLetter>,
    notifications: Vec<SinkNotification>,
    status: Status,
    state_row: SinkStateRow,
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
            return Ok(SinkDeliver {
                run_id: params.run_id,
                sink: sink_name,
                delivered: 0,
                dead_letters: initial_dead_letters,
                status: SinkStatus::Failed,
            });
        }
    };

    let should_finish = matches!(
        params.action,
        SinkDeliverAction::Replay | SinkDeliverAction::Backfill
    ) && run_lifecycle == Lifecycle::Finished;
    let action = params.action;
    let driver_for_read = Arc::clone(&driver);
    let sink_for_read = sink_name.clone();
    let output = match reader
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

    let mut output = output;
    if should_finish
        && matches!(
            output.status,
            Status::Complete | Status::CompleteWithRejections
        )
    {
        let driver_for_finish = Arc::clone(&driver);
        let finish_status = context
            .engine()
            .owner()
            .blocking(move || driver_for_finish.lock().finish())
            .await;
        let _ = apply_finish_status(&sink_name, finish_status, &mut output.state_row);
    }
    scope_owner.stop().await;

    let delivered = output.delivered;
    let (remaining_dead_letters, final_status) =
        persist_action_output(&context, &params.run_id, &sink_name, output, masks).await?;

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
    sink_name: &str,
    output: ActionOutput,
    masks: goodfetch_engine::mask::Masks,
) -> Result<(u64, SinkStatus), CallError> {
    let sink_for_write = sink_name.to_owned();
    context
        .runs()
        .update_ended(run_id.clone(), move |connection| {
            for id in &output.removed_dead_letters {
                dead_letters::remove(connection, &sink_for_write, id)?;
            }
            for entry in &output.recorded_dead_letters {
                dead_letters::record(connection, entry, &masks)?;
            }
            for notification in &output.notifications {
                let _ = report::record_notification(connection, notification, &masks)?;
            }
            let remaining = u64::try_from(dead_letters::list(connection, &sink_for_write)?.len())
                .unwrap_or(u64::MAX);
            let final_status = match output.state_row.status {
                SinkStatus::Failed | SinkStatus::Behind | SinkStatus::Inactive => {
                    output.state_row.status
                }
                SinkStatus::Complete | SinkStatus::CompleteWithRejections => {
                    if remaining > 0 {
                        SinkStatus::CompleteWithRejections
                    } else {
                        SinkStatus::Complete
                    }
                }
            };
            let mut row = output.state_row;
            row.sink = sink_for_write;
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
) -> rusqlite::Result<ActionOutput> {
    let mut guard = driver.lock();
    let (delivered, removed_dead_letters, mut recorded_dead_letters, status) = match action {
        SinkDeliverAction::Redeliver { delivery_id } => {
            let outcome = guard.redeliver(run_file, &delivery_id)?;
            let removed = outcome
                .delivered
                .then(|| DeliveryId::from_stored(delivery_id))
                .into_iter()
                .collect();
            let recorded = outcome.still_rejected.into_iter().collect();
            (
                u64::from(outcome.delivered),
                removed,
                recorded,
                outcome.status,
            )
        }
        SinkDeliverAction::Recover { since } => {
            let matching = dead_letters_since(run_file, sink_name, since)?;
            let outcome = guard.retry_dead_letters(run_file, &matching)?;
            let count = u64::try_from(outcome.delivered.len()).unwrap_or(u64::MAX);
            (
                count,
                outcome.delivered,
                outcome.still_rejected,
                outcome.status,
            )
        }
        SinkDeliverAction::Replay => {
            let status = guard.deliver(run_file)?;
            (guard.delivered_count(), Vec::new(), Vec::new(), status)
        }
        SinkDeliverAction::Backfill => {
            let status = guard.backfill(run_file)?;
            (guard.delivered_count(), Vec::new(), Vec::new(), status)
        }
    };
    let side_effects = guard.drain_side_effects();
    recorded_dead_letters.extend(side_effects.dead_letters);
    let notifications = side_effects.notifications;
    let state_row = SinkStateRow {
        sink: sink_name.to_owned(),
        guarantee_class: guard.class().unwrap_or(GuaranteeClass::AtLeastOnce),
        status: guard.report_status(),
        paused_reason: guard.paused_reason(),
        outside_dedup_window: guard.outside_dedup_window(),
        undeclared_datasets: Vec::new(),
    };
    Ok(ActionOutput {
        delivered,
        removed_dead_letters,
        recorded_dead_letters,
        notifications,
        status,
        state_row,
    })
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
