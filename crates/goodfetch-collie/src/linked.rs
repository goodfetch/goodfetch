//! The linked engine (ADRs 0078, 0081 and 0087): the engine a Product's
//! Rust SDK composes, which each connection starts in the program's own
//! process and reaches over area 3's in-memory network. It serves its one
//! Connection as an Attached engine does, and stops at the end of its
//! input, which closing the Connection gives it. A connection reaches a
//! Daemon in its place when [`EngineChoice`] says so.
//!
//! [`ProductConnection`] is the one way both Products' SDKs open a
//! connection: [`Collie`](crate::Collie) with [`Composed::COLLIE`], and
//! Foxhound's crate with its own composition, which starts from Collie's
//! (ADR 0087). It names no Product's entries, so Foxhound's stay out of
//! this crate's API (ADR 0095).
//!
//! Size: one concern, opening and closing a Product's connection to its
//! linked engine or a Daemon from `ConnectOptions` through `Opening` and
//! `LinkedEngine`, kept together so the option-checking, runtime sizing,
//! handover fallback and shutdown share one private state.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use goodfetch_collie_client::logging::{CLIENT, engine_log_level};
use goodfetch_collie_client::settings::Settings;
use goodfetch_collie_client::transport::{Dial, Endpoint, Link, Network};
use goodfetch_collie_client::{
    ClientConnection, ConnectTimeout, ConnectionRuntime, Error, Limits, ListenerQueue,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::governor::System;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::installed::{InstalledList, fingerprint};
use goodfetch_engine::plugin_shim::{PluginShim, default_pin};
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::settings::{
    SettingsError, SettingsFiles, check_environment, deployment_variable, taken_value,
};
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, InMemoryDialer};
use goodfetch_engine::{AttachedFailure, Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_protocol::catalog::{Product, SettingScope};
use goodfetch_protocol::connection::{
    EngineExitedDetails, HelloParams, HelloResult, ProductVersion, Surface,
};
use goodfetch_protocol::executables::{ExecutableKind, InstalledExecutable};
use goodfetch_protocol::settings::{
    BROWSERS_PATH_VARIABLE, DEPLOYMENT_PREFIX, DEPLOYMENT_VARIABLES, HOME_VARIABLE,
    SettingInvalidDetails, SettingUnknownDetails, TIMEOUT_CLOSE,
};
use goodfetch_protocol::usage::{self, LimitUsage, USAGE_SET, UsageSetParams};
use tokio::runtime::{Handle, Runtime};
use tokio_util::task::TaskTracker;

use self::project::{Project, ProjectChoice};
use crate::engine_choice::{
    self, DaemonReach, EngineChoice, EngineFallback, EngineInfo, EngineKind, Reach,
};
use crate::runtime::{self, Threads};
use crate::trace_context;

/// The linked engine opens its own keychain, never one shared by clones
/// of the connection options. Testing kits keep their keys in their home.
#[derive(Clone, Copy, Debug, Default)]
enum LinkedKeychain {
    #[default]
    Os,
    #[cfg(feature = "test-util")]
    Absent,
}

/// What a connection opens with, in either Product's SDK. Its `Debug`
/// output names the environment's variables without their values, which
/// may hold a token such as `GOODFETCH_TOKEN`'s (ADR 0067).
#[derive(Clone, Default)]
pub struct ConnectOptions {
    environment: Option<BTreeMap<OsString, OsString>>,
    linked_keychain: LinkedKeychain,
    limits: Limits,
    timeout: ConnectTimeout,
    max_listener_queue: Option<usize>,
    engine: EngineChoice,
    settings: Settings,
    project: ProjectChoice,
    handlers: BTreeMap<String, BTreeSet<String>>,
    duplicate_handlers: Vec<(String, String)>,
    resolve_secret: bool,
}

impl fmt::Debug for ConnectOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectOptions")
            .field(
                "environment",
                &self.environment.as_ref().map(BTreeMap::keys),
            )
            .field("limits", &self.limits)
            .field("timeout", &self.timeout)
            .field("max_listener_queue", &self.max_listener_queue)
            .field("engine", &self.engine)
            .field("linked_keychain", &self.linked_keychain)
            .field("settings", &self.settings)
            .field("project", &self.project)
            .field("handlers", &self.handlers)
            .field("duplicate_handlers", &self.duplicate_handlers)
            .field("resolve_secret", &self.resolve_secret)
            .finish()
    }
}

impl ConnectOptions {
    /// A testing kit runs in the caller's process. Clearing the engine's
    /// environment cannot hide the process's OS keychain.
    #[cfg(feature = "test-util")]
    pub(crate) fn isolated() -> Self {
        Self {
            engine: EngineChoice::Linked,
            linked_keychain: LinkedKeychain::Absent,
            ..Self::default()
        }
    }

    /// The engine the connection reaches, in place of
    /// [`EngineChoice::Auto`], whatever `GOODFETCH_URL` says.
    #[must_use]
    pub fn engine(mut self, engine: EngineChoice) -> Self {
        self.engine = engine;
        self
    }

    /// The environment variables the connection and its linked engine
    /// read, such as `GOODFETCH_HOME` and `GOODFETCH_URL`, in place of the
    /// process's own. A `GOODFETCH_` variable off the closed list of
    /// deployment variables fails the connect with `setting_unknown`, naming
    /// the closest, and an empty one, one that is no Unicode or one the
    /// engine cannot parse, such as a `GOODFETCH_CHANNEL` naming no
    /// channel, with `setting_invalid`, before any engine is reached (ADR
    /// 0083).
    #[must_use]
    pub fn environment(mut self, environment: BTreeMap<OsString, OsString>) -> Self {
        self.environment = Some(environment);
        self
    }

    /// The connection's own `limits` (ADR 0080), in place of any given
    /// before: each only lowers what covers the connection's work. The
    /// connection sets each with `usage.set` once `hello` is answered, and
    /// one the engine refuses closes it and fails the connect.
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// The connection's own settings (ADR 0083), in place of any given
    /// before: they travel in `hello`, over configuration and the Operator
    /// policy, and every Run the connection starts inherits what its own
    /// settings leave out. A key the engine refuses, such as one a lower
    /// layer locked, fails the connect with the engine's error.
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Fails the connect if the engine has not answered `hello` within
    /// `timeout`, with `deadline_exceeded` naming `timeout.connect` at the
    /// run layer, given as an argument (ADR 0083); left out, the connect
    /// waits `timeout.connect`'s 30 s. A zero `timeout` is refused with
    /// `setting_invalid` before the engine starts.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = ConnectTimeout::after(timeout);
        self
    }

    /// Waits for the engine to answer `hello` as long as it takes.
    #[must_use]
    pub fn no_timeout(mut self) -> Self {
        self.timeout = ConnectTimeout::off();
        self
    }

    /// Reads the project file `path` (ADR 0083), a relative one from the
    /// working directory, in place of the `goodfetch.toml` found in the
    /// working directory or the nearest folder above it. A file that is not
    /// there, where `config explain --project` would only report it
    /// missing, or that does not read as a project file, fails the connect
    /// with `setting_invalid` before any engine is reached, and one of a
    /// format version this Goodfetch cannot read with
    /// `format_version_unsupported`.
    #[must_use]
    pub fn project(mut self, path: impl Into<PathBuf>) -> Self {
        self.project = ProjectChoice::Named(path.into());
        self
    }

    /// Reads no project file: the connection's Runs and its
    /// `explain_settings()` have no layer 3.
    #[must_use]
    pub fn no_project(mut self) -> Self {
        self.project = ProjectChoice::Skipped;
        self
    }

    /// How many unread events each stream of a Session's events holds
    /// (ADR 0081), in place of 1,024: a stream left unread past it loses
    /// only its own events, hands those it held, then ends with
    /// `listener_events_lost`, while the other streams go on. A bound below
    /// 16 can end even a stream read at once, as events arrive up to 16 at
    /// a time. 0 is refused with `setting_invalid` before the engine
    /// starts.
    #[must_use]
    pub fn max_listener_queue(mut self, bound: usize) -> Self {
        self.max_listener_queue = Some(bound);
        self
    }

    pub(crate) fn register_handler(&mut self, kind: impl Into<String>, name: String) {
        let kind = kind.into();
        if !self
            .handlers
            .entry(kind.clone())
            .or_default()
            .insert(name.clone())
        {
            self.duplicate_handlers.push((kind, name));
        }
    }

    /// Registers a Plugin-kind SDK handler and tracks duplicate registrations
    /// for validation at connect time (used by Foxhound's `ConnectOptions`,
    /// ADRs 0095 and 0104).
    #[doc(hidden)]
    pub fn register_plugin_handler(&mut self, kind: impl Into<String>, name: String) {
        self.register_handler(kind, name);
    }

    /// Declares a Plugin-kind SDK handler named `name` under `kind` on this
    /// connection (ADR 0104): sent in `hello.handlers` so Runs started by this
    /// connection route calls for `(kind, name)` back to this Client.
    ///
    /// ```
    /// use goodfetch_collie::ConnectOptions;
    ///
    /// let options = ConnectOptions::default().with_handler("extract", "custom");
    /// assert!(format!("{options:?}").contains("custom"));
    /// ```
    #[must_use]
    pub fn with_handler(mut self, kind: impl Into<String>, name: impl Into<String>) -> Self {
        self.register_handler(kind, name.into());
        self
    }

    /// Declares that this program answers `caller:<name>` Secret references
    /// through [`crate::Collie::secret_requests`] (ADRs 0092 and 0104).
    /// Calling `secret_requests()` without declaring this fails with
    /// `setting_invalid`.
    #[must_use]
    pub fn resolve_secret(mut self) -> Self {
        self.resolve_secret = true;
        self
    }

    /// The environment the connection reads, the one set or the
    /// process's, the connection's Limits, its `timeout` and its listener
    /// queue, once checked, the project file it read, with the `timeout`
    /// that file sets taken, its engine, and its settings as `hello`
    /// carries them, once checked.
    #[expect(
        clippy::disallowed_methods,
        reason = "the SDK's connect(), given no environment map, reads the process environment once, the one reader besides main (ADR 0083)"
    )]
    fn into_parts(self) -> Result<Parts, Error> {
        if let Some((kind, name)) = self.duplicate_handlers.first() {
            let key = goodfetch_protocol::entries::MODULES
                .iter()
                .flat_map(|entries| entries.plugin_kinds)
                .find(|plugin_kind| plugin_kind.name == kind.as_str())
                .and_then(|plugin_kind| plugin_kind.chosen_by)
                .map_or_else(
                    || format!("handlers.{kind}"),
                    |setting| setting.name.to_owned(),
                );
            return Err(Error::setting_invalid(
                format!("SDK handler `{name}` of kind `{kind}` was registered more than once"),
                &SettingInvalidDetails {
                    key: key.clone(),
                    layer: None,
                    reason: format!("duplicate `{kind}` handler `{name}`"),
                    limit: None,
                    fix: Some(format!(
                        "Register each `{kind}` handler name once on `ConnectOptions` (for `{key}`)."
                    )),
                },
            ));
        }
        self.timeout.check()?;
        let listener_queue = self
            .max_listener_queue
            .map_or(Ok(ListenerQueue::DEFAULT), ListenerQueue::new)?;
        let settings = self.settings.within(SettingScope::Connection)?;
        let (environment, environment_source) = match self.environment {
            Some(environment) => (environment, EnvironmentSource::Explicit),
            None => (std::env::vars_os().collect(), EnvironmentSource::Inherited),
        };
        check_environment(&environment).map_err(environment_refused)?;
        let project = self.project.read()?;
        let timeout =
            crate::discovery::resolve_connect_timeout_with_project(self.timeout, project.as_ref())?;
        Ok(Parts {
            environment,
            environment_source,
            linked_keychain: self.linked_keychain,
            asked: Asked {
                limits: self.limits,
                timeout,
                listener_queue,
                project,
                resolve_secret: self.resolve_secret,
            },
            engine: self.engine,
            settings,
            handlers: self.handlers,
        })
    }
}

goodfetch_collie_client::impl_connect_options_plugin_builders!(ConnectOptions);

/// The connect's error for a deployment variable `check_environment`
/// refused, as the TypeScript and Python SDKs raise it.
fn environment_refused(error: SettingsError) -> Error {
    let message = error.to_string();
    match error {
        SettingsError::Unknown { key, closest, .. } => {
            let fix = match &closest {
                Some(closest) => format!("Rename {key} to {closest}, or unset it."),
                None => format!(
                    "Unset {key}: the {DEPLOYMENT_PREFIX} prefix is reserved for the deployment variables, {}.",
                    DEPLOYMENT_VARIABLES.join(", ")
                ),
            };
            Error::setting_unknown(
                message,
                &SettingUnknownDetails {
                    key,
                    layer: None,
                    closest,
                },
                fix,
            )
        }
        SettingsError::Invalid { key, reason, .. } => Error::setting_invalid(
            message,
            &SettingInvalidDetails {
                fix: Some(format!("Set {key} to {}, or unset it.", taken_value(&key))),
                key,
                layer: None,
                reason,
                limit: None,
            },
        ),
        other => unreachable!("invariant: check_environment refuses no variable with {other:?}"),
    }
}

/// Whether an environment map was read from the running process or passed
/// explicitly by the caller (ADRs 0059 and 0083).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnvironmentSource {
    /// Inherited from the current process (`std::env::vars_os`).
    Inherited,
    /// Supplied explicitly by the caller; never consults host OS fallbacks.
    Explicit,
}

/// What a connection opens with, once checked.
struct Parts {
    environment: BTreeMap<OsString, OsString>,
    environment_source: EnvironmentSource,
    linked_keychain: LinkedKeychain,
    asked: Asked,
    engine: EngineChoice,
    /// The connection's own settings, nested by key.
    settings: serde_json::Map<String, serde_json::Value>,
    /// The SDK handler names declared on `hello`, by Plugin kind (ADR 0104).
    handlers: BTreeMap<String, BTreeSet<String>>,
}

/// What the program asked of a connection, whatever engine it reaches: its
/// Limits, how long it waits for `hello`'s answer, how many unread events
/// each stream of a Session's events holds, and the project file it read.
#[derive(Debug, Default)]
pub(crate) struct Asked {
    pub(crate) limits: Limits,
    pub(crate) timeout: ConnectTimeout,
    pub(crate) listener_queue: ListenerQueue,
    pub(crate) project: Option<Project>,
    pub(crate) resolve_secret: bool,
}

/// The engine a connection links: its Product and that Product's
/// composition (ADR 0087).
#[derive(Clone, Copy, Debug)]
pub struct Composed {
    /// The Product the engine is.
    pub product: Product,
    /// What its engine is composed of.
    pub composition: fn() -> Composition,
}

impl Composed {
    /// Collie's engine, of [`crate::composition`].
    pub const COLLIE: Self = Self {
        product: Product::Collie,
        composition: crate::composition,
    };
}

/// A connection to the engine [`ConnectOptions::engine`] chooses: a
/// linked engine of its own, or a Daemon. A Product's connection wraps it.
/// Cloning it is cheap and every clone is the same connection.
///
/// ```
/// use goodfetch_collie::ConnectOptions;
/// use goodfetch_collie::linked::{Composed, ProductConnection};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let home = tempfile::tempdir()?;
/// # let options = ConnectOptions::default()
/// #     .environment([("GOODFETCH_HOME".into(), home.path().into())].into());
/// let linked = ProductConnection::connect_blocking(Composed::COLLIE, options)?;
/// # goodfetch_runtime::current_thread().enable_all().build()?.block_on(async {
/// let report = linked.connection().start().await?.finish().await?;
/// println!("{} ended {:?}", report.run_id, report.lifecycle);
/// linked.close().await?;
/// # Ok::<(), goodfetch_collie::Error>(())
/// # })?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct ProductConnection {
    connection: ClientConnection,
    /// The linked engine it started; `None` for a Daemon.
    engine: Option<Arc<LinkedEngine>>,
    handle: Handle,
    info: Arc<EngineInfo>,
}

impl ProductConnection {
    /// Opens a connection to the engine `options` chooses, whose `hello`
    /// needs `engine`'s Product: a linked `engine` of its own, or a Daemon
    /// ([`EngineChoice`]). The connection runs on a runtime it owns, so it
    /// works from any executor, and reads `options`' environment, or the
    /// process's, for its Goodfetch home, a remote Daemon and the
    /// machine's settings. It logs the engine it reached at info, and sets
    /// `options`' Limits on the connection before it returns.
    ///
    /// When this machine's Daemon refuses `hello` by Product or protocol
    /// version (ADR 0098), the connection waits for the pick it hands over
    /// to, if it does, within the same `timeout.connect`; otherwise, at
    /// [`EngineChoice::Auto`], it links its own engine in the Daemon's
    /// place, which [`EngineInfo::fallback`] says why, and warns once on
    /// `goodfetch::client`. A program linking the engine records itself in
    /// the home's list of installed executables.
    ///
    /// # Errors
    ///
    /// `engine_exited` when the linked engine cannot start, with no
    /// Goodfetch home among others, `setting_invalid` for a zero `timeout`
    /// ([`ConnectOptions::timeout`]), a zero
    /// [`ConnectOptions::max_listener_queue`] or a remote Daemon's URL that names no
    /// loopback `ws://` address, or `GOODFETCH_URL` without
    /// `GOODFETCH_TOKEN`, `setting_invalid` at `project_configuration`
    /// for a project file that cannot be read or found
    /// ([`ConnectOptions::project`]) or whose `timeout.connect` is no whole
    /// number of 1 ms or more, `format_version_unsupported` for one of a
    /// format version this Goodfetch cannot read, `daemon_unreachable` when the Daemon chosen
    /// cannot be reached, `deadline_exceeded` naming
    /// `timeout.connect` when `hello` is not answered within it, or no
    /// pick serves within it after a handover, what `hello` fails with,
    /// such as a remote Daemon's refusal, unchanged, or at
    /// [`EngineChoice::Daemon`] this machine's Daemon's, whose `fix` names
    /// the install of this Product's executable first, then its `daemon
    /// restart`, and what `usage.set` fails with for a Limit the engine
    /// refuses, such as
    /// `not_in_product` for a Usage kind its Product does not count; the
    /// connection is closed then.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes stops the linked engine it
    /// started, or leaves the Daemon.
    pub async fn connect(engine: Composed, options: ConnectOptions) -> Result<Self, Error> {
        Self::connect_needing(engine, engine.product, options).await
    }

    /// Opens a connection as [`ProductConnection::connect`] does, whose
    /// `hello` needs `needs`: it fails with `not_in_product` when `engine`
    /// does not contain `needs`.
    async fn connect_needing(
        engine: Composed,
        needs: Product,
        options: ConnectOptions,
    ) -> Result<Self, Error> {
        Self::open_planned(Opening::of_async(engine, needs, options).await?).await
    }

    /// Opens a connection as [`ProductConnection::connect`] does, blocking
    /// the calling thread until it is open. It never enters a runtime, so
    /// it works inside one too.
    ///
    /// # Errors
    ///
    /// As [`ProductConnection::connect`].
    pub fn connect_blocking(engine: Composed, options: ConnectOptions) -> Result<Self, Error> {
        let opening = Opening::of(engine, engine.product, options)?;
        let handle = opening.handle.clone();
        wait(&handle, Self::open_planned(opening))
    }

    /// The client crate's connection, which each Product's connection
    /// drives.
    pub fn connection(&self) -> &ClientConnection {
        &self.connection
    }

    /// The engine the connection reached, fixed when it opened. It never
    /// holds a Daemon's token.
    pub fn engine(&self) -> &EngineInfo {
        &self.info
    }

    /// Closes the connection for every clone: first every Run it started
    /// that still runs, then the linked engine, which checkpoints and
    /// stops; returns once it has stopped, or once `timeout.close` has run
    /// out. A Daemon is left running. Any later call fails with `closed`. Closing again
    /// does nothing.
    ///
    /// # Errors
    ///
    /// What closing a Run fails with, `engine_exited` when the linked
    /// engine failed, and `deadline_exceeded` when `timeout.close` ran out
    /// first, the engine then stopping on its own. `connection_forked` in
    /// a process other than the one that opened it, such as the child of
    /// a `fork`, where it closes nothing.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes leaves the engine stopping
    /// on its own.
    pub async fn close(&self) -> Result<(), Error> {
        // In another process, the engine and the timer are the opener's.
        self.connection.ensure_opener()?;
        let closing = async {
            let closed = self.connection.close().await;
            let stopped = match &self.engine {
                Some(engine) => engine.stopped().await,
                None => Ok(()),
            };
            closed.and(stopped)
        };
        // The timer is the engine's runtime's, so the close runs on any
        // executor (ADR 0081).
        let bounded = {
            let _entered = self.handle.enter();
            tokio::time::timeout(close_timeout(), closing)
        };
        bounded.await.unwrap_or_else(|_| Err(Error::timed_out()))
    }

    /// Closes the connection as [`ProductConnection::close`] does, blocking
    /// the calling thread until its linked engine, if any, has stopped.
    ///
    /// # Errors
    ///
    /// As [`ProductConnection::close`].
    pub fn close_blocking(&self) -> Result<(), Error> {
        self.connection.ensure_opener()?;
        let linked = self.clone();
        wait(&self.handle, async move { linked.close().await })
    }

    /// Opens a planned [`Opening`] to either a linked engine or a Daemon
    /// (with handover retry and `EngineChoice::Auto` linked fallback).
    async fn open_planned(opening: Opening) -> Result<Self, Error> {
        let Opening {
            runtime,
            handle,
            engine,
            hello,
            target,
            asked,
        } = opening;
        match target {
            Target::Linked(dependencies) => {
                Self::open(runtime, handle, engine, hello, *dependencies, asked, None).await
            }
            Target::Daemon { daemon, home, auto } => {
                Self::open_planned_daemon(
                    runtime, handle, engine, hello, *daemon, home, auto, asked,
                )
                .await
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards unpacked Opening fields into the Daemon handover and Auto-fallback loop"
    )]
    async fn open_planned_daemon(
        runtime: ConnectionRuntime,
        handle: Handle,
        engine: Composed,
        hello: HelloParams,
        mut daemon: DaemonReach,
        home: Option<Home>,
        auto: Option<BTreeMap<OsString, OsString>>,
        asked: Asked,
    ) -> Result<Self, Error> {
        let clock = Clock::system();
        let started = clock.now();
        let tasks = TaskTracker::new();
        let outcome = loop {
            let timeout = match refusable::rest(asked.timeout, clock, started) {
                Ok(timeout) => timeout,
                Err(error) => break Err(error),
            };
            let opened = Self::open_daemon(
                runtime.clone(),
                handle.clone(),
                &daemon,
                home.as_ref(),
                hello.clone(),
                timeout,
                &asked,
            )
            .await;
            let refused = match opened {
                Ok(opened) => break opened.reached(asked).await,
                Err(error) => error,
            };
            let (Some(handed_over), Some(home_dir)) = (daemon.pid(), home.as_ref()) else {
                break Err(refused);
            };
            let Some(handover) = refusable::refusal(&refused) else {
                break Err(refused);
            };
            if handover {
                match refusable::pick_of(
                    home_dir,
                    handed_over,
                    started,
                    asked.timeout,
                    clock,
                    &handle,
                    &tasks,
                )
                .await
                {
                    Ok(next) => {
                        daemon = next;
                        continue;
                    }
                    Err(error) => break Err(error),
                }
            }
            let product = engine.product;
            let given = refused.fix().unwrap_or_default();
            let fix = refusable::linked_fix(given, product);
            let Some(environment) = auto else {
                break Err(refused.with_fix(fix));
            };
            let dependencies = match dependencies(environment, home, LinkedKeychain::Os) {
                Ok(dependencies) => dependencies,
                Err(error) => break Err(error),
            };
            let url = daemon.url();
            let (code, message) = (refused.code(), refused.message());
            tracing::warn!(
                target: CLIENT,
                "{} runs on its linked engine instead of the Daemon at {url}, which refused it with {code}: {message} {fix}",
                product.name(),
            );
            let fallback = EngineFallback {
                cause: format!("The Daemon at {url} refused this Client with {code}: {message}"),
                fix,
            };
            break Self::open(
                runtime,
                handle,
                engine,
                hello,
                dependencies,
                asked,
                Some(fallback),
            )
            .await;
        };
        tasks.close();
        tasks.wait().await;
        outcome
    }

    /// A connection on `runtime` saying `hello`, to a linked `engine` that
    /// runs on `handle`, that runtime's handle, with `dependencies`, and
    /// with what is `asked`: its Limits set on it once `hello` is answered
    /// within its timeout. `fallback` says why it links its engine in
    /// place of the Daemon `auto` found, if it does. When `hello` fails,
    /// the engine is left to stop at the end of its input, unwaited; when
    /// a Limit is refused, the connection is closed.
    pub(crate) async fn open(
        runtime: ConnectionRuntime,
        handle: Handle,
        engine: Composed,
        hello: HelloParams,
        dependencies: Dependencies,
        asked: Asked,
        fallback: Option<EngineFallback>,
    ) -> Result<Self, Error> {
        let home = dependencies.home.root().to_owned();
        let (linked, network) = LinkedEngine::start(&handle, engine, dependencies)?;
        let (connection, said) = ClientConnection::open_within(
            runtime,
            &network,
            &Endpoint::InMemory,
            hello,
            asked.timeout,
            asked.listener_queue,
            asked.project.as_ref().map(Project::carried),
            trace_context::source(),
        )
        .await?;
        let opened = Self {
            connection,
            engine: Some(Arc::new(linked)),
            handle,
            info: Arc::new(EngineInfo {
                fallback,
                ..info(EngineKind::Linked, None, said, Some(home))
            }),
        };
        opened.reached(asked).await
    }

    /// A connection on `runtime`, whose handle is `handle`, saying `hello`
    /// with the token of the Daemon `daemon` names, the one of `home`
    /// unless it is remote, waiting for its answer within `timeout`, each
    /// stream of a Session's events holding at most `asked`'s listener
    /// queue of unread ones, carrying the project file `asked` names. Its
    /// Limits are not set yet.
    async fn open_daemon(
        runtime: ConnectionRuntime,
        handle: Handle,
        daemon: &DaemonReach,
        home: Option<&Home>,
        hello: HelloParams,
        timeout: ConnectTimeout,
        asked: &Asked,
    ) -> Result<Self, Error> {
        let hello = HelloParams {
            token: Some(daemon.token.expose().to_owned()),
            ..hello
        };
        let endpoint = daemon.endpoint();
        let (connection, said) = ClientConnection::open_within(
            runtime,
            &Network::Os,
            &endpoint,
            hello,
            timeout,
            asked.listener_queue,
            asked.project.as_ref().map(Project::carried),
            trace_context::source(),
        )
        .await
        .map_err(|error| daemon.unreached(error, home, &version()))?;
        Ok(Self {
            connection,
            engine: None,
            handle,
            info: Arc::new(info(
                daemon.kind(),
                Some(daemon.url()),
                said,
                daemon.home(home),
            )),
        })
    }

    /// The connection, opened, once `engine()` reports the project file
    /// `asked` names, which it carries, it logged the engine it reached
    /// and set each of `asked`'s Limits; when a Limit is refused, it is
    /// closed.
    async fn reached(mut self, asked: Asked) -> Result<Self, Error> {
        if asked.resolve_secret {
            self.connection.declare_resolve_secret();
        }
        if let Some(project) = asked.project {
            self.info = Arc::new(EngineInfo {
                project_file: Some(project.file),
                ..(*self.info).clone()
            });
        }
        tracing::info!(
            target: CLIENT,
            kind = %self.info.kind,
            url = self.info.url,
            project_file = self.info.project_file.as_ref().map(|file| file.display().to_string()),
            "connect() reached its engine"
        );
        if let Err(refused) = self.set(asked.limits).await {
            if let Err(error) = self.close().await {
                tracing::warn!(
                    target: "goodfetch::collie",
                    %error,
                    "closing a connection whose Limit was refused failed"
                );
            }
            return Err(refused);
        }
        Ok(self)
    }

    /// Sets each of `limits` on the connection, one `usage.set` on its own
    /// scope with no period (ADR 0080), and stops at the first refused.
    async fn set(&self, limits: Limits) -> Result<(), Error> {
        for limit in Vec::from(limits) {
            let params = UsageSetParams {
                scope: usage::CONNECTION.to_owned(),
                scope_id: None,
                usage_kind: limit.usage_kind,
                currency: limit.currency,
                period: None,
                amount: limit.amount,
            };
            let _set: LimitUsage = self.connection.call(USAGE_SET.name, &params).await?;
        }
        Ok(())
    }
}

/// C-SEND-SYNC: a connection moves between threads, is shared between
/// them and outlives the borrow that made it (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<ProductConnection>();
    send_sync_static::<ConnectOptions>();
};

/// The Product version this crate is, which its linked engine and its
/// connection both speak.
fn version() -> ProductVersion {
    ProductVersion::parse(env!("CARGO_PKG_VERSION"))
        .expect("invariant: the crate's version is a Product version")
}

/// Which OS's data-folder rules [`home_for`] applies when `GOODFETCH_HOME`
/// is unset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HomePlatform {
    Windows,
    MacOs,
    Unix,
}

impl HomePlatform {
    const CURRENT: Self = match std::env::consts::OS.as_bytes() {
        b"windows" => Self::Windows,
        b"macos" => Self::MacOs,
        _ => Self::Unix,
    };
}

/// Resolves the Goodfetch home from `environment` according to `source`.
///
/// Always checks `environment` first (`GOODFETCH_HOME`, then the platform's
/// usual data-folder variable: case-insensitive `APPDATA` on Windows, `HOME`
/// on macOS, absolute `XDG_DATA_HOME` else `HOME/.local/share` on other Unix).
///
/// For [`EnvironmentSource::Explicit`], resolves strictly from `environment`
/// and returns `None` when absent — never consulting host `std::env` or OS
/// user-database / Known Folder fallbacks (ADRs 0059 and 0083).
///
/// For [`EnvironmentSource::Inherited`], falls back to [`dirs::data_dir`] on
/// all OSes when `environment` names no data folder (reaching
/// `SHGetKnownFolderPath(FOLDERID_RoamingAppData)` on Windows and `getpwuid_r`
/// on Unix/macOS, since the environment variables `dirs::data_dir` reads were
/// already checked in the inherited map).
pub(crate) fn home_in(
    environment: &BTreeMap<OsString, OsString>,
    source: EnvironmentSource,
) -> Option<Home> {
    match source {
        EnvironmentSource::Explicit => home_for(environment, HomePlatform::CURRENT, || None),
        EnvironmentSource::Inherited => {
            home_for(environment, HomePlatform::CURRENT, dirs::data_dir)
        }
    }
}

/// Resolves the Goodfetch home from `environment` under `platform`'s data
/// folder rules; `fallback` is consulted only when neither `GOODFETCH_HOME`
/// nor `platform`'s environment variables resolve a data folder.
fn home_for(
    environment: &BTreeMap<OsString, OsString>,
    platform: HomePlatform,
    fallback: impl FnOnce() -> Option<PathBuf>,
) -> Option<Home> {
    let root = match deployment_variable(environment, HOME_VARIABLE) {
        Some(home) => PathBuf::from(home),
        None => data_dir_for(environment, platform, fallback)?
            .join(goodfetch_protocol::home::HOME_FOLDER),
    };
    Some(Home::new(root).with_browsers_path(
        deployment_variable(environment, BROWSERS_PATH_VARIABLE).map(Into::into),
    ))
}

/// The OS's usual data folder for `platform`, reading `environment` first
/// (`APPDATA` on Windows, `HOME` on macOS, absolute `XDG_DATA_HOME` else
/// `HOME/.local/share` on other Unix) and consulting `fallback` only when
/// absent.
fn data_dir_for(
    environment: &BTreeMap<OsString, OsString>,
    platform: HomePlatform,
    fallback: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let from_env = match platform {
        HomePlatform::Windows => windows_variable(environment, "APPDATA").map(PathBuf::from),
        HomePlatform::MacOs => deployment_variable(environment, "HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
        }),
        HomePlatform::Unix => deployment_variable(environment, "XDG_DATA_HOME")
            .filter(|dir| dir.as_encoded_bytes().starts_with(b"/"))
            .map(PathBuf::from)
            .or_else(|| {
                deployment_variable(environment, "HOME")
                    .map(|home| PathBuf::from(home).join(".local").join("share"))
            }),
    };
    from_env.or_else(fallback)
}

/// Non-empty value of `name` in `environment`, matching ASCII case
/// insensitively as Windows environment variables do without letting an empty
/// exact-case or earlier-sorting variant shadow a non-empty sibling.
fn windows_variable<'a>(
    environment: &'a BTreeMap<OsString, OsString>,
    name: &str,
) -> Option<&'a OsStr> {
    environment
        .get(OsStr::new(name))
        .map(OsString::as_os_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            environment.iter().find_map(|(key, value)| {
                (key.eq_ignore_ascii_case(name) && !value.is_empty()).then_some(value.as_os_str())
            })
        })
}

/// What `engine()` reports of an engine of `kind`, reached at `url`, which
/// answered `hello` with `said` and runs in `home`.
fn info(
    kind: EngineKind,
    url: Option<String>,
    said: HelloResult,
    home: Option<PathBuf>,
) -> EngineInfo {
    EngineInfo {
        kind,
        product: said.product,
        version: said.product_version,
        protocol_version: said.protocol_version,
        project_file: None,
        home,
        engine_path: None,
        url,
        fallback: None,
    }
}

/// A connection whose engine is chosen, ready to open: the runtime it runs
/// on, shared by each engine it tries, and that runtime's handle, its
/// `hello`, how its engine is reached, and what the program asked of it.
struct Opening {
    runtime: ConnectionRuntime,
    handle: Handle,
    engine: Composed,
    hello: HelloParams,
    target: Target,
    asked: Asked,
}

/// How an opening connection's engine is reached.
enum Target {
    /// The linked engine it starts, with what it runs on.
    Linked(Box<Dependencies>),
    /// A Daemon, the one of `home` unless it is remote: boxed, as its reach
    /// outweighs the linked variant several times on Windows.
    Daemon {
        daemon: Box<DaemonReach>,
        home: Option<Home>,
        /// At [`EngineChoice::Auto`], the environment of the linked engine
        /// it starts when the Daemon refuses it (ADR 0098).
        auto: Option<BTreeMap<OsString, OsString>>,
    },
}

/// Base `hello` params for a Rust client needing `needs`.
pub(crate) fn hello_params(needs: Product) -> HelloParams {
    HelloParams {
        needs: Some(needs),
        log_level: Some(engine_log_level()),
        form: Some(goodfetch_protocol::connection::Form::Rust),
        ..HelloParams::new(Surface::Rust, version())
    }
}

/// Checked connection inputs prior to local Daemon discovery and runtime
/// construction, shared by [`Opening::of`] and [`Opening::of_async`].
struct PreparedOpening {
    engine: Composed,
    hello: HelloParams,
    asked: Asked,
    environment: BTreeMap<OsString, OsString>,
    linked_keychain: LinkedKeychain,
    found: Option<Home>,
    auto: bool,
}

impl Opening {
    fn prepare(
        engine: Composed,
        needs: Product,
        options: ConnectOptions,
    ) -> Result<(PreparedOpening, EngineChoice), Error> {
        let Parts {
            environment,
            environment_source,
            linked_keychain,
            asked,
            engine: choice,
            settings,
            handlers,
        } = options.into_parts()?;
        let hello = HelloParams {
            settings,
            handlers,
            ..hello_params(needs)
        };
        let auto = matches!(choice, EngineChoice::Auto);
        let found = home_in(&environment, environment_source);
        Ok((
            PreparedOpening {
                engine,
                hello,
                asked,
                environment,
                linked_keychain,
                found,
                auto,
            },
            choice,
        ))
    }

    /// The connection `options` open, whose `hello` needs `needs`, to the
    /// engine they choose, `engine` when it is the linked one (blocking path).
    fn of(engine: Composed, needs: Product, options: ConnectOptions) -> Result<Self, Error> {
        let (prepared, choice) = Self::prepare(engine, needs, options)?;
        let reach = engine_choice::reach(
            choice,
            &prepared.environment,
            prepared.found.as_ref(),
            prepared.engine.product,
            &version(),
        )?;
        Self::from_reach(prepared, reach)
    }

    /// Async counterpart to [`Opening::of`] that offloads local Daemon
    /// runtime-file discovery (which retries transient Windows sharing errors
    /// with a short sleep) onto Tokio's blocking pool when invoked inside a
    /// Tokio runtime (ADR 0060), while preserving direct execution on
    /// non-Tokio async executors (ADR 0081).
    async fn of_async(
        engine: Composed,
        needs: Product,
        options: ConnectOptions,
    ) -> Result<Self, Error> {
        let (prepared, choice) = Self::prepare(engine, needs, options)?;
        let reach = reach_offloaded(
            choice,
            &prepared.environment,
            prepared.found.as_ref(),
            prepared.engine.product,
            &version(),
        )
        .await?;
        Self::from_reach(prepared, reach)
    }

    fn from_reach(prepared: PreparedOpening, reach: Reach) -> Result<Self, Error> {
        let PreparedOpening {
            engine,
            hello,
            asked,
            environment,
            linked_keychain,
            found,
            auto,
        } = prepared;
        let (runtime, target) = match reach {
            Reach::Linked => {
                let dependencies = dependencies(environment, found, linked_keychain)?;
                // Built last, as nothing after it fails: dropping a
                // runtime inside another one panics.
                let runtime = production_runtime(engine.product, &dependencies.home);
                (runtime, Target::Linked(Box::new(dependencies)))
            }
            Reach::Daemon(daemon) => {
                // Only this machine's Daemon is fallen back from, onto a
                // linked engine sized as the executable's. That engine
                // runs on this runtime, which the opening itself runs on
                // and so cannot replace, so it is sized here, before the
                // Daemon is asked.
                let auto = (auto && daemon.pid().is_some()).then_some(environment);
                let runtime = match (&auto, &found) {
                    (Some(_), Some(found)) => production_runtime(engine.product, found),
                    _ => runtime::multi_thread(Threads::of(None)),
                };
                let target = Target::Daemon {
                    daemon: Box::new(daemon),
                    home: found,
                    auto,
                };
                (runtime, target)
            }
        };
        Ok(Self {
            handle: runtime.handle().clone(),
            runtime: ConnectionRuntime::owned(runtime),
            engine,
            hello,
            target,
            asked,
        })
    }
}

/// Resolves the target engine without blocking a Tokio async worker during
/// local Daemon runtime-file reads (ADR 0060), while remaining executor-agnostic
/// outside Tokio (ADR 0081).
async fn reach_offloaded(
    choice: EngineChoice,
    environment: &BTreeMap<OsString, OsString>,
    home: Option<&Home>,
    product: Product,
    version: &ProductVersion,
) -> Result<Reach, Error> {
    if matches!(choice, EngineChoice::Auto | EngineChoice::Daemon)
        && let Ok(handle) = Handle::try_current()
    {
        let environment = environment.clone();
        let home = home.cloned();
        let version = version.clone();
        let tasks = TaskTracker::new();
        return tasks
            .spawn_blocking_on(
                move || {
                    engine_choice::reach(choice, &environment, home.as_ref(), product, &version)
                },
                &handle,
            )
            .await
            .unwrap_or_else(|_| Err(Error::closed()));
    }
    engine_choice::reach(choice, environment, home, product, version)
}

/// The runtime a production linked engine of `product` in `home` and its
/// connection run on, sized by the machine's settings as the executable's
/// are.
fn production_runtime(product: Product, home: &Home) -> Runtime {
    let settings = SettingsFiles::of(home, &version()).machine_settings(product);
    runtime::multi_thread(Threads::of(settings.as_ref().ok()))
}

/// What a production linked engine runs on, from `environment` and `home`.
///
/// # Errors
///
/// `engine_exited` with no Goodfetch home, or no entropy from the OS.
fn dependencies(
    environment: BTreeMap<OsString, OsString>,
    home: Option<Home>,
    keychain: LinkedKeychain,
) -> Result<Dependencies, Error> {
    let home = home.ok_or_else(|| {
        Error::engine_failed("no Goodfetch home: set GOODFETCH_HOME, or a home folder the OS knows")
    })?;
    let entropy = Entropy::from_os().map_err(Error::engine_failed)?;
    Ok(Dependencies {
        environment,
        keychain: match keychain {
            LinkedKeychain::Os => Keychain::os(),
            #[cfg(feature = "test-util")]
            LinkedKeychain::Absent => Keychain::absent(),
        },
        home,
        clock: Clock::system(),
        entropy,
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
    })
}

/// Runs `future` on `handle`'s runtime and blocks the calling thread until
/// it ends.
fn wait<T: Send + 'static>(
    handle: &Handle,
    future: impl Future<Output = Result<T, Error>> + Send + 'static,
) -> Result<T, Error> {
    let tasks = TaskTracker::new();
    let (done, ended) = mpsc::sync_channel(1);
    tasks.spawn_on(
        async move {
            let _gone = done.send(future.await);
        },
        handle,
    );
    tasks.close();
    // The task ends without sending only when the runtime shut down.
    ended.recv().unwrap_or_else(|_| Err(Error::closed()))
}

/// A linked engine serving one Connection on its runtime.
#[derive(Debug)]
struct LinkedEngine {
    tasks: TaskTracker,
    failure: Arc<OnceLock<Arc<AttachedFailure>>>,
}

impl LinkedEngine {
    /// Starts `engine` on `handle`'s runtime with `dependencies`, and the
    /// network its Connection reaches it over. The program records itself
    /// in the home's list of installed executables as a linked program
    /// meanwhile (ADR 0098), which the engine's stop waits for.
    fn start(
        handle: &Handle,
        engine: Composed,
        dependencies: Dependencies,
    ) -> Result<(Self, Network), Error> {
        let product = engine.product;
        let product_version = version();
        let identity = Identity {
            product,
            product_version: product_version.clone(),
            channel: Channel::CratesIo,
        };
        let engine = Engine::new(identity, &(engine.composition)())
            .map_err(Error::engine_failed)?
            .with_plugin_shim(PluginShim::linked(product, product_version, None))
            .with_governor(System::os());
        let (network, dialer) = transport::in_memory();
        let tasks = TaskTracker::new();
        let (home, clock) = (dependencies.home.clone(), dependencies.clock);
        tasks.spawn_blocking_on(
            move || {
                if let Err(error) = record(product, &home, clock) {
                    tracing::warn!(
                        target: "goodfetch::collie",
                        %error,
                        "the program could not record itself as a linked program"
                    );
                }
            },
            handle,
        );
        let failure = Arc::new(OnceLock::new());
        let failed = Arc::clone(&failure);
        tasks.spawn_on(
            async move {
                let served = engine
                    .run_attached(transport::Network::InMemory(network), dependencies)
                    .await;
                if let Err(error) = served {
                    tracing::warn!(target: "goodfetch::collie", %error, "the linked engine failed");
                    let _first = failed.set(Arc::new(error));
                }
            },
            handle,
        );
        tasks.close();
        let linked = Self { tasks, failure };
        Ok((linked, Network::in_memory(InMemory(dialer))))
    }

    /// Waits for the engine to stop, which it does once its Connection is
    /// closed.
    ///
    /// # Errors
    ///
    /// `engine_exited` when the engine failed.
    async fn stopped(&self) -> Result<(), Error> {
        self.tasks.wait().await;
        match self.failure.get() {
            Some(failure) => Err(Error::engine_failed(Arc::clone(failure))),
            None => Ok(()),
        }
    }
}

/// Records the program, which links `product`'s engine, in `home`'s list
/// of installed executables as a linked program seen now by `clock`,
/// pinning its version's downloads (ADR 0098).
fn record(product: Product, home: &Home, clock: Clock) -> std::io::Result<()> {
    let path = std::env::current_exe()?;
    let (size, modified_at) = fingerprint(&path)?;
    let product_version = version();
    let mut pins = crate::pins::pinned_artifact_ids();
    pins.push(default_pin(product, &product_version).id);
    InstalledList::of(home).record(&InstalledExecutable {
        kind: ExecutableKind::LinkedProgram,
        product,
        product_version,
        path: path.display().to_string(),
        size,
        modified_at,
        pins,
        copy: None,
        last_seen: clock.wall(),
    })
}

/// How long a close waits: `timeout.close`'s default (ADR 0078).
fn close_timeout() -> Duration {
    let millis = (TIMEOUT_CLOSE.default)()
        .as_u64()
        .expect("invariant: `timeout.close` defaults to a duration in milliseconds");
    Duration::from_millis(millis)
}

mod project;
mod refusable;
#[cfg(test)]
mod tests;

/// The engine's in-memory dialer as the client crate dials. The linked
/// engine serves one Connection and stops when it ends, so the engine
/// ending the Connection is the engine ending: each call it leaves
/// unanswered fails with `engine_exited`, whose details hold no exit code,
/// signal or stderr, the engine being the program's own process (ADR
/// 0078).
struct InMemory(InMemoryDialer);

impl Dial for InMemory {
    fn dial(&self) -> Pin<Box<dyn Future<Output = std::io::Result<Link>> + Send + '_>> {
        Box::pin(async {
            let (reader, writer) = self
                .0
                .connect()
                .await
                .map_err(std::io::Error::other)?
                .split();
            let ended = std::future::ready(EngineExitedDetails::without_evidence());
            Ok(Link::new(reader, writer).ending_with(ended))
        })
    }
}
