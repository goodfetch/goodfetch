//! The engine: an identity and a composition, checked once at start, which
//! serves Connections from the values it is given (ADR 0059): the Goodfetch
//! home, the `Clock`, the `Entropy`, the blocking policy and where run state
//! goes, with its event stream's buffers. An Attached engine serves the one Connection its network gives it
//! and, on the OS, its private endpoint (the `attached` module), and stops
//! when that Connection ends or its parent is gone, its live Runs stopped
//! as aborted by their Client (ADRs 0024 and 0078). A Daemon serves every Connection its
//! listener gives it until it stops: idle, asked to, or handing over to its
//! major's pick (the `daemon` module).
//!
//! Size: one concern, an engine's start: the values its Runs and calls are
//! given, built once from its dependencies, its Run registry and its
//! startup writes, then the Connections it serves as an Attached engine or
//! a Daemon.

use goodfetch_counted_work::CountedWork;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::connection::PrivateEndpoint;
use goodfetch_protocol::connection::{EngineInstance, PanicEnded, ProductVersion};
use goodfetch_protocol::daemon::DRAIN_GRACE;
use goodfetch_protocol::governor::{SYSTEM_INFO, SystemInfo};
use goodfetch_protocol::run::{RunKind, RunOwner};
use goodfetch_protocol::secret_reference::Provider;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::admission::Gates;
use crate::attached::{ParentWatch, PrivateFiles, relay};
use crate::audit::{AuditEvents, AuditLog};
use crate::clock::Clock;
use crate::composition::{Composition, CompositionError, DaemonDispatchSlot};
use crate::control_state::ControlStateRegistry;
use crate::controls::Controls;
use crate::daemon::{self, DaemonEnd, DaemonOptions};
use crate::endpoint::Refusals;
use crate::engine_context::{
    BrowserRoots, EngineContext, Host, HostZone, LocalDispatcher, Stores, ToTheDaemon, has_display,
    host_lang, os_user, places,
};
use crate::entropy::Entropy;
use crate::events::{Events, EventsOptions};
use crate::forward::{DaemonReach, ThroughTheReach, ToOwner};
use crate::governor::{Governor, System};
use crate::home::{Home, RunStateLocation};
use crate::log::LogEvents;
use crate::mask::Masks;
use crate::metrics::Metrics;
use crate::needs_you::{NeedsYou, NeedsYouSource, SourceContext};
use crate::ops::{self, Health, OpsOptions};
use crate::plugin_provenance::AttestationTrustRoot;
use crate::plugin_shim::PluginShim;
use crate::politeness::{PolitenessOptions, PolitenessTables};
use crate::product::Identity;
use crate::response_recording::Recordings;
use crate::rpc::{self, Access, Dispatch};
use crate::run_state::install::InstallDatabase;
use crate::run_state::{RunStateOptions, RunStateTables};
use crate::runs::{
    CleanUpVersions, Driving, ExplainPart, PanicStop, ProgressPart, ReportPart, RunEndObserver,
    Runs, RunsSetup, SendWindow,
};
use crate::sandbox_probe::{self, SandboxProbe};
use crate::secrets::{self, Carried, DriverSlot, Keychain, ProviderFactory, Secrets};
use crate::settings::{
    HostDefaults, HostSearch, Resolved, Settings, SettingsFiles, get_or_default,
};
use crate::signed_set::TrustRoot;
use crate::tasks::{BlockingPolicy, BlockingThreads, OwnerKind, TaskOwner};
use crate::transition::{
    self,
    engine::{EngineEvent, EngineState},
};
use crate::transport::{Connection, DaemonListener, Network, TransportError};
use crate::user_store::UserStoreKind;

/// The stream of the engine's entropy its handlers draw from, such as a
/// schedule's ID; drawn from the seed alone, so no other owner's draws move.
const HANDLERS_STREAM: u64 = 1;

/// An engine of one Product, composed and ready to serve.
#[derive(Clone)]
pub struct Engine {
    dispatch: Arc<Dispatch>,
    tables: Vec<RunStateTables>,
    driving: BTreeMap<RunKind, Driving>,
    politeness_tables: Vec<PolitenessTables>,
    report_parts: Vec<Arc<dyn ReportPart>>,
    explain_parts: Vec<Arc<dyn ExplainPart>>,
    progress_parts: Vec<Arc<dyn ProgressPart>>,
    limit_scope_readers: Arc<[crate::composition::LimitScopeReader]>,
    peer_extensions: Arc<BTreeMap<&'static str, Arc<dyn crate::composition::PeerExtensionHandler>>>,
    group_membership_hooks: Arc<[Arc<dyn crate::composition::GroupMembershipHook>]>,
    local_run_coordinators: Arc<[crate::composition::LocalRunCoordinator]>,
    run_adopt_hooks: Arc<[Arc<dyn crate::composition::RunAdoptHook>]>,
    clean_up: Option<Arc<dyn CleanUpVersions>>,
    send_window: Option<Arc<dyn SendWindow>>,
    gates: Option<Arc<dyn Gates>>,
    needs_you_sources: Vec<NeedsYouSource>,
    notification_dispatcher: Option<Arc<dyn crate::composition::NotificationDispatcher>>,
    trace_page_capturer: Option<Arc<dyn crate::composition::TracePageCapturer>>,
    secret_providers: Vec<(Provider, ProviderFactory)>,
    user_stores: Vec<&'static UserStoreKind>,
    control_stores: Arc<ControlStateRegistry>,
    controls: Controls,
    run_end_observers: Vec<RunEndObserver>,
    sampled_folders: Vec<(
        crate::runs::StorageHolds,
        crate::runs::SampledFolderResolver,
    )>,
    events: EventsOptions,
    metrics: Metrics,
    system: Option<System>,
    audit_events: Option<AuditEvents>,
    driver_slot: DriverSlot,
    drain_grace: Duration,
    daemon_reach: Option<Arc<dyn DaemonReach>>,
    initial_group_peer: Option<Arc<dyn crate::engine_context::GroupPeer>>,
    websub: Arc<crate::websub::WebSubRegistry>,
    plugin_index_trust_root: TrustRoot,
    plugin_attestation_trust_root: AttestationTrustRoot,
    plugin_setup_target: Option<crate::plugin_setup::SetupTarget>,
    plugin_shim: PluginShim,
    exposed_setup: Option<crate::daemon::setup::SetupConfig>,
}

/// What an engine runs on, which `main` builds once (the system versions)
/// and a test builds for itself (ADR 0059).
pub struct Dependencies {
    /// One user's Goodfetch data folder.
    pub home: Home,
    /// Where time is read.
    pub clock: Clock,
    /// Where random choices are drawn.
    pub entropy: Entropy,
    /// Where blocking work runs.
    pub blocking: BlockingPolicy,
    /// Where the run folders are (`run_state.location`).
    pub run_state_location: RunStateLocation,
    /// How run files open.
    pub run_state: RunStateOptions,
    /// How the per-user Politeness file opens.
    pub politeness: PolitenessOptions,
    /// The engine's environment map, which `main` reads once (ADR 0083)
    /// and `env:` Secret references resolve in.
    pub environment: BTreeMap<OsString, OsString>,
    /// The OS keychain `keychain:` Secret references resolve in, whose
    /// absence makes the encrypted local file `run_state.key_reference`'s
    /// default: `Keychain::os()` in `main`, absent in most tests.
    pub keychain: Keychain,
}

impl Engine {
    /// The engine `composition` makes for the Product `identity` names.
    pub fn new(identity: Identity, composition: &Composition) -> Result<Self, CompositionError> {
        let metrics = Metrics::none();
        Ok(Self {
            dispatch: Arc::new(Dispatch {
                identity: Arc::new(identity),
                handlers: composition.handlers()?,
                drivers: Arc::new(composition.drivers()),
                log_events: None,
                masks: Masks::new(),
                metrics: metrics.clone(),
                runs_of_calls: composition.runs_of_calls(),
                watched_sessions: composition.watched_sessions(),
                attempt_stagings: composition.attempt_stagings(),
                http_records_operation: composition.http_records_operation(),
            }),
            tables: composition.run_state_tables(),
            driving: composition.driving(),
            politeness_tables: composition.politeness_tables(),
            report_parts: composition.report_parts(),
            explain_parts: composition.explain_parts(),
            progress_parts: composition.progress_parts(),
            limit_scope_readers: composition.limit_scope_readers(),
            peer_extensions: Arc::new(composition.peer_extensions()),
            group_membership_hooks: composition.group_membership_hooks(),
            local_run_coordinators: composition.local_run_coordinators(),
            run_adopt_hooks: composition.run_adopt_hooks(),
            clean_up: composition.clean_up_versions()?,
            send_window: composition.send_window(),
            gates: composition.admission_gates()?,
            needs_you_sources: composition.needs_you_sources(),
            notification_dispatcher: composition.notification_dispatcher(),
            trace_page_capturer: composition.trace_page_capturer(),
            secret_providers: composition.secret_providers(),
            user_stores: composition.user_stores(),
            control_stores: Arc::new(composition.control_stores()?),
            controls: composition.controls(),
            run_end_observers: composition.run_end_observers(),
            sampled_folders: composition.sampled_folders(),
            events: EventsOptions::default(),
            metrics,
            system: None,
            audit_events: None,
            driver_slot: DriverSlot::default(),
            drain_grace: get_or_default(None, &DRAIN_GRACE),
            daemon_reach: None,
            initial_group_peer: None,
            websub: Arc::new(crate::websub::WebSubRegistry::new()),
            plugin_index_trust_root: TrustRoot::bundled(),
            plugin_attestation_trust_root: AttestationTrustRoot::bundled(),
            plugin_setup_target: None,
            plugin_shim: PluginShim::CurrentExecutable,
            exposed_setup: None,
        })
    }

    /// Attaches a pre-configured [`GroupPeer`] to the engine context on start
    /// (for simulated or embedded Daemon group transports, ADRs 0054 and 0060).
    #[must_use]
    pub fn with_group_peer(mut self, peer: Arc<dyn crate::engine_context::GroupPeer>) -> Self {
        self.initial_group_peer = Some(peer);
        self
    }

    /// The engine's `WebSub` callback registry shared with the HTTP listener
    /// (`/v1/websub/<id>`, ADR 0139, issue 1880).
    pub fn websub(&self) -> &Arc<crate::websub::WebSubRegistry> {
        &self.websub
    }

    /// The same, resolving `plugin-shim` via `shim` (used by linked Rust
    /// engines to read the Product's engine-path variable or download the
    /// pinned executable on first use, ADR 0051, issue 1077).
    #[must_use]
    pub fn with_plugin_shim(mut self, shim: PluginShim) -> Self {
        self.plugin_shim = shim;
        self
    }

    /// The same, verifying signed Plugin index updates and offline imports
    /// against `trust` instead of the bundled release trust root (ADR 0059).
    #[must_use]
    pub fn with_plugin_index_trust_root(mut self, trust: TrustRoot) -> Self {
        self.plugin_index_trust_root = trust;
        self
    }

    /// The same, verifying Plugin artifact provenance attestations against
    /// `trust` instead of the bundled release trust root (ADR 0059).
    #[must_use]
    pub fn with_plugin_attestation_trust_root(mut self, trust: AttestationTrustRoot) -> Self {
        self.plugin_attestation_trust_root = trust;
        self
    }

    /// The same, installing `plugin.setup` artifacts into `target` instead of
    /// the production system paths (ADR 0059).
    #[must_use]
    pub fn with_plugin_setup_target(mut self, target: crate::plugin_setup::SetupTarget) -> Self {
        self.plugin_setup_target = Some(target);
        self
    }

    /// The same, recording the runtime's metrics on `metrics` (ADR 0050).
    #[must_use]
    pub fn with_metrics(mut self, metrics: Metrics) -> Self {
        Arc::make_mut(&mut self.dispatch).metrics = metrics.clone();
        self.metrics = metrics;
        self
    }

    /// Adopts checkpointed Runs from a departed Group member (ADR 0055),
    /// invoking every Contribution-registered [`crate::composition::RunAdoptHook`].
    ///
    /// # Errors
    ///
    /// Any group or storage error from [`crate::group::adopt_runs_with_hooks`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops adoption between Runs; Runs already adopted
    /// stay registered in the local Run index.
    pub async fn adopt_runs(
        &self,
        home: &Home,
        identity: &Identity,
        clock: Clock,
        locations: &[std::path::PathBuf],
        from_member: Option<&str>,
    ) -> Result<crate::group::AdoptedSummary, crate::call_error::CallError> {
        crate::group::adopt_runs_with_hooks(
            home,
            identity,
            clock,
            locations,
            from_member,
            &self.run_adopt_hooks,
        )
        .await
    }

    /// The same, its Resource governor sampling `system` (ADR 0040), as
    /// each Product's executable reads the OS it runs on; without it, the
    /// governor holds each kind of work at its default ceiling.
    #[must_use]
    pub fn with_governor(mut self, system: System) -> Self {
        self.system = Some(system);
        self
    }

    /// The same, each of its Connections receiving the log events of
    /// `log_events`, whose layer the process's `tracing` subscriber holds,
    /// at the level the Connection asks for.
    #[must_use]
    pub fn with_log_events(mut self, log_events: LogEvents) -> Self {
        Arc::make_mut(&mut self.dispatch).log_events = Some(log_events);
        self
    }

    /// The same, masking every live Run's resolved values with `masks`,
    /// which the process's log writers also pass their lines through
    /// (spec #564); without it the engine masks with its own.
    #[must_use]
    pub fn with_masks(mut self, masks: Masks) -> Self {
        Arc::make_mut(&mut self.dispatch).masks = masks;
        self
    }

    /// The same, its Audit log also sending each entry it appends to
    /// `events`, the OpenTelemetry events of `audit.otlp` (ADR 0016).
    #[must_use]
    pub fn with_audit_events(mut self, events: AuditEvents) -> Self {
        self.audit_events = Some(events);
        self
    }

    /// The same, filling `slot` with its Secret references' driver once it
    /// built it, for a part made before it, such as the OTLP exports'
    /// collector, which reads its client certificate's key through it
    /// (issue 1648).
    #[must_use]
    pub fn with_driver_slot(mut self, slot: DriverSlot) -> Self {
        self.driver_slot = slot;
        self
    }

    /// An OTLP collector configured from `settings`, presenting any client
    /// certificate configured for its host once this engine fills its secret
    /// driver slot (issue 1648).
    pub fn otlp_collector(
        &self,
        settings: &Resolved,
        clock: Clock,
        blocking: BlockingThreads,
    ) -> crate::otlp::Collector {
        crate::otlp::Collector::of(settings, clock, blocking)
            .with_client_certificates(settings, self.driver_slot.clone())
    }

    /// The same, its event stream's buffers sized by `options`.
    #[must_use]
    pub fn with_events(mut self, options: EventsOptions) -> Self {
        self.events = options;
        self
    }

    /// The same, an Attached engine that stops on a panic in a part every
    /// Run shares waiting at most `grace` for its Runs: the value of
    /// `daemon.drain_grace`, which a Daemon drains within (ADR 0148).
    /// Without it, that setting's default.
    #[must_use]
    pub fn with_drain_grace(mut self, grace: Duration) -> Self {
        self.drain_grace = grace;
        self
    }

    /// The same, an Attached engine that forwards the calls its major's
    /// Daemon keeps, such as `schedule.*`, to the Daemon `reach` reaches,
    /// started when none runs (spec 589). Without it, and on a Daemon, the
    /// engine answers them itself.
    #[must_use]
    pub fn with_daemon_reach(mut self, reach: Arc<dyn DaemonReach>) -> Self {
        self.daemon_reach = Some(reach);
        self
    }

    /// Configures one-time setup for a fresh Exposed Daemon (ADR 0049;
    /// ticket #668): every request other than `daemon.setup` is refused with
    /// `setup_required` until the one-time setup code is submitted.
    #[must_use]
    pub fn with_exposed_setup(mut self, setup: crate::daemon::setup::SetupConfig) -> Self {
        self.exposed_setup = Some(setup);
        self
    }

    /// The engine's shared [`Masks`], which redacts secrets in every log,
    /// response, and kept output.
    pub fn masks(&self) -> &Masks {
        &self.dispatch.masks
    }

    /// Resolves a machine-configured [`SecretReference`] (such as
    /// `daemon.setup_token`) using the engine's configured Secret providers
    /// before the Daemon opens its listener (ADR 0049).
    ///
    /// # Errors
    ///
    /// Returns [`crate::secrets::SecretError`] when the reference cannot be
    /// resolved.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight provider resolution.
    pub async fn resolve_machine_secret(
        &self,
        settings: &crate::settings::Resolved,
        dependencies: &mut Dependencies,
        placeholder: &str,
        layer: Option<goodfetch_protocol::settings::SettingsLayer>,
        reference: &goodfetch_protocol::secret_reference::SecretReference,
    ) -> Result<secrecy::SecretString, crate::secrets::SecretError> {
        let owner = TaskOwner::root(dependencies.blocking);
        let audit_owner = Arc::new(owner.part("Audit log"));
        stop_parts_in_order(&owner, [Arc::clone(&audit_owner)]);
        let audit = Arc::new(AuditLog::of(
            &dependencies.home,
            dependencies.run_state.vfs.clone(),
            audit_owner,
        ));
        let secrets = Secrets::new(
            Carried {
                environment: dependencies.environment.clone(),
                keychain: dependencies.keychain.clone(),
                home: dependencies.home.clone(),
                entropy: dependencies.entropy.fork(),
            },
            audit,
            Arc::new(owner.part("machine secrets")),
            dependencies.clock,
        )
        .masked_by(self.dispatch.masks.clone());
        let secrets = self
            .secret_providers
            .iter()
            .fold(secrets, |secrets, (provider, factory)| {
                secrets.with_configured(*provider, Arc::clone(factory))
            });
        let run_secrets = secrets.for_run_under(
            settings,
            settings.get::<Duration>(&goodfetch_protocol::secrets::TIMEOUT_SECRET),
            crate::mask::Redaction::On,
        );
        let result = run_secrets
            .resolve(
                reference,
                &crate::secrets::Purpose {
                    placeholder,
                    domain: None,
                    domains: &[],
                    layer,
                    run_id: None,
                },
            )
            .await;
        owner.stop().await;
        result
    }

    /// What it runs as.
    pub fn identity(&self) -> &Identity {
        &self.dispatch.identity
    }

    /// Serves `connection` until it ends, its tasks those of `owner`, its
    /// calls reaching the Runs of `runs`, the event stream `events` and
    /// what `context` gives them.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves its calls to `owner`, which stops them.
    pub async fn serve(
        &self,
        connection: Connection,
        owner: &TaskOwner,
        runs: Runs,
        events: Events,
        context: EngineContext,
    ) {
        let _ = rpc::serve(
            Arc::clone(&self.dispatch),
            connection,
            owner,
            runs,
            events,
            Access::Attached(None),
            context,
        )
        .await;
    }

    /// Runs as a listening Browser host (`browser-host --listen`, ADRs 0022
    /// and 0096): accepts connections on `listener` gated by `token`, accepts
    /// engines of either Product as Collie under `LowerMinor`, serves one
    /// authenticated engine connection, stops its Runs and tasks cleanly and
    /// returns so the caller can wipe its ephemeral profile directory.
    ///
    /// # Errors
    ///
    /// When the listener closes before an authenticated engine connects.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels nothing it started; run it to its end.
    pub async fn run_browser_host_listen(
        &self,
        mut listener: DaemonListener,
        token: String,
        dependencies: Dependencies,
        shutdown: CancellationToken,
    ) -> Result<(), TransportError> {
        let owner = TaskOwner::root(dependencies.blocking);
        let trace_mirror = crate::run_trace::TraceMirror::default();
        let (runs, events, context) = self
            .start_runs_with_trace_mirror(
                dependencies,
                &owner,
                None,
                None,
                Some(trace_mirror.clone()),
            )
            .await
            .into_core();
        let token: Arc<str> = Arc::from(token);
        let mut outcome = Ok(());
        loop {
            let connection = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok(connection) => connection,
                    Err(TransportError::Stream(_)) => continue,
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            };
            let connection_owner = owner.child_for(OwnerKind::Connection);
            let authenticated = tokio::select! {
                biased;
                () = shutdown.cancelled() => false,
                authenticated = rpc::serve(
                    Arc::clone(&self.dispatch),
                    connection,
                    &connection_owner,
                    runs.clone(),
                    events.clone(),
                    Access::BrowserHost(Arc::clone(&token), trace_mirror.clone()),
                    context.clone(),
                ) => authenticated,
            };
            connection_owner.stop().await;
            if authenticated {
                break;
            }
        }
        runs.stop_all().await;
        drop(runs);
        owner.stop().await;
        outcome
    }

    /// Runs as an outbound Browser host (`browser-host --connect`, ADRs 0056
    /// and 0096): sends a Browser host `hello` carrying `token` and this
    /// executable's Product version over `connection`, verifies protocol
    /// compatibility under `LowerMinor`, and serves the engine's Session
    /// operations until the connection ends or `shutdown` cancels.
    ///
    /// # Errors
    ///
    /// When the outbound `hello` cannot be sent, is refused, or speaks an
    /// incompatible protocol major.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels nothing it started; run it to its end.
    pub async fn run_browser_host_connect(
        &self,
        connection: Connection,
        token: String,
        dependencies: Dependencies,
        shutdown: CancellationToken,
    ) -> Result<(), String> {
        use goodfetch_protocol::connection::{HELLO, HelloParams, HelloResult, Surface};
        use goodfetch_protocol::jsonrpc::RequestId;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (mut reader, mut writer) = connection.split();
        let hello = HelloParams {
            token: Some(token),
            needs: None,
            ..HelloParams::new(
                Surface::BrowserHost,
                self.identity().product_version.clone(),
            )
        };
        let request = crate::wire::request_line(&RequestId::Number(0), HELLO, &hello)
            .expect("invariant: Browser host `hello` encodes as JSON");
        writer
            .write_all(&request)
            .await
            .map_err(|error| format!("sending Browser host `hello`: {error}"))?;
        writer
            .flush()
            .await
            .map_err(|error| format!("flushing Browser host `hello`: {error}"))?;
        let mut line = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            match reader.read(&mut byte).await {
                Ok(0) => {
                    return Err("the engine closed the connection before answering `hello`".into());
                }
                Ok(_) if byte[0] == b'\n' => break,
                Ok(_) => {
                    line.push(byte[0]);
                    if line.len() > crate::framing::MAX_MESSAGE_BYTES {
                        return Err("the engine's `hello` reply exceeded the line limit".into());
                    }
                }
                Err(error) => {
                    return Err(format!("reading engine's `hello` reply: {error}"));
                }
            }
        }
        let reply: serde_json::Value = serde_json::from_slice(&line)
            .map_err(|error| format!("engine's `hello` reply is not JSON: {error}"))?;
        if let Some(error) = reply.get("error") {
            return Err(format!("the engine refused Browser host `hello`: {error}"));
        }
        let result: HelloResult = reply
            .get("result")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .ok_or_else(|| "the engine's `hello` reply is unreadable".to_owned())?;
        if let Some((message, _)) = rpc::version_refusal(result.protocol_version, true) {
            return Err(message);
        }
        let connection = Connection::rejoin(reader, writer);
        let owner = TaskOwner::root(dependencies.blocking);
        let trace_mirror = crate::run_trace::TraceMirror::default();
        let (runs, events, context) = self
            .start_runs_with_trace_mirror(
                dependencies,
                &owner,
                None,
                None,
                Some(trace_mirror.clone()),
            )
            .await
            .into_core();
        let connection_owner = owner.child_for(OwnerKind::Connection);
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {}
            _ = rpc::serve(
                Arc::clone(&self.dispatch),
                connection,
                &connection_owner,
                runs.clone(),
                events,
                Access::BrowserHostOutbound(trace_mirror),
                context,
            ) => {}
        }
        connection_owner.stop().await;
        runs.stop_all().await;
        drop(runs);
        owner.stop().await;
        Ok(())
    }

    /// Runs as a Daemon on `dependencies`: serves every Connection
    /// `listener` gives it, each Client's Runs its own, until it stops as
    /// [`DaemonEnd`] says; then stops its live Runs and every task it
    /// started.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels nothing it started; run it to its end.
    pub fn run_daemon(
        &self,
        listener: DaemonListener,
        dependencies: Dependencies,
        options: DaemonOptions,
    ) -> impl std::future::Future<Output = DaemonEnd> + Send + use<'_> {
        self.run_daemon_with_ready(listener, dependencies, options, None)
    }

    /// Runs as a Daemon on `dependencies`, invoking `on_ready` once
    /// [`crate::group::resume`] has finished and before accepting Client
    /// Connections. If `on_ready` returns `Err`, the Daemon stops its started
    /// tasks and returns that error without serving.
    ///
    /// # Errors
    ///
    /// Any error returned by `on_ready`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels nothing it started; run it to its end.
    pub async fn run_daemon_announcing<E: Send>(
        &self,
        listener: DaemonListener,
        dependencies: Dependencies,
        options: DaemonOptions,
        on_ready: impl FnOnce() -> Result<(), E> + Send,
    ) -> Result<DaemonEnd, E> {
        let mut on_ready = Some(on_ready);
        let mut announce_error = None;
        let mut announce = || match on_ready
            .take()
            .expect("invariant: on_ready runs at most once")()
        {
            Ok(()) => true,
            Err(error) => {
                announce_error = Some(error);
                false
            }
        };
        let ended = self
            .run_daemon_with_ready(listener, dependencies, options, Some(&mut announce))
            .await;
        match announce_error {
            Some(error) => Err(error),
            None => Ok(ended),
        }
    }

    async fn run_daemon_with_ready(
        &self,
        listener: DaemonListener,
        dependencies: Dependencies,
        mut options: DaemonOptions,
        on_ready: Option<&mut (dyn FnMut() -> bool + Send)>,
    ) -> DaemonEnd {
        let owner = TaskOwner::root(dependencies.blocking);
        let StartedEngine {
            runs,
            events,
            context,
            local_dispatcher,
            daemon_dispatch,
        } = self
            .start_runs(
                dependencies,
                &owner,
                Some(RunOwner::Daemon(options.endpoint.clone())),
                options.install.take(),
            )
            .await;
        context.set_daemon_flags(options.accounts.is_some(), options.websocket.is_some());
        let live_view = daemon::start_live_view(
            Arc::clone(&self.dispatch.watched_sessions),
            &context,
            &owner,
            options.live_view.take(),
        );
        // A Daemon in a Daemon group serves its peer link again before
        // accepting calls, so its listener, Live view, and lead-confirmation
        // state are ready at once.
        crate::group::resume(
            crate::group::PeerHost {
                engine: context.clone(),
                runs: runs.clone(),
                live_view: Some(live_view.driver()),
                local_dispatcher,
            },
            self.identity().clone(),
        )
        .await;
        let ended = if let Some(on_ready) = on_ready
            && !on_ready()
        {
            drop((listener, options, events, live_view));
            DaemonEnd::Stopped
        } else {
            daemon::serve(
                daemon::Serving {
                    dispatch: Arc::clone(&self.dispatch),
                    runs: runs.clone(),
                    events,
                    engine: context.clone(),
                    metrics: self.metrics.clone(),
                    setup: self.exposed_setup.clone(),
                },
                live_view,
                daemon_dispatch.clone(),
                listener,
                options,
                &owner,
            )
            .await
        };
        daemon_dispatch.clear();
        context.clear_runtime_handles();
        drop(context);
        if matches!(
            ended,
            DaemonEnd::Drained | DaemonEnd::ListenerFailed | DaemonEnd::Panicked
        ) {
            // Its process exits now, within its drain grace: a Run whose
            // tasks did not stop in time stays as it is, resumable from its
            // run file, and nothing waits for them. One that panicked waits
            // for no task either, as one of them may hold what the panic
            // left half done (ADR 0148).
            drop(runs);
            owner.cancel();
        } else {
            runs.stop_all().await;
            drop(runs);
            owner.stop().await;
        }
        self.late_panic(&owner, ended)
    }

    /// `ended`, unless a part every Run shares panicked after the Daemon's
    /// loop stopped waiting for a panic, as it stopped: then
    /// [`DaemonEnd::Panicked`], which exits 1 like any other such panic
    /// (ADR 0148). A handover keeps its end, the next Daemon serving on.
    fn run_tables(&self) -> Vec<RunStateTables> {
        let mut tables = self.tables.clone();
        tables.push(crate::response_recording::TABLES);
        tables
    }

    fn late_panic(&self, owner: &TaskOwner, ended: DaemonEnd) -> DaemonEnd {
        match ended {
            DaemonEnd::Idle
            | DaemonEnd::Stopped
            | DaemonEnd::Drained
            | DaemonEnd::ListenerFailed
                if owner.has_panicked() =>
            {
                tracing::error!(
                    part = owner.panicked_part(),
                    "a part every Run shares panicked as the Daemon stopped"
                );
                self.metrics.panicked(PanicEnded::Engine);
                DaemonEnd::Panicked
            }
            ended => ended,
        }
    }

    /// The engine's Resource governor, a task of `owner` that reads
    /// `settings` on `clock` and reports each sample to `events`, when its
    /// starter gave it the machine to read; else one that never samples.
    fn governor(
        &self,
        settings: &Settings,
        clock: Clock,
        owner: &TaskOwner,
        events: &Events,
    ) -> Governor {
        let Some(system) = &self.system else {
            return Governor::unsampled();
        };
        let governor = Governor::start(
            system.clone(),
            settings.clone(),
            clock,
            owner,
            self.metrics.counted_work().clone(),
        );
        owner.spawn(report_samples(
            governor.system_info(),
            events.clone(),
            self.metrics.clone(),
            owner.token().clone(),
        ));
        governor
    }

    /// The engine's event stream, Runs registry and what its Runs and
    /// calls are given, tasks of `owner`; the Run index names `reached_at`
    /// as the owner of its live Runs, whose run state is in `install` in
    /// the per-install layout. On any engine but a Daemon, the calls the
    /// major's Daemon keeps go to the Daemon its reach reaches, if it has
    /// one.
    async fn start_runs(
        &self,
        dependencies: Dependencies,
        owner: &TaskOwner,
        reached_at: Option<RunOwner>,
        install: Option<InstallDatabase>,
    ) -> StartedEngine {
        self.start_runs_with_trace_mirror(dependencies, owner, reached_at, install, None)
            .await
    }

    async fn start_runs_with_trace_mirror(
        &self,
        mut dependencies: Dependencies,
        owner: &TaskOwner,
        reached_at: Option<RunOwner>,
        install: Option<InstallDatabase>,
        trace_mirror: Option<crate::run_trace::TraceMirror>,
    ) -> StartedEngine {
        self.dispatch
            .masks
            .bind_owner(owner.part("masks").state_owner());
        dependencies.run_state.work = self.metrics.counted_work().clone();
        dependencies.run_state.metrics = Some(self.metrics.clone());
        dependencies.politeness.work = self.metrics.counted_work().clone();
        let instance = EngineInstance::new(format!("{:016x}", dependencies.entropy.next_u64()));
        let events = Events::start(
            self.events,
            instance.clone(),
            owner,
            self.metrics.counted_work().clone(),
        );
        let sandbox_probe =
            SandboxProbe::of(sandbox_probe::this_host, dependencies.environment.clone());
        let settings = host_settings(
            SettingsFiles::of(&dependencies.home, &self.identity().product_version),
            self.identity().product,
            owner,
            dependencies.keychain.clone(),
            sandbox_probe.clone(),
            self.metrics.counted_work().clone(),
        );
        let governor = self.governor(&settings, dependencies.clock, owner, &events);
        let connections = Arc::new(owner.part("engine's store connections"));
        let stores = Stores::of(
            &dependencies.home,
            &self.identity().product_version,
            dependencies.run_state.vfs.clone(),
            (
                Arc::new(owner.part("engine's stores")),
                Arc::clone(&connections),
            ),
            (self.metrics.counted_work().clone(), &governor, &settings),
            &self.user_stores,
        );
        let needs_you =
            self.start_needs_you(&dependencies, &governor, &stores, &settings, &events, owner);
        let forwarder = Arc::new(ToOwner {
            home: dependencies.home.clone(),
            version: self.identity().product_version.clone(),
            clock: dependencies.clock,
            settings: settings.clone(),
        });
        let daemon = self.to_the_daemon(reached_at.as_ref(), &forwarder);
        let (context, secrets) = self.engine_context(
            &mut dependencies,
            settings,
            EngineContextParts {
                needs_you,
                sandbox_probe,
                stores,
                connections,
                daemon,
                events: events.clone(),
                governor: governor.clone(),
            },
            owner,
        );
        let runs = self.start_runs_registry(
            context.clone(),
            secrets,
            reached_at,
            forwarder,
            dependencies,
            install,
            instance,
            events.clone(),
            governor,
            owner,
            trace_mirror,
        );
        let (local_dispatcher, daemon_dispatch) =
            self.wire_group_handles(&context, &runs, &events, owner);
        context.bind_group_hosts().await;
        StartedEngine {
            runs,
            events,
            context,
            local_dispatcher,
            daemon_dispatch,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "constructs RunsSetup from the components assembled in start_runs"
    )]
    fn start_runs_registry(
        &self,
        context: EngineContext,
        secrets: Secrets,
        reached_at: Option<RunOwner>,
        forwarder: Arc<ToOwner>,
        dependencies: Dependencies,
        install: Option<InstallDatabase>,
        instance: EngineInstance,
        events: Events,
        governor: Governor,
        owner: &TaskOwner,
        trace_mirror: Option<crate::run_trace::TraceMirror>,
    ) -> Runs {
        let mut report_parts = self.report_parts.clone();
        report_parts.push(Arc::new(RecordingReportPart(context.recordings().clone())));
        let run_state = match &install {
            Some(install) => RunStateOptions {
                vfs: Some(install.vfs().to_owned()),
                ..dependencies.run_state
            },
            None => dependencies.run_state,
        };
        Runs::start_registry(
            RunsSetup {
                engine: context.clone(),
                secrets,
                product: self.identity().product,
                engine_identity: self.identity().clone(),
                reached_at,
                forwarder,
                version: self.identity().product_version.clone(),
                location: dependencies.run_state_location,
                run_state,
                install: install.map(Arc::new),
                tables: self.run_tables(),
                driving: self.driving.clone(),
                report_parts,
                explain_parts: self.explain_parts.clone(),
                progress_parts: self.progress_parts.clone(),
                limit_scope_readers: Arc::clone(&self.limit_scope_readers),
                clean_up: self.clean_up.clone(),
                send_window: self.send_window.clone(),
                gates: self.gates.clone(),
                politeness: dependencies.politeness,
                politeness_tables: self.politeness_tables.clone(),
                entropy: dependencies.entropy,
                instance,
                events,
                metrics: self.metrics.clone(),
                governor,
                controls: self.controls.clone(),
                run_end_observers: self.run_end_observers.clone(),
                sampled_folders: self.sampled_folders.clone(),
                masks: self.dispatch.masks.clone(),
                trace_mirror,
            },
            Box::pin(write_managed(
                context,
                self.identity().product_version.clone(),
            )),
            owner,
        )
    }

    fn wire_group_handles(
        &self,
        context: &EngineContext,
        runs: &Runs,
        events: &Events,
        owner: &TaskOwner,
    ) -> (Arc<dyn LocalDispatcher>, DaemonDispatchSlot) {
        let daemon_dispatch = DaemonDispatchSlot::owned(owner.state_owner());
        let local_dispatcher = rpc::local_dispatcher(
            Arc::clone(&self.dispatch),
            runs.clone(),
            events.clone(),
            context.clone(),
            daemon_dispatch.clone(),
        );
        context.set_local_dispatcher(Some(Arc::clone(&local_dispatcher)));
        let cleanup = context.clone();
        let cleanup_dispatch = daemon_dispatch.clone();
        let token = owner.token().clone();
        owner.spawn(async move {
            token.cancelled().await;
            cleanup_dispatch.clear();
            cleanup.clear_runtime_handles();
        });
        (local_dispatcher, daemon_dispatch)
    }

    fn start_needs_you(
        &self,
        dependencies: &Dependencies,
        governor: &Governor,
        stores: &Stores,
        settings: &Settings,
        events: &Events,
        owner: &TaskOwner,
    ) -> NeedsYou {
        NeedsYou::start(
            &self.needs_you_sources,
            SourceContext {
                clock: dependencies.clock,
                storage: governor.storage(),
                run_index: stores.run_index().clone(),
                ledger: stores.ledger().clone(),
                settings: settings.clone(),
                known_certificates: stores.known_certificates().clone(),
                owner: Arc::new(owner.part("Needs-you list")),
            },
            events.clone(),
            owner,
        )
    }

    /// What sends the calls the major's Daemon keeps to it, through the
    /// engine's reach and as `forwarder` calls: none on a Daemon, which
    /// `reached_at` names, nor on an engine without a reach.
    fn to_the_daemon(
        &self,
        reached_at: Option<&RunOwner>,
        forwarder: &Arc<ToOwner>,
    ) -> Option<Arc<dyn ToTheDaemon>> {
        let reach = match reached_at {
            Some(RunOwner::Daemon(_) | RunOwner::GroupMember(_)) => None,
            Some(RunOwner::Attached(_)) | None => self.daemon_reach.clone(),
        }?;
        Some(Arc::new(ThroughTheReach::new(reach, Arc::clone(forwarder))))
    }

    /// Starts the Audit log, listener refusals, and background store
    /// maintenance tasks (Audit pruning and Saved identity expiry sweep on
    /// their derived daily cadences; ADRs 0098 and 0140), wiring ordered
    /// shutdown drain so maintenance finishes before store connections close
    /// and Audit closes last.
    fn start_audit_and_refusals(
        &self,
        dependencies: &Dependencies,
        settings: &Settings,
        stores: &Stores,
        connections: Arc<TaskOwner>,
        owner: &TaskOwner,
    ) -> (Arc<AuditLog>, Refusals) {
        let audit_owner = Arc::new(owner.part("Audit log"));
        let maintenance = Arc::new(owner.part("store maintenance"));
        let refusals_owner = Arc::new(owner.part("listener refusals"));
        let audit = Arc::new(
            AuditLog::of(
                &dependencies.home,
                dependencies.run_state.vfs.clone(),
                Arc::clone(&audit_owner),
            )
            .counting_on(dependencies.run_state.work.clone())
            .retained_under(settings.clone())
            .sending_to(self.audit_events.clone()),
        );
        audit.start_pruning(dependencies.clock, &maintenance);
        stores.saved_identities().start_expiry_sweep(
            Arc::clone(&audit),
            settings.clone(),
            dependencies.clock,
            &maintenance,
        );
        let refusals = Refusals::new(
            (*audit).clone(),
            dependencies.clock,
            Arc::clone(&refusals_owner),
        )
        .limited_under(settings.clone());
        stop_parts_in_order(
            owner,
            [maintenance, refusals_owner, connections, audit_owner],
        );
        (audit, refusals)
    }

    /// What the engine's Runs and calls are given, under `settings` with
    /// `parts`, and the engine's Secret-provider driver, which records in the
    /// same Audit log: both over `dependencies`' home and clock, the driver
    /// over its environment map, its keychain and a fork of its entropy.
    /// Nothing here opens the keychain: it opens on the first reference that
    /// needs it.
    fn engine_context(
        &self,
        dependencies: &mut Dependencies,
        settings: Settings,
        parts: EngineContextParts,
        owner: &TaskOwner,
    ) -> (EngineContext, Secrets) {
        let EngineContextParts {
            needs_you,
            sandbox_probe,
            stores,
            connections,
            daemon,
            events,
            governor,
        } = parts;
        let (audit, refusals) =
            self.start_audit_and_refusals(dependencies, &settings, &stores, connections, owner);
        let context = EngineContext::new(
            dependencies.home.clone(),
            dependencies.clock,
            settings,
            (Arc::clone(&audit), refusals),
            stores,
            needs_you,
            sandbox_probe,
            Host {
                product: self.identity().product,
                person: os_user(&dependencies.environment),
                zone: HostZone::from_environment(&dependencies.environment),
                lang: host_lang(&dependencies.environment),
                browser_roots: BrowserRoots::from_environment(&dependencies.environment),
                display: has_display(&dependencies.environment),
                entropy: dependencies.entropy.stream(HANDLERS_STREAM),
                places: places(&dependencies.home, &dependencies.environment),
                daemon,
                control_stores: Arc::clone(&self.control_stores),
                events,
                metrics: self.metrics.clone(),
                governor,
                sigterm_is_removal: crate::group::classify_sigterm_drain(&dependencies.environment)
                    == crate::group::DrainMode::Removal,
                environment: dependencies.environment.clone(),
                peer_extensions: Arc::clone(&self.peer_extensions),
                group_membership_hooks: Arc::clone(&self.group_membership_hooks),
                local_run_coordinators: Arc::clone(&self.local_run_coordinators),
                notifier: self.notification_dispatcher.clone(),
                trace_page_capturer: self.trace_page_capturer.clone(),
                secrets: self.driver_slot.clone(),
                websub: Arc::clone(&self.websub),
                plugin_index_trust_root: self.plugin_index_trust_root.clone(),
                plugin_attestation_trust_root: self.plugin_attestation_trust_root.clone(),
                plugin_setup_target: self.plugin_setup_target.clone(),
                plugin_shim: self
                    .plugin_shim
                    .clone()
                    .with_environment(&dependencies.environment),
                masks: self.dispatch.masks.clone(),
            },
        );
        let secrets = Secrets::new(
            Carried {
                environment: std::mem::take(&mut dependencies.environment),
                keychain: dependencies.keychain.clone(),
                home: dependencies.home.clone(),
                entropy: dependencies.entropy.fork(),
            },
            audit,
            Arc::clone(context.owner()),
            dependencies.clock,
        )
        .masked_by(self.dispatch.masks.clone())
        .with_group_flag(context.in_group_flag());
        let secrets = self
            .secret_providers
            .iter()
            .fold(secrets, |secrets, (provider, factory)| {
                secrets.with_configured(*provider, Arc::clone(factory))
            });
        self.driver_slot.fill(&secrets);
        if let Some(peer) = &self.initial_group_peer {
            context.set_initial_group_peer(Arc::clone(peer));
        }
        (context, secrets)
    }

    async fn parent_gone(parent: Option<ParentWatch>) {
        match parent {
            Some(parent) => parent.gone().await,
            None => std::future::pending().await,
        }
    }

    /// Runs as an Attached engine in the per-install layout, which hands
    /// its Runs to the Daemon (`run_state.layout`, ADR 0002): relays the
    /// one Connection `network` gives it to `daemon`, the Daemon of its
    /// major reached with `token`, which it adds to the Client's `hello`,
    /// until either ends or, on the OS, its parent is gone.
    ///
    /// # Errors
    ///
    /// When `network` gives no Connection.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes both Connections.
    pub async fn relay_attached(
        mut network: Network,
        daemon: Connection,
        token: String,
    ) -> Result<(), TransportError> {
        let parent = matches!(network, Network::Os).then(ParentWatch::start);
        let client = network.attached_connection().await?;
        let gone = Self::parent_gone(parent);
        tokio::select! {
            () = relay(client, daemon, &token) => {}
            () = gone => tracing::warn!("the Attached engine's parent is gone: its Runs on the Daemon stop"),
        }
        Ok(())
    }

    /// Runs as an Attached engine on `dependencies`: serves the one
    /// Connection `network` gives it and, on the OS, its private endpoint,
    /// whose every Connection must say `hello` with its token (ADRs 0024
    /// and 0031); stops its live Runs once that one Connection ends or, on
    /// the OS, once its parent is gone, then stops every task it started
    /// and removes its private endpoint. A panic in a part every Run shares
    /// stops it too, with no drain: it stops its live Runs for the panic,
    /// unless the Run registry is what panicked, waiting for them at most
    /// its drain grace ([`Engine::with_drain_grace`]), each Run not stopped
    /// by then left resumable from its run file; then it cancels every task
    /// it started and fails with [`AttachedFailure::Panicked`] (ADR 0148).
    ///
    /// # Errors
    ///
    /// [`AttachedFailure::NoConnection`] when `network` gave it no
    /// Connection; [`AttachedFailure::Panicked`] when it stopped on such a
    /// panic.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels nothing it started; run it to its end.
    pub async fn run_attached(
        &self,
        network: Network,
        dependencies: Dependencies,
    ) -> Result<(), AttachedFailure> {
        Box::pin(self.attached(network, dependencies, None)).await
    }

    /// Runs as an Attached engine, as [`Engine::run_attached`] does, and
    /// serves `ops` beside its Connection while it runs: an ops listener
    /// (ADR 0050) whose `/metrics` gives the metrics of the meter this
    /// engine was made with ([`Engine::with_metrics`]), its Counted work
    /// among them, and whose probes answer from its Runs. It is the
    /// listener `ops.attached_address` asks for; without one, an Attached
    /// engine serves none.
    ///
    /// # Errors
    ///
    /// As [`Engine::run_attached`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels nothing it started; run it to its end.
    pub async fn run_attached_with_ops(
        &self,
        network: Network,
        dependencies: Dependencies,
        ops: OpsOptions,
    ) -> Result<(), AttachedFailure> {
        Box::pin(self.attached(network, dependencies, Some(ops))).await
    }

    async fn attached(
        &self,
        mut network: Network,
        dependencies: Dependencies,
        ops: Option<OpsOptions>,
    ) -> Result<(), AttachedFailure> {
        let on_the_os = matches!(network, Network::Os);
        let parent = on_the_os.then(ParentWatch::start);
        let connection = network.attached_connection().await?;
        let owner = TaskOwner::root(dependencies.blocking);
        let clock = dependencies.clock;
        let private = if on_the_os {
            private_endpoint(network, &owner).await
        } else {
            None
        };
        let (runs, events, context) = self
            .start_runs(
                dependencies,
                &owner,
                private
                    .as_ref()
                    .map(|(_, endpoint, _)| RunOwner::Attached(endpoint.clone())),
                None,
            )
            .await
            .into_core();
        let connection_owner = owner.child_for(OwnerKind::Connection);
        let reported = private.as_ref().map(|(_, endpoint, _)| endpoint.clone());
        let accepting = owner.part("private endpoint");
        serve_attached_ops(ops, &runs, &owner, &context);
        let stdio = rpc::serve(
            Arc::clone(&self.dispatch),
            connection,
            &connection_owner,
            runs.clone(),
            events.clone(),
            Access::Attached(reported),
            context.clone(),
        );
        let gone = Self::parent_gone(parent);
        let private_files = private.map(|(listener, _, files)| {
            serve_private_endpoint(
                &accepting,
                Arc::clone(&self.dispatch),
                listener,
                Arc::from(files.token()),
                runs.clone(),
                events,
                context.clone(),
            );
            files
        });
        let panicked = owner.panicked();
        let ended = tokio::select! {
            _ = stdio => EngineEvent::StdioEnded,
            () = gone => {
                tracing::warn!("the Attached engine's parent is gone: its Runs stop");
                EngineEvent::ParentGone
            }
            () = panicked => EngineEvent::panicked(runs.registry_panicked()),
        };
        // Each end stops it, as the engine's table says (ADR 0128).
        if let Err(refused) = transition::engine::engine(EngineState::Attached, ended) {
            let _ = refused.logged();
        }
        accepting.stop().await;
        context.clear_runtime_handles();
        drop(context);
        match ended {
            EngineEvent::PartPanicked | EngineEvent::RegistryPanicked => {
                // A panic in a part every Run shares stops the engine with
                // no drain, and its process exits 1 (ADR 0148). Its Runs
                // stop for the panic first, within the drain grace, unless
                // the registry that stops them is what panicked: then each
                // stays as it is, read as interrupted.
                let registry = matches!(ended, EngineEvent::RegistryPanicked);
                tracing::error!(
                    part = owner.panicked_part(),
                    registry,
                    "a part every Run shares panicked: the Attached engine stops"
                );
                self.metrics.panicked(PanicEnded::Engine);
                if !registry {
                    stop_runs_on_panic(&runs, clock.sleep(self.drain_grace)).await;
                }
                drop(runs);
                connection_owner.cancel();
                owner.cancel();
                drop(private_files);
                Err(AttachedFailure::Panicked)
            }
            _ => {
                runs.stop_all().await;
                drop(runs);
                connection_owner.stop().await;
                owner.stop().await;
                drop(private_files);
                if owner.has_panicked() {
                    // One panicked after the wait above stopped waiting, as
                    // the engine stopped: it fails all the same (ADR 0148).
                    tracing::error!(
                        part = owner.panicked_part(),
                        "a part every Run shares panicked as the Attached engine stopped"
                    );
                    self.metrics.panicked(PanicEnded::Engine);
                    return Err(AttachedFailure::Panicked);
                }
                Ok(())
            }
        }
    }
}

/// Why an Attached engine failed ([`Engine::run_attached`]).
#[derive(Debug, thiserror::Error)]
pub enum AttachedFailure {
    /// It got no Connection.
    #[error("it got no Connection: {0}")]
    NoConnection(#[from] TransportError),
    /// A part every Run shares panicked, so it stopped (ADR 0148).
    #[error("it stopped on a panic in a part every Run shares")]
    Panicked,
}

/// Stops `parts` sequentially once `owner` begins stopping, waiting for each
/// part's tasks and actors to finish before closing the next part's actors:
/// maintenance tasks drain before store connections close, and store
/// connections and listener refusals drain before the Audit log's writer
/// closes last (ADR 0060).
pub(crate) fn stop_parts_in_order<const N: usize>(owner: &TaskOwner, parts: [Arc<TaskOwner>; N]) {
    let stopping = owner.token().clone();
    owner.spawn(async move {
        stopping.cancelled().await;
        for part in parts {
            part.stop().await;
        }
    });
}

/// Writes the managed Operator policy's Limits into the Usage ledger, from
/// the engine's snapshot of the machine's settings, read as the engine
/// starts (ADR 0140), so no Run counts a read of its own for them.
async fn write_managed(context: EngineContext, version: ProductVersion) {
    sync_group_redirect_config(&context).await;
    let snapshot = context.settings().snapshot().await;
    let machine = match snapshot.layers() {
        Ok(machine) => machine,
        Err(error) => {
            tracing::warn!(%error, "the machine's settings files could not be read, so no managed Limit was written");
            return;
        }
    };
    let limits: Vec<goodfetch_protocol::usage::Limit> = machine
        .operator_policy
        .managed
        .iter()
        .flat_map(|managed| managed.install_limits.iter())
        .map(goodfetch_protocol::usage::ManagedLimit::limit)
        .collect();
    let ledger = context.ledger().clone();
    let major = version.line().to_string();
    let now = context.now();
    let written = context
        .owner()
        .blocking(move || ledger.write_managed(&major, &limits, now))
        .await;
    if let Err(error) = written {
        tracing::warn!(%error, "the Usage ledger could not be opened to write the managed Operator policy's Limits");
    }
}

/// If this engine is an Attached or embedded engine starting on a Group
/// member's machine (where the per-user Usage ledger carries a *group
/// redirect* row for that Group member), fetches the Group member's cached
/// Operator policy, user configuration and Politeness configuration through
/// its local redirect endpoint (ADR 0055).
async fn sync_group_redirect_config(context: &EngineContext) {
    let ledger = context.ledger().clone();
    if ledger.direct_authority().is_some() || ledger.own_redirect_member().is_some() {
        return;
    }
    let found = context
        .owner()
        .blocking(move || ledger.external_group_redirect())
        .await;
    let Ok(Some(row)) = found else {
        return;
    };
    context.set_group_member(Some(row.member_name.clone()));
    let timeout = context.waits().await.peer_redirect_timeout;
    let client = crate::ledger::RedirectClient::new(row).with_timeout(timeout);
    let fetched = context
        .owner()
        .blocking(move || client.fetch_config())
        .await;
    let Ok(config) = fetched else {
        return;
    };
    for (layer, content) in [
        (
            goodfetch_protocol::settings::SettingsLayer::OperatorPolicy,
            config.operator_policy,
        ),
        (
            goodfetch_protocol::settings::SettingsLayer::UserConfiguration,
            config.user_configuration,
        ),
    ] {
        if let Some(text) = content {
            let existing = context
                .settings()
                .read_file_text(layer)
                .await
                .ok()
                .flatten();
            if existing.as_deref() != Some(text.as_str()) {
                let _ = context
                    .settings()
                    .write_cached_file(layer, Some(text))
                    .await;
            }
        }
    }
}

/// The engine's settings, whose host defaults are those of `probe`,
/// Chromium's sandbox's, and `keychain`'s, their reads counted on `work`.
/// The probe starts now, at startup (ADR 0049); every opening of a Run's
/// settings waits for its answer, which each browser launch reads. The
/// keychain's are only asked for where they are needed, such as where a
/// Run first makes its data key, so that an opening opens no OS keychain
/// (issue 2204).
fn host_settings(
    files: SettingsFiles,
    product: goodfetch_protocol::catalog::Product,
    owner: &TaskOwner,
    keychain: Keychain,
    probe: SandboxProbe,
    work: CountedWork,
) -> Settings {
    let probing = Arc::new(owner.part("sandbox probe"));
    {
        let (probing, probe) = (Arc::clone(&probing), probe.clone());
        owner.spawn(async move {
            probing
                .blocking(move || {
                    probe.probed();
                })
                .await;
        });
    }
    let asking = keychain.clone();
    let search = HostSearch::opening(move || {
        let (probing, probe) = (Arc::clone(&probing), probe.clone());
        Box::pin(async move {
            let probed = probing.blocking(move || probe.probed().clone()).await;
            sandbox_probe::host_defaults(HostDefaults::default(), &probed)
        })
    })
    .asking(
        move || {
            let keychain = asking.clone();
            Box::pin(async move { secrets::host_defaults(&keychain).await })
        },
        move || secrets::known_host_defaults(&keychain),
    );
    Settings::with_host(files, product, owner.part("settings"), work, search)
}

/// Sends each of the Resource governor's samples as `engine.system_info`
/// to the subscriptions that take it, and records it in the runtime's
/// metrics, until `token` is cancelled.
async fn report_samples(
    mut samples: watch::Receiver<Option<SystemInfo>>,
    events: Events,
    metrics: Metrics,
    token: CancellationToken,
) {
    loop {
        tokio::select! {
            () = token.cancelled() => return,
            changed = samples.changed() => if changed.is_err() {
                return;
            },
        }
        let sample = samples.borrow_and_update().clone();
        if let Some(sample) = sample {
            metrics.governor(&sample);
            events.publish(&SYSTEM_INFO, None, &sample).await;
        }
    }
}

/// Opens an Attached engine's private endpoint on `network`: its listener,
/// what the Client is told of it, and its files. `None`, logged, when the
/// OS refuses it; the engine then serves its stdio alone.
async fn private_endpoint(
    network: Network,
    owner: &TaskOwner,
) -> Option<(DaemonListener, PrivateEndpoint, PrivateFiles)> {
    let files = match owner.blocking(PrivateFiles::create).await {
        Ok(files) => files,
        Err(error) => {
            tracing::warn!(%error, "the private endpoint's files cannot be made: no worker or Daemon reaches this engine");
            return None;
        }
    };
    let socket = files.socket();
    match owner.blocking(move || network.listen(&socket)).await {
        Ok((listener, address)) => {
            let endpoint = PrivateEndpoint {
                address,
                token_file: files.token_file(),
            };
            Some((listener, endpoint, files))
        }
        Err(error) => {
            tracing::warn!(%error, "the private endpoint cannot listen: no worker or Daemon reaches this engine");
            None
        }
    }
}

/// Stops an Attached engine's live Runs for a panic in a part every Run
/// shares, waiting for them until `grace`, its drain grace, ends; then logs
/// how many it left, or that the Runs' registry never answered, each such
/// Run resumable from its run file (ADR 0148).
async fn stop_runs_on_panic(runs: &Runs, grace: impl Future<Output = ()>) {
    match runs.stop_all_on_panic(grace).await {
        PanicStop::Ended => {}
        PanicStop::NotEnded(live_runs) => tracing::warn!(
            live_runs,
            "the drain grace passed: each run not yet stopped stays resumable from its run file"
        ),
        PanicStop::Unanswered => tracing::warn!(
            "the drain grace passed before the Runs' registry answered: each live run stays resumable from its run file"
        ),
    }
}

/// Serves `ops`, if any, under `owner` while an Attached engine runs (ADR
/// 0050): its probes answer from `runs` alone, since an Attached engine
/// launches each Run's browser as the Run asks, and `/metrics` from
/// `context`'s meter.
fn serve_attached_ops(
    ops: Option<OpsOptions>,
    runs: &Runs,
    owner: &TaskOwner,
    context: &EngineContext,
) {
    let Some(ops) = ops else {
        return;
    };
    let health = Health::new(
        runs.clone(),
        None,
        Arc::new(owner.part("ops checks")),
        context.clone(),
    );
    owner.spawn(ops::serve(
        ops,
        health,
        owner.part("ops endpoint"),
        context.clone(),
    ));
}

/// Serves every Connection of an Attached engine's private endpoint on
/// `listener`, each opening with a `hello` that carries `token`, until the
/// listener fails or `accepting` stops. `accepting` runs the accept loop
/// alone: each Connection and its calls belong to an owner under it, so
/// `accepting`'s stop waits for no call, even one that cannot be cancelled,
/// and an engine stopping on a panic goes on to its Runs' stop at once (ADR
/// 0148).
fn serve_private_endpoint(
    accepting: &TaskOwner,
    dispatch: Arc<Dispatch>,
    listener: DaemonListener,
    token: Arc<str>,
    runs: Runs,
    events: Events,
    context: EngineContext,
) {
    accepting.spawn(accept_private_connections(
        dispatch,
        listener,
        token,
        accepting.child(),
        runs,
        events,
        context,
    ));
}

/// The private endpoint's accept loop: serves every Connection on
/// `listener`, its tasks children of `owner`, until the listener fails or
/// `owner` is cancelled, never waiting for those tasks.
async fn accept_private_connections(
    dispatch: Arc<Dispatch>,
    listener: DaemonListener,
    token: Arc<str>,
    owner: TaskOwner,
    runs: Runs,
    events: Events,
    context: EngineContext,
) {
    let mut accepts =
        daemon::Accepts::new(listener, context.clock()).with_settings(context.settings().clone());
    loop {
        let connection = tokio::select! {
            () = owner.token().cancelled() => return,
            accepted = accepts.next() => match accepted {
                Ok(connection) => connection,
                Err(daemon::NoMoreConnections::DialersGone) => return,
                Err(daemon::NoMoreConnections::ListenerClosed(error)) => {
                    tracing::warn!(%error, "the private endpoint stopped accepting");
                    return;
                }
            },
        };
        let (dispatch, token, runs, events, context) = (
            Arc::clone(&dispatch),
            Arc::clone(&token),
            runs.clone(),
            events.clone(),
            context.clone(),
        );
        let its_owner = owner.child_for(OwnerKind::Connection);
        owner.spawn(async move {
            tokio::select! {
                () = its_owner.token().cancelled() => {}
                _ = rpc::serve(dispatch, connection, &its_owner, runs, events, Access::PrivateEndpoint(token), context) => {}
            }
            its_owner.stop().await;
        });
    }
}

/// Subsystems wired into [`EngineContext`] alongside its settings and owner.
/// Runtime handles returned by [`Engine::start_runs`] so Daemon startup can
/// construct `LiveView` before `group::resume` and pass concrete typed handles
/// into `group` and `daemon`.
struct StartedEngine {
    runs: Runs,
    events: Events,
    context: EngineContext,
    local_dispatcher: Arc<dyn LocalDispatcher>,
    daemon_dispatch: DaemonDispatchSlot,
}

impl StartedEngine {
    /// Drops the Daemon-only handles (`local_dispatcher`, `daemon_dispatch`)
    /// immediately so non-Daemon callers never keep an extra `Runs` clone
    /// alive across `owner.stop().await`.
    fn into_core(self) -> (Runs, Events, EngineContext) {
        (self.runs, self.events, self.context)
    }
}

struct EngineContextParts {
    needs_you: NeedsYou,
    sandbox_probe: SandboxProbe,
    stores: Stores,
    connections: Arc<TaskOwner>,
    daemon: Option<Arc<dyn ToTheDaemon>>,
    events: Events,
    governor: Governor,
}

/// Adds the Run's Response recording summary to its report when it ends
/// (ADR 0105).
struct RecordingReportPart(Recordings);

impl ReportPart for RecordingReportPart {
    fn fill(
        &self,
        connection: &rusqlite::Connection,
        report: &mut goodfetch_protocol::run::RunReport,
    ) -> rusqlite::Result<()> {
        self.0.apply_to_report(connection, report)
    }
}

#[cfg(test)]
mod tests;
