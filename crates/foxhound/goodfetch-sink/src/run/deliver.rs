//! Post-Run delivery outliving the Run (ADR 0026): Daemon backlog delivery
//! after a Run finishes, and `sink.deliver` (`redeliver`, `recover`, `replay`
//! and `backfill`) against past Runs and Sinks configured later.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::run::run_error;
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::{RunError, RunReader};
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

/// Called after releasing the Run reader, while still owning the delivery
/// turn. A superseded copy must stop without publishing any state.
pub(super) async fn conclude(
    driver: &Arc<Mutex<Driver<BuiltInSink>>>,
    sink_name: &str,
    status: Status,
    finished: bool,
    owner: &TaskStarter,
) -> Option<PassOutput> {
    let status = if finished && matches!(status, Status::Complete | Status::CompleteWithRejections)
    {
        let driver = Arc::clone(driver);
        owner.blocking(move || driver.lock().finish()).await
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

/// Per-Run-instance marker file inside the originating Run's folder
/// (`.sink-backlog-<32-hex>`), created on the live Run's writer actor while it
/// holds `run.lock` and removed automatically by `run.discard`. Verifying its
/// presence inside reads and `Runs::update_ended_if` proves the folder still
/// holds the originating Run instance even if a replacement Run reuses the same
/// `RunId`, epoch, clock tick, and Sink name.
#[derive(Clone, Debug)]
struct BacklogMarker {
    path: PathBuf,
}

impl BacklogMarker {
    fn for_run(folder: &Path, nonce: [u8; 16]) -> Self {
        let mut hex = String::with_capacity(32);
        for byte in nonce {
            let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
        }
        Self {
            path: folder.join(format!(".sink-backlog-{hex}")),
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "runs on RunState::write while the live Run holds run.lock, outside per-unit Shared paths"
    )]
    fn create_sync(&self) -> std::io::Result<()> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)?;
        Ok(())
    }

    fn exists(&self) -> bool {
        self.path.try_exists().unwrap_or(false)
    }

    async fn exists_blocking(&self, owner: &TaskStarter) -> bool {
        let marker = self.clone();
        owner.blocking(move || marker.exists()).await
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "runs under TaskOwner::blocking when a post-Run Daemon backlog task exits, outside per-unit Shared paths"
    )]
    fn remove_sync(&self) {
        let _ = std::fs::remove_file(&self.path);
    }

    async fn remove(&self, owner: &TaskStarter) {
        let marker = self.clone();
        owner.blocking(move || marker.remove_sync()).await;
    }
}

/// Captures a live [`RunReader`] and creates a per-Run-instance backlog marker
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
    if sink.notifier.activation.ensure_live().is_err() {
        return;
    }
    let nonce = sink.notifier.activation.backlog_nonce().await;
    let marker = BacklogMarker::for_run(sink.identity.folder(), nonce);
    let activation = Arc::clone(&sink.notifier.activation);
    let marker_for_create = marker.clone();
    let created = sink
        .state
        .write(move |_connection| {
            if activation.ensure_live().is_err() {
                return Ok(false);
            }
            if let Err(error) = marker_for_create.create_sync() {
                tracing::warn!(%error, "could not create Daemon backlog ownership marker");
                return Ok(false);
            }
            Ok(true)
        })
        .await;
    if !matches!(created, Ok(true)) {
        return;
    }
    if sink.notifier.activation.ensure_live().is_err() {
        marker.remove(sink.identity.owner()).await;
        return;
    }
    let owner = Arc::clone(engine_owner);
    engine_owner.spawn(async move {
        deliver_backlog(sink, owner, initial_wait, run_reader, marker).await;
    });
}

/// Retries `sink`'s backlog against the originating ended Run's file until
/// every Record lands, the Sink pauses/fails/is superseded, the Run is
/// discarded or replaced, or the Daemon shuts down.
async fn deliver_backlog(
    sink: Arc<Sink>,
    engine_owner: Arc<TaskOwner>,
    mut wait: Duration,
    mut run_reader: RunReader,
    marker: BacklogMarker,
) {
    let Some(Ok(driver)) = sink.driver.get().cloned() else {
        marker.remove(&engine_owner).await;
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
        let marker_for_read = marker.clone();
        let delivered = run_reader
            .read(move |run_file| {
                if !marker_for_read.exists() || run_row::lifecycle(run_file)? != Lifecycle::Finished
                {
                    return Ok(None);
                }
                driver_for_read
                    .lock()
                    .deliver_pass(run_file, true)
                    .map(Some)
            })
            .await;
        let Ok(Some(status)) = delivered else {
            break;
        };
        if !marker.exists_blocking(&engine_owner).await {
            break;
        }
        let Some(output) = conclude(&driver, &sink.name, status, true, &engine_owner).await else {
            break;
        };
        match persist_backlog_pass(&sink, &marker, &masks, output).await {
            Some(Next::Retry(after)) => wait = after,
            Some(Next::Wait | Next::Stop) | None => break,
        }
    }
    marker.remove(&engine_owner).await;
}

/// Persists one Daemon backlog delivery pass into the originating ended Run's
/// file under `Runs::update_ended_if`. Returns `None` when the originating Run
/// is gone, replaced, or no longer `Finished`.
async fn persist_backlog_pass(
    sink: &Sink,
    marker: &BacklogMarker,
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
    let sink_name_for_write = sink_name.clone();
    let masks_for_write = masks.clone();
    let marker_for_check = marker.clone();
    // Share the ended writer only for bookkeeping, never for a send.
    let _edit = match sink.notifier.reader.get() {
        Some(reader) => Some(reader.lock().await),
        None => None,
    };
    match sink
        .runs
        .update_ended_if(
            run_id.clone(),
            move |connection| {
                Ok(marker_for_check.exists()
                    && run_row::lifecycle(connection)? == Lifecycle::Finished)
            },
            move |connection| {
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
            },
        )
        .await
    {
        Ok(Some(())) => Some(next),
        Ok(None) | Err(RunError::NotFound(_) | RunError::Live(_) | RunError::Discarding { .. }) => {
            None
        }
        Err(error) => {
            tracing::warn!(
                sink = %sink_name,
                %run_id,
                %error,
                "Daemon backlog delivery could not persist updated Sink state"
            );
            Some(next)
        }
    }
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
