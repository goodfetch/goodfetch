//! The Sink Plugin kind's adapters (ADRs 0008, 0026, 0033, 0104, 0127 and 0129;
//! spec #597, issues 1129 and 1140): wraps a confined process `sink` Plugin or
//! an SDK-registered `sinks` handler behind `goodfetch-sink`'s [`Primitives`]
//! trait so ADR 0129's delivery driver owns retries, delivery IDs, run epochs,
//! dead letters, and Guarantee-class enforcement once for every Sink.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::framing::Received;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::ledger::RunCharging;
use goodfetch_engine::plugin_host::instance::{CallFailure, CallOptions};
use goodfetch_engine::plugin_kinds::run_plugins::RunKindPlugin;
use goodfetch_engine::plugin_kinds::{
    Accounts, Failure as PluginFailure, PluginCall, call_sdk_handler,
};
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::{CallError, named};
use goodfetch_protocol::catalog::OperationClass;
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, WaitedFor};
use goodfetch_protocol::foxhound::sink::{
    SINK_HANDLER_FAILED, SINK_PLUGIN_DELIVER, SINK_PLUGIN_FINISH, SINK_PLUGIN_KIND,
    SINK_PLUGIN_PROBE, SINK_UNAVAILABLE, SINKS, SinkHandlerFailedDetails, SinkPluginDeliverParams,
    SinkPluginDeliverResult, SinkPluginFinishParams, SinkPluginFinishResult, SinkPluginProbeParams,
    SinkPluginProbeResult, SinkPluginRecord, SinkUnavailableDetails, WriteMode,
};
use goodfetch_protocol::plugin::approvals::{PLUGIN_NOT_ALLOWED, PLUGIN_PERMISSION_DENIED};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_SINK_WRITE};
use goodfetch_protocol::usage::LIMIT_REACHED;
use serde::Serialize;

use crate::contract::{
    Batch, Failure, FailureKind, Primitives, Probe, RunCopy, SwappedRecords, Written,
};
use crate::throughput::DEFAULT_WRITE_TIMEOUT;

/// Errors returned by [`PluginSink`] before mapping to [`Failure`].
#[derive(Debug, thiserror::Error)]
pub enum PluginSinkError {
    /// A typed engine/protocol failure from calling the Plugin or SDK handler
    /// (`sink_handler_failed`, `sink_unavailable`, `deadline_exceeded`,
    /// `lease_lost`, `limit_reached`, etc.).
    #[error("{0}")]
    Call(CallError),
    /// The destination explicitly rejected one or more Records in the batch.
    #[error("{0}")]
    Rejected(String),
    /// No active Tokio runtime when called through synchronous [`Primitives`].
    #[error("Sink Plugin requires an active Tokio runtime")]
    NoRuntime,
}

impl PluginSinkError {
    /// Returns the underlying [`CallError`], when this failure carries one.
    #[must_use]
    pub const fn call_error(&self) -> Option<&CallError> {
        match self {
            Self::Call(error) => Some(error),
            Self::Rejected(_) | Self::NoRuntime => None,
        }
    }
}

/// Builds `sink_handler_failed` for a process Plugin whose answer could not be
/// taken (ADR 0127: keeps the Plugin's text out of the error).
#[must_use]
fn handler_failed(sink: &str, delivery_id: Option<&str>) -> CallError {
    CallError::new(
        &SINK_HANDLER_FAILED,
        format!(
            "The Sink `{sink}` named by {} answered with what the engine cannot take.",
            named::setting(SINKS.name),
        ),
        &SinkHandlerFailedDetails {
            sink: sink.to_owned(),
            delivery_id: delivery_id.map(str::to_owned),
            handler: None,
            exception_type: None,
            exception_message: None,
            exception_stack: None,
        },
    )
}

/// Builds `sink_unavailable` for a Sink Plugin or SDK handler no one answers for.
#[must_use]
pub(crate) fn unavailable(sink: &str) -> CallError {
    CallError::new(
        &SINK_UNAVAILABLE,
        format!(
            "No Sink answers for `{sink}`, which {} names.",
            named::setting(SINKS.name),
        ),
        &SinkUnavailableDetails {
            sink: sink.to_owned(),
        },
    )
}

/// Owned handles for Run-scoped Plugin accounting (`plugin_calls`,
/// `plugin_time`, `trace/plugin-calls.jsonl`), bridging [`RunAccounts`] into
/// a `'static` [`PluginSink`].
#[derive(Clone)]
pub struct SinkAccounts {
    /// Which Run the Sink delivers for.
    pub identity: RunIdentity,
    /// The Run's charging handle.
    pub charging: RunCharging,
    /// The Run's trace writer.
    pub trace: RunTrace,
}

impl std::fmt::Debug for SinkAccounts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SinkAccounts")
            .field("run_id", self.identity.id())
            .finish_non_exhaustive()
    }
}

impl SinkAccounts {
    fn as_run_accounts(&self) -> RunAccounts<'_> {
        RunAccounts {
            identity: &self.identity,
            charging: &self.charging,
            trace: &self.trace,
        }
    }
}

/// A Sink implemented by a confined process Plugin or an SDK handler registered
/// by name on the Run's owning Connection (ADRs 0026, 0033 and 0104).
#[derive(Clone, Debug)]
pub struct PluginSink {
    name: String,
    resolved: RunKindPlugin,
    mode: WriteMode,
    /// The active copy's accepted batches, pending confirmation by finish.
    staged_records: Option<(RunCopy, u64)>,
    swaps: SwappedRecords,
    key: Option<Vec<String>>,
    clock: Clock,
    accounts: Option<SinkAccounts>,
    lease: Option<Arc<dyn LeaseCheck>>,
    write_timeout: Duration,
    layer: SettingsLayer,
}

impl PluginSink {
    /// Wraps a resolved [`RunKindPlugin`] (`Process` or `Sdk`) for `sinks.<name>`.
    #[must_use]
    pub fn from_resolved(
        name: impl Into<String>,
        resolved: RunKindPlugin,
        mode: WriteMode,
        key: Option<Vec<String>>,
        clock: Clock,
    ) -> Self {
        Self {
            name: name.into(),
            resolved,
            mode,
            staged_records: None,
            swaps: SwappedRecords::default(),
            key,
            clock,
            accounts: None,
            lease: None,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            layer: SettingsLayer::Run,
        }
    }

    /// Attaches Run accounting (`plugin_calls`, `plugin_time`, `trace/plugin-calls.jsonl`).
    #[must_use]
    pub fn with_accounts(mut self, accounts: SinkAccounts) -> Self {
        self.accounts = Some(accounts);
        self
    }

    /// Bounds every `sink.*` call by `lease`, refusing calls once the lease
    /// ends and never outliving [`LeaseCheck::enclosing`] (story 235).
    #[must_use]
    pub fn with_lease(mut self, lease: Arc<dyn LeaseCheck>) -> Self {
        self.lease = Some(lease);
        self
    }

    /// Configures the per-delivery `timeout.sink_write` duration and setting
    /// layer reported in `deadline_exceeded`.
    #[must_use]
    pub const fn with_write_timeout(mut self, timeout: Duration, layer: SettingsLayer) -> Self {
        self.write_timeout = timeout;
        self.layer = layer;
        self
    }

    /// Probes the Sink asynchronously (`sink.probe`), reporting its Guarantee
    /// class and per-Dataset watermarks (ADR 0026).
    ///
    /// # Errors
    ///
    /// [`PluginSinkError::Call`] when the Plugin or SDK handler fails, times
    /// out under `timeout.sink_write`, or is unavailable.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight process Plugin or SDK call.
    pub async fn probe_async(&self, run: &RunCopy) -> Result<Probe, PluginSinkError> {
        let params = SinkPluginProbeParams {
            run_id: run.run_id.clone(),
            run_epoch: run.run_epoch,
            write_mode: self.mode,
            key: self.key.clone(),
            handler: self.sdk_handler_name(),
        };
        let received = self
            .call_accounted(SINK_PLUGIN_PROBE, &params, None, self.write_timeout)
            .await?;
        let result: SinkPluginProbeResult = match received.read() {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    sink = %self.name,
                    %error,
                    "a Sink answered `sink.probe` with an unreadable result"
                );
                let err = handler_failed(&self.name, None);
                self.record_malformed_result(SINK_PLUGIN_PROBE, &err).await;
                return Err(PluginSinkError::Call(err));
            }
        };
        Ok(Probe {
            class: result.guarantee_class,
            delivered: result.delivered,
            superseded_by: result.superseded_run_epoch,
        })
    }

    /// Delivers `batch` asynchronously (`sink.deliver`) bounded by `timeout`
    /// (`timeout.sink_write`) and any attached lease (ADRs 0008, 0033, 0080).
    ///
    /// # Errors
    ///
    /// [`PluginSinkError::Call`] with `deadline_exceeded` (naming
    /// `timeout.sink_write`), `sink_handler_failed`, `sink_unavailable`, or
    /// `lease_lost`; [`PluginSinkError::Rejected`] when the destination
    /// explicitly rejected Records in the batch.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future sends `$/cancel` to the Plugin or SDK handler;
    /// `sink.deliver` is idempotent-write class under ADR 0008's delivery ID.
    pub async fn deliver_async(
        &mut self,
        batch: &Batch,
        timeout: Duration,
    ) -> Result<Written, PluginSinkError> {
        if batch.records.is_empty() {
            return Ok(Written::Delivered);
        }
        let delivery_id = batch.records[0].delivery_id.as_str().to_owned();
        let params = SinkPluginDeliverParams {
            delivery_id: delivery_id.clone(),
            run_id: batch.run.run_id.clone(),
            run_epoch: batch.run.run_epoch,
            dataset: batch.dataset.clone(),
            records: batch
                .records
                .iter()
                .map(|record| SinkPluginRecord {
                    delivery_id: record.delivery_id.as_str().to_owned(),
                    number: record.number,
                    committed_at: record.committed_at.clone(),
                    value: record.value.clone(),
                    key: record.key.as_ref().map(|v| match v {
                        serde_json::Value::Array(items) => items.clone(),
                        other => vec![other.clone()],
                    }),
                })
                .collect(),
            write_mode: self.mode,
            key: self.key.clone(),
            declared_schema: batch.declared_schema.clone(),
            handler: self.sdk_handler_name(),
        };
        let received = self
            .call_accounted(SINK_PLUGIN_DELIVER, &params, Some(&delivery_id), timeout)
            .await?;
        let result: SinkPluginDeliverResult = match received.read() {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    sink = %self.name,
                    delivery_id = %delivery_id,
                    %error,
                    "a Sink answered `sink.deliver` with an unreadable result"
                );
                let err = handler_failed(&self.name, Some(&delivery_id));
                self.record_malformed_result(SINK_PLUGIN_DELIVER, &err)
                    .await;
                return Err(PluginSinkError::Call(err));
            }
        };
        if let Some(epoch) = result.superseded_run_epoch {
            return Ok(Written::Superseded { run_epoch: epoch });
        }
        if !result.rejected.is_empty() {
            let reasons: Vec<String> = result
                .rejected
                .iter()
                .map(|entry| {
                    format!(
                        "record {} ({}): {}",
                        entry.number, entry.delivery_id, entry.reason
                    )
                })
                .collect();
            return Err(PluginSinkError::Rejected(reasons.join("; ")));
        }
        if !result.delivered {
            return Err(PluginSinkError::Call(handler_failed(
                &self.name,
                Some(&delivery_id),
            )));
        }
        if self.mode == WriteMode::Replace {
            let count = u64::try_from(batch.records.len()).unwrap_or(u64::MAX);
            match &mut self.staged_records {
                Some((run, staged)) if *run == batch.run => *staged = staged.saturating_add(count),
                _ => self.staged_records = Some((batch.run.clone(), count)),
            }
        }
        Ok(Written::Delivered)
    }

    /// Finalises delivery asynchronously (`sink.finish`) at the end of a Run.
    ///
    /// # Errors
    ///
    /// As [`Self::probe_async`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight `sink.finish` call.
    pub async fn finish_async(&mut self, run: &RunCopy) -> Result<Written, PluginSinkError> {
        let params = SinkPluginFinishParams {
            run_id: run.run_id.clone(),
            run_epoch: run.run_epoch,
            handler: self.sdk_handler_name(),
        };
        let received = self
            .call_accounted(SINK_PLUGIN_FINISH, &params, None, self.write_timeout)
            .await?;
        let result: SinkPluginFinishResult = match received.read() {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    sink = %self.name,
                    %error,
                    "a Sink answered `sink.finish` with an unreadable result"
                );
                let err = handler_failed(&self.name, None);
                self.record_malformed_result(SINK_PLUGIN_FINISH, &err).await;
                return Err(PluginSinkError::Call(err));
            }
        };
        if let Some(epoch) = result.superseded_run_epoch {
            return Ok(Written::Superseded { run_epoch: epoch });
        }
        if !result.delivered {
            return Err(PluginSinkError::Call(handler_failed(&self.name, None)));
        }
        // The Plugin confirms whole batches without reporting a row count.
        // A takeover can finish without ever staging a batch of its own.
        if let Some((_, count)) = self.staged_records.take_if(|(copy, _)| copy == run) {
            self.swaps.committed(count);
        }
        Ok(Written::Delivered)
    }

    fn sdk_handler_name(&self) -> Option<String> {
        match &self.resolved {
            RunKindPlugin::Sdk { .. } => Some(self.name.clone()),
            RunKindPlugin::Process { .. } => None,
        }
    }

    async fn call_accounted<P: Serialize + Sync>(
        &self,
        method: &'static str,
        params: &P,
        delivery_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Received, PluginSinkError> {
        let call = PluginCall {
            plugin: &self.name,
            kind: SINK_PLUGIN_KIND.name,
            method,
            class: OperationClass::IdempotentWrite,
            time: 0,
            failed: None,
        };
        if let Some(accounts) = &self.accounts {
            accounts
                .as_run_accounts()
                .call_starts(&call)
                .await
                .map_err(PluginSinkError::Call)?;
        }
        let started = self.clock.now();
        let outcome = self.call_raw(method, params, delivery_id, timeout).await;
        let failed = outcome
            .as_ref()
            .err()
            .and_then(|err| err.call_error().map(CallError::code));
        let ended = call.ended(self.clock.now().duration_since(started), failed);
        if let Some(accounts) = &self.accounts
            && let Err(refused) = accounts.as_run_accounts().call_ended(&ended).await
            && outcome.is_ok()
        {
            return Err(PluginSinkError::Call(refused));
        }
        outcome
    }

    async fn call_raw<P: Serialize + Sync>(
        &self,
        method: &'static str,
        params: &P,
        delivery_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Received, PluginSinkError> {
        let millis = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let deadline = Deadline::given(&TIMEOUT_SINK_WRITE, millis, self.layer);
        let on_malformed = || handler_failed(&self.name, delivery_id);
        let result = match &self.resolved {
            RunKindPlugin::Process { instance, .. } => {
                let mut options = CallOptions::idempotent_write(deadline);
                if let Some(lease) = &self.lease {
                    options = options.with_lease(Arc::clone(lease));
                }
                instance.call_under(method, params, options).await
            }
            RunKindPlugin::Sdk { client, clock } => {
                if let Some(lease) = &self.lease
                    && let Err(ended) = lease.check()
                {
                    return Err(PluginSinkError::Call(lease.withheld(ended, method)));
                }
                let enclosing = self.lease.as_deref().and_then(LeaseCheck::enclosing);
                let mut extra: Vec<(&str, &str)> =
                    vec![("sink", &self.name), ("handler", &self.name)];
                if let Some(id) = delivery_id {
                    extra.push(("delivery_id", id));
                }
                call_sdk_handler(
                    client,
                    clock,
                    method,
                    params,
                    (
                        Some((&deadline, WaitedFor::PLUGIN_ANSWER)),
                        enclosing.as_ref(),
                    ),
                    || unavailable(&self.name),
                    (SINK_HANDLER_FAILED.name, &extra),
                )
                .await
            }
        };
        match result {
            Ok(received) => Ok(received),
            Err(failure) => {
                let plugin_failure = match failure {
                    CallFailure::Unavailable(err) if err.code() != SINK_UNAVAILABLE.name => {
                        // Preserve `lease_lost` or other refused codes; normalize transport drops
                        // from process Plugins into `sink_unavailable` (ADR 0104).
                        if err.code() == goodfetch_protocol::plugin::PLUGIN_CRASHED.name {
                            PluginFailure::Ended(unavailable(&self.name))
                        } else {
                            PluginFailure::Ended(err)
                        }
                    }
                    other => PluginFailure::of(other, on_malformed),
                };
                if let Some(accounts) = &self.accounts
                    && let Some(entry) = goodfetch_engine::plugin_kinds::handler_failure_entry(
                        &self.name,
                        method,
                        None,
                        &plugin_failure,
                        SINK_HANDLER_FAILED.name,
                    )
                {
                    let _ = accounts.trace.record_handler_failure(entry).await;
                }
                Err(PluginSinkError::Call(plugin_failure.into_error()))
            }
        }
    }

    async fn record_malformed_result(&self, method: &'static str, error: &CallError) {
        if let Some(accounts) = &self.accounts
            && let Some(entry) = goodfetch_engine::plugin_kinds::handler_failure_entry(
                &self.name,
                method,
                None,
                &PluginFailure::Malformed(error.clone()),
                SINK_HANDLER_FAILED.name,
            )
        {
            let _ = accounts.trace.record_handler_failure(entry).await;
        }
    }
}

impl Primitives for PluginSink {
    type Error = PluginSinkError;

    fn published_records(&self) -> Option<u64> {
        self.swaps.published(self.mode)
    }

    fn probe(&mut self, run: &RunCopy) -> Result<Probe, Self::Error> {
        crate::contract::block_on_current(PluginSinkError::NoRuntime, self.probe_async(run))
    }

    fn write(&mut self, batch: &Batch) -> Result<Written, Self::Error> {
        self.write_with_timeout(batch, self.write_timeout)
    }

    fn write_with_timeout(
        &mut self,
        batch: &Batch,
        timeout: Duration,
    ) -> Result<Written, Self::Error> {
        crate::contract::block_on_current(
            PluginSinkError::NoRuntime,
            self.deliver_async(batch, timeout),
        )
    }

    fn finish(&mut self, run: &RunCopy) -> Result<Written, Self::Error> {
        crate::contract::block_on_current(PluginSinkError::NoRuntime, self.finish_async(run))
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        map_plugin_failure(&self.name, error)
    }
}

/// Translates a [`PluginSinkError`] into a driver [`Failure`] (ADR 0127).
///
/// When a sink process or Sink Plugin answers `sink_handler_failed` with
/// structured `details.sink_failure_kind`, maps that kind directly without
/// inspecting third-party error text. Any `"unrecognized"` or unknown kind is
/// mapped to [`FailureKind::Unrecognized`] (counted as transient by the
/// driver) and logged at `warn` with its redacted reason.
#[must_use]
pub fn map_plugin_failure(sink_name: &str, error: PluginSinkError) -> Failure {
    match error {
        PluginSinkError::Rejected(reason) => Failure::new(FailureKind::RejectedRecords, reason),
        PluginSinkError::NoRuntime => Failure::new(
            FailureKind::Permanent,
            "Sink Plugin requires an active Tokio runtime",
        ),
        PluginSinkError::Call(call_error) => map_plugin_call_error(sink_name, &call_error),
    }
}

fn map_plugin_call_error(sink_name: &str, call_error: &CallError) -> Failure {
    let code = call_error.code();
    if code == DEADLINE_EXCEEDED.name {
        return Failure::new(
            FailureKind::Transient,
            format!(
                "deadline_exceeded ({}): {}",
                TIMEOUT_SINK_WRITE.name,
                call_error.message()
            ),
        );
    }
    if code == LIMIT_REACHED.name {
        return Failure::new(FailureKind::QuotaExhausted, call_error.message().to_owned());
    }
    if code == PLUGIN_PERMISSION_DENIED.name || code == PLUGIN_NOT_ALLOWED.name {
        return Failure::new(FailureKind::Permanent, call_error.message().to_owned());
    }
    if code == SINK_HANDLER_FAILED.name {
        if let Some(details) = call_error.details()
            && let Some(kind_str) = details.get("sink_failure_kind").and_then(|v| v.as_str())
        {
            let reason = details
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| call_error.message())
                .to_owned();
            let retry_after = details
                .get("retry_after_ms")
                .and_then(serde_json::Value::as_u64)
                .map(Duration::from_millis);
            let kind = match kind_str {
                "transient" => FailureKind::Transient,
                "quota_exhausted" => FailureKind::QuotaExhausted,
                "rejected_records" => FailureKind::RejectedRecords,
                "auth" => FailureKind::Auth,
                "gone" => FailureKind::Gone,
                "permanent" => FailureKind::Permanent,
                _ => {
                    tracing::warn!(
                        sink = sink_name,
                        sink_failure_kind = kind_str,
                        reason = %reason,
                        "sink process reported unrecognized failure; counting as transient"
                    );
                    FailureKind::Unrecognized
                }
            };
            let failure = Failure::new(kind, reason);
            return match (kind, retry_after) {
                (FailureKind::Transient | FailureKind::QuotaExhausted, Some(wait)) => {
                    failure.with_retry_after(wait)
                }
                _ => failure,
            };
        }
        return Failure::new(
            FailureKind::Transient,
            format!("{code}: {}", call_error.message()),
        );
    }
    if code == SINK_UNAVAILABLE.name {
        return Failure::new(
            FailureKind::Transient,
            format!("{code}: {}", call_error.message()),
        );
    }
    tracing::warn!(
        sink = sink_name,
        code,
        message = %call_error.message(),
        "unrecognized sink plugin CallError; counting as transient"
    );
    Failure::new(FailureKind::Unrecognized, call_error.message().to_owned())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests run on a paused Tokio current-thread runtime with Clock::paused (ADR 0059)"
)]
#[expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use goodfetch_engine::CallError;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
    use goodfetch_engine::plugin_gate::PluginFetch;
    use goodfetch_engine::plugin_host::instance::{InMemoryPlugin, PluginInstance, Scope};
    use goodfetch_engine::plugin_kinds::run_plugins::RunKindPlugin;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::DEADLINE_EXCEEDED;
    use goodfetch_protocol::foxhound::sink::{
        GuaranteeClass, SINK_HANDLER_FAILED, SINK_UNAVAILABLE, WriteMode,
    };
    use goodfetch_protocol::plugin::PluginManifest;
    use goodfetch_protocol::run::PluginConfinement;
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_SINK_WRITE};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use super::{PluginSink, PluginSinkError};
    use crate::contract::{Batch, Delivered, DeliveryId, FailureKind, Primitives, RunCopy};

    #[derive(Debug)]
    struct EndedLease;

    impl LeaseCheck for EndedLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            Err(LeaseEnded::Lost)
        }

        fn withheld(&self, _ended: LeaseEnded, method: &str) -> CallError {
            CallError::new(
                &goodfetch_protocol::foxhound::crawl::LEASE_LOST,
                format!("lease lost before `{method}`"),
                &serde_json::json!({}),
            )
        }
    }

    fn test_manifest() -> PluginManifest {
        PluginManifest::read(
            json!({
                "manifest_version": "0.1",
                "name": "toy-sink",
                "version": "1.0.0",
                "kinds": ["sink"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap()
    }

    fn sample_batch() -> Batch {
        Batch {
            run: RunCopy {
                run_id: "run-1".to_owned(),
                run_epoch: 1,
            },
            dataset: "items".to_owned(),
            declared_schema: None,
            records: Arc::from([Delivered {
                delivery_id: DeliveryId::new("run-1", "toy-sink", "items", 1),
                number: 1,
                committed_at: "2026-11-29T00:00:00Z".to_owned(),
                value: json!({ "sku": "k-1" }),
                key: None,
            }]),
        }
    }

    /// Starts an in-memory `PluginInstance` with a peer task controlled by `on_request`.
    fn start_in_memory_sink(
        owner: &TaskOwner,
        clock: Clock,
        on_request: impl Fn(Value) -> Option<Value> + Send + Sync + 'static,
    ) -> PluginInstance {
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let fetch = Arc::new(
            PluginFetch::of(&settings, "toy-sink", clock, owner.blocking_threads()).unwrap(),
        );
        let (instance, mut peer) = PluginInstance::start_in_memory(
            owner,
            InMemoryPlugin {
                manifest: test_manifest(),
                product: Product::Foxhound,
                fetch,
                clock,
                spend: None,
            },
            Scope::Task(None),
        );
        let handler = Arc::new(on_request);
        owner.spawn(async move {
            let mut lines = BufReader::new(peer.from_engine).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if msg["method"] == "hello" {
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": {
                            "protocol_version": "0.1",
                            "name": "toy-sink",
                            "version": "1.0.0",
                            "kinds": [{ "kind": "sink", "capabilities": ["deliver"] }],
                            "network_level": "none",
                        },
                    });
                    let mut bytes = serde_json::to_vec(&reply).unwrap();
                    bytes.push(b'\n');
                    let _ = peer.to_engine.write_all(&bytes).await;
                    let _ = peer.to_engine.flush().await;
                    continue;
                }
                if msg.get("id").is_none() {
                    continue;
                }
                if let Some(mut reply) = handler(msg.clone()) {
                    reply["jsonrpc"] = json!("2.0");
                    reply["id"] = msg["id"].clone();
                    let mut bytes = serde_json::to_vec(&reply).unwrap();
                    bytes.push(b'\n');
                    let _ = peer.to_engine.write_all(&bytes).await;
                    let _ = peer.to_engine.flush().await;
                }
            }
        });
        instance
    }

    /// A hung `sink.deliver` call fails with `deadline_exceeded` naming
    /// `timeout.sink_write` once the paused clock advances past it (story 235).
    ///
    /// Covers: story:7-235, error:deadline_exceeded, setting:timeout.sink_write
    #[tokio::test(start_paused = true)]
    async fn hung_sink_deliver_fails_with_deadline_exceeded_naming_timeout_sink_write() {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let instance = start_in_memory_sink(&owner, clock, |_msg| None);
        let mut sink = PluginSink::from_resolved(
            "toy-sink",
            RunKindPlugin::Process {
                instance,
                confinement: PluginConfinement::Full,
            },
            WriteMode::Append,
            None,
            clock,
        )
        .with_write_timeout(Duration::from_secs(30), SettingsLayer::Run);

        let batch = sample_batch();
        let err = {
            let deliver = sink.deliver_async(&batch, Duration::from_secs(30));
            tokio::pin!(deliver);
            tokio::select! {
                _ = &mut deliver => panic!("hung delivery must not finish before timeout"),
                () = tokio::task::yield_now() => {}
            }
            tokio::time::advance(Duration::from_secs(30)).await;
            deliver.await.expect_err("hung delivery must time out")
        };
        let call_err = err.call_error().expect("timeout returns CallError");
        assert_eq!(call_err.code(), DEADLINE_EXCEEDED.name);
        let details = call_err
            .details()
            .expect("deadline_exceeded carries details");
        assert_eq!(
            details["limit"]["key"],
            json!(TIMEOUT_SINK_WRITE.name),
            "{details:?}"
        );

        let mapped = sink.map_failure(err);
        assert_eq!(mapped.kind(), FailureKind::Transient);
        owner.stop().await;
    }

    /// A `sink.deliver` call never outlives its request lease (story 235).
    ///
    /// Covers: story:7-235
    #[tokio::test(start_paused = true)]
    async fn sink_deliver_never_outlives_its_lease() {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let instance = start_in_memory_sink(&owner, clock, |_msg| None);
        let lease: Arc<dyn LeaseCheck> = Arc::new(EndedLease);
        let mut sink = PluginSink::from_resolved(
            "toy-sink",
            RunKindPlugin::Process {
                instance,
                confinement: PluginConfinement::Full,
            },
            WriteMode::Append,
            None,
            clock,
        )
        .with_lease(lease);

        let err = sink
            .deliver_async(&sample_batch(), Duration::from_secs(30))
            .await
            .expect_err("ended lease must refuse sink.deliver immediately");
        assert!(err.call_error().is_some());
        owner.stop().await;
    }

    /// Malformed answers map to `sink_handler_failed` (Transient, retried on
    /// ADR 0008's schedule) and valid probe/deliver answers succeed.
    ///
    /// Covers: story:7-212, error:sink_handler_failed, error:sink_unavailable
    #[tokio::test(start_paused = true)]
    async fn malformed_sink_answer_maps_to_transient_sink_handler_failed() {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let instance = start_in_memory_sink(&owner, clock, |msg| match msg["method"].as_str() {
            Some("sink.probe") => Some(json!({
                "result": { "guarantee_class": "keyed", "delivered": {} }
            })),
            Some("sink.deliver") => Some(json!({
                "result": { "delivered": true, "bogus": 1 }
            })),
            _ => None,
        });
        let mut sink = PluginSink::from_resolved(
            "toy-sink",
            RunKindPlugin::Process {
                instance,
                confinement: PluginConfinement::Full,
            },
            WriteMode::Append,
            None,
            clock,
        );
        let probed = sink
            .probe_async(&RunCopy {
                run_id: "run-1".to_owned(),
                run_epoch: 1,
            })
            .await
            .unwrap();
        assert_eq!(probed.class, GuaranteeClass::Keyed);

        let err = sink
            .deliver_async(&sample_batch(), Duration::from_secs(30))
            .await
            .unwrap_err();
        assert_eq!(err.call_error().unwrap().code(), SINK_HANDLER_FAILED.name);
        assert_eq!(sink.map_failure(err).kind(), FailureKind::Transient);

        let unavail = PluginSinkError::Call(super::unavailable("toy-sink"));
        assert_eq!(unavail.call_error().unwrap().code(), SINK_UNAVAILABLE.name);
        assert_eq!(sink.map_failure(unavail).kind(), FailureKind::Transient);
        owner.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn sink_handler_failure_and_malformed_record_on_run_timeline() {
        use std::collections::BTreeMap;

        use goodfetch_engine::entropy::Entropy;
        use goodfetch_engine::home::{Home, RunStateLocation};
        use goodfetch_engine::politeness::PolitenessOptions;
        use goodfetch_engine::run_state::RunStateOptions;
        use goodfetch_engine::run_trace::{TimelineRead, read_timeline};
        use goodfetch_engine::secrets::Keychain;
        use goodfetch_engine::transport::{self, Network};
        use goodfetch_engine::{
            CallContext, Channel, Composition, Contribution, Dependencies, Engine, Handler,
            Identity,
        };
        use goodfetch_protocol::catalog::{
            Operation, OperationClass, OperationKind, Reach, Stability, schema_of,
        };
        use goodfetch_protocol::connection::ProductVersion;
        use goodfetch_protocol::foxhound::sink::SINK_PLUGIN_DELIVER;
        use goodfetch_protocol::run::RunId;
        use goodfetch_protocol::run_trace::TimelineKind;
        use goodfetch_test_support::TestEnv;

        const RUN_SINK_TEST: Operation = Operation {
            name: "test.run_sink_timeline",
            description: "Runs PluginSink failure cases inside a live Run.",
            class: OperationClass::Effect,
            kind: OperationKind::RoundTrip,
            reach: Reach::AllSurfaces,
            params: schema_of::<Value>,
            result: schema_of::<Value>,
            events: &[],
            cancellable: false,
            input: None,
            bound: None,
            stability: Stability::Experimental,
            deprecated: None,
            arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
        };

        let env = TestEnv::new();
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(Contribution::new("sink-tl-test").with_handler(Handler::new(
                &RUN_SINK_TEST,
                move |_: Value, context: CallContext| async move {
                    let run = context
                        .runs()
                        .live(RunId::parse("run-sink-tl").unwrap())
                        .await
                        .expect("live run");
                    let accounts = super::SinkAccounts {
                        identity: run.identity.clone(),
                        charging: run.charging.clone(),
                        trace: run.trace.clone(),
                    };
                    let plugin_owner = TaskOwner::root(BlockingPolicy::Inline);
                    let call_count = Arc::new(crate::sync::Mutex::new(0usize));
                    let counter = Arc::clone(&call_count);
                    let instance = start_in_memory_sink(&plugin_owner, clock, move |msg| {
                        if msg["method"].as_str() == Some("sink.deliver") {
                            let n = {
                                let mut count = counter.lock();
                                let cur = *count;
                                *count += 1;
                                cur
                            };
                            if n == 0 {
                                return Some(json!({
                                    "error": {
                                        "code": -32000,
                                        "message": "db write failed",
                                        "data": {
                                            "code": SINK_HANDLER_FAILED.name,
                                            "retryable": false,
                                            "exception_type": "SqlError",
                                            "exception_message": "db write failed",
                                        }
                                    }
                                }));
                            }
                            return Some(json!({ "result": { "delivered": true, "bogus": 1 } }));
                        }
                        None
                    });
                    let mut sink = PluginSink::from_resolved(
                        "sdk-sink",
                        RunKindPlugin::Process {
                            instance,
                            confinement: PluginConfinement::Full,
                        },
                        WriteMode::Append,
                        None,
                        clock,
                    )
                    .with_accounts(accounts);
                    let batch = sample_batch();
                    let _ = sink
                        .deliver_async(&batch, Duration::from_secs(30))
                        .await
                        .unwrap_err();
                    let _ = sink
                        .deliver_async(&batch, Duration::from_secs(30))
                        .await
                        .unwrap_err();
                    let _ = run.trace.flush_segments_snapshot().await;
                    drop(sink);
                    plugin_owner.stop().await;
                    Ok(json!({ "folder": run.identity.folder().display().to_string() }))
                },
            )));
        let engine = Engine::new(identity, &composition).unwrap();
        let deps = Dependencies {
            home: Home::new(env.home().to_owned()),
            clock,
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
        };
        let (network, dialer) = transport::in_memory();
        let engine_task = tokio::spawn(async move {
            let _ = engine.run_attached(Network::InMemory(network), deps).await;
        });

        let conn = dialer.connect().await.unwrap();
        let (reader, mut writer) = conn.split();
        let mut lines = BufReader::new(reader).lines();
        let mut call = async |id: i64, method: &str, params: Value| -> Value {
            let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            writer
                .write_all(format!("{req}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
            let line = lines.next_line().await.unwrap().unwrap();
            serde_json::from_str(&line).unwrap()
        };

        let hello = call(
            1,
            "hello",
            json!({
                "protocol_version": "0.1",
                "surface": "rust",
                "needs": "foxhound",
                "product_version": "0.1.0",
            }),
        )
        .await;
        assert!(hello.get("result").is_some(), "{hello}");

        let started = call(
            2,
            "run.start",
            json!({
                "run_id": "run-sink-tl",
                "settings": { "trace": { "keep": "always", "frame_interval": 0 } },
            }),
        )
        .await;
        assert!(started.get("result").is_some(), "{started}");

        let ran = call(3, RUN_SINK_TEST.name, json!({})).await;
        assert!(ran.get("result").is_some(), "{ran}");
        let run_folder = std::path::PathBuf::from(ran["result"]["folder"].as_str().unwrap());

        let finished = call(4, "run.finish", json!({ "run_id": "run-sink-tl" })).await;
        assert!(finished.get("result").is_some(), "{finished}");
        drop((writer, lines));
        engine_task.await.unwrap();

        let timeline = read_timeline(TimelineRead {
            run_folder: &run_folder,
            indexed_segments: &[],
            no_trace: None,
            run_ended: true,
            after: None,
            limit: Some(20),
            kinds: Some(&[TimelineKind::Handler]),
        })
        .expect("read sink timeline");

        assert_eq!(timeline.steps.len(), 2, "{:?}", timeline.steps);
        assert_eq!(timeline.steps[0].name.as_deref(), Some("sdk-sink"));
        assert_eq!(
            timeline.steps[0].operation.as_deref(),
            Some(SINK_PLUGIN_DELIVER)
        );
        assert_eq!(
            timeline.steps[0]
                .exception
                .as_ref()
                .map(|e| (e.exception_type.as_str(), e.message.as_str())),
            Some(("SqlError", "db write failed"))
        );
        assert_eq!(
            timeline.steps[1]
                .exception
                .as_ref()
                .map(|e| e.exception_type.as_str()),
            Some("MalformedAnswer")
        );
    }
}
