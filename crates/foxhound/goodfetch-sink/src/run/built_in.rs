//! Built-in Sink destinations opened by a Run or on-demand Sink operation
//! (`sqlite`, `webhook`, `s3`, `gcs`, `azure_blob`, `postgres`, `supabase`,
//! `mysql`, `duckdb`, `smtp`, `sftp` and `ftp`, ADRs 0026 and 0103).
//!
//! Size: single destination-opener dispatch table mapping each built-in,
//! plugin, and Bridge Sink kind to its secret-resolution and open routine.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
use goodfetch_engine::mask::{Mask, Reach};
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::plugin_kinds::run_plugins::{RunPlugins, StartError};
use goodfetch_engine::secrets::{Purpose, RunSecrets, secret_error};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_engine::webhook_signing::{EndpointId, Scheme, Signer, SigningKey};
use goodfetch_protocol::egress::EGRESS_NO_PRIVATE_ENDPOINTS;
use goodfetch_protocol::foxhound::sink::{SINK_KIND, SINKS, SinkSettings, SinkType, WriteMode};
use goodfetch_protocol::plugin::approvals::{
    NotAllowedReason, PLUGIN_NOT_ALLOWED, PluginNotAllowedDetails, fix as plugin_fix,
};
use goodfetch_protocol::plugin::settings::{PLUGINS, PluginEntry};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::SettingsLayer;
use rusqlite::Connection;
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use crate::bridge::{
    BridgeSink, BridgeSinkConfig, BridgeSinkError, admit_bridge_sink, is_offline,
    parse_bridge_image, release_bridge_config,
};
use crate::contract::{Batch, Failure, Primitives, Probe, RunCopy, Written};
use crate::driver::Driver;
use crate::duckdb_sink::{DEFAULT_DUCKDB_TARGET, DuckDbError, DuckDbSink};
use crate::files::{FilesConfig, FilesError, FilesSink};
use crate::ftp::{FtpDestination, FtpSinkError};
use crate::mysql::{DEFAULT_MYSQL_TARGET, MySqlError, MySqlSink};
use crate::object_store_sink::{ObjectStoreBackend, ObjectStoreDestination, ObjectStoreError};
use crate::plugin_sink::{self, PluginSink, PluginSinkError, SinkAccounts};
use crate::postgres::{DEFAULT_POSTGRES_TARGET, PostgresError, PostgresSink};
use crate::sftp::{SftpDestination, SftpError};
use crate::sink_process::{
    Sha256Digest, SinkProcessCache, SinkProcessError, SinkProcessLaunch, SinkProcessSink,
    SinkProcessSpec, default_search_dirs, first_party_sink_process,
};
use crate::smtp_sink::{SmtpError, SmtpSink};
use crate::sqlite::{SqliteError, SqliteSink};
use crate::throughput::Throughput;
use crate::webhook::{DEFAULT_MAX_BATCH_BYTES, WebhookConfig, WebhookError, WebhookSink};

/// The table a SQLite Sink writes when its `target` names none.
const SQLITE_TARGET: &str = "records";

/// Why opening a Sink destination did not yield a driver.
#[derive(Clone, Debug)]
pub(super) enum OpenError {
    /// Policy, permission, confinement or availability refusal that stops the
    /// Run or call directly with its typed catalog Error code (ADR 0033).
    Refused(CallError),
    /// Destination setup or connectivity error treated as a probe failure.
    Failed(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(error) => formatter.write_str(error.message()),
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

impl From<String> for OpenError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Any in-binary Sink destination or Sink Plugin the runtime opens directly.
pub(super) enum BuiltInSink {
    Sqlite(SqliteSink),
    Webhook(WebhookSink),
    ObjectStore(FilesSink<ObjectStoreDestination>),
    Postgres(PostgresSink),
    MySql(MySqlSink),
    DuckDb(DuckDbSink),
    Smtp(SmtpSink),
    Sftp(FilesSink<SftpDestination>),
    Ftp(FilesSink<FtpDestination>),
    Plugin(PluginSink),
    Bridge(BridgeSink),
    SinkProcess(Box<SinkProcessSink>),
}

/// Errors from any [`BuiltInSink`].
pub(super) enum BuiltInError {
    Sqlite(SqliteError),
    Webhook(WebhookError),
    ObjectStore(FilesError<ObjectStoreError>),
    Postgres(PostgresError),
    MySql(MySqlError),
    DuckDb(DuckDbError),
    Smtp(SmtpError),
    Sftp(FilesError<SftpError>),
    Ftp(FilesError<FtpSinkError>),
    Plugin(PluginSinkError),
    Bridge(BridgeSinkError),
    SinkProcess(PluginSinkError),
}

impl Primitives for BuiltInSink {
    type Error = BuiltInError;

    fn probe(&mut self, run: &RunCopy) -> Result<Probe, BuiltInError> {
        match self {
            Self::Sqlite(sink) => sink.probe(run).map_err(BuiltInError::Sqlite),
            Self::Webhook(sink) => sink.probe(run).map_err(BuiltInError::Webhook),
            Self::ObjectStore(sink) => sink.probe(run).map_err(BuiltInError::ObjectStore),
            Self::Postgres(sink) => sink.probe(run).map_err(BuiltInError::Postgres),
            Self::MySql(sink) => sink.probe(run).map_err(BuiltInError::MySql),
            Self::DuckDb(sink) => sink.probe(run).map_err(BuiltInError::DuckDb),
            Self::Smtp(sink) => sink.probe(run).map_err(BuiltInError::Smtp),
            Self::Sftp(sink) => sink.probe(run).map_err(BuiltInError::Sftp),
            Self::Ftp(sink) => sink.probe(run).map_err(BuiltInError::Ftp),
            Self::Plugin(sink) => sink.probe(run).map_err(BuiltInError::Plugin),
            Self::Bridge(sink) => sink.probe(run).map_err(BuiltInError::Bridge),
            Self::SinkProcess(sink) => sink.probe(run).map_err(BuiltInError::SinkProcess),
        }
    }

    fn reprobe(&mut self, run: &RunCopy) -> Result<crate::contract::GuaranteeClass, BuiltInError> {
        match self {
            Self::Sqlite(sink) => sink.reprobe(run).map_err(BuiltInError::Sqlite),
            Self::Webhook(sink) => sink.reprobe(run).map_err(BuiltInError::Webhook),
            Self::ObjectStore(sink) => sink.reprobe(run).map_err(BuiltInError::ObjectStore),
            Self::Postgres(sink) => sink.reprobe(run).map_err(BuiltInError::Postgres),
            Self::MySql(sink) => sink.reprobe(run).map_err(BuiltInError::MySql),
            Self::DuckDb(sink) => sink.reprobe(run).map_err(BuiltInError::DuckDb),
            Self::Smtp(sink) => sink.reprobe(run).map_err(BuiltInError::Smtp),
            Self::Sftp(sink) => sink.reprobe(run).map_err(BuiltInError::Sftp),
            Self::Ftp(sink) => sink.reprobe(run).map_err(BuiltInError::Ftp),
            Self::Plugin(sink) => sink.reprobe(run).map_err(BuiltInError::Plugin),
            Self::Bridge(sink) => sink.reprobe(run).map_err(BuiltInError::Bridge),
            Self::SinkProcess(sink) => sink.reprobe(run).map_err(BuiltInError::SinkProcess),
        }
    }

    fn unacknowledged_from(&self, dataset: &str) -> Option<u64> {
        match self {
            Self::ObjectStore(sink) => sink.unacknowledged_from(dataset),
            Self::Sftp(sink) => sink.unacknowledged_from(dataset),
            Self::Ftp(sink) => sink.unacknowledged_from(dataset),
            _ => None,
        }
    }

    fn write(&mut self, batch: &Batch) -> Result<Written, BuiltInError> {
        match self {
            Self::Sqlite(sink) => sink.write(batch).map_err(BuiltInError::Sqlite),
            Self::Webhook(sink) => sink.write(batch).map_err(BuiltInError::Webhook),
            Self::ObjectStore(sink) => sink.write(batch).map_err(BuiltInError::ObjectStore),
            Self::Postgres(sink) => sink.write(batch).map_err(BuiltInError::Postgres),
            Self::MySql(sink) => sink.write(batch).map_err(BuiltInError::MySql),
            Self::DuckDb(sink) => sink.write(batch).map_err(BuiltInError::DuckDb),
            Self::Smtp(sink) => sink.write(batch).map_err(BuiltInError::Smtp),
            Self::Sftp(sink) => sink.write(batch).map_err(BuiltInError::Sftp),
            Self::Ftp(sink) => sink.write(batch).map_err(BuiltInError::Ftp),
            Self::Plugin(sink) => sink.write(batch).map_err(BuiltInError::Plugin),
            Self::Bridge(sink) => sink.write(batch).map_err(BuiltInError::Bridge),
            Self::SinkProcess(sink) => sink.write(batch).map_err(BuiltInError::SinkProcess),
        }
    }

    fn write_with_timeout(
        &mut self,
        batch: &Batch,
        timeout: Duration,
    ) -> Result<Written, BuiltInError> {
        match self {
            Self::Sqlite(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::Sqlite),
            Self::Webhook(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::Webhook),
            Self::ObjectStore(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::ObjectStore),
            Self::Postgres(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::Postgres),
            Self::MySql(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::MySql),
            Self::DuckDb(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::DuckDb),
            Self::Smtp(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::Smtp),
            Self::Sftp(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::Sftp),
            Self::Ftp(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::Ftp),
            Self::Plugin(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::Plugin),
            Self::Bridge(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::Bridge),
            Self::SinkProcess(sink) => sink
                .write_with_timeout(batch, timeout)
                .map_err(BuiltInError::SinkProcess),
        }
    }

    fn finish(&mut self, run: &RunCopy) -> Result<Written, BuiltInError> {
        match self {
            Self::Sqlite(sink) => sink.finish(run).map_err(BuiltInError::Sqlite),
            Self::Webhook(sink) => sink.finish(run).map_err(BuiltInError::Webhook),
            Self::ObjectStore(sink) => sink.finish(run).map_err(BuiltInError::ObjectStore),
            Self::Postgres(sink) => sink.finish(run).map_err(BuiltInError::Postgres),
            Self::MySql(sink) => sink.finish(run).map_err(BuiltInError::MySql),
            Self::DuckDb(sink) => sink.finish(run).map_err(BuiltInError::DuckDb),
            Self::Smtp(sink) => sink.finish(run).map_err(BuiltInError::Smtp),
            Self::Sftp(sink) => sink.finish(run).map_err(BuiltInError::Sftp),
            Self::Ftp(sink) => sink.finish(run).map_err(BuiltInError::Ftp),
            Self::Plugin(sink) => sink.finish(run).map_err(BuiltInError::Plugin),
            Self::Bridge(sink) => sink.finish(run).map_err(BuiltInError::Bridge),
            Self::SinkProcess(sink) => sink.finish(run).map_err(BuiltInError::SinkProcess),
        }
    }

    fn flush_expired(&mut self, run: &RunCopy) -> Result<Written, BuiltInError> {
        match self {
            Self::ObjectStore(sink) => sink.flush_expired(run).map_err(BuiltInError::ObjectStore),
            Self::Sftp(sink) => sink.flush_expired(run).map_err(BuiltInError::Sftp),
            Self::Ftp(sink) => sink.flush_expired(run).map_err(BuiltInError::Ftp),
            _ => Ok(Written::Delivered),
        }
    }

    fn next_flush_after(&self) -> Option<Duration> {
        match self {
            Self::ObjectStore(sink) => sink.next_flush_after(),
            Self::Sftp(sink) => sink.next_flush_after(),
            Self::Ftp(sink) => sink.next_flush_after(),
            _ => None,
        }
    }

    fn dedup_window(&self) -> Option<Duration> {
        match self {
            Self::Sqlite(sink) => sink.dedup_window(),
            Self::Webhook(sink) => sink.dedup_window(),
            Self::ObjectStore(sink) => sink.dedup_window(),
            Self::Postgres(sink) => sink.dedup_window(),
            Self::MySql(sink) => sink.dedup_window(),
            Self::DuckDb(sink) => sink.dedup_window(),
            Self::Smtp(sink) => sink.dedup_window(),
            Self::Sftp(sink) => sink.dedup_window(),
            Self::Ftp(sink) => sink.dedup_window(),
            Self::Plugin(sink) => sink.dedup_window(),
            Self::Bridge(sink) => sink.dedup_window(),
            Self::SinkProcess(sink) => sink.dedup_window(),
        }
    }

    fn map_failure(&self, error: BuiltInError) -> Failure {
        match (self, error) {
            (Self::Sqlite(sink), BuiltInError::Sqlite(err)) => sink.map_failure(err),
            (Self::Webhook(sink), BuiltInError::Webhook(err)) => sink.map_failure(err),
            (Self::ObjectStore(sink), BuiltInError::ObjectStore(err)) => sink.map_failure(err),
            (Self::Postgres(sink), BuiltInError::Postgres(err)) => sink.map_failure(err),
            (Self::MySql(sink), BuiltInError::MySql(err)) => sink.map_failure(err),
            (Self::DuckDb(sink), BuiltInError::DuckDb(err)) => sink.map_failure(err),
            (Self::Smtp(sink), BuiltInError::Smtp(err)) => sink.map_failure(err),
            (Self::Sftp(sink), BuiltInError::Sftp(err)) => sink.map_failure(err),
            (Self::Ftp(sink), BuiltInError::Ftp(err)) => sink.map_failure(err),
            (Self::Plugin(sink), BuiltInError::Plugin(err)) => sink.map_failure(err),
            (Self::Bridge(sink), BuiltInError::Bridge(err)) => sink.map_failure(err),
            (Self::SinkProcess(sink), BuiltInError::SinkProcess(err)) => sink.map_failure(err),
            _ => unreachable!("invariant: error matches its BuiltInSink variant"),
        }
    }
}

/// A Sink's destination, as its entry names it.
pub(super) struct Destination<'a> {
    pub(super) name: &'a str,
    pub(super) settings: &'a SinkSettings,
    /// The layer that set its entry.
    pub(super) layer: SettingsLayer,
    /// Per-write timeout (`timeout.sink_write`, ADR 0080).
    pub(super) write_timeout: Duration,
    /// The Run it delivers for; none for a probe outside any Run.
    pub(super) run_id: Option<&'a RunId>,
    /// Operator-configured HTTP endpoint for webhook Sinks.
    pub(super) endpoint: &'a NotificationEndpoint,
    /// Bound HTTP listener origin (e.g. `http://127.0.0.1:7801`), when on, for
    /// thin webhook `fetch_url` construction (ADR 0027).
    pub(super) http_listener_origin: Option<&'a str>,
    /// Continuous crawl Files-mode part rotation bounds (`sink.files.rotate_size`,
    /// `sink.files.rotate_after`, ADR 0139); `None` for batch crawls.
    pub(super) files_rotation: Option<(usize, Duration)>,
    /// Process Plugins and SDK handlers available to open a `sink` Plugin.
    pub(super) plugins: &'a Arc<RunPlugins>,
    /// Full resolved settings, for Plugin admission and settings schema checks.
    pub(super) resolved_settings: &'a Resolved,
    /// Optional Run accounting (`plugin_calls`, `plugin_time`, trace) for live Runs.
    pub(super) accounts: Option<&'a SinkAccounts>,
    /// Injected parent directory under `Home` or the Run folder for Bridge Sink
    /// private `0700` read-only mount directories (never `std::env::temp_dir()`).
    pub(super) bridge_dir: PathBuf,
    /// Content-addressed digest cache directory for first-party Sink process
    /// executables (ADR 0026; issue 1176).
    pub(super) sink_process_cache_dir: PathBuf,
}

/// Bounds a Run-scoped [`PluginSink`] to the owning Run or operation's
/// [`TaskStarter`] so calls never outlive their scope (ADR 0033; story 235).
#[derive(Debug)]
struct RunOwnerLease {
    sink_name: String,
    owner: TaskStarter,
}

impl LeaseCheck for RunOwnerLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        if self.owner.is_cancelled() {
            Err(LeaseEnded::Released)
        } else {
            Ok(())
        }
    }

    fn withheld(&self, _ended: LeaseEnded, _method: &str) -> CallError {
        plugin_sink::unavailable(&self.sink_name)
    }
}

impl Destination<'_> {
    /// Opens the configured built-in Sink or Sink Plugin driver, resolving any
    /// Secret references through `secrets`.
    pub(super) async fn open_with_epoch(
        &self,
        secrets: &RunSecrets,
        owner: &TaskStarter,
        clock: Clock,
        mut run: RunCopy,
        keep_destination_epoch: bool,
    ) -> Result<Driver<BuiltInSink>, OpenError> {
        let mode = self.settings.mode.unwrap_or_default();
        let mut throughput = Throughput::from_settings(
            self.settings.sink_type,
            self.settings.rate.as_ref(),
            self.settings.batch.as_ref(),
            self.write_timeout,
        );
        let built_in = match self.settings.sink_type {
            None => self.open_plugin_sink(mode, secrets, owner, clock).await?,
            Some(sink_type @ (SinkType::Airbyte | SinkType::Singer)) => {
                self.open_bridge_sink(sink_type, mode, secrets, owner, clock)
                    .await?
            }
            Some(sink_type) if first_party_sink_process(sink_type).is_some() => {
                let spec = first_party_sink_process(sink_type)
                    .expect("invariant: matched first-party sink process above");
                let resolved_dest = self
                    .resolve_secret(
                        self.settings.destination.as_deref().expect(
                            "invariant: `read_sink_settings` refuses a typed Sink with no `destination`",
                        ),
                        "destination",
                        secrets,
                    )
                    .await?;
                self.open_sink_process(spec, resolved_dest, mode, secrets, owner, clock)
                    .await?
            }
            Some(_) => {
                let resolved_dest = self
                    .resolve_secret(
                        self.settings.destination.as_deref().expect(
                            "invariant: `read_sink_settings` refuses a typed Sink with no `destination`",
                        ),
                        "destination",
                        secrets,
                    )
                    .await?;
                self.open_built_in(
                    resolved_dest,
                    mode,
                    secrets,
                    owner,
                    clock,
                    &mut run,
                    &mut throughput,
                    keep_destination_epoch,
                )
                .await?
            }
        };
        let driver = Driver::new(self.name, built_in, run, self.settings.datasets.clone())
            .with_clock(clock)
            .with_masks(secrets.mask().masks().clone())
            .with_throughput(throughput);
        Ok(if mode == WriteMode::Append {
            driver
        } else {
            driver.keyed(self.settings.key.clone())
        })
    }

    async fn open_plugin_sink(
        &self,
        mode: WriteMode,
        secrets: &RunSecrets,
        owner: &TaskStarter,
        clock: Clock,
    ) -> Result<BuiltInSink, OpenError> {
        let resolved = self
            .plugins
            .plugin_of_kind_for_run(
                self.name,
                &SINK_KIND,
                Some(self.resolved_settings),
                secrets,
                plugin_sink::unavailable,
            )
            .await
            .map_err(|error| match error {
                StartError::Refused(call_error) => OpenError::Refused(call_error),
                StartError::Secret(error) => OpenError::Refused(secret_error(&error)),
            })?;
        let lease: Arc<dyn LeaseCheck> = Arc::new(RunOwnerLease {
            sink_name: self.name.to_owned(),
            owner: owner.clone(),
        });
        let mut sink =
            PluginSink::from_resolved(self.name, resolved, mode, self.settings.key.clone(), clock)
                .with_write_timeout(self.write_timeout, self.layer)
                .with_lease(lease);
        if let Some(accounts) = self.accounts {
            sink = sink.with_accounts(accounts.clone());
        }
        Ok(BuiltInSink::Plugin(sink))
    }

    async fn open_bridge_sink(
        &self,
        sink_type: SinkType,
        mode: WriteMode,
        secrets: &RunSecrets,
        owner: &TaskStarter,
        clock: Clock,
    ) -> Result<BuiltInSink, OpenError> {
        let protocol = BridgeSink::protocol_for(sink_type)
            .expect("invariant: open_bridge_sink only handles Airbyte or Singer");
        let image =
            parse_bridge_image(self.name, self.settings, self.layer).map_err(OpenError::Refused)?;
        let destination_ref =
            self.settings.destination.as_deref().expect(
                "invariant: `read_sink_settings` refuses a typed Sink with no `destination`",
            );
        admit_bridge_sink(
            self.name,
            &image,
            &[destination_ref.to_owned()],
            self.resolved_settings,
        )
        .map_err(OpenError::Refused)?;

        let config_json =
            release_bridge_config(self.name, destination_ref, secrets, self.run_id, self.layer)
                .await
                .map_err(OpenError::Refused)?;

        let masks = secrets.mask().masks().clone();
        let runtime = BridgeSink::detect_default_runtime(self.name, &masks)
            .await
            .map_err(OpenError::Refused)?;

        let config = BridgeSinkConfig {
            name: self.name.to_owned(),
            protocol,
            image: image.clone(),
            runtime,
            mode,
            key: self.settings.key.clone(),
            config_json,
            base_dir: self.bridge_dir.clone(),
            blocking: owner.blocking_threads(),
            masks,
            clock,
            write_timeout: self.write_timeout,
            offline: is_offline(self.resolved_settings),
            accounts: self.accounts.cloned(),
        };
        let sink = owner
            .blocking(move || BridgeSink::new(config))
            .await
            .map_err(OpenError::Failed)?;

        self.plugins
            .record_bridge_sink(self.name, image.digest(), Some(self.layer))
            .await;

        Ok(BuiltInSink::Bridge(sink))
    }

    async fn open_sink_process(
        &self,
        spec: SinkProcessSpec,
        resolved_dest: SecretString,
        mode: WriteMode,
        secrets: &RunSecrets,
        owner: &TaskStarter,
        clock: Clock,
    ) -> Result<BuiltInSink, OpenError> {
        self.judge_destination_endpoint(resolved_dest.expose_secret())
            .await
            .map_err(OpenError::Failed)?;

        let pinned_digest = self
            .resolved_settings
            .value(&PLUGINS)
            .get(spec.binary_name())
            .and_then(|value| PluginEntry::read(value).ok())
            .and_then(|entry| entry.digest)
            .map(|raw| Sha256Digest::parse(&raw))
            .transpose()
            .map_err(|err| OpenError::Failed(err.to_string()))?;

        let cache = SinkProcessCache::new(self.sink_process_cache_dir.clone());
        let search_dirs = default_search_dirs();
        let binary = owner
            .blocking(move || {
                cache.resolve_from_search_paths(spec, pinned_digest.as_ref(), &search_dirs)
            })
            .await
            .map_err(map_sink_process_open_error)?;

        let lease: Arc<dyn LeaseCheck> = Arc::new(RunOwnerLease {
            sink_name: self.name.to_owned(),
            owner: owner.clone(),
        });
        let target = self
            .settings
            .target
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(spec.default_target())
            .to_owned();
        let files_json = spec.holds_files().then(|| {
            let cfg = FilesConfig::from_settings_with_rotation(
                self.settings.files.as_ref(),
                self.files_rotation,
            );
            serde_json::json!({
                "format": cfg.format,
                "compression": cfg.compression,
                "max_records": cfg.max_records,
                "max_bytes": cfg.max_bytes,
                "max_age_ms": u64::try_from(cfg.max_age.as_millis()).unwrap_or(u64::MAX).max(1),
            })
            .to_string()
        });
        let schema_json = self
            .settings
            .schema
            .as_ref()
            .and_then(|s| serde_json::to_string(s).ok());
        let sink = SinkProcessSink::start_async(
            owner,
            SinkProcessLaunch {
                name: self.name.to_owned(),
                binary,
                destination: resolved_dest,
                target,
                database: None,
                files_json,
                schema_json,
                mode,
                key: self.settings.key.clone(),
                clock,
                write_timeout: self.write_timeout,
                layer: self.layer,
                masks: secrets.mask().masks().clone(),
                accounts: self.accounts.cloned(),
                lease: Some(lease),
            },
        )
        .await
        .map_err(map_sink_process_open_error)?;

        Ok(BuiltInSink::SinkProcess(Box::new(sink)))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal factory split from open_with_epoch"
    )]
    async fn open_built_in(
        &self,
        resolved_dest: SecretString,
        mode: WriteMode,
        secrets: &RunSecrets,
        owner: &TaskStarter,
        clock: Clock,
        run: &mut RunCopy,
        throughput: &mut Throughput,
        keep_destination_epoch: bool,
    ) -> Result<BuiltInSink, String> {
        let schema_cfg = self.settings.schema.as_ref();
        let contract = schema_cfg.and_then(|s| s.contract).unwrap_or_default();
        let flatten = schema_cfg.and_then(|s| s.flatten).unwrap_or(false);
        match self.settings.sink_type {
            Some(SinkType::Sqlite) => {
                let (sqlite, existing_epoch) = self
                    .open_sqlite(
                        resolved_dest.expose_secret().to_owned(),
                        mode,
                        &run.run_id,
                        keep_destination_epoch,
                        owner,
                    )
                    .await?;
                if let Some(existing) = existing_epoch {
                    run.run_epoch = existing;
                }
                Ok(BuiltInSink::Sqlite(sqlite))
            }
            Some(SinkType::Webhook) => {
                let (webhook, max_bytes) = self
                    .open_webhook(resolved_dest.expose_secret(), secrets, clock)
                    .await?;
                throughput.batch.max_bytes = throughput.batch.max_bytes.min(max_bytes);
                Ok(BuiltInSink::Webhook(webhook))
            }
            Some(
                sink_type @ (SinkType::S3
                | SinkType::Gcs
                | SinkType::AzureBlob
                | SinkType::Sftp
                | SinkType::Ftp),
            ) => self.open_files_sink(sink_type, &resolved_dest, clock).await,
            Some(
                sink_type @ (SinkType::Postgres
                | SinkType::Supabase
                | SinkType::Mysql
                | SinkType::Duckdb),
            ) => {
                self.open_sql_sink(
                    sink_type,
                    resolved_dest,
                    mode,
                    contract,
                    flatten,
                    owner,
                    run,
                    keep_destination_epoch,
                )
                .await
            }
            Some(SinkType::Smtp) => {
                let smtp = SmtpSink::from_url(
                    self.name,
                    resolved_dest.expose_secret(),
                    self.settings.target.as_deref(),
                    self.endpoint.clone(),
                )
                .map_err(|err| err.to_string())?;
                Ok(BuiltInSink::Smtp(smtp))
            }
            other => Err(format!(
                "Sink type `{other:?}` is not deliverable by this engine"
            )),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "SQL Sink opener threads settings, schema options, task starter and epoch flag"
    )]
    async fn open_sql_sink(
        &self,
        sink_type: SinkType,
        resolved_dest: SecretString,
        mode: WriteMode,
        contract: goodfetch_protocol::foxhound::sink::SchemaContract,
        flatten: bool,
        owner: &TaskStarter,
        run: &mut RunCopy,
        keep_destination_epoch: bool,
    ) -> Result<BuiltInSink, String> {
        match sink_type {
            SinkType::Postgres | SinkType::Supabase => {
                self.judge_destination_endpoint(resolved_dest.expose_secret())
                    .await?;
                let table = self
                    .settings
                    .target
                    .as_deref()
                    .unwrap_or(DEFAULT_POSTGRES_TARGET);
                let mut pg = PostgresSink::with_starter(
                    resolved_dest,
                    table,
                    mode,
                    contract,
                    flatten,
                    owner.clone(),
                )
                .map_err(|_| "could not configure PostgreSQL Sink destination".to_owned())?;
                if keep_destination_epoch
                    && let Ok(Some(existing)) = pg.current_epoch(&run.run_id).await
                {
                    run.run_epoch = existing;
                }
                Ok(BuiltInSink::Postgres(pg))
            }
            SinkType::Mysql => {
                self.judge_destination_endpoint(resolved_dest.expose_secret())
                    .await?;
                let table = self
                    .settings
                    .target
                    .as_deref()
                    .unwrap_or(DEFAULT_MYSQL_TARGET);
                let mut mysql =
                    MySqlSink::from_secret(resolved_dest, table, mode, contract, flatten)
                        .map_err(|_| "could not configure MySQL Sink destination".to_owned())?;
                if keep_destination_epoch
                    && let Ok(Some(existing)) = mysql.current_epoch(&run.run_id).await
                {
                    run.run_epoch = existing;
                }
                Ok(BuiltInSink::MySql(mysql))
            }
            SinkType::Duckdb => {
                let table = self
                    .settings
                    .target
                    .as_deref()
                    .unwrap_or(DEFAULT_DUCKDB_TARGET)
                    .to_owned();
                let path = resolved_dest.expose_secret().to_owned();
                let run_id = run.run_id.clone();
                let (duck, existing_epoch) = owner
                    .blocking(move || {
                        let duck = DuckDbSink::open(&path, table, mode, contract, flatten)
                            .map_err(|_| "could not open DuckDB Sink destination".to_owned())?;
                        let existing = if keep_destination_epoch {
                            duck.current_epoch(&run_id).ok().flatten()
                        } else {
                            None
                        };
                        Ok::<_, String>((duck, existing))
                    })
                    .await?;
                if let Some(existing) = existing_epoch {
                    run.run_epoch = existing;
                }
                Ok(BuiltInSink::DuckDb(duck))
            }
            other => Err(format!("Sink type `{other:?}` is not a SQL Sink")),
        }
    }

    async fn judge_destination_endpoint(&self, destination: &str) -> Result<(), String> {
        let no_private_endpoints = self.resolved_settings.get(&EGRESS_NO_PRIVATE_ENDPOINTS);
        judge_destination_endpoint_with(self.endpoint, no_private_endpoints, destination).await
    }

    async fn open_files_sink(
        &self,
        sink_type: SinkType,
        resolved_dest: &SecretString,
        clock: Clock,
    ) -> Result<BuiltInSink, String> {
        let dest_str = resolved_dest.expose_secret();
        self.judge_destination_endpoint(dest_str).await?;
        let prefix = self.settings.target.as_deref().unwrap_or_default();
        let config = FilesConfig::from_settings_with_rotation(
            self.settings.files.as_ref(),
            self.files_rotation,
        );
        match sink_type {
            SinkType::S3 | SinkType::Gcs | SinkType::AzureBlob => {
                let backend = match sink_type {
                    SinkType::S3 => ObjectStoreBackend::S3,
                    SinkType::Gcs => ObjectStoreBackend::Gcs,
                    SinkType::AzureBlob => ObjectStoreBackend::AzureBlob,
                    _ => unreachable!("invariant: matched above"),
                };
                let dest = ObjectStoreDestination::from_url(
                    backend,
                    self.name,
                    dest_str,
                    self.settings.target.as_deref(),
                )
                .map_err(|_| "could not configure object-store Sink destination".to_owned())?;
                let full_prefix = dest.prefix().to_owned();
                Ok(BuiltInSink::ObjectStore(FilesSink::new(
                    self.name,
                    full_prefix,
                    config,
                    clock,
                    dest,
                )))
            }
            SinkType::Sftp => {
                let dest = SftpDestination::from_url(self.name, dest_str, Some(prefix))
                    .map_err(|err| err.to_string())?;
                Ok(BuiltInSink::Sftp(FilesSink::new(
                    self.name, prefix, config, clock, dest,
                )))
            }
            SinkType::Ftp => {
                let dest = FtpDestination::from_url(self.name, dest_str, Some(prefix))
                    .map_err(|err| err.to_string())?;
                Ok(BuiltInSink::Ftp(FilesSink::new(
                    self.name, prefix, config, clock, dest,
                )))
            }
            _ => unreachable!("invariant: open_files_sink called only for files SinkTypes"),
        }
    }

    pub(super) async fn open(
        &self,
        secrets: &RunSecrets,
        owner: &TaskStarter,
        clock: Clock,
        run: RunCopy,
    ) -> Result<Driver<BuiltInSink>, OpenError> {
        self.open_with_epoch(secrets, owner, clock, run, false)
            .await
    }

    async fn resolve_secret(
        &self,
        raw_reference: &str,
        key_suffix: &str,
        secrets: &RunSecrets,
    ) -> Result<SecretString, String> {
        let reference = SecretReference::parse(raw_reference)
            .map_err(|error| format!("its `{key_suffix}` is no valid Secret reference: {error}"))?;
        let placeholder = format!("{}.{}.{key_suffix}", SINKS.name, self.name);
        let purpose = Purpose {
            placeholder: &placeholder,
            domain: None,
            domains: &[],
            layer: Some(self.layer),
            run_id: self.run_id,
        };
        let resolved = secrets
            .resolve(&reference, &purpose)
            .await
            .map_err(|error| {
                format!("its `{key_suffix}` (`{raw_reference}`) did not resolve: {error}")
            })?;
        if key_suffix == "destination" {
            mask_destination_components(&placeholder, resolved.expose_secret(), secrets.mask());
        }
        Ok(resolved)
    }

    async fn open_sqlite(
        &self,
        path: String,
        mode: WriteMode,
        run_id: &str,
        keep_destination_epoch: bool,
        owner: &TaskStarter,
    ) -> Result<(SqliteSink, Option<u64>), String> {
        let target = self
            .settings
            .target
            .as_deref()
            .unwrap_or(SQLITE_TARGET)
            .to_owned();
        let schema = self.settings.schema.clone().unwrap_or_default();
        let run_id_owned = run_id.to_owned();
        owner
            .blocking(move || {
                let connection = Connection::open(path)?;
                let sqlite = SqliteSink::new(connection, &target)
                    .with_mode(mode)
                    .with_schema(schema);
                let existing = keep_destination_epoch
                    .then(|| sqlite.current_epoch(&run_id_owned))
                    .flatten();
                Ok::<_, rusqlite::Error>((sqlite, existing))
            })
            .await
            .map_err(|error| {
                format!(
                    "its SQLite database did not open ({:?})",
                    error.sqlite_error_code()
                )
            })
    }

    async fn open_webhook(
        &self,
        url_text: &str,
        secrets: &RunSecrets,
        clock: Clock,
    ) -> Result<(WebhookSink, usize), String> {
        let url =
            Url::parse(url_text).map_err(|error| format!("its webhook URL is invalid: {error}"))?;
        self.endpoint
            .judge(&url)
            .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
        let webhook_settings = self.settings.webhook.as_ref();
        let secret_ref = webhook_settings
            .and_then(|w| w.signing_secret.as_deref())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "its `webhook.signing_secret` is missing".to_owned())?;
        let signing_secret = self
            .resolve_secret(secret_ref, "webhook.signing_secret", secrets)
            .await?;
        let key = SigningKey::from_secret(&signing_secret)
            .map_err(|error| format!("its `webhook.signing_secret` is invalid: {error}"))?;
        let endpoint_id = if key.scheme() == Scheme::V2a {
            Some(EndpointId::new(self.name).map_err(|error| {
                format!(
                    "its Sink name `{}` cannot be used as a Standard Webhooks v2a endpoint ID: {error}",
                    self.name
                )
            })?)
        } else {
            EndpointId::new(self.name).ok()
        };
        let signer = Signer::new(vec![key], endpoint_id)
            .map_err(|error| format!("its webhook signer did not build: {error}"))?;
        let max_batch_bytes = webhook_settings
            .and_then(|w| w.max_batch_bytes)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(DEFAULT_MAX_BATCH_BYTES)
            .max(1);
        let config = WebhookConfig {
            payload: webhook_settings.and_then(|w| w.payload).unwrap_or_default(),
            max_batch_bytes,
            fetch_base_url: self.http_listener_origin.unwrap_or_default().to_owned(),
            ..WebhookConfig::default()
        };
        let sink = WebhookSink::new(self.name, url, signer, self.endpoint.clone(), clock, config)
            .map_err(|error| error.to_string())?;
        Ok((sink, max_batch_bytes))
    }
}

async fn judge_destination_endpoint_with(
    endpoint: &NotificationEndpoint,
    no_private_endpoints: bool,
    destination: &str,
) -> Result<(), String> {
    let trimmed = destination.trim();
    if let Some(is_srv) = mongodb_uri_scheme(trimmed) {
        return judge_mongodb_uri_with(endpoint, no_private_endpoints, trimmed, is_srv).await;
    }
    if trimmed.starts_with('{')
        && let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
    {
        for key in ["api_base", "upload_base", "endpoint"] {
            if let Some(raw_ep) = map.get(key).and_then(serde_json::Value::as_str)
                && let Ok(ep_url) = Url::parse(raw_ep.trim())
                && matches!(ep_url.scheme(), "http" | "https")
            {
                endpoint
                    .judge(&ep_url)
                    .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
                if let Some(host) = ep_url.host_str() {
                    let port = ep_url
                        .port_or_known_default()
                        .unwrap_or(if ep_url.scheme() == "https" { 443 } else { 80 });
                    endpoint
                        .judge_host(ep_url.as_str(), host, port)
                        .await
                        .map_err(|_| {
                            "Sink destination endpoint refused by egress policy".to_owned()
                        })?;
                }
            }
        }
        return Ok(());
    }
    let Ok(url) = Url::parse(trimmed) else {
        return judge_libpq_dsn_with(endpoint, trimmed).await;
    };
    let endpoint_param = url
        .query_pairs()
        .find(|(k, _)| {
            matches!(
                k.as_ref(),
                "endpoint" | "emulator_host" | "api_base" | "upload_base"
            )
        })
        .map(|(_, v)| v.into_owned());
    if let Some(ep) = endpoint_param
        && let Ok(ep_url) = Url::parse(&ep).or_else(|_| Url::parse(&format!("http://{ep}")))
        && matches!(ep_url.scheme(), "http" | "https")
    {
        endpoint
            .judge(&ep_url)
            .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
        if let Some(host) = ep_url.host_str() {
            let port = ep_url
                .port_or_known_default()
                .unwrap_or(if ep_url.scheme() == "https" { 443 } else { 80 });
            endpoint
                .judge_host(ep_url.as_str(), host, port)
                .await
                .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
        }
        return Ok(());
    }
    if let Some(default_port) = default_port_for_scheme(url.scheme())
        && let Some(host) = url.host_str()
    {
        let port = url.port().unwrap_or(default_port);
        let named = format!("{}://{host}:{port}", url.scheme());
        endpoint
            .judge_host(&named, host, port)
            .await
            .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
    }
    Ok(())
}

/// Returns `Some(true)` for `mongodb+srv://`, `Some(false)` for `mongodb://`,
/// and `None` for any other scheme.
fn mongodb_uri_scheme(trimmed: &str) -> Option<bool> {
    let (scheme, _) = trimmed.split_once("://")?;
    if scheme.eq_ignore_ascii_case("mongodb+srv") {
        Some(true)
    } else if scheme.eq_ignore_ascii_case("mongodb") {
        Some(false)
    } else {
        None
    }
}

fn parse_nonzero_port(raw: &str) -> Result<u16, String> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
    if port == 0 {
        return Err("Sink destination endpoint refused by egress policy".to_owned());
    }
    Ok(port)
}

fn parse_mongodb_query_proxy(query: &str) -> Result<Option<(String, u16)>, String> {
    let mut proxy_host: Option<String> = None;
    let mut proxy_port: Option<u16> = None;
    for pair in query.split('&') {
        if let Some((raw_key, raw_val)) = pair.split_once('=') {
            let key = crate::contract::percent_decode(raw_key);
            if key.eq_ignore_ascii_case("proxyhost") && !raw_val.is_empty() {
                let decoded = crate::contract::percent_decode(raw_val);
                let host = decoded
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .unwrap_or(&decoded);
                if host.is_empty() || host.contains('/') {
                    return Err("Sink destination endpoint refused by egress policy".to_owned());
                }
                proxy_host = Some(host.to_owned());
            } else if key.eq_ignore_ascii_case("proxyport") && !raw_val.is_empty() {
                let decoded = crate::contract::percent_decode(raw_val);
                proxy_port = Some(parse_nonzero_port(decoded.trim())?);
            }
        }
    }
    Ok(proxy_host.map(|host| (host, proxy_port.unwrap_or(1080))))
}

enum MongoHostEntry {
    Tcp(String, u16),
    UnixSocket,
}

fn parse_mongodb_host_entry(entry: &str, refused: &str) -> Result<MongoHostEntry, String> {
    if entry.is_empty() {
        return Err(refused.to_owned());
    }
    if let Some(rest) = entry.strip_prefix('[') {
        let Some((ipv6, after_bracket)) = rest.split_once(']') else {
            return Err(refused.to_owned());
        };
        if ipv6.is_empty() {
            return Err(refused.to_owned());
        }
        let port = if after_bracket.is_empty() {
            27017
        } else if let Some(port_str) = after_bracket.strip_prefix(':') {
            parse_nonzero_port(port_str)?
        } else {
            return Err(refused.to_owned());
        };
        return Ok(MongoHostEntry::Tcp(ipv6.to_owned(), port));
    }
    let decoded = crate::contract::percent_decode(entry);
    if decoded.starts_with('/')
        || std::path::Path::new(&decoded)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sock"))
        || decoded.eq_ignore_ascii_case(".sock")
    {
        return Ok(MongoHostEntry::UnixSocket);
    }
    let (raw_name, port) = if let Some((h, p)) = entry.split_once(':') {
        if p.contains(':') {
            return Err(refused.to_owned());
        }
        (h, parse_nonzero_port(p)?)
    } else {
        (entry, 27017)
    };
    let host = crate::contract::percent_decode(raw_name);
    if host.is_empty() || host.contains('/') {
        return Err(refused.to_owned());
    }
    Ok(MongoHostEntry::Tcp(host, port))
}

/// Explicitly parses and judges `mongodb://` (including multi-host replica-set
/// seed lists, IPv6 literals, Unix sockets, and `proxyHost`/`proxyPort`) and
/// `mongodb+srv://` URIs without ever falling through to `judge_libpq_dsn`.
async fn judge_mongodb_uri_with(
    endpoint: &NotificationEndpoint,
    no_private_endpoints: bool,
    trimmed: &str,
    is_srv: bool,
) -> Result<(), String> {
    const REFUSED: &str = "Sink destination endpoint refused by egress policy";
    let (_, after_scheme) = trimmed
        .split_once("://")
        .ok_or_else(|| REFUSED.to_owned())?;
    let authority_end = after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let seed_list = match authority.rfind('@') {
        Some(at_pos) => &authority[at_pos + 1..],
        None => authority,
    };
    let seed_list = seed_list.split_once('#').map_or(seed_list, |(h, _)| h);
    if seed_list.is_empty() {
        return Err(REFUSED.to_owned());
    }

    let mut targets: Vec<(String, u16)> = Vec::new();
    let mut saw_unix_socket = false;

    if is_srv {
        if seed_list.contains(',')
            || seed_list.contains(':')
            || seed_list.contains('[')
            || seed_list.contains(']')
        {
            return Err(REFUSED.to_owned());
        }
        let host = crate::contract::percent_decode(seed_list);
        if host.is_empty() || host.contains('/') {
            return Err(REFUSED.to_owned());
        }
        if no_private_endpoints {
            return Err(format!(
                "{REFUSED}: mongodb+srv:// is disallowed under egress.no_private_endpoints"
            ));
        }
        targets.push((host, 27017));
    } else {
        for entry in seed_list.split(',') {
            match parse_mongodb_host_entry(entry, REFUSED)? {
                MongoHostEntry::UnixSocket => {
                    if no_private_endpoints {
                        return Err(REFUSED.to_owned());
                    }
                    saw_unix_socket = true;
                }
                MongoHostEntry::Tcp(host, port) => targets.push((host, port)),
            }
        }
        if targets.is_empty() && !saw_unix_socket {
            return Err(REFUSED.to_owned());
        }
    }

    if let Some(q_offset) = after_scheme[authority_end..].find('?') {
        let query = &after_scheme[authority_end + q_offset + 1..];
        if let Some(proxy_target) = parse_mongodb_query_proxy(query)? {
            targets.push(proxy_target);
        }
    }

    let scheme_label = if is_srv { "mongodb+srv" } else { "mongodb" };
    for (host, port) in targets {
        let named = if host.contains(':') {
            format!("{scheme_label}://[{host}]:{port}")
        } else {
            format!("{scheme_label}://{host}:{port}")
        };
        endpoint
            .judge_host(&named, &host, port)
            .await
            .map_err(|_| REFUSED.to_owned())?;
    }
    Ok(())
}

async fn judge_libpq_dsn_with(
    endpoint: &NotificationEndpoint,
    destination: &str,
) -> Result<(), String> {
    let (hosts, port) = parse_libpq_hosts_and_port(destination);
    for host in hosts {
        if host.is_empty() || host.starts_with('/') {
            continue;
        }
        let named = format!("postgres://{host}:{port}");
        endpoint
            .judge_host(&named, &host, port)
            .await
            .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
    }
    Ok(())
}

fn default_port_for_scheme(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        "postgres" | "postgresql" => Some(5432),
        "mysql" => Some(3306),
        "mongodb" | "mongodb+srv" => Some(27017),
        "sftp" => Some(22),
        "ftp" => Some(21),
        "ftps" => Some(990),
        _ => None,
    }
}

/// Extracts `host` (comma-separated in libpq) and `port` (default 5432) from
/// a libpq `key=value` PostgreSQL connection string.
fn parse_libpq_hosts_and_port(dsn: &str) -> (Vec<String>, u16) {
    let mut hosts = Vec::new();
    let mut port = 5432_u16;
    let bytes = dsn.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = &dsn[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    value.push(bytes[i] as char);
                    i += 1;
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    value.push(bytes[i] as char);
                    i += 1;
                }
            }
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            value.push_str(&dsn[val_start..i]);
        }
        match key {
            "host" | "hostaddr" => {
                for entry in value.split(',') {
                    let trimmed = entry.trim();
                    if !trimmed.is_empty() {
                        hosts.push(trimmed.to_owned());
                    }
                }
            }
            "port" => {
                if let Some(first) = value.split(',').next()
                    && let Ok(parsed) = first.trim().parse::<u16>()
                {
                    port = parsed;
                }
            }
            _ => {}
        }
    }
    (hosts, port)
}

/// Registers credential parts embedded inside a Sink destination URL (userinfo
/// password and sensitive credential query values) with the Run's [`Mask`] so
/// that an upstream error echoing only the password or query token is still
/// redacted in Notifications, dead letters and logs without over-masking normal
/// Run outputs or Records (ADRs 0015 and 0067).
fn join_secret_variants(mask: &Mask, placeholder: &str, raw: &str) {
    if raw.is_empty() {
        return;
    }
    mask.join(
        placeholder,
        &SecretString::from(raw.to_owned()),
        Reach::Value,
    );
    let decoded = crate::contract::percent_decode(raw);
    if !decoded.is_empty() && decoded != raw {
        mask.join(placeholder, &SecretString::from(decoded), Reach::Value);
    }
}

fn is_credential_query_key(lower: &str) -> bool {
    matches!(
        lower,
        "token"
            | "secret"
            | "key"
            | "api_key"
            | "apikey"
            | "password"
            | "passwd"
            | "pass"
            | "pwd"
            | "access_token"
            | "auth"
            | "sig"
            | "signature"
            | "sas"
            | "secret_access_key"
            | "aws_secret_access_key"
            | "aws_session_token"
            | "client_secret"
            | "credentials"
            | "service_account_key"
            | "tlscertificatekeyfilepassword"
            | "proxypassword"
    )
}

fn mask_query_secret(mask: &Mask, placeholder: &str, raw_key: &str, raw_value: &str) {
    if raw_value.is_empty() {
        return;
    }
    let lower = crate::contract::percent_decode(raw_key).to_ascii_lowercase();
    if lower == "authmechanismproperties" {
        for candidate in [
            raw_value.to_owned(),
            crate::contract::percent_decode(raw_value),
        ] {
            for prop in candidate.split(',') {
                if let Some((prop_key, prop_val)) = prop.split_once(':') {
                    let prop_lower = prop_key.trim().to_ascii_lowercase();
                    if prop_lower == "aws_session_token"
                        || prop_lower.contains("token")
                        || prop_lower.contains("secret")
                        || prop_lower.contains("password")
                        || prop_lower.contains("credential")
                        || prop_lower.contains("key")
                    {
                        join_secret_variants(mask, placeholder, prop_val.trim());
                    }
                }
            }
        }
        return;
    }
    if is_credential_query_key(&lower) {
        join_secret_variants(mask, placeholder, raw_value);
    }
}

fn mask_destination_components(placeholder: &str, destination: &str, mask: &Mask) {
    let trimmed = destination.trim();
    if !trimmed.is_empty() && trimmed != destination {
        mask.join(
            placeholder,
            &SecretString::from(trimmed.to_owned()),
            Reach::Value,
        );
    }
    if trimmed.starts_with('{')
        && let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
    {
        for (k, v) in &map {
            let lower = k.to_ascii_lowercase();
            if (is_credential_query_key(&lower) || lower == "refresh_token")
                && let Some(val) = v.as_str()
                && !val.is_empty()
            {
                join_secret_variants(mask, placeholder, val);
            }
        }
        return;
    }
    let is_mongodb = mongodb_uri_scheme(trimmed).is_some();
    if is_mongodb && let Some((_, after_scheme)) = trimmed.split_once("://") {
        let authority_end = after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let userinfo = &authority[..at_pos];
            if let Some((user, pass)) = userinfo.split_once(':') {
                join_secret_variants(mask, placeholder, user);
                join_secret_variants(mask, placeholder, pass);
                if let Some((_, suffix)) = pass.split_once('#') {
                    join_secret_variants(mask, placeholder, suffix);
                }
            } else {
                join_secret_variants(mask, placeholder, userinfo);
            }
        }
        if let Some(q_offset) = after_scheme[authority_end..].find('?') {
            let query = &after_scheme[authority_end + q_offset + 1..];
            for pair in query.split('&') {
                if let Some((key, value)) = pair.split_once('=') {
                    mask_query_secret(mask, placeholder, key, value);
                }
            }
        }
    }
    let Ok(url) = Url::parse(trimmed) else {
        return;
    };
    if is_mongodb && !url.username().is_empty() {
        join_secret_variants(mask, placeholder, url.username());
    }
    if let Some(password) = url.password() {
        join_secret_variants(mask, placeholder, password);
    }
    for (key, value) in url.query_pairs() {
        mask_query_secret(mask, placeholder, &key, &value);
    }
}

fn map_sink_process_open_error(err: SinkProcessError) -> OpenError {
    match err {
        SinkProcessError::DigestMismatch {
            binary,
            expected,
            actual,
        } => OpenError::Refused(CallError::new(
            &PLUGIN_NOT_ALLOWED,
            format!(
                "Sink process `{binary}` refused: digest `{actual}` does not match expected `{expected}`."
            ),
            &PluginNotAllowedDetails {
                plugin: binary.clone(),
                reason: NotAllowedReason::Digest,
                pinned: Some(expected.to_string()),
                found: Some(actual.to_string()),
                fix: plugin_fix(&binary, "digest"),
            },
        )),
        other => OpenError::Failed(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::mask::{Masks, Redaction, Scope as MaskScope};
    use goodfetch_engine::notification_endpoint::NotificationEndpoint;
    use goodfetch_engine::settings::{Layers, Policy, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::plugin::approvals::PLUGIN_NOT_ALLOWED;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use super::{
        OpenError, Sha256Digest, SinkProcessError, judge_destination_endpoint_with,
        map_sink_process_open_error, mask_destination_components,
    };

    #[test]
    fn sink_process_digest_mismatch_maps_to_plugin_not_allowed() {
        let expected = Sha256Digest::of_bytes(b"expected");
        let actual = Sha256Digest::of_bytes(b"tampered");
        let mapped = map_sink_process_open_error(SinkProcessError::DigestMismatch {
            binary: "goodfetch-plugin-sink-mongodb".to_owned(),
            expected: expected.clone(),
            actual: actual.clone(),
        });
        match mapped {
            OpenError::Refused(call_err) => {
                assert_eq!(call_err.code(), PLUGIN_NOT_ALLOWED.name);
                assert!(call_err.message().contains(actual.as_str()));
                assert!(call_err.message().contains(expected.as_str()));
            }
            OpenError::Failed(msg) => panic!("expected Refused(PLUGIN_NOT_ALLOWED), got: {msg}"),
        }
    }

    fn endpoint_with_policy(no_private_endpoints: bool) -> NotificationEndpoint {
        let policy_val = if no_private_endpoints {
            json!({ "egress": { "no_private_endpoints": true } })
        } else {
            json!({})
        };
        let serde_json::Value::Object(policy) = policy_val else {
            unreachable!("object");
        };
        let layers = Layers {
            operator_policy: Policy {
                settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Foxhound)
                    .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        };
        let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
        NotificationEndpoint::of(
            &resolved,
            Clock::system(),
            TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
        )
    }

    #[test]
    fn mongodb_egress_judge_blocks_multihost_ssrf_and_srv_under_no_private_endpoints() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let strict = endpoint_with_policy(true);
            let relaxed = endpoint_with_policy(false);

            // Multi-host replica set with a private/loopback/metadata second member must be refused.
            for refused_uri in [
                "mongodb://127.0.0.1:27017/goodfetch",
                "mongodb://93.184.216.34:27017,127.0.0.1:27017/goodfetch",
                "mongodb://93.184.216.34:27017,10.0.0.1:27017/goodfetch",
                "  mongodb://user:p%23ss@93.184.216.34:27017,169.254.169.254:27017/goodfetch?replicaSet=rs0  ",
                "mongodb://93.184.216.34:27017,[::1]:27017/goodfetch",
                "mongodb://93.184.216.34:27017/goodfetch?proxyHost=127.0.0.1&proxyPort=1080",
                "mongodb://93.184.216.34:27017/goodfetch?appName=a#b&proxyHost=127.0.0.1&proxyPort=1080",
                "mongodb+srv://cluster0.example.net/goodfetch",
                "MONGODB+SRV://cluster0.example.net/goodfetch",
                "mongodb://%2Ftmp%2Fmongodb-27017.sock/goodfetch",
                "mongodb://mongodb-27017.sock/goodfetch",
                "mongodb://run%2Fmongodb-27017.sock/goodfetch",
                "mongodb:///goodfetch",
                "mongodb://93.184.216.34:0/goodfetch",
                "mongodb://93.184.216.34:notaport/goodfetch",
            ] {
                assert!(
                    judge_destination_endpoint_with(&strict, true, refused_uri)
                        .await
                        .is_err(),
                    "must refuse `{refused_uri}` under egress.no_private_endpoints"
                );
            }

            // Invalid multi-host SRV URI is refused even when no_private_endpoints is off.
            assert!(
                judge_destination_endpoint_with(
                    &relaxed,
                    false,
                    "mongodb+srv://a.example.net,b.example.net/goodfetch",
                )
                .await
                .is_err(),
                "multi-host mongodb+srv must be refused"
            );

            // All-public multi-host URI is allowed under strict egress policy.
            judge_destination_endpoint_with(
                &strict,
                true,
                "mongodb://93.184.216.34:27017,93.184.216.35:27018/goodfetch?replicaSet=rs0",
            )
            .await
            .expect("public multi-host mongodb URI must be allowed");

            // Loopback multi-host and SRV are allowed when no_private_endpoints is off.
            judge_destination_endpoint_with(
                &relaxed,
                false,
                "mongodb://127.0.0.1:27017,127.0.0.1:27018/goodfetch",
            )
            .await
            .expect("loopback multi-host allowed when no_private_endpoints is false");
            judge_destination_endpoint_with(
                &relaxed,
                false,
                "mongodb+srv://cluster0.example.net/goodfetch",
            )
            .await
            .expect("mongodb+srv allowed when no_private_endpoints is false");
            judge_destination_endpoint_with(
                &relaxed,
                false,
                "mongodb://mongodb-27017.sock/goodfetch",
            )
            .await
            .expect("relative .sock Unix socket allowed when no_private_endpoints is false");
        });
    }

    #[test]
    fn mask_destination_components_scrubs_multihost_mongodb_credentials_and_query_secrets() {
        let masks = Masks::new();
        let run_mask = masks.for_run(Redaction::On);
        let uri = "  mongodb://user_canary_991:pass%23word_canary_772@host1.example:27017,host2.example:27017/goodfetch?tlsCertificateKeyFilePassword=tls_secret_canary_331&proxyPassword=proxy_secret_canary_442&authMechanismProperties=AWS_SESSION_TOKEN:aws_session_canary_553,SERVICE_NAME:mongodb  ";
        mask_destination_components("sinks.mongo.destination", uri, &run_mask);

        for secret in [
            "user_canary_991",
            "pass%23word_canary_772",
            "pass#word_canary_772",
            "tls_secret_canary_331",
            "proxy_secret_canary_442",
            "aws_session_canary_553",
        ] {
            let line = format!("echo {secret} end");
            let masked_kept = masks.apply(&line, MaskScope::Kept);
            assert!(
                !masked_kept.contains(secret),
                "Kept mask leaked `{secret}`: {masked_kept}"
            );
            let masked_ret = masks.apply(&line, MaskScope::Returned);
            assert!(
                !masked_ret.contains(secret),
                "Returned mask leaked `{secret}`: {masked_ret}"
            );
        }

        // Unescaped `#` in password on multi-host URI, and `#` inside query values before secrets.
        let masks2 = Masks::new();
        let run_mask2 = masks2.for_run(Redaction::On);
        let hash_uri = "mongodb://user_hash_881:raw#pass_canary_882@h1.example:27017,h2.example:27017/db?appName=a#b&authMechanismProperties=AWS_SESSION_TOKEN:aws_after_hash_canary_664";
        mask_destination_components("sinks.mongo.destination", hash_uri, &run_mask2);
        for secret in [
            "user_hash_881",
            "raw#pass_canary_882",
            "pass_canary_882",
            "aws_after_hash_canary_664",
        ] {
            let line = format!("err {secret}");
            let masked = masks2.apply(&line, MaskScope::Kept);
            assert!(
                !masked.contains(secret),
                "hash URI mask leaked `{secret}`: {masked}"
            );
        }
    }

    #[test]
    fn json_destination_masks_oauth_tokens_and_enforces_egress_on_api_base() {
        let masks = Masks::new();
        let run_mask = masks.for_run(Redaction::On);
        let dest = json!({
            "access_token": "oauth_access_canary_912",
            "refresh_token": "oauth_refresh_canary_913",
            "api_base": "http://127.0.0.1:9999",
        })
        .to_string();
        mask_destination_components("sinks.drive.destination", &dest, &run_mask);
        for secret in ["oauth_access_canary_912", "oauth_refresh_canary_913"] {
            let masked = masks.apply(&format!("log {secret}"), MaskScope::Kept);
            assert!(!masked.contains(secret), "leaked `{secret}`: {masked}");
        }

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let strict = endpoint_with_policy(true);
            let relaxed = endpoint_with_policy(false);
            assert!(
                judge_destination_endpoint_with(&strict, true, &dest)
                    .await
                    .is_err(),
                "private JSON api_base must be refused under no_private_endpoints"
            );
            judge_destination_endpoint_with(&relaxed, false, &dest)
                .await
                .expect("loopback JSON api_base allowed when no_private_endpoints is false");
        });
    }
}
