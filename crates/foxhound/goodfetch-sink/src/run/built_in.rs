//! Built-in Sink destinations opened by a Run or on-demand Sink operation
//! (`sqlite`, `webhook`, `s3`, `gcs`, `azure_blob`, `postgres`, `supabase`,
//! `mysql`, `duckdb`, `smtp`, `sftp` and `ftp`, ADRs 0026 and 0103).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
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

use super::destination_uri::{judge_destination_endpoint_with, mask_destination_components};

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

macro_rules! delegate_built_in {
    (map_err $self:expr, |$sink:ident| $call:expr) => {
        match $self {
            Self::Sqlite($sink) => $call.map_err(BuiltInError::Sqlite),
            Self::Webhook($sink) => $call.map_err(BuiltInError::Webhook),
            Self::ObjectStore($sink) => $call.map_err(BuiltInError::ObjectStore),
            Self::Postgres($sink) => $call.map_err(BuiltInError::Postgres),
            Self::MySql($sink) => $call.map_err(BuiltInError::MySql),
            Self::DuckDb($sink) => $call.map_err(BuiltInError::DuckDb),
            Self::Smtp($sink) => $call.map_err(BuiltInError::Smtp),
            Self::Sftp($sink) => $call.map_err(BuiltInError::Sftp),
            Self::Ftp($sink) => $call.map_err(BuiltInError::Ftp),
            Self::Plugin($sink) => $call.map_err(BuiltInError::Plugin),
            Self::Bridge($sink) => $call.map_err(BuiltInError::Bridge),
            Self::SinkProcess($sink) => $call.map_err(BuiltInError::SinkProcess),
        }
    };
    (plain $self:expr, |$sink:ident| $call:expr) => {
        match $self {
            Self::Sqlite($sink) => $call,
            Self::Webhook($sink) => $call,
            Self::ObjectStore($sink) => $call,
            Self::Postgres($sink) => $call,
            Self::MySql($sink) => $call,
            Self::DuckDb($sink) => $call,
            Self::Smtp($sink) => $call,
            Self::Sftp($sink) => $call,
            Self::Ftp($sink) => $call,
            Self::Plugin($sink) => $call,
            Self::Bridge($sink) => $call,
            Self::SinkProcess($sink) => $call,
        }
    };
    (map_failure $self:expr, $error:expr) => {
        match ($self, $error) {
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
    };
}

impl Primitives for BuiltInSink {
    type Error = BuiltInError;

    fn probe(&mut self, run: &RunCopy) -> Result<Probe, BuiltInError> {
        delegate_built_in!(map_err self, |sink| sink.probe(run))
    }

    fn reprobe(&mut self, run: &RunCopy) -> Result<crate::contract::GuaranteeClass, BuiltInError> {
        delegate_built_in!(map_err self, |sink| sink.reprobe(run))
    }

    fn unacknowledged_from(&self, dataset: &str) -> Option<u64> {
        match self {
            Self::ObjectStore(sink) => sink.unacknowledged_from(dataset),
            Self::Sftp(sink) => sink.unacknowledged_from(dataset),
            Self::Ftp(sink) => sink.unacknowledged_from(dataset),
            _ => None,
        }
    }

    fn published_records(&self) -> Option<u64> {
        delegate_built_in!(plain self, |sink| sink.published_records())
    }

    fn write(&mut self, batch: &Batch) -> Result<Written, BuiltInError> {
        delegate_built_in!(map_err self, |sink| sink.write(batch))
    }

    fn write_with_timeout(
        &mut self,
        batch: &Batch,
        timeout: Duration,
    ) -> Result<Written, BuiltInError> {
        delegate_built_in!(map_err self, |sink| sink.write_with_timeout(batch, timeout))
    }

    fn finish(&mut self, run: &RunCopy) -> Result<Written, BuiltInError> {
        delegate_built_in!(map_err self, |sink| sink.finish(run))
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
        delegate_built_in!(plain self, |sink| sink.dedup_window())
    }

    fn map_failure(&self, error: BuiltInError) -> Failure {
        delegate_built_in!(map_failure self, error)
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
        run: RunCopy,
        keep_destination_epoch: bool,
    ) -> Result<Driver<BuiltInSink>, OpenError> {
        self.open_inner(secrets, owner, clock, run, keep_destination_epoch, None)
            .await
    }

    /// Opens the destination for a live Run, checking `activation.ensure_live`
    /// after secret resolution and on the blocking thread before creating local
    /// SQLite/DuckDB destination files.
    pub(super) async fn open_live(
        &self,
        secrets: &RunSecrets,
        owner: &TaskStarter,
        clock: Clock,
        run: RunCopy,
        activation: Arc<super::notify::Activation>,
    ) -> Result<Driver<BuiltInSink>, OpenError> {
        self.open_inner(secrets, owner, clock, run, false, Some(activation))
            .await
    }

    async fn open_inner(
        &self,
        secrets: &RunSecrets,
        owner: &TaskStarter,
        clock: Clock,
        mut run: RunCopy,
        keep_destination_epoch: bool,
        activation: Option<Arc<super::notify::Activation>>,
    ) -> Result<Driver<BuiltInSink>, OpenError> {
        if let Some(activation) = &activation {
            activation.ensure_live().map_err(OpenError::Refused)?;
        }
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
                if let Some(activation) = &activation {
                    activation.ensure_live().map_err(OpenError::Refused)?;
                }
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
                if let Some(activation) = &activation {
                    activation.ensure_live().map_err(OpenError::Refused)?;
                }
                self.open_built_in(
                    resolved_dest,
                    mode,
                    secrets,
                    owner,
                    clock,
                    &mut run,
                    &mut throughput,
                    keep_destination_epoch,
                    activation,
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
        let sink = SinkProcessSink::start_async(
            owner,
            SinkProcessLaunch {
                name: self.name.to_owned(),
                binary,
                destination: resolved_dest,
                target,
                database: None,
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
        activation: Option<Arc<super::notify::Activation>>,
    ) -> Result<BuiltInSink, OpenError> {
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
                        activation,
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
            ) => Ok(self
                .open_files_sink(sink_type, &resolved_dest, clock)
                .await?),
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
                    activation,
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
                .map_err(|err| OpenError::Failed(err.to_string()))?;
                Ok(BuiltInSink::Smtp(smtp))
            }
            other => Err(OpenError::Failed(format!(
                "Sink type `{other:?}` is not deliverable by this engine"
            ))),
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
        activation: Option<Arc<super::notify::Activation>>,
    ) -> Result<BuiltInSink, OpenError> {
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
                .map_err(|_| {
                    OpenError::Failed("could not configure PostgreSQL Sink destination".to_owned())
                })?;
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
                    MySqlSink::from_secret(resolved_dest, table, mode, contract, flatten).map_err(
                        |_| {
                            OpenError::Failed(
                                "could not configure MySQL Sink destination".to_owned(),
                            )
                        },
                    )?;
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
                        if let Some(activation) = activation {
                            activation.ensure_live().map_err(OpenError::Refused)?;
                        }
                        let duck = DuckDbSink::open(&path, table, mode, contract, flatten)
                            .map_err(|_| {
                                OpenError::Failed(
                                    "could not open DuckDB Sink destination".to_owned(),
                                )
                            })?;
                        let existing = if keep_destination_epoch {
                            duck.current_epoch(&run_id).ok().flatten()
                        } else {
                            None
                        };
                        Ok::<_, OpenError>((duck, existing))
                    })
                    .await?;
                if let Some(existing) = existing_epoch {
                    run.run_epoch = existing;
                }
                Ok(BuiltInSink::DuckDb(duck))
            }
            other => Err(OpenError::Failed(format!(
                "Sink type `{other:?}` is not a SQL Sink"
            ))),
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
        activation: Option<Arc<super::notify::Activation>>,
    ) -> Result<(SqliteSink, Option<u64>), OpenError> {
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
                if let Some(activation) = activation {
                    activation.ensure_live().map_err(OpenError::Refused)?;
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "canonical SQLite sink destination opener running under TaskStarter::blocking"
                )]
                let connection = Connection::open(path).map_err(|error| {
                    OpenError::Failed(format!(
                        "its SQLite database did not open ({:?})",
                        error.sqlite_error_code()
                    ))
                })?;
                let sqlite = SqliteSink::new(connection, &target)
                    .with_mode(mode)
                    .with_schema(schema);
                let existing = keep_destination_epoch
                    .then(|| sqlite.current_epoch(&run_id_owned))
                    .flatten();
                Ok((sqlite, existing))
            })
            .await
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
    use goodfetch_protocol::plugin::approvals::PLUGIN_NOT_ALLOWED;

    use super::{OpenError, Sha256Digest, SinkProcessError, map_sink_process_open_error};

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
}
