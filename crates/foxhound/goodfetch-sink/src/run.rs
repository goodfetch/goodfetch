//! A crawl's Sinks on its Run: [`Sinks`], the value Foxhound's composition
//! passes the crawl, refuses at the start a Sink this engine cannot deliver
//! to yet, probes each other Sink at the Run's start against the Run's
//! `crawl.min_sink_guarantee` (ADR 0026), and delivers its Datasets from
//! the run file while the Run goes. A Sink reads only committed Records, so
//! it waits for each of the run file's commits, one per Run-state batch,
//! and never forces one while the Run goes (spec #2138); the Run's end
//! writes the last batch and waits for a last delivery. [`contribution`]
//! answers `sink.probe`, a probe of one Sink outside any Run.
//!
//! Size: one Run-scoped Sink delivery coordinator (`Sinks`, `Delivery`,
//! `Sink` probe/reprobe/deliver/finish, dead-letter retries, and Sink
//! settings validation).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::mask::Masks;
use goodfetch_engine::notification::NotificationTurns;
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::plugin_kinds::run_plugins::RunPlugins;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::{RunState, run_row};
use goodfetch_engine::runs::{RunFileOpener, RunKeys, RunParts, Runs};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_engine::{CallError, Contribution, Handler, named};
use goodfetch_notification::dispatch::configured_channels;
use goodfetch_notification::rate_limit::RateLimit as NotificationRateLimit;
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_CONTINUOUS, SINK_DEFAULT_REPROBE_INTERVAL_MS, SINK_FILES_DEFAULT_ROTATE_AFTER_MS,
    SINK_FILES_DEFAULT_ROTATE_SIZE_BYTES, SINK_FILES_ROTATE_AFTER, SINK_FILES_ROTATE_SIZE,
    SINK_REPROBE_INTERVAL,
};
use goodfetch_protocol::foxhound::dataset::DatasetDeclaration;
use goodfetch_protocol::foxhound::report::SinkStatus;
use goodfetch_protocol::foxhound::sink::{
    CRAWL_MIN_SINK_GUARANTEE, CRAWL_ON_SINK_FAILURE, DeliveredAs, OnSinkFailure, SINK_DELIVER,
    SINK_LIST, SINK_PROBE, SINKS, SinkSettings, SinkType,
};
use goodfetch_protocol::run::{Lifecycle, Presence, RunId, RunKind, RunListParams};
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SettingsLayer, TIMEOUT_SINK_WRITE,
};
use rusqlite::Connection;
use tokio::sync::{OnceCell, watch};

use crate::contract::{Failure, FailureKind, GuaranteeClass, ProbeOutcome, RunCopy};
use crate::dead_letters;
use crate::driver::{Driver, RetryOutcome};
use crate::guarantee;
use crate::plugin_sink::SinkAccounts;
use crate::report::{self, SinkExplainPart, SinkReportPart, SinkStateRow};
use crate::schedule::{SinkNotification, SinkNotificationEvent};
use crate::sync::{AsyncMutex, Mutex};
use crate::throughput::DEFAULT_WRITE_TIMEOUT;

mod built_in;
mod check;
mod deliver;
mod destination_uri;
mod notify;
mod ops;

use built_in::{BuiltInSink, Destination, OpenError};

/// Facilities that Sink delivery shares with its engine (ADRs 0026 and 0027).
#[derive(Clone, Debug)]
pub struct DeliveryHost {
    /// Each destination's Notification turns, independent of Record throughput.
    pub notification_turns: Arc<NotificationTurns>,
    /// The Daemon's task owner for backlog delivery after a Run ends.
    pub daemon: Option<Arc<TaskOwner>>,
    /// The HTTP listener's origin for thin webhook `fetch_url` values
    /// when `http_listener.enabled` is on (ADR 0027, issue 1525).
    pub http_listener_origin: Option<String>,
    /// The engine's Home root directory (`<home>`), used to share the
    /// content-addressed first-party Sink process cache across Runs
    /// (`<home>/cache/sink-processes`, ADR 0026).
    pub home_root: Option<PathBuf>,
}

/// Goodfetch-sink's composition value (ADR 0087): what the crawl's Run
/// asks of its Sinks, the catalog's in-binary destinations this engine
/// delivers to (`sqlite`, `webhook`, `s3`, `gcs`, `azure_blob`, `postgres`,
/// `supabase`, `mysql`, `duckdb`, `smtp`, `sftp`, `ftp`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Sinks;

impl Sinks {
    /// The Sinks this engine delivers to.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Refuses `settings` when one of their `sinks` asks for what this
    /// engine does not deliver yet, rather than run with its Records going
    /// nowhere (ADR 0083), or is keyed on no key of the Datasets
    /// `declarations` declare (ADR 0103).
    ///
    /// # Errors
    ///
    /// `capability_unavailable` naming the first such Sink's key: its
    /// `type` when it is not `sqlite` or is left out for a program's own
    /// handler, its `deliver` when not `records`. `setting_invalid` naming
    /// its `key`, when its mode is keyed, it names none and a Dataset it
    /// receives has none, or when it names a field a schema of one of them
    /// does not require.
    pub fn check(
        self,
        settings: &Resolved,
        declarations: &[DatasetDeclaration],
        own_sinks: &BTreeSet<String>,
        registered_sinks: &BTreeSet<String>,
    ) -> Result<(), CallError> {
        let layer = layer(settings);
        let declared_names: BTreeSet<&str> = declarations.iter().map(|d| d.name.as_str()).collect();
        entries(settings).try_for_each(|(name, sink)| {
            if own_sinks.contains(&name) {
                check::declared_datasets(&name, &sink, layer, &declared_names)?;
            } else if !sink
                .datasets
                .iter()
                .any(|dataset| declared_names.contains(dataset.as_str()))
            {
                // An inherited Sink naming none of this crawl's Datasets is
                // inactive and delivers nothing (ADR 0103).
                return Ok(());
            }
            check::registered_sink_without_type(&name, &sink, layer, registered_sinks)?;
            deliverable(&name, &sink, layer)?;
            check::webhook(&name, &sink, layer)?;
            check::bridge_image(&name, &sink, layer)?;
            check::keyed(&name, &sink, layer, declarations)
        })
    }

    /// The deliveries of the Run `run`'s Datasets to each of the Sinks its
    /// `settings` name, which [`Delivery::start`] probes and starts and
    /// [`Delivery::finish`] finishes before the Run ends. `settings` passed
    /// [`Sinks::check`]; `runs` lets each Sink retry dead letters left by
    /// earlier ended Runs, and `daemon` (present on a Daemon engine) lets
    /// behind Sinks keep delivering a finished Run's backlog after the Run
    /// ends (ADR 0026).
    #[must_use]
    pub fn deliver(
        self,
        run: &RunParts,
        settings: &Resolved,
        runs: &Runs,
        host: DeliveryHost,
        declared_datasets: Option<&BTreeSet<String>>,
        own_sinks: &BTreeSet<String>,
    ) -> Delivery {
        let DeliveryHost {
            notification_turns,
            daemon,
            http_listener_origin,
            home_root,
        } = host;
        let sink_process_cache_dir = home_root.map_or_else(
            || run.identity.folder().join("sink-processes"),
            |root| root.join("cache/sink-processes"),
        );
        let layer = layer(settings);
        let minimum = minimum(settings);
        let on_failure = on_sink_failure(settings);
        let write_timeout = sink_write_timeout(settings);
        let continuous = settings.value(&CRAWL_CONTINUOUS).as_bool().unwrap_or(false);
        let reprobe_interval = continuous.then(|| sink_reprobe_interval(settings));
        let files_rotation = continuous.then(|| sink_files_rotation(settings));
        let endpoint = NotificationEndpoint::of(
            settings,
            run.identity.clock(),
            run.identity.owner().blocking_threads(),
        );
        let notification_rate_limit = NotificationRateLimit::shared(notification_turns, settings);
        let notification_reader = Arc::new(OnceCell::new());
        let ended_edit = Arc::new(AsyncMutex::new(()));
        let notifications = Arc::new(notify::Activation::new(run, configured_channels(settings)));
        let stop_requested = Arc::new(watch::Sender::new(None));
        let accounts = SinkAccounts {
            identity: run.identity.clone(),
            charging: run.charging.clone(),
            trace: run.trace.clone(),
        };
        let sinks = entries(settings)
            .map(|(name, mut sink_settings)| {
                let mut inactive_undeclared = Vec::new();
                if let Some(declared) = declared_datasets
                    && !own_sinks.contains(&name)
                {
                    let (matched, undeclared): (Vec<String>, Vec<String>) = sink_settings
                        .datasets
                        .iter()
                        .cloned()
                        .partition(|dataset| declared.contains(dataset));
                    if matched.is_empty() {
                        inactive_undeclared = undeclared;
                    } else {
                        sink_settings.datasets = matched;
                    }
                }
                Arc::new(Sink {
                    name: name.clone(),
                    settings: sink_settings,
                    resolved_settings: settings.clone(),
                    layer,
                    minimum,
                    write_timeout,
                    reprobe_interval,
                    files_rotation,
                    endpoint: endpoint.clone(),
                    http_listener_origin: http_listener_origin.clone(),
                    process_cache_dir: sink_process_cache_dir.clone(),
                    identity: run.identity.clone(),
                    state: run.state.clone(),
                    keys: run.keys.clone(),
                    plugins: Arc::clone(&run.plugins),
                    accounts: accounts.clone(),
                    runs: runs.clone(),
                    driver: OnceCell::new(),
                    delivering: AsyncMutex::new(()),
                    ended_edit: Arc::clone(&ended_edit),
                    retried_dead_letters: OnceCell::new(),
                    last_persisted: Mutex::new(None),
                    last_acknowledged: Mutex::new(BTreeMap::new()),
                    phase: watch::Sender::new(SinkPhase::Pending),
                    on_failure,
                    stop_requested: Arc::clone(&stop_requested),
                    inactive_undeclared,
                    notifier: notify::Notifier {
                        sink_name: name,
                        trace: run.trace.clone(),
                        keys: run.keys.clone(),
                        endpoint: endpoint.clone(),
                        rate_limit: Arc::clone(&notification_rate_limit),
                        daemon: daemon.clone(),
                        runs: runs.clone(),
                        reader: Arc::clone(&notification_reader),
                        activation: Arc::clone(&notifications),
                        pending: Arc::new(watch::Sender::new(None)),
                    },
                })
            })
            .collect();
        Delivery {
            sinks,
            notifications,
            minimum,
            stop_requested,
            daemon,
        }
    }
}

/// Probed Sink outcomes held between [`Delivery::probe`] and
/// [`Delivery::activate`] so a resumed Crawl can commit redeclared Dataset
/// schemas and keys after every Sink probe passes and before all-Dataset
/// subscriptions register or background delivery tasks start.
pub struct ProbedDelivery {
    outcomes: Vec<ProbedSink>,
}

enum ProbedSink {
    Skip,
    Inactive,
    Ready {
        initial: SinkStateRow,
        notifications: Vec<SinkNotification>,
        failed_cause: Option<String>,
    },
}

/// The deliveries of one Run to its Sinks.
pub struct Delivery {
    sinks: Vec<Arc<Sink>>,
    notifications: Arc<notify::Activation>,
    /// The weakest Guarantee class the Run accepts of each Sink, its
    /// `crawl.min_sink_guarantee`; none when it accepts any.
    minimum: Option<GuaranteeClass>,
    /// Set to a failure reason when `crawl.on_sink_failure` is `stop` and any
    /// Sink fails (ADR 0026).
    stop_requested: Arc<watch::Sender<Option<String>>>,
    /// The Daemon engine's task owner, when running on a Daemon, so behind
    /// Sinks keep delivering a finished Run's backlog after the Run ends.
    daemon: Option<Arc<TaskOwner>>,
}

impl Delivery {
    /// Returns the Sink failure reason if `crawl.on_sink_failure` is `stop`
    /// and a Sink has already failed.
    #[must_use]
    pub fn failure_reason(&self) -> Option<String> {
        self.stop_requested.borrow().clone()
    }

    /// Resolves once a Sink fails under `crawl.on_sink_failure: stop` (pends
    /// forever when `crawl.on_sink_failure` is `continue`).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels only the watch subscription.
    pub async fn failed(&self) -> String {
        let mut rx = self.stop_requested.subscribe();
        let _ = rx.wait_for(Option::is_some).await;
        rx.borrow()
            .clone()
            .unwrap_or_else(|| "a Sink failed".to_owned())
    }

    /// Probes each Sink (ADR 0026), then starts delivering to each, as
    /// tasks of the Run, each waking at the run file's commits; what the
    /// Run does before any other work.
    ///
    /// # Errors
    ///
    /// Returns a Run state error if the Run ended or the Notification ledger
    /// cannot be activated, or `sink_guarantee_unmet` for the first Sink
    /// whose probe proved a weaker class than the Run's
    /// `crawl.min_sink_guarantee` or failed under one. No Sink then delivers
    /// anything.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves no Dataset delivery started. A transfer of
    /// queued Notifications may still commit. A probe already on its blocking
    /// thread runs to its end.
    pub async fn start(&self) -> Result<(), CallError> {
        let probed = self.probe().await?;
        self.activate(probed).await;
        Ok(())
    }

    /// Probes every active Sink against `crawl.min_sink_guarantee` (ADR 0026)
    /// without registering Dataset subscriptions or spawning background
    /// delivery tasks yet. Call [`Self::activate`] once any redeclared Dataset
    /// declarations have been committed to the run file.
    ///
    /// # Errors
    ///
    /// As [`Self::start`]. On error, stops every Sink so `finish` is a no-op.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves no Dataset delivery started; an in-flight
    /// probe on its blocking thread runs to its end.
    pub async fn probe(&self) -> Result<ProbedDelivery, CallError> {
        if let Err(error) = self.notifications.start(!self.sinks.is_empty()).await {
            self.stop_all();
            return Err(error);
        }
        let mut outcomes = Vec::with_capacity(self.sinks.len());
        for sink in &self.sinks {
            if let Err(error) = sink.notifier.start().await {
                self.stop_all();
                return Err(error);
            }
            let outcome = match self.probe_one(sink).await {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.stop_all();
                    return Err(error);
                }
            };
            if let Err(error) = self.notifications.ensure_live() {
                self.stop_all();
                return Err(error);
            }
            outcomes.push(outcome);
        }
        Ok(ProbedDelivery { outcomes })
    }

    /// Persists initial Sink states, registers Dataset subscriptions (reading
    /// committed Dataset declarations for all-Dataset Sinks), and spawns
    /// background delivery tasks for each active Sink in `probed`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves any unactivated Sinks in `Pending`; calling
    /// [`Self::finish`] handles them cleanly.
    pub async fn activate(&self, probed: ProbedDelivery) {
        if self.notifications.ensure_live().is_err() {
            self.stop_all();
            return;
        }
        for (sink, outcome) in self.sinks.iter().zip(probed.outcomes) {
            match outcome {
                ProbedSink::Skip => {}
                ProbedSink::Inactive => {
                    Self::record_inactive(sink).await;
                }
                ProbedSink::Ready {
                    initial,
                    notifications,
                    failed_cause,
                } => {
                    let persisted = sink
                        .persist_state(initial, Vec::new(), notifications, BTreeMap::new(), true)
                        .await;
                    sink.notifier.spawn(persisted);
                    if let Some(cause) = failed_cause {
                        sink.stop();
                        sink.note_failure(&cause);
                    } else if sink.phase.send_if_modified(|phase| {
                        if *phase == SinkPhase::Pending {
                            *phase = SinkPhase::Running;
                            true
                        } else {
                            false
                        }
                    }) {
                        sink.identity.spawn(keep_delivering(Arc::clone(sink)));
                    }
                }
            }
        }
    }

    fn stop_all(&self) {
        for sink in &self.sinks {
            sink.stop();
        }
    }

    async fn record_inactive(sink: &Sink) {
        let _ = sink
            .persist_state(
                SinkStateRow {
                    sink: sink.name.clone(),
                    guarantee_class: GuaranteeClass::AtLeastOnce,
                    status: SinkStatus::Inactive,
                    paused_reason: None,
                    outside_dedup_window: 0,
                    undeclared_datasets: sink.inactive_undeclared.clone(),
                },
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                false,
            )
            .await;
        sink.stop();
    }

    fn probe_failure_notification(
        sink: &Sink,
        cause: &str,
        failure: Option<&Failure>,
    ) -> SinkNotification {
        let is_auth = failure.is_some_and(|failure| failure.kind() == FailureKind::Auth);
        tracing::warn!(sink = %sink.name, %cause, "a Sink's probe at the Run's start failed");
        SinkNotification {
            sink: sink.name.clone(),
            run_id: sink.identity.id().as_str().to_owned(),
            event: if is_auth {
                SinkNotificationEvent::AuthExpired
            } else {
                SinkNotificationEvent::Failed
            },
            reason: cause.to_owned(),
            occurred_at: sink.identity.clock().wall(),
        }
    }

    fn record_retryable_probe_failure(
        sink: &Sink,
        cause: String,
        failure: Failure,
    ) -> (SinkStateRow, Vec<SinkNotification>, Option<String>) {
        let driver = sink
            .driver
            .get()
            .and_then(|res| res.as_ref().ok())
            .expect("invariant: probe failure came from an opened Sink driver");
        let mut guard = driver.lock();
        let status = guard.record_probe_failure(failure);
        let side_effects = guard.drain_side_effects();
        let failed_cause = match status {
            crate::driver::Status::Behind { retry_in, .. } => {
                tracing::warn!(
                    sink = %sink.name,
                    %cause,
                    ?retry_in,
                    "a Sink's probe at the Run's start hit a retryable failure: it starts behind"
                );
                None
            }
            crate::driver::Status::Paused { .. } | crate::driver::Status::Failed(_) => {
                tracing::warn!(sink = %sink.name, %cause, "a Sink's probe at the Run's start failed");
                Some(cause)
            }
            crate::driver::Status::Complete
            | crate::driver::Status::CompleteWithRejections
            | crate::driver::Status::Superseded { .. } => None,
        };
        let state_row = SinkStateRow {
            sink: sink.name.clone(),
            guarantee_class: guard.class().unwrap_or(GuaranteeClass::AtLeastOnce),
            status: guard.report_status(),
            paused_reason: guard.paused_reason(),
            outside_dedup_window: guard.outside_dedup_window(),
            undeclared_datasets: Vec::new(),
        };
        (state_row, side_effects.notifications, failed_cause)
    }

    async fn probe_one(&self, sink: &Sink) -> Result<ProbedSink, CallError> {
        if *sink.phase.borrow() == SinkPhase::Stopped {
            return Ok(ProbedSink::Skip);
        }
        if !sink.inactive_undeclared.is_empty() {
            return Ok(ProbedSink::Inactive);
        }
        let probed = match sink.probe().await {
            Ok(ProbeOutcome::Ready(class)) => Ok(class),
            Ok(ProbeOutcome::Superseded { run_epoch }) => {
                tracing::info!(
                    sink = %sink.name,
                    run_epoch,
                    "a later copy of the Run delivers to this Sink: this copy stops"
                );
                sink.stop();
                return Ok(ProbedSink::Skip);
            }
            Err(ProbeError::Refused(error)) => return Err(error),
            Err(ProbeError::Failed { cause, failure }) => Err((cause, failure)),
        };
        let probed_cause = probed.as_ref().copied().map_err(|(cause, _)| cause.clone());
        if let Err(error) = guarantee::require(self.minimum, &sink.name, probed_cause) {
            if let Err((cause, failure)) = &probed {
                let note = Self::probe_failure_notification(sink, cause, failure.as_ref());
                let persisted = sink
                    .persist_state(
                        SinkStateRow {
                            sink: sink.name.clone(),
                            guarantee_class: GuaranteeClass::AtLeastOnce,
                            status: SinkStatus::Failed,
                            paused_reason: None,
                            outside_dedup_window: 0,
                            undeclared_datasets: Vec::new(),
                        },
                        Vec::new(),
                        vec![note],
                        BTreeMap::new(),
                        false,
                    )
                    .await;
                sink.notifier.spawn(persisted);
                sink.notifier.wait_pending().await;
            }
            return Err(error);
        }
        let (initial, notifications, failed_cause) = match probed {
            Ok(class) => (
                SinkStateRow {
                    sink: sink.name.clone(),
                    guarantee_class: class,
                    status: SinkStatus::Complete,
                    paused_reason: None,
                    outside_dedup_window: 0,
                    undeclared_datasets: Vec::new(),
                },
                Vec::new(),
                None,
            ),
            Err((cause, Some(failure)))
                if matches!(
                    failure.kind(),
                    FailureKind::Transient
                        | FailureKind::QuotaExhausted
                        | FailureKind::Unrecognized
                ) =>
            {
                Self::record_retryable_probe_failure(sink, cause, failure)
            }
            Err((cause, failure)) => {
                let note = Self::probe_failure_notification(sink, &cause, failure.as_ref());
                (
                    SinkStateRow {
                        sink: sink.name.clone(),
                        guarantee_class: GuaranteeClass::AtLeastOnce,
                        status: SinkStatus::Failed,
                        paused_reason: None,
                        outside_dedup_window: 0,
                        undeclared_datasets: Vec::new(),
                    },
                    vec![note],
                    Some(cause),
                )
            }
        };
        Ok(ProbedSink::Ready {
            initial,
            notifications,
            failed_cause,
        })
    }

    /// Writes the run file's open batch, then delivers once more to each
    /// Sink still delivering what the run file has committed, then stops
    /// its deliveries: what the Run's end waits for, so a Sink holds the
    /// Records the Run committed before its end, the last batch's included.
    /// When the Run `finished`, a Sink that delivered all of them then
    /// swaps in what it wrote apart, as `replace` does (ADR 0026). On a
    /// Daemon, a Sink still behind on retries continues delivering the
    /// finished Run's backlog on the Daemon's task owner (ADR 0026).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the Sinks it had not reached stopped,
    /// with what they last delivered.
    pub async fn finish(&self, finished: bool) {
        let Some(first) = self.sinks.first() else {
            return;
        };
        if self.notifications.ensure_live().is_err() {
            for sink in &self.sinks {
                sink.stop();
            }
            return;
        }
        if let Err(error) = first.state.seal().await {
            tracing::warn!(%error, "the run file's last batch did not commit before the Sinks' last delivery");
        }
        for sink in &self.sinks {
            if let Next::Retry(wait) = sink.deliver(Pass::Last { finished }).await
                && finished
                && self.notifications.ensure_live().is_ok()
                && let Some(engine_owner) = &self.daemon
            {
                deliver::spawn_backlog(Arc::clone(sink), engine_owner, wait).await;
            }
        }
        if self.notifications.ensure_live().is_ok() {
            futures_util::future::join_all(
                self.sinks.iter().map(|sink| sink.notifier.wait_pending()),
            )
            .await;
        }
    }
}

/// Goodfetch-sink's contribution (ADR 0087): `sink.probe`, `sink.list`,
/// `sink.deliver`, the `sink_dead_letters`, `sink_state` and
/// `sink_notifications` run-state tables, and the Run report's `sinks` part
/// (ADRs 0026 and 0102).
#[must_use]
pub fn contribution() -> Contribution {
    Contribution::new("goodfetch-sink")
        .with_run_state_tables(dead_letters::TABLES)
        .with_run_state_tables(report::TABLES)
        .with_report_part(Arc::new(SinkReportPart))
        .with_explain_part(Arc::new(SinkExplainPart))
        .with_handler(Handler::new(&SINK_PROBE, ops::probe))
        .with_handler(Handler::new(&SINK_LIST, ops::list))
        .with_handler(Handler::new(&SINK_DELIVER, deliver::deliver_op))
}

/// One Sink of a Run: its entry and what its delivery reads and writes.
struct Sink {
    name: String,
    settings: SinkSettings,
    resolved_settings: Resolved,
    layer: SettingsLayer,
    minimum: Option<GuaranteeClass>,
    write_timeout: Duration,
    reprobe_interval: Option<Duration>,
    files_rotation: Option<(usize, Duration)>,
    endpoint: NotificationEndpoint,
    http_listener_origin: Option<String>,
    process_cache_dir: PathBuf,
    identity: RunIdentity,
    state: RunState,
    keys: RunKeys,
    plugins: Arc<RunPlugins>,
    accounts: SinkAccounts,
    /// The engine's Runs registry, used once per Sink to retry dead
    /// letters left by earlier ended Runs (ADR 0026).
    runs: Runs,
    /// Its delivery driver, once its destination opened; why it did not
    /// otherwise.
    driver: OnceCell<Result<Arc<Mutex<Driver<BuiltInSink>>>, OpenError>>,
    /// Serializes delivery passes (including persisting dead letters into
    /// `state`) so `Delivery::finish` never overtakes an in-flight pass
    /// before `RunEnd::end` closes the run-state writer.
    delivering: AsyncMutex<()>,
    /// Shared across all Sinks of one Run to serialize post-Run ended
    /// bookkeeping (`persist_backlog_pass`) in strict lock order
    /// `ended_edit < notifier.reader < run.lock`, avoiding `run.lock`
    /// contention among sibling Sinks even without Notification channels.
    ended_edit: Arc<AsyncMutex<()>>,
    /// Set once dead letters from this Run and earlier ended Runs have
    /// been retried.
    retried_dead_letters: OnceCell<()>,
    /// Last `sink_state` row written to the run file, so unchanged delivery
    /// passes skip redundant writes that would re-trigger `commits.changed()`.
    last_persisted: Mutex<Option<SinkStateRow>>,
    /// Highest per-Dataset Record watermark persisted to `sink_acknowledgements`
    /// for this Sink, so unchanged watermarks do not trigger redundant writes.
    last_acknowledged: Mutex<BTreeMap<String, u64>>,
    /// Lifecycle phase of this Sink's Dataset delivery: stays `Pending` until
    /// `Delivery::start` completes so cancelled or unstarted deliveries never
    /// open destinations or read a replacement Run in `Delivery::finish`;
    /// its delivery task watches for leaving `Running`, since the run file's
    /// commits go on until the Run's tasks end.
    phase: watch::Sender<SinkPhase>,
    /// Whether a failure of this Sink should stop the Run.
    on_failure: OnSinkFailure,
    /// Shared signal telling the crawl loop to stop when `on_failure == Stop`.
    stop_requested: Arc<watch::Sender<Option<String>>>,
    /// Non-empty when this inherited Sink names none of the crawl's Datasets
    /// and is therefore inactive for the Run (ADR 0103).
    inactive_undeclared: Vec<String>,
    /// Asynchronous Sink Notification dispatcher (ADR 0027; issue 1527).
    notifier: notify::Notifier,
}

/// Lifecycle phase of one Sink's Dataset delivery on its Run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SinkPhase {
    /// Constructed; `Delivery::start` has not completed yet.
    Pending,
    /// Probed and actively delivering committed Records for the live Run.
    Running,
    /// Stopped: inactive, probe-failed, refused, cancelled, superseded, or finished.
    Stopped,
}

/// Outcome of a failed Sink probe, distinguishing policy/permission refusals
/// (which stop Run start with their typed Error code) from destination probe
/// failures, and preserving whether a probe failure was an auth expiry so
/// `Delivery::start` emits `sink_auth_expired` (ADRs 0026 and 0033).
#[derive(Clone, Debug)]
enum ProbeError {
    Refused(CallError),
    Failed {
        cause: String,
        failure: Option<Failure>,
    },
}

/// Only the last pass stops the commit listener. An interrupted Run must
/// leave staged replacements unpublished.
enum Pass {
    Live,
    Last { finished: bool },
}

/// What a Sink's delivery does after an attempt.
enum Next {
    /// Waits for the run file's next commit.
    Wait,
    /// Tries again after the wait.
    Retry(Duration),
    /// Stops.
    Stop,
}

impl Sink {
    /// Marks this Sink stopped so no further Dataset delivery or reprobe runs.
    fn stop(&self) {
        self.phase.send_replace(SinkPhase::Stopped);
    }

    /// Signals the crawl loop to stop if `crawl.on_sink_failure` is `stop`.
    fn note_failure(&self, cause: &str) {
        if self.on_failure == OnSinkFailure::Stop && self.stop_requested.borrow().is_none() {
            self.stop_requested
                .send_replace(Some(format!("Sink `{}` failed: {cause}", self.name)));
        }
    }

    /// Probes its destination, opening it first: the class it proves,
    /// whether a newer copy already holds the fence, or why it proved none
    /// (preserving `FailureKind::Auth` and policy refusals).
    async fn probe(&self) -> Result<ProbeOutcome, ProbeError> {
        // Opening can suspend while resolving Secrets. Recheck before
        // resuming it and on the blocking thread before the actual probe.
        let activation = &self.notifier.activation;
        let mut opening = std::pin::pin!(self.driver());
        let driver = std::future::poll_fn(|context| {
            activation.ensure_live().map_err(OpenError::Refused)?;
            opening.as_mut().poll(context)
        })
        .await
        .map_err(|error| match error {
            OpenError::Refused(call_error) => ProbeError::Refused(call_error),
            OpenError::Failed(cause) => ProbeError::Failed {
                cause,
                failure: None,
            },
        })?;
        let activation = Arc::clone(activation);
        self.identity
            .owner()
            .blocking(move || {
                activation.ensure_live().map_err(ProbeError::Refused)?;
                driver.lock().probe().map_err(|failure| ProbeError::Failed {
                    cause: probe_failed(&failure),
                    failure: Some(failure),
                })
            })
            .await
    }

    /// Checks destination reachability without wiping healthy unflushed
    /// buffers, for periodic Continuous-crawl reprobes (ADR 0139).
    async fn reprobe_destination(&self) -> Result<ProbeOutcome, String> {
        self.notifier
            .activation
            .ensure_live()
            .map_err(|error| error.message().to_owned())?;
        let driver = self.driver().await.map_err(|error| error.to_string())?;
        let activation = Arc::clone(&self.notifier.activation);
        self.identity
            .owner()
            .blocking(move || {
                activation
                    .ensure_live()
                    .map_err(|error| error.message().to_owned())?;
                driver
                    .lock()
                    .reprobe()
                    .map_err(|failure| probe_failed(&failure))
            })
            .await
    }

    /// Periodically reprobes the destination during a Continuous crawl
    /// (`sink.reprobe_interval`, ADR 0139). A superseded Sink stops silently
    /// without recording a failure; a failing reprobe or a class below
    /// `crawl.min_sink_guarantee` follows `crawl.on_sink_failure`, marks the
    /// Sink `failed`, and stops its delivery; returns `true` when healthy.
    async fn reprobe(&self) -> bool {
        let failure_cause = {
            let _turn = self.delivering.lock().await;
            if *self.phase.borrow() != SinkPhase::Running
                || self.notifier.activation.ensure_live().is_err()
            {
                self.stop();
                return false;
            }
            let probed = self.reprobe_destination().await;
            if self.notifier.activation.ensure_live().is_err() {
                self.stop();
                return false;
            }
            let probed = match probed {
                Ok(ProbeOutcome::Ready(class)) => Ok(class),
                Ok(ProbeOutcome::Superseded { run_epoch }) => {
                    tracing::info!(
                        sink = %self.name,
                        run_epoch,
                        "a later copy of the Run delivers to this Sink: this copy stops"
                    );
                    self.stop();
                    return false;
                }
                Err(cause) => Err(cause),
            };
            let required = guarantee::require(self.minimum, &self.name, probed.clone());
            if required.is_ok() && probed.is_ok() {
                return true;
            }
            let cause = match (&probed, &required) {
                (Err(cause), _) => cause.clone(),
                (Ok(_), Err(error)) => error.message().to_owned(),
                (Ok(_), Ok(())) => unreachable!("invariant: checked above"),
            };
            tracing::warn!(sink = %self.name, %cause, "a Sink's periodic reprobe failed");
            let (guarantee_class, outside_dedup_window) = self
                .driver
                .get()
                .and_then(|res| res.as_ref().ok())
                .map_or((GuaranteeClass::AtLeastOnce, 0), |driver| {
                    let guard = driver.lock();
                    (
                        guard.class().unwrap_or(GuaranteeClass::AtLeastOnce),
                        guard.outside_dedup_window(),
                    )
                });
            self.persist_state(
                SinkStateRow {
                    sink: self.name.clone(),
                    guarantee_class,
                    status: SinkStatus::Failed,
                    paused_reason: None,
                    outside_dedup_window,
                    undeclared_datasets: Vec::new(),
                },
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                false,
            )
            .await;
            self.stop();
            cause
        };
        // Signal the crawl loop only after state is persisted, `stopped` is
        // set, and `_turn` is released so `Delivery::finish` never races with
        // this reprobe pass.
        self.note_failure(&failure_cause);
        false
    }

    /// Stop the commit listener while holding the delivery turn. Preserve
    /// any retry scheduled by the preceding pass for the Daemon.
    fn stop_listener(&self) -> Option<Duration> {
        self.stop();
        let driver = self.driver.get()?.as_ref().ok()?;
        driver.lock().pending_retry()
    }

    async fn record_open_failure(&self, cause: &str) -> Option<i64> {
        tracing::warn!(sink = %self.name, %cause, "a Sink's destination did not open: it delivers nothing");
        let open_note = SinkNotification {
            sink: self.name.clone(),
            run_id: self.identity.id().as_str().to_owned(),
            event: SinkNotificationEvent::Failed,
            reason: cause.to_owned(),
            occurred_at: self.identity.clock().wall(),
        };
        self.persist_state(
            SinkStateRow {
                sink: self.name.clone(),
                guarantee_class: GuaranteeClass::AtLeastOnce,
                status: SinkStatus::Failed,
                paused_reason: None,
                outside_dedup_window: 0,
                undeclared_datasets: Vec::new(),
            },
            Vec::new(),
            vec![open_note],
            BTreeMap::new(),
            false,
        )
        .await
    }

    /// Delivers what the run file has committed and says what follows.
    /// On the first delivery pass, retries any dead letters stored for this
    /// Sink in this Run or in earlier ended Runs (ADR 0026). Notification
    /// channel delivery is spawned asynchronously outside `self.delivering`.
    async fn deliver(&self, pass: Pass) -> Next {
        let (next, failure_cause, pending_notes) = {
            let turn = self.delivering.lock().await;
            // Serialize the stop with any in-flight delivery or reprobe. No
            // queued commit may publish over the last pass or its retries.
            if *self.phase.borrow() != SinkPhase::Running
                || self.notifier.activation.ensure_live().is_err()
            {
                self.stop();
                return Next::Stop;
            }
            if matches!(pass, Pass::Last { .. })
                && let Some(wait) = self.stop_listener()
            {
                return Next::Retry(wait);
            }
            let finished = matches!(pass, Pass::Last { finished: true });
            let driver = match self.driver().await {
                Ok(driver) => driver,
                Err(OpenError::Refused(_)) => {
                    self.stop();
                    return Next::Stop;
                }
                Err(OpenError::Failed(cause)) => {
                    let persisted = self.record_open_failure(&cause).await;
                    self.stop();
                    drop(turn);
                    self.notifier.spawn(persisted);
                    self.note_failure(&cause);
                    return Next::Stop;
                }
            };
            let (next, failure_cause, pending_notes) =
                self.deliver_with_driver(&driver, finished).await;
            if matches!(next, Next::Stop) {
                self.stop();
            }
            (next, failure_cause, pending_notes)
        };
        self.notifier.spawn(pending_notes);
        if let Some(cause) = failure_cause {
            self.note_failure(&cause);
        }
        next
    }

    /// Runs one delivery pass against `driver` while holding `self.delivering`,
    /// rechecking that the originating Run is still live before dead-letter
    /// retries, run-file reads, conclusion, and state persistence.
    async fn deliver_with_driver(
        &self,
        driver: &Arc<Mutex<Driver<BuiltInSink>>>,
        finished: bool,
    ) -> (Next, Option<String>, Option<i64>) {
        if self.notifier.activation.ensure_live().is_err() {
            return (Next::Stop, None, None);
        }
        let () = *self
            .retried_dead_letters
            .get_or_init(|| self.retry_dead_letters(driver))
            .await;
        if self.notifier.activation.ensure_live().is_err() {
            return (Next::Stop, None, None);
        }
        let activation = Arc::clone(&self.notifier.activation);
        let driver_for_read = Arc::clone(driver);
        let delivered = self
            .state
            .read(move |run_file| {
                if activation.ensure_live().is_err() {
                    return Ok(None);
                }
                driver_for_read
                    .lock()
                    .deliver_pass_while(run_file, finished, || activation.ensure_live().is_ok())
            })
            .await;
        match delivered {
            Ok(Some(status)) => {
                if self.notifier.activation.ensure_live().is_err() {
                    return (Next::Stop, None, None);
                }
                // Release the reader but keep the delivery turn through
                // finish and persistence. Otherwise a later pass could
                // publish its status before this one saves its outcome.
                let fence = deliver::FinishFence::Live(Arc::clone(&self.notifier.activation));
                let Some(output) = deliver::conclude(
                    driver,
                    &self.name,
                    status,
                    finished,
                    self.identity.owner(),
                    fence,
                )
                .await
                else {
                    return (Next::Stop, None, None);
                };
                if self.notifier.activation.ensure_live().is_err() {
                    return (Next::Stop, None, None);
                }
                let persisted = self
                    .persist_state(
                        output.state_row,
                        output.rejected,
                        output.notifications,
                        output.acknowledged,
                        false,
                    )
                    .await;
                (output.next, output.failure_cause, persisted)
            }
            Ok(None) => (Next::Stop, None, None),
            Err(error) => {
                tracing::warn!(sink = %self.name, %error, "a Sink's delivery could not read the run file: it stops");
                (Next::Stop, None, None)
            }
        }
    }

    /// Persists `state_row` into `sink_state`, plus any new `rejected` dead
    /// letters, `notifications`, and `sink_acknowledgements`, in a single
    /// run-state write. The first queued row wakes delivery outside
    /// `self.delivering`.
    async fn persist_state(
        &self,
        state_row: SinkStateRow,
        rejected: Vec<dead_letters::DeadLetter>,
        notifications: Vec<SinkNotification>,
        acknowledged: BTreeMap<String, u64>,
        register_datasets: bool,
    ) -> Option<i64> {
        let has_new_ack = {
            let last = self.last_acknowledged.lock();
            acknowledged
                .iter()
                .any(|(dataset, &number)| number > last.get(dataset).copied().unwrap_or(0))
        };
        if !register_datasets
            && !has_new_ack
            && rejected.is_empty()
            && notifications.is_empty()
            && self.last_persisted.lock().as_ref() == Some(&state_row)
        {
            return None;
        }
        let masks = self.keys.secrets().mask().masks().clone();
        let notifier = (!notifications.is_empty() && self.notifier.activation.subscribed())
            .then(|| self.notifier.clone());
        let persisted_row = state_row.clone();
        let ack_for_cache = acknowledged.clone();
        let sink_name = self.name.clone();
        let configured_datasets = self.settings.datasets.clone();
        match self
            .state
            .write(move |connection| {
                if register_datasets {
                    let datasets = if configured_datasets.is_empty() {
                        let declared: Vec<String> =
                            goodfetch_dataset::Declarations::read(connection)?
                                .declarations()
                                .iter()
                                .map(|declaration| declaration.name.clone())
                                .collect();
                        if declared.is_empty() {
                            vec!["default".to_owned()]
                        } else {
                            declared
                        }
                    } else {
                        configured_datasets
                    };
                    for dataset in &datasets {
                        goodfetch_dataset::register_sink(connection, dataset, &sink_name)?;
                    }
                }
                for (dataset, number) in &acknowledged {
                    goodfetch_dataset::acknowledge_sink(connection, dataset, &sink_name, *number)?;
                }
                for entry in &rejected {
                    dead_letters::record(connection, entry, &masks)?;
                }
                let mut first = None;
                for notification in notifications {
                    let row_id = report::record_notification(connection, &notification, &masks)?;
                    if let Some(notifier) = &notifier
                        && notifier.queue(connection, row_id, &notification)?
                    {
                        first.get_or_insert(row_id);
                    }
                }
                report::record_state(connection, &state_row)?;
                Ok(first)
            })
            .await
        {
            Ok(result) => {
                *self.last_persisted.lock() = Some(persisted_row);
                let mut last = self.last_acknowledged.lock();
                for (dataset, number) in ack_for_cache {
                    last.entry(dataset)
                        .and_modify(|prev| *prev = (*prev).max(number))
                        .or_insert(number);
                }
                result
            }
            Err(error) => {
                tracing::warn!(sink = %self.name, %error, "Sink state could not be recorded in the run file");
                None
            }
        }
    }

    /// Retries dead letters stored for this Sink in this Run (on resume)
    /// and in earlier ended Crawl Runs, removing each that succeeds and
    /// updating each that is rejected again (ADR 0026).
    async fn retry_dead_letters(&self, driver: &Arc<Mutex<Driver<BuiltInSink>>>) {
        let masks = self.keys.secrets().mask().masks().clone();
        self.retry_own_dead_letters(driver, &masks).await;
        self.retry_past_runs_dead_letters(driver, &masks).await;
    }

    async fn retry_own_dead_letters(
        &self,
        driver: &Arc<Mutex<Driver<BuiltInSink>>>,
        masks: &Masks,
    ) {
        if self.notifier.activation.ensure_live().is_err() {
            return;
        }
        let sink_name = self.name.clone();
        let driver = Arc::clone(driver);
        let activation = Arc::clone(&self.notifier.activation);
        let retried = self
            .state
            .read(move |run_file| {
                retry_in_while(run_file, &sink_name, &driver, || {
                    activation.ensure_live().is_ok()
                })
            })
            .await;
        let Ok(Some((snapshot, outcome))) = retried else {
            return;
        };
        if (outcome.delivered.is_empty() && outcome.still_rejected.is_empty())
            || self.notifier.activation.ensure_live().is_err()
        {
            return;
        }
        let sink_name = self.name.clone();
        let masks = masks.clone();
        let activation = Arc::clone(&self.notifier.activation);
        if let Err(error) = self
            .state
            .write(move |connection| {
                if activation.ensure_live().is_err() {
                    return Ok(());
                }
                apply_retry_outcome(connection, &sink_name, &snapshot, &outcome, &masks)
            })
            .await
        {
            tracing::warn!(sink = %self.name, %error, "dead-letter retry results could not be saved");
        }
    }

    async fn retry_past_runs_dead_letters(
        &self,
        driver: &Arc<Mutex<Driver<BuiltInSink>>>,
        masks: &Masks,
    ) {
        if self.notifier.activation.ensure_live().is_err() {
            return;
        }
        let Ok(rows) = self.runs.list(RunListParams::default()).await else {
            return;
        };
        for row in rows {
            if self.notifier.activation.ensure_live().is_err() {
                return;
            }
            if row.run_id == *self.identity.id()
                || row.presence != Presence::Present
                || row.lifecycle == Lifecycle::Running
                || row.kind != RunKind::Crawl
            {
                continue;
            }
            self.retry_past_run_dead_letters(row.run_id, driver, masks)
                .await;
        }
    }

    async fn prepare_and_retry_past_run_dead_letters(
        &self,
        past_run_id: &RunId,
        driver: &Arc<Mutex<Driver<BuiltInSink>>>,
    ) -> Option<(
        run_row::RunInstance,
        BTreeMap<String, dead_letters::DeadLetter>,
        RetryOutcome,
    )> {
        let mut reader = self.runs.reader(past_run_id.clone()).await.ok()?;
        if self.notifier.activation.ensure_live().is_err() {
            return None;
        }
        let sink_name = self.name.clone();
        let driver_for_read = Arc::clone(driver);
        let activation_for_read = Arc::clone(&self.notifier.activation);
        let (past_instance, snapshot, prepared_entries) = reader
            .read(move |run_file| {
                if activation_for_read.ensure_live().is_err()
                    || run_row::lifecycle(run_file)? == Lifecycle::Running
                    || !run_row::is_of_kind(run_file, RunKind::Crawl)?
                {
                    return Ok(None);
                }
                let Some(past_instance) = run_row::instance(run_file)? else {
                    return Ok(None);
                };
                let entries = dead_letters::list(run_file, &sink_name)?;
                if entries.is_empty() || activation_for_read.ensure_live().is_err() {
                    return Ok(None);
                }
                let snapshot: BTreeMap<String, dead_letters::DeadLetter> = entries
                    .iter()
                    .map(|entry| (entry.delivery_id.as_str().to_owned(), entry.clone()))
                    .collect();
                let prepared_entries = driver_for_read
                    .lock()
                    .prepare_dead_letters(run_file, entries)?;
                Ok(Some((past_instance, snapshot, prepared_entries)))
            })
            .await
            .ok()??;
        let driver_for_retry = Arc::clone(driver);
        let activation_for_retry = Arc::clone(&self.notifier.activation);
        let opener = reader.opener();
        let outcome = reader
            .blocking(move || {
                let mut should_continue = || {
                    activation_for_retry.ensure_live().is_ok()
                        && past_run_fence_on_disk(&opener, past_instance)
                };
                let outcome = driver_for_retry
                    .lock()
                    .retry_prepared_dead_letters_while(&prepared_entries, &mut should_continue);
                should_continue().then_some(outcome)
            })
            .await?;
        Some((past_instance, snapshot, outcome))
    }

    async fn retry_past_run_dead_letters(
        &self,
        past_run_id: RunId,
        driver: &Arc<Mutex<Driver<BuiltInSink>>>,
        masks: &Masks,
    ) {
        let Some((past_instance, snapshot, outcome)) = self
            .prepare_and_retry_past_run_dead_letters(&past_run_id, driver)
            .await
        else {
            return;
        };
        if (outcome.delivered.is_empty() && outcome.still_rejected.is_empty())
            || self.notifier.activation.ensure_live().is_err()
        {
            return;
        }
        let targeted_snapshot: BTreeMap<String, dead_letters::DeadLetter> = outcome
            .delivered
            .iter()
            .map(crate::contract::DeliveryId::as_str)
            .chain(
                outcome
                    .still_rejected
                    .iter()
                    .map(|entry| entry.delivery_id.as_str()),
            )
            .filter_map(|id| snapshot.get(id).map(|entry| (id.to_owned(), entry.clone())))
            .collect();
        let sink_name_for_check = self.name.clone();
        let sink_name = self.name.clone();
        let masks = masks.clone();
        let activation = Arc::clone(&self.notifier.activation);
        if let Err(error) = self
            .runs
            .update_ended_if(
                past_run_id.clone(),
                move |connection| {
                    if activation.ensure_live().is_err()
                        || !past_run_fence_matches(connection, past_instance)?
                    {
                        return Ok(false);
                    }
                    let current = dead_letters::list(connection, &sink_name_for_check)?;
                    Ok(current.iter().any(|entry| {
                        targeted_snapshot
                            .get(entry.delivery_id.as_str())
                            .is_some_and(|expected| expected == entry)
                    }))
                },
                move |connection| {
                    apply_retry_outcome(connection, &sink_name, &snapshot, &outcome, &masks)?;
                    report::refresh_stored_report(connection)
                },
            )
            .await
        {
            tracing::warn!(sink = %self.name, run_id = %past_run_id, %error, "earlier Run's dead letters could not be updated");
        }
    }

    /// Its delivery driver, opened by the first probe or delivery to reach
    /// it.
    async fn driver(&self) -> Result<Arc<Mutex<Driver<BuiltInSink>>>, OpenError> {
        self.driver
            .get_or_init(|| async {
                self.notifier
                    .activation
                    .ensure_live()
                    .map_err(OpenError::Refused)?;
                let run = RunCopy {
                    run_id: self.identity.id().as_str().to_owned(),
                    run_epoch: self.state.epoch(),
                };
                let destination = Destination {
                    name: &self.name,
                    settings: &self.settings,
                    layer: self.layer,
                    write_timeout: self.write_timeout,
                    run_id: Some(self.identity.id()),
                    endpoint: &self.endpoint,
                    http_listener_origin: self.http_listener_origin.as_deref(),
                    files_rotation: self.files_rotation,
                    plugins: &self.plugins,
                    resolved_settings: &self.resolved_settings,
                    accounts: Some(&self.accounts),
                    bridge_dir: self.identity.folder().join("bridge-sinks"),
                    sink_process_cache_dir: self.process_cache_dir.clone(),
                };
                destination
                    .open_live(
                        self.keys.secrets(),
                        self.identity.owner(),
                        self.identity.clock(),
                        run,
                        Arc::clone(&self.notifier.activation),
                    )
                    .await
                    .map(|driver| Arc::new(Mutex::new(driver)))
            })
            .await
            .clone()
    }
}

/// Whether `connection` still holds the same ended Crawl Run instance
/// (`Stopped`, `Finished`, or `Failed` — never `Running`) at the same
/// `live_epoch`, rejecting discarded+reused Runs and in-place reopens.
fn past_run_fence_matches(
    connection: &Connection,
    expected: run_row::RunInstance,
) -> rusqlite::Result<bool> {
    Ok(run_row::lifecycle(connection)? != Lifecycle::Running
        && run_row::is_of_kind(connection, RunKind::Crawl)?
        && run_row::instance(connection)? == Some(expected))
}

/// Reopens the past Run's file by path read-only (catching unlinked inodes
/// after `run.discard` as well as in-place `live_epoch`/lifecycle changes),
/// verifies [`past_run_fence_matches`], and drops the transient connection
/// immediately.
fn past_run_fence_on_disk(opener: &RunFileOpener, expected: run_row::RunInstance) -> bool {
    matches!(
        opener.open(),
        Ok(Some(conn)) if past_run_fence_matches(&conn, expected).unwrap_or(false)
    )
}

/// Retries every dead letter of `sink_name` stored in `run_file` through
/// `driver` while `should_continue` holds, returning the pre-retry snapshot
/// paired with the retry outcome, or `None` when none are stored or stopped.
fn retry_in_while(
    run_file: &Connection,
    sink_name: &str,
    driver: &Mutex<Driver<BuiltInSink>>,
    mut should_continue: impl FnMut() -> bool,
) -> rusqlite::Result<Option<(BTreeMap<String, dead_letters::DeadLetter>, RetryOutcome)>> {
    let entries = dead_letters::list(run_file, sink_name)?;
    if entries.is_empty() || !should_continue() {
        return Ok(None);
    }
    let snapshot: BTreeMap<String, dead_letters::DeadLetter> = entries
        .iter()
        .map(|entry| (entry.delivery_id.as_str().to_owned(), entry.clone()))
        .collect();
    let outcome =
        driver
            .lock()
            .retry_dead_letters_while(run_file, &entries, &mut should_continue)?;
    if !should_continue() {
        return Ok(None);
    }
    Ok(Some((snapshot, outcome)))
}

/// Applies `outcome` to `connection`'s `sink_dead_letters`, touching only rows
/// that still match `snapshot` exactly: removes each delivered dead letter and
/// conditionally updates each still-rejected one without mutating `record` JSON
/// or inserting removed rows.
fn apply_retry_outcome(
    connection: &Connection,
    sink_name: &str,
    snapshot: &BTreeMap<String, dead_letters::DeadLetter>,
    outcome: &RetryOutcome,
    masks: &Masks,
) -> rusqlite::Result<()> {
    let current: BTreeMap<String, dead_letters::DeadLetter> =
        dead_letters::list(connection, sink_name)?
            .into_iter()
            .map(|entry| (entry.delivery_id.as_str().to_owned(), entry))
            .collect();
    for id in &outcome.delivered {
        if let Some(expected) = snapshot.get(id.as_str())
            && current.get(id.as_str()) == Some(expected)
        {
            dead_letters::remove(connection, sink_name, id)?;
        }
    }
    for entry in &outcome.still_rejected {
        if let Some(expected) = snapshot.get(entry.delivery_id.as_str())
            && current.get(entry.delivery_id.as_str()) == Some(expected)
        {
            dead_letters::update_retried(connection, entry, expected.attempts, masks)?;
        }
    }
    Ok(())
}

/// Why a probe that answered `failure` proved nothing, without the
/// destination's own text, which may echo a credential.
fn probe_failed(failure: &Failure) -> String {
    format!("its destination failed the probe ({:?})", failure.kind())
}

/// Delivers to `sink` at each of the run file's commits until it stops,
/// the Run's tasks are cancelled or the run file's writer ends. Its waits
/// end at the stop, never only at a commit: the writer, an actor of the
/// Run, ends only after the Run's tasks, this one among them.
async fn keep_delivering(sink: Arc<Sink>) {
    let mut commits = sink.state.commits();
    let mut phase = sink.phase.subscribe();
    let clock = sink.identity.clock();
    let owner = sink.identity.owner().clone();
    let mut next_reprobe_at = sink.reprobe_interval.map(|interval| clock.now() + interval);
    if let Some(wait) = sink
        .driver
        .get()
        .and_then(|res| res.as_ref().ok().and_then(|drv| drv.lock().pending_retry()))
    {
        let wait = next_reprobe_at
            .map(|due| due.saturating_duration_since(clock.now()))
            .map_or(wait, |reprobe| wait.min(reprobe));
        tokio::select! {
            biased;
            _ = phase.wait_for(|phase| *phase != SinkPhase::Running) => return,
            () = owner.cancelled() => {
                sink.stop();
                return;
            }
            () = clock.sleep(wait) => {}
        }
    }
    while *phase.borrow_and_update() == SinkPhase::Running {
        let next = sink.deliver(Pass::Live).await;
        if !matches!(next, Next::Stop) && next_reprobe_at.is_some_and(|due| clock.now() >= due) {
            if !sink.reprobe().await {
                return;
            }
            next_reprobe_at = sink.reprobe_interval.map(|interval| clock.now() + interval);
        }
        let flush_after = sink.driver.get().and_then(|res| {
            res.as_ref()
                .ok()
                .and_then(|drv| drv.lock().next_flush_after())
        });
        let reprobe_after = next_reprobe_at.map(|due| due.saturating_duration_since(clock.now()));
        let wake_after = match (flush_after, reprobe_after) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let goes_on = async {
            match next {
                Next::Wait => match wake_after {
                    Some(after) => {
                        tokio::select! {
                            res = commits.changed() => res.is_ok(),
                            () = clock.sleep(after) => true,
                        }
                    }
                    None => commits.changed().await.is_ok(),
                },
                Next::Retry(after) => {
                    let wait = reprobe_after.map_or(after, |reprobe| after.min(reprobe));
                    clock.sleep(wait).await;
                    true
                }
                Next::Stop => false,
            }
        };
        tokio::select! {
            biased;
            _ = phase.wait_for(|phase| *phase != SinkPhase::Running) => return,
            () = owner.cancelled() => {
                sink.stop();
                return;
            }
            goes_on = goes_on => if !goes_on {
                return;
            },
        }
    }
}

/// Each Sink `settings` name, with its entry.
fn entries(settings: &Resolved) -> impl Iterator<Item = (String, SinkSettings)> + '_ {
    settings
        .value(&SINKS)
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, entry)| {
            let entry = goodfetch_protocol::foxhound::sink::read_sink_settings(entry)
                .expect("invariant: `sinks` resolved only from entries its shape's check read");
            (name.clone(), entry)
        })
}

/// The weakest Guarantee class `settings` accept of each Sink.
fn minimum(settings: &Resolved) -> Option<GuaranteeClass> {
    serde_json::from_value(settings.value(&CRAWL_MIN_SINK_GUARANTEE).clone())
        .expect("invariant: `crawl.min_sink_guarantee` resolves to one of its choices or null")
}

/// Refuses the Sink `name`, of entry `sink` set in `layer`, when it asks
/// for what this engine does not deliver yet.
///
/// # Errors
///
/// `capability_unavailable` naming the entry's key that asks for it.
fn deliverable(name: &str, sink: &SinkSettings, layer: SettingsLayer) -> Result<(), CallError> {
    let Some((key, kind)) = unavailable(sink) else {
        return Ok(());
    };
    let key = format!("{}.{name}.{key}", SINKS.name);
    Err(CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "`{}` asks for a Sink's `{kind}`, which this engine does not deliver yet: use one of the built-in Sink types (`sqlite`, `webhook`, `s3`, `gcs`, `azure_blob`, `postgres`, `supabase`, `mysql`, `duckdb`, `smtp`, `sftp`, `ftp`) with its supported `deliver` mode, or leave the Sink out.",
            named::setting_in(&key, layer),
        ),
        &CapabilityUnavailableDetails {
            key,
            layer,
            kind,
            fix: "use a built-in Sink type with its supported `deliver` mode".to_owned(),
        },
    ))
}

/// The key of `sink`'s entry that asks for what this engine does not
/// deliver yet, with the feature it asks for; none when it delivers it.
fn unavailable(sink: &SinkSettings) -> Option<(&'static str, String)> {
    let Some(sink_type) = sink.sink_type else {
        return sink
            .deliver
            .filter(|deliver| *deliver != DeliveredAs::Records)
            .map(|deliver| ("deliver", wire_name(serde_json::to_value(deliver))));
    };
    if !matches!(
        sink_type,
        SinkType::Sqlite
            | SinkType::Webhook
            | SinkType::S3
            | SinkType::Gcs
            | SinkType::AzureBlob
            | SinkType::Postgres
            | SinkType::Supabase
            | SinkType::Mysql
            | SinkType::Duckdb
            | SinkType::Smtp
            | SinkType::Sftp
            | SinkType::Ftp
            | SinkType::Airbyte
            | SinkType::Singer
            | SinkType::Mongodb
    ) {
        return Some(("type", wire_name(serde_json::to_value(sink_type))));
    }
    if matches!(
        sink_type,
        SinkType::S3 | SinkType::Gcs | SinkType::AzureBlob | SinkType::Sftp | SinkType::Ftp
    ) {
        return sink
            .deliver
            .filter(|deliver| *deliver != DeliveredAs::Files)
            .map(|deliver| ("deliver", wire_name(serde_json::to_value(deliver))));
    }
    sink.deliver
        .filter(|deliver| *deliver != DeliveredAs::Records)
        .map(|deliver| ("deliver", wire_name(serde_json::to_value(deliver))))
}

/// The layer that set `sinks`, the Run's when none did.
fn layer(settings: &Resolved) -> SettingsLayer {
    settings
        .effective(&SINKS)
        .map_or(SettingsLayer::Run, |effective| effective.layer)
}

/// The crawl's `crawl.on_sink_failure` choice, defaulting to `continue`.
fn on_sink_failure(settings: &Resolved) -> OnSinkFailure {
    serde_json::from_value(settings.value(&CRAWL_ON_SINK_FAILURE).clone()).unwrap_or_default()
}

/// The Run's `timeout.sink_write` duration, defaulting to 30 s (ADR 0080).
pub(super) fn sink_write_timeout(settings: &Resolved) -> Duration {
    settings
        .value(&TIMEOUT_SINK_WRITE)
        .as_u64()
        .map_or(DEFAULT_WRITE_TIMEOUT, Duration::from_millis)
}

/// The Continuous crawl's `sink.reprobe_interval`, defaulting to 24 hours (ADR 0139).
fn sink_reprobe_interval(settings: &Resolved) -> Duration {
    let ms = settings
        .value(&SINK_REPROBE_INTERVAL)
        .as_u64()
        .unwrap_or(SINK_DEFAULT_REPROBE_INTERVAL_MS);
    Duration::from_millis(ms.max(1))
}

/// The Continuous crawl's `sink.files.rotate_size` (1 GiB) and
/// `sink.files.rotate_after` (24 hours) defaults (ADR 0139).
fn sink_files_rotation(settings: &Resolved) -> (usize, Duration) {
    let size = settings
        .value(&SINK_FILES_ROTATE_SIZE)
        .as_u64()
        .unwrap_or(SINK_FILES_DEFAULT_ROTATE_SIZE_BYTES);
    let after_ms = settings
        .value(&SINK_FILES_ROTATE_AFTER)
        .as_u64()
        .unwrap_or(SINK_FILES_DEFAULT_ROTATE_AFTER_MS);
    (
        usize::try_from(size).unwrap_or(usize::MAX).max(1),
        Duration::from_millis(after_ms.max(1)),
    )
}

/// The wire name of a value of one of the Sink entry's enums.
fn wire_name(value: serde_json::Result<serde_json::Value>) -> String {
    value
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .expect("invariant: a Sink entry's enums encode as their snake_case names")
}
