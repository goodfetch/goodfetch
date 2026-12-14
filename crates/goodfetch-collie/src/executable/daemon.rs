//! The Daemon from both Products' executables (ADRs 0024, 0030 and 0098):
//! `daemon start|stop|restart|status|health`, the hidden `daemon launched`
//! that a start runs from the pick's versioned copy, and the Client side
//! every command that reaches the Daemon shares. `daemon health` asks the
//! running Daemon of the major, or else the foreground Daemon at
//! `daemon.address` with the persistent token, what its ops listener's
//! probes check (ADR 0050), for `exec` probes and systemd.
//!
//! Each executable records itself in the list of installed executables
//! when it runs. Whatever starts the Daemon, under the start lock so two
//! starts start one, starts its major's pick from the pick's versioned copy
//! in the Browser cache and waits for the line the Daemon prints once its
//! runtime file is written. A Client finds the Daemon through that file,
//! replaces one whose Daemon died, and opens with `hello` and the file's
//! token; a refusal marked as a handover makes it wait for the pick, and a
//! refusal by Product or protocol version fails with a `fix` naming this
//! executable's `daemon restart`. A Daemon that hands over starts the pick
//! itself. Every Client of the major's Daemon or a remote one, a `daemon`
//! command's and a command's call alike, goes through that one Daemon
//! client, [`Machine::open_daemon`]; only the foreground Daemon at
//! `daemon.address`, which nothing starts or hands over to, is opened once.
//!
//! The machine's settings are read once, by `main`, and held on the
//! [`Machine`]: a command that needs them and cannot read them fails with
//! their Error code, and no Daemon starts on them.
//!
//! Once `daemon install` registered the major's service with socket
//! activation (macOS and Linux), a Client that finds no running Daemon
//! connects to the service's socket with the persistent token, and that
//! connection starts the Daemon (ADR 0031). The service runs `daemon
//! launched --service`, which takes the place of the pick's copy when it
//! is not the pick, takes the socket its service manager hands over, and
//! leaves that socket to it; a Daemon a service activated hands over by
//! stopping, so the next connection starts the pick.
//!
//! The `daemon` commands need Collie, which carries `daemon.*`, so either
//! executable stops or asks a Daemon of either Product; a command that
//! runs the engine needs its executable's own Product (spec #213).
//!
//! Size: one concern, the executables' side of the Daemon: the `daemon`
//! commands and the start every Client shares, kept whole so finding,
//! starting and handing over a Daemon follow one start lock.
#![expect(
    clippy::disallowed_methods,
    reason = "the CLI reads the machine's files, starts the Daemon's process and builds its runtime before and outside any async worker (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use goodfetch_engine::Identity;
use goodfetch_engine::browser_cache::{self, CacheLocation, HOME_FOLDER, MaxUnusedAge};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::files::{DaemonFiles, ExistingLock};
use goodfetch_engine::daemon::{RefusedClient, RefusedExecutable, refusal_fix};
use goodfetch_engine::home::Home;
use goodfetch_engine::installed::{InstalledList, Seen, fingerprint, pick, stores_floor};
use goodfetch_engine::run::{local_settings_error, store_refusal};
use goodfetch_engine::settings::{Resolved, SettingsError};
use goodfetch_protocol::browser_cache::MAX_UNUSED_AGE;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{
    CONNECTION_LOST, NOT_IN_PRODUCT, PROTOCOL_VERSION_UNSUPPORTED, ProductVersion,
};
use goodfetch_protocol::daemon::{
    DaemonEndpoint, DaemonHealth, DaemonHealthOutput, DaemonRuntimeFile, DaemonState, DaemonStatus,
    DaemonStopping, DaemonToken, HealthProbe, InstalledService, ServiceManager, Unready,
};
use goodfetch_protocol::executables::{ExecutableKind, InstalledExecutable};
use goodfetch_protocol::jsonrpc::ErrorObject;
use goodfetch_protocol::run::{LAYOUT_PER_INSTALL, RUN_STATE_LAYOUT};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::exit_codes;
pub(super) use super::link::{DaemonTarget, connect_target};
use super::link::{Interrupt, Interrupts, Link, Opening, connection_lost_at, hello, unreachable};
use super::output::{self, Human};

mod for_attached;
mod foreground;
mod http_listener;
mod launched;
#[cfg(target_os = "linux")]
mod reaper;
mod remote;
#[cfg(test)]
pub(super) mod tests;
pub(super) mod tls;

pub(super) use for_attached::DaemonOfTheMajor;
use launched::launch;
pub(super) use launched::launched;

/// `daemon run`, the foreground Daemon (ADR 0049); on Linux, under its
/// reaper unless `reaped` says it runs under it already.
pub(super) fn run(
    engine: &goodfetch_engine::Engine,
    dependencies: goodfetch_engine::Dependencies,
    machine: &Machine<'_>,
    reaped: bool,
    json: bool,
) -> ExitCode {
    #[cfg(target_os = "linux")]
    if !reaped {
        let Some(executable) = machine.executable.as_deref() else {
            tracing::error!(
                "the executable's own path is unknown, so its reaper cannot start the Daemon"
            );
            return ExitCode::FAILURE;
        };
        return reaper::reap_around(executable, machine.environment, json);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = reaped;
    foreground::run(engine, dependencies, machine, json)
}

/// Whether the machine's `settings` choose the per-install layout
/// (`run_state.layout`), in which the Daemon alone writes run state.
pub(super) fn per_install(settings: Option<&Resolved>) -> bool {
    settings.is_some_and(|settings| settings.get::<&str>(&RUN_STATE_LAYOUT) == LAYOUT_PER_INSTALL)
}

/// How many times a Client looks for the Daemon again when the one it
/// found went away, or handed over, before it gives up.
const ATTEMPTS: usize = 3;

/// How long a Client waits for a Daemon to let its serving lock go: one
/// that went away, before the Client looks again, and one it asked to stop,
/// before that stop fails. It limits the Client's patience, not the Daemon,
/// which stops its Runs and saves their Checkpoints with no limit of its
/// own and may still be doing so when the Client gives up.
const STOPPING: Duration = Duration::from_secs(30);

/// How often a Client that waits for a stopping Daemon looks at its
/// runtime file.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// How often `Machine::stop` re-probes the serving lock while waiting for
/// the Daemon it asked to stop to release it or hand over.
const STOP_POLL: Duration = Duration::from_millis(10);

/// What every `daemon` command and every Client of the Daemon works with:
/// the executable's machine, as `main` read it once, and the one Daemon
/// client every command reaches its major's Daemon through.
pub struct Machine<'a> {
    /// The executable's Product, version and channel.
    pub(super) identity: &'a Identity,
    /// Goodfetch home.
    pub(super) home: &'a Home,
    /// The environment `main` read once, which a started Daemon gets.
    pub(super) environment: &'a BTreeMap<OsString, OsString>,
    /// This executable's path, as the OS started it.
    pub(super) executable: Option<PathBuf>,
    /// The engine's Clock supplies wall time and paces the wait for a
    /// Daemon to stop.
    pub(super) clock: Clock,
    /// The machine's settings, its Operator policy and user configuration,
    /// which `main` read once, or why they cannot be read.
    pub(super) settings: &'a Result<Resolved, SettingsError>,
}

/// Why reaching the Daemon failed.
pub(super) enum Failure {
    /// The Daemon, or this executable before it, refused or failed the
    /// call `operation` with an Error code; `None` when it failed before
    /// any call.
    Refused {
        error: ErrorObject,
        operation: Option<String>,
    },
    /// The Daemon refused this Client's `hello` by Product or by protocol
    /// version and cannot hand over, its `fix` naming this executable's
    /// `daemon restart`.
    DaemonRefused(ErrorObject),
    /// The Daemon cannot be started or reached: `daemon_unreachable`.
    Unavailable(String),
}

/// The `fix` of a Daemon that cannot be started or reached.
const UNAVAILABLE_FIX: &str = "Check that Goodfetch home can be read and written and `daemon status`, then run the command again.";

impl Failure {
    /// A failure with the Error code of `error`, before any call.
    pub(super) fn of(error: ErrorObject) -> Self {
        Self::Refused {
            error,
            operation: None,
        }
    }

    /// The same failure with the `fix` that `reword` makes of its own, for
    /// a command that did more or less than the step that failed knows.
    pub(super) fn with_fix(self, reword: impl FnOnce(&str) -> String) -> Self {
        let reworded = |mut error: ErrorObject| {
            let fix = error.data.details.get("fix").and_then(Value::as_str);
            let fix = reword(fix.unwrap_or_default()).trim().to_owned();
            error.data.details.insert("fix".to_owned(), fix.into());
            error
        };
        match self {
            Self::Refused { error, operation } => Self::Refused {
                error: reworded(error),
                operation,
            },
            Self::DaemonRefused(error) => Self::DaemonRefused(reworded(error)),
            Self::Unavailable(problem) => Self::of(reworded(unreachable(problem, UNAVAILABLE_FIX))),
        }
    }

    /// Logs it and answers its exit code, as `daemon launched` does, whose
    /// output is the Daemon's log.
    pub(super) fn report(&self) -> ExitCode {
        match self {
            Self::Refused { error, .. } => {
                tracing::error!(code = error.data.code.as_str(), "{}", self.text());
                ExitCode::from(exit_codes::of_error(&error.data.code, error.group()))
            }
            Self::DaemonRefused(error) => {
                tracing::error!(code = error.data.code.as_str(), "{}", self.text());
                ExitCode::from(exit_codes::DAEMON_REFUSED)
            }
            Self::Unavailable(problem) => {
                tracing::error!("{problem}");
                ExitCode::FAILURE
            }
        }
    }

    /// Prints it as every command's failure prints (ADR 0069): under
    /// `json` the `CommandFailed` on stdout, else its message, `code`,
    /// `retryable` and `fix` on stderr; answers its exit code, its Error
    /// code's row, or `11` for a refusal of `hello` by Product or version.
    pub(super) fn print(self, json: bool, human: &Human) -> ExitCode {
        match self {
            Self::Refused { error, operation } => {
                output::fail(error, operation.as_deref(), json, human)
            }
            Self::DaemonRefused(error) => {
                output::fail_exiting(error, None, exit_codes::DAEMON_REFUSED, json, human)
            }
            Self::Unavailable(problem) => {
                output::fail(unreachable(problem, UNAVAILABLE_FIX), None, json, human)
            }
        }
    }

    /// Its error object, with its Error code.
    pub(super) fn into_error(self) -> ErrorObject {
        match self {
            Self::Refused { error, .. } | Self::DaemonRefused(error) => error,
            Self::Unavailable(problem) => unreachable(problem, UNAVAILABLE_FIX),
        }
    }

    /// Whether this failure is a dropped connection mid-call.
    fn is_connection_lost(&self) -> bool {
        matches!(
            self,
            Self::Refused { error, .. } if error.data.code == CONNECTION_LOST.name
        )
    }

    /// What it says, for people: its message and its `fix`.
    fn text(&self) -> String {
        match self {
            Self::Refused { error, .. } | Self::DaemonRefused(error) => {
                let fix = error.data.details.get("fix").and_then(Value::as_str);
                format!("{} {}", error.message, fix.unwrap_or_default())
                    .trim()
                    .to_owned()
            }
            Self::Unavailable(problem) => problem.clone(),
        }
    }
}

fn unavailable(what: &str) -> impl Fn(std::io::Error) -> Failure + '_ {
    move |error| Failure::Unavailable(format!("{what}: {error}"))
}

/// The major's pick as one executable reads it on the machine (ADR 0098):
/// what every `daemon` command reads, and what a Daemon keeps for its
/// life to ask whether it is still the pick.
pub(super) struct MajorsPick {
    home: Home,
    /// The Browser cache the versioned copies are in.
    cache: PathBuf,
    /// The executable's Product and version.
    product: Product,
    version: ProductVersion,
    max_unused_age: MaxUnusedAge,
    clock: Clock,
}

impl MajorsPick {
    /// The pick now: among the executables Goodfetch home lists, of at
    /// least the shared stores' lowest minor; `None` when none can be.
    pub(super) fn picked(&self) -> Option<InstalledExecutable> {
        let entries = InstalledList::of(&self.home).read().unwrap_or_default();
        let seen: Vec<Seen<'_>> = entries
            .iter()
            .map(|entry| Seen::look(entry, &self.cache))
            .collect();
        pick(
            &seen,
            &self.version,
            stores_floor(&self.home, &self.version).map(|floor| floor.version),
            now_of(self.clock),
            self.max_unused_age,
        )
        .cloned()
    }

    /// Whether the executable that reads it is the pick now, as it is
    /// when no executable can be.
    pub(super) fn is_this_executable(&self) -> bool {
        self.picked().is_none_or(|picked| {
            picked.product == self.product && picked.product_version == self.version
        })
    }
}

impl Machine<'_> {
    /// Wall time now, on the engine's Clock.
    pub(super) fn now(&self) -> jiff::Timestamp {
        now_of(self.clock)
    }

    pub(super) fn files(&self) -> DaemonFiles {
        DaemonFiles::of(self.home, &self.identity.product_version)
    }

    pub(super) fn major(&self) -> String {
        self.identity.product_version.line().to_string()
    }

    pub(super) fn list(&self) -> InstalledList {
        InstalledList::of(self.home)
    }

    /// The Browser cache this executable uses: `GOODFETCH_BROWSERS_PATH`,
    /// else `browsers` in Goodfetch home.
    pub(super) fn cache_location(&self) -> CacheLocation {
        CacheLocation::new(
            self.home.root(),
            self.home.browsers_path().map(Path::to_owned),
        )
    }

    /// The Browser cache the Daemon's copies go in: the one this executable
    /// uses, or `browsers` in Goodfetch home when that one cannot be
    /// written (ADR 0098's note under #259).
    pub(super) fn cache(&self) -> PathBuf {
        let root = self.cache_location().root().to_owned();
        if std::fs::create_dir_all(&root).is_ok()
            && tempfile::Builder::new()
                .prefix(".write-check")
                .tempfile_in(&root)
                .is_ok()
        {
            root
        } else {
            self.home.root().join(HOME_FOLDER)
        }
    }

    /// The machine's settings, as the engine resolves them before any Run;
    /// or, when they cannot be read, the failure every command that needs
    /// them fails with, their Error code's.
    pub(super) fn settings(&self) -> Result<&Resolved, Failure> {
        self.settings.as_ref().map_err(|error| {
            Failure::of(local_settings_error(error, self.identity).to_error_object())
        })
    }

    /// `browser_cache.max_unused_age` from the machine's settings, or its
    /// default where they cannot be read: only a refusal's `fix` reads the
    /// pick then, since a start fails first ([`Self::start_pick`]).
    fn max_unused_age(&self) -> MaxUnusedAge {
        self.settings()
            .map(|settings| MaxUnusedAge::new(settings.get(&MAX_UNUSED_AGE)))
            .unwrap_or_default()
    }

    /// The major's pick, as this executable reads it on the machine.
    pub(super) fn majors_pick(&self) -> MajorsPick {
        MajorsPick {
            home: self.home.clone(),
            cache: self.cache(),
            product: self.identity.product,
            version: self.identity.product_version.clone(),
            max_unused_age: self.max_unused_age(),
            clock: self.clock,
        }
    }

    /// The major's pick now.
    pub(super) fn pick(&self) -> Option<InstalledExecutable> {
        self.majors_pick().picked()
    }

    /// Whether this executable is its major's pick.
    fn is_the_pick(&self) -> bool {
        self.majors_pick().is_this_executable()
    }

    /// The running Daemon's runtime file.
    fn running_file(&self) -> Result<Option<DaemonRuntimeFile>, Failure> {
        self.files()
            .running()
            .map_err(unavailable("the Daemon's runtime file cannot be read"))
    }

    /// The running Daemon, from its runtime file.
    fn running(&self) -> Result<Option<Reach>, Failure> {
        Ok(self.running_file()?.map(Reach::from))
    }

    /// The socket of the major's installed service and its persistent
    /// token, whose first connection starts the Daemon; `None` when no
    /// service with socket activation is installed.
    pub(super) fn activated_service(&self) -> Result<Option<Reach>, Failure> {
        let files = self.files();
        let Some(socket) = files
            .service()
            .map_err(unavailable("the installed service's record cannot be read"))?
            .and_then(|service| service.socket)
        else {
            return Ok(None);
        };
        let token = files
            .read_token()
            .map_err(unavailable("the Daemon's persistent token cannot be read"))?
            .ok_or_else(|| {
                Failure::Unavailable(format!(
                    "the service of major {} has no persistent token at {}: run `daemon install` again",
                    self.major(),
                    files.token_file().display()
                ))
            })?;
        Ok(Some(Reach {
            target: DaemonTarget::Plain(DaemonEndpoint::Unix(socket)),
            token: DaemonToken::new(token),
            service: true,
            remote: false,
        }))
    }

    /// The running Daemon, the installed service's socket, which starts
    /// one at its first connection, or one this starts: the pick, under
    /// the start lock. `true` when no Daemon ran before. A Daemon starts
    /// only on machine settings it can read, so where none runs it fails
    /// first with their Error code when they cannot be: the service's
    /// Daemon would stop at its first lines, its reason only in its log.
    fn running_or_started(&self, keep_alive: bool) -> Result<(FoundDaemon, bool), Failure> {
        if let Some(found) = self.running_file()? {
            return Ok((FoundDaemon::from(found), false));
        }
        self.settings()?;
        if let Some(service) = self.activated_service()? {
            return Ok((
                FoundDaemon {
                    reach: service,
                    pid: None,
                },
                true,
            ));
        }
        let start = self
            .files()
            .start_lock()
            .map_err(unavailable("the Daemon's start lock cannot be taken"))?;
        if let Some(found) = self.running_file()? {
            return Ok((FoundDaemon::from(found), false));
        }
        let started = self.start_pick(keep_alive)?;
        drop(start);
        Ok((FoundDaemon::from(started), true))
    }

    /// The pick when it is not this executable, which a service's
    /// `daemon launched` gives its place to.
    #[cfg(unix)]
    pub(super) fn other_pick(&self) -> Option<InstalledExecutable> {
        self.pick().filter(|picked| {
            picked.product != self.identity.product
                || picked.product_version != self.identity.product_version
        })
    }

    /// The pick's versioned copy, placed in the Browser cache unless it is
    /// there: the executable to run and its build.
    pub(super) fn copy_of(
        &self,
        picked: &InstalledExecutable,
    ) -> Result<(PathBuf, String), Failure> {
        let cache = self.cache();
        let copy = match &picked.copy {
            Some(copy) if browser_cache::entry_present(&cache, copy) => copy.clone(),
            _ => {
                let placed = browser_cache::place_executable_copy(
                    &cache,
                    Path::new(&picked.path),
                    picked.product,
                    &picked.product_version,
                    self.now(),
                )
                .map_err(unavailable("the Daemon's versioned copy cannot be made"))?;
                let recorded = InstalledExecutable {
                    copy: Some(placed.id.clone()),
                    ..picked.clone()
                };
                if let Err(error) = self.list().record(&recorded) {
                    tracing::warn!(%error, "the versioned copy is not recorded in the list of installed executables");
                }
                placed.id
            }
        };
        let file_name = Path::new(&picked.path)
            .file_name()
            .map(ToOwned::to_owned)
            .unwrap_or_default();
        let executable = cache
            .join(copy.kind.as_str())
            .join(&copy.name)
            .join(&copy.build)
            .join("files")
            .join(file_name);
        Ok((executable, copy.build))
    }

    /// Starts the major's pick from its versioned copy and waits for its
    /// runtime file; whoever calls it holds the start lock. A Daemon starts
    /// only on machine settings it can read, so it fails first with their
    /// Error code when they cannot be. With no executable able to be the
    /// pick because a shared store's lowest minor is raised past every one,
    /// it fails with that store's version refusal, naming the version to
    /// install (ADR 0098).
    pub(super) fn start_pick(&self, keep_alive: bool) -> Result<DaemonRuntimeFile, Failure> {
        self.settings()?;
        let Some(picked) = self.pick() else {
            return Err(
                match stores_floor(self.home, &self.identity.product_version) {
                    Some(floor) => Failure::of(
                        store_refusal(
                            floor.format,
                            &floor.found.to_string(),
                            &floor.version.to_string(),
                        )
                        .to_error_object(),
                    ),
                    None => Failure::Unavailable(format!(
                        "no installed executable can run the Daemon of major {}: install {} {} or newer",
                        self.major(),
                        self.identity.product.name(),
                        self.identity.product_version,
                    )),
                },
            );
        };
        let (executable, build) = self.copy_of(&picked)?;
        launch(&executable, &build, keep_alive, self.environment, self.home)
    }

    /// A Connection to the Daemon that `hello` opened, needing `needs`: the
    /// running Daemon, or the pick this starts when `start` and none runs.
    /// A `daemon` command's, which listens for no interrupt.
    pub(super) fn connect(
        &self,
        start: bool,
        needs: Product,
    ) -> Result<Option<Connected>, Failure> {
        let runtime = runtime();
        let wanted = Wanted {
            start,
            remote: false,
            needs,
        };
        match self.open_daemon_found(&runtime, &wanted, Interrupts::none) {
            Ok(Some((connection, found))) => Ok(Some(Connected {
                runtime,
                connection,
                target: found.reach.target,
                token: found.reach.token,
                pid: found.pid,
                next: 1,
            })),
            Ok(None) => Ok(None),
            Err(not_opened) => Err(not_opened.failure_of_a_daemon_command()),
        }
    }

    /// The one Daemon client's opening (ADRs 0024 and 0098): finds the
    /// Daemon `wanted` asks for, opens a Link to it with `hello`, listening
    /// for `interrupts`, and looks again when it went away or hands over,
    /// at most [`ATTEMPTS`] times; `None` when none runs and none is to be
    /// started. A refusal by Product or protocol version gets the `fix`
    /// naming this executable's `daemon restart`; a remote Daemon is never
    /// waited for nor told how to restart.
    pub(super) fn open_daemon(
        &self,
        runtime: &tokio::runtime::Runtime,
        wanted: &Wanted,
        interrupts: fn() -> Interrupts,
    ) -> Result<Option<(Link, Reach)>, NotOpened> {
        Ok(self
            .open_daemon_found(runtime, wanted, interrupts)?
            .map(|(link, found)| (link, found.reach)))
    }

    /// Opens a Link via [`Self::find`], preserving the local runtime file's
    /// process ID when the Daemon came from one.
    fn open_daemon_found(
        &self,
        runtime: &tokio::runtime::Runtime,
        wanted: &Wanted,
        interrupts: fn() -> Interrupts,
    ) -> Result<Option<(Link, FoundDaemon)>, NotOpened> {
        for _ in 0..ATTEMPTS {
            // Found and started outside the runtime, which this blocking
            // work would stall.
            let Some(found) = self.find(wanted).map_err(NotOpened::Failed)? else {
                return Ok(None);
            };
            let reach = &found.reach;
            let hello = hello(self.identity, wanted.needs, Some(&reach.token));
            let opening = match runtime.block_on(Link::open(&reach.target, &hello, interrupts)) {
                Ok(link) => return Ok(Some((link, found))),
                Err(opening) => opening,
            };
            match opening {
                Opening::Interrupted(interrupt) => return Err(NotOpened::Interrupted(interrupt)),
                Opening::Refused(error) => return Err(self.refusal(error, reach.remote)),
                Opening::HandOver(error) if reach.remote => return Err(NotOpened::Refused(error)),
                // It hands over: once the start lock is free, the pick runs.
                Opening::HandOver(_) => drop(
                    self.files()
                        .start_lock()
                        .map_err(unavailable("the Daemon's start lock cannot be taken"))
                        .map_err(NotOpened::Failed)?,
                ),
                Opening::Gone if reach.remote => {
                    return Err(NotOpened::Failed(Failure::of(unreachable(
                        format!(
                            "The Daemon at {} closed the Connection before it answered `hello`, as it does for a token it does not take.",
                            reach.target
                        ),
                        "Set `GOODFETCH_TOKEN` to the token the Daemon `GOODFETCH_URL` names takes, then run the command again.",
                    ))));
                }
                Opening::Unreachable if reach.remote => {
                    return Err(NotOpened::Failed(Failure::of(unreachable(
                        format!(
                            "Nothing answers at {}, the Daemon `GOODFETCH_URL` names.",
                            reach.target
                        ),
                        "Start the Daemon `GOODFETCH_URL` names, or unset `GOODFETCH_URL` to use this machine's, then run the command again.",
                    ))));
                }
                // The service's socket answers no connection: its service
                // manager does not listen there.
                Opening::Unreachable if reach.service => {
                    return Err(NotOpened::Failed(Failure::Unavailable(format!(
                        "the service of major {} does not answer at {}: run `daemon install` again to repair it, or `daemon uninstall`",
                        self.major(),
                        reach.target
                    ))));
                }
                // It went away in between: once it stopped, look again.
                Opening::Gone | Opening::Unreachable => {
                    if let Some(endpoint) = reach.target.plain_endpoint() {
                        self.stopped(endpoint).map_err(NotOpened::Failed)?;
                    }
                }
            }
        }
        Err(NotOpened::Failed(Failure::Unavailable(format!(
            "the Daemon of major {} went away {ATTEMPTS} times while this Client connected",
            self.major()
        ))))
    }

    /// Finds the Daemon for an MCP server: a running or configured remote
    /// Daemon, starting the major's pick only when `start` is true (`--daemon`).
    pub(super) fn daemon_for_mcp(
        &self,
        start: bool,
    ) -> Result<Option<(DaemonTarget, DaemonToken)>, Failure> {
        let wanted = Wanted {
            start,
            remote: true,
            needs: self.identity.product,
        };
        Ok(self
            .find(&wanted)?
            .map(|found| (found.reach.target, found.reach.token)))
    }

    /// The Daemon `wanted` asks for: the remote one `GOODFETCH_URL` names,
    /// when it asks for it and the variable is set; else the running Daemon
    /// of the major, the installed service's socket, or, when it asks to
    /// start one, the pick this starts; `None` when none runs and none is
    /// to be started.
    fn find(&self, wanted: &Wanted) -> Result<Option<FoundDaemon>, Failure> {
        if wanted.remote
            && let Some(remote) = self.remote().map_err(Failure::of)?
        {
            return Ok(Some(FoundDaemon {
                reach: remote,
                pid: None,
            }));
        }
        if wanted.start {
            Ok(Some(self.running_or_started(false)?.0))
        } else {
            Ok(self.running_file()?.map(FoundDaemon::from))
        }
    }

    /// A Link to the Daemon `found`, opened with this Client's `hello`
    /// needing `needs`; it leaves the interrupts to their default.
    async fn open(&self, found: &Reach, needs: Product) -> Result<Link, Opening> {
        let hello = hello(self.identity, needs, Some(&found.token));
        Link::open(&found.target, &hello, Interrupts::none).await
    }

    /// The refusal `error` of this Client's `hello` by a Daemon, `remote`
    /// or the major's: by Product or protocol version from the major's, its
    /// `fix` adding this executable's `daemon restart` (ADR 0098).
    fn refusal(&self, mut error: ErrorObject, remote: bool) -> NotOpened {
        let by_product_or_version = [NOT_IN_PRODUCT.name, PROTOCOL_VERSION_UNSUPPORTED.name]
            .contains(&error.data.code.as_str());
        if remote || !by_product_or_version {
            return NotOpened::Refused(error);
        }
        let given = error
            .data
            .details
            .get("fix")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let fix = self.fix_of(given);
        error
            .data
            .details
            .insert("fix".to_owned(), Value::from(fix));
        NotOpened::RefusedByProductOrVersion(error)
    }

    /// Waits, at most [`STOPPING`], until the Daemon of the major that
    /// listened at `endpoint` and went away has stopped: a stopping Daemon
    /// drops its listener first, then stops its Runs, and only then lets
    /// its runtime file and serving lock go (608-4).
    pub(super) fn stopped(&self, endpoint: &DaemonEndpoint) -> Result<(), Failure> {
        let mut logged = false;
        for _ in 0..STOPPING.as_millis() / LOOK_AGAIN.as_millis() {
            match self.running()? {
                Some(found) if found.target.plain_endpoint() == Some(endpoint) => {
                    if !logged {
                        tracing::debug!(
                            %endpoint,
                            "waiting for the stopping Daemon to release its serving lock"
                        );
                        logged = true;
                    }
                    std::thread::sleep(LOOK_AGAIN);
                }
                _ => return Ok(()),
            }
        }
        Ok(())
    }

    /// The `fix` of a refusal whose own is `given`, adding this
    /// executable's `daemon restart` by its path (ADR 0098).
    fn fix_of(&self, given: &str) -> String {
        let executable = self.executable.clone().unwrap_or_default();
        let ours = refusal_fix(&RefusedClient {
            product: self.identity.product,
            version: &self.identity.product_version,
            executable: RefusedExecutable::Path(&executable),
            channel: self.identity.channel,
            would_be_pick: self.is_the_pick(),
        });
        format!("{given} {ours}").trim().to_owned()
    }

    /// Records this executable in the list of installed executables.
    pub(super) fn record(&self) {
        let Some(path) = &self.executable else {
            return;
        };
        let recorded = fingerprint(path).and_then(|(size, modified_at)| {
            self.list().record(&InstalledExecutable {
                kind: ExecutableKind::ProductExecutable,
                product: self.identity.product,
                product_version: self.identity.product_version.clone(),
                path: path.display().to_string(),
                size,
                modified_at,
                pins: crate::pins::pinned_artifact_ids(),
                copy: None,
                last_seen: SystemTime::from(self.now()),
            })
        });
        if let Err(error) = recorded {
            tracing::warn!(%error, "this executable is not recorded in the list of installed executables");
        }
    }

    /// Asks the running Daemon to stop, then waits at most [`STOPPING`] for
    /// each Daemon it asks to release its serving lock. It waits on
    /// `waiting`, the runtime the Machine's Clock runs on. A lock still held
    /// at the limit fails the stop as `daemon_unreachable`. `None` when none
    /// runs. The limit covers the serving lock alone. The `hello` and the
    /// `daemon.stop` before it, and the wait for the start lock of a Daemon
    /// that is handing over, have none, so a suspended Daemon still holds
    /// its Client.
    pub(super) fn stop(
        &self,
        waiting: &tokio::runtime::Runtime,
    ) -> Result<Option<DaemonStopping>, Failure> {
        let mut last_stopping: Option<DaemonStopping> = None;
        for _ in 0..ATTEMPTS {
            let Some(mut connected) = self.connect(false, Product::Collie)? else {
                // A Daemon that is handing over or starting unpublishes its
                // runtime file while holding the start lock; wait for that
                // transition to finish before concluding that none runs.
                if self.wait_for_handover_replacement()? {
                    continue;
                }
                return Ok(last_stopping);
            };
            let stopped_daemon = connected.identity();
            let stopped: Result<DaemonStopping, Failure> =
                connected.call("daemon.stop", &serde_json::json!({}));
            connected.close();
            let accepted = match stopped {
                Ok(stopping) => {
                    last_stopping = Some(stopping);
                    true
                }
                Err(failure) if failure.is_connection_lost() => false,
                Err(failure) => return Err(failure),
            };
            // The Daemon holds its serving lock until it has stopped or
            // handed off to start its replacement under `start_lock`. Poll
            // non-blockingly so a fast handover that already gave the serving
            // lock to a replacement Daemon never deadlocks on that replacement.
            match self.wait_for_stopped_daemon(waiting, &stopped_daemon, accepted)? {
                StopWait::Released => {
                    // If the Daemon we connected to had already committed to a
                    // handover, `daemon.stop` either replied `live_runs: 0` without
                    // stopping the handover or dropped the connection when handover
                    // closed connections; `launched` drops `serving_lock` before
                    // starting the replacement under `start_lock`. Sync on the
                    // existing `start_lock` (if any) and retry if a replacement runs.
                    if !self.wait_for_handover_replacement()? {
                        return Ok(last_stopping);
                    }
                }
                StopWait::Replaced => {}
            }
        }
        Err(Failure::Unavailable(format!(
            "the Daemon of major {} went away {ATTEMPTS} times while stopping it",
            self.major()
        )))
    }

    /// Waits, at most [`STOPPING`], for `stopped` to release its serving
    /// lock without blocking unconditionally on a fast-handover
    /// replacement's serving lock. Once that deadline passes with the lock
    /// still held, it fails as [`Self::not_stopped`] says, `accepted` telling
    /// whether `stopped` answered the stop. The deadline and each wait
    /// between two looks are the Machine's Clock's, on `runtime`, the
    /// runtime that Clock runs on.
    fn wait_for_stopped_daemon(
        &self,
        runtime: &tokio::runtime::Runtime,
        stopped: &StoppedDaemon,
        accepted: bool,
    ) -> Result<StopWait, Failure> {
        let files = self.files();
        // The Clock reads the time of the runtime it waits on.
        let _on_runtime = runtime.enter();
        let deadline = self.clock.now() + STOPPING;
        loop {
            match files
                .try_existing_serving_lock()
                .map_err(unavailable("the Daemon's serving lock cannot be probed"))?
            {
                ExistingLock::Missing => return Ok(StopWait::Released),
                ExistingLock::Acquired(lock) => {
                    drop(lock);
                    return Ok(StopWait::Released);
                }
                ExistingLock::Held => {
                    let current = self.running_file()?;
                    if current
                        .as_ref()
                        .is_some_and(|current| !stopped.matches(current))
                    {
                        return Ok(StopWait::Replaced);
                    }
                    let now = self.clock.now();
                    if now >= deadline {
                        return Err(self.not_stopped(accepted, current.map(|current| current.pid)));
                    }
                    runtime.block_on(self.clock.sleep_until(deadline.min(now + STOP_POLL)));
                }
            }
        }
    }

    /// The failure of a stop that found the serving lock still held after
    /// [`STOPPING`]: `daemon_unreachable`. `accepted` tells whether the
    /// Daemon answered the stop, and `pid` is its process while the runtime
    /// file still names it. A Daemon removes that file when it begins a
    /// handover or, on a normal stop, after its Runs end and just before
    /// it releases the lock. With the file gone, a replacement may already
    /// hold the lock without having published its own file, so no process
    /// is named.
    fn not_stopped(&self, accepted: bool, pid: Option<u32>) -> Failure {
        let major = self.major();
        let limit = STOPPING.as_secs();
        let asked = if accepted {
            "accepted the stop"
        } else {
            "closed the Connection without answering the stop"
        };
        let (message, fix) = match pid {
            Some(pid) => (
                format!(
                    "The Daemon of major {major} (PID {pid}) {asked}, but still holds its serving lock after {limit} seconds: its Runs may still be ending."
                ),
                "Let its Runs finish saving their Checkpoints, then run the command again. End its process only if it never stops: Checkpoints it has not saved are lost.",
            ),
            None => (
                format!(
                    "The Daemon of major {major} {asked}, but its serving lock is still held after {limit} seconds, perhaps by a Daemon starting in its place."
                ),
                "Check `daemon status`, then run the command again.",
            ),
        };
        Failure::of(unreachable(message, fix))
    }

    /// Waits for any in-flight start or handover holding an existing
    /// `start_lock` to finish (without creating `daemon-start.lock`), then
    /// reports whether a Daemon is now running.
    ///
    /// Never holds `start_lock` across `connect()`, RPC, or `serving_lock()`
    /// because `begin_handover()` takes `start_lock` while holding
    /// `serving_lock`.
    fn wait_for_handover_replacement(&self) -> Result<bool, Failure> {
        let start = self
            .files()
            .existing_start_lock()
            .map_err(unavailable("the Daemon's start lock cannot be taken"))?;
        let running = self.running()?;
        drop(start);
        Ok(running.is_some())
    }

    /// Where the running Daemon is reached and the token its `hello`
    /// takes, starting the pick when none runs: what an Attached engine in
    /// the per-install layout relays its Client to (ADR 0002).
    pub(super) fn reach_for_relay(&self) -> Result<(DaemonEndpoint, DaemonToken), Failure> {
        let (found, _) = self.running_or_started(false)?;
        let DaemonTarget::Plain(endpoint) = found.reach.target else {
            return Err(Failure::Unavailable(
                "local relay requires a local Daemon endpoint".to_owned(),
            ));
        };
        Ok((endpoint, found.reach.token))
    }

    /// What the remote Daemon (`GOODFETCH_URL`), else the running Daemon of
    /// the major, else the foreground Daemon at `daemon.address`, answers
    /// `daemon.health`; `None` when none answers.
    fn health(&self) -> Result<Option<DaemonHealth>, Failure> {
        if let Some(remote) = self.remote().map_err(Failure::of)? {
            let Some(mut connected) = self.open_foreground(remote)? else {
                return Ok(None);
            };
            let health = connected.call::<DaemonHealth>("daemon.health", &serde_json::json!({}));
            connected.close();
            return health.map(Some);
        }
        if let Some(mut connected) = self.connect(false, Product::Collie)? {
            let health = connected.call::<DaemonHealth>("daemon.health", &serde_json::json!({}));
            connected.close();
            return health.map(Some);
        }
        let Some(found) = foreground::reach(
            self.settings,
            self.environment,
            &self.files(),
            self.identity,
        )?
        else {
            return Ok(None);
        };
        let Some(mut connected) = self.open_foreground(found)? else {
            return Ok(None);
        };
        let health = connected.call::<DaemonHealth>("daemon.health", &serde_json::json!({}));
        connected.close();
        health.map(Some)
    }

    /// A Connection to the foreground or remote Daemon `found` names, opened
    /// with its token; `None` when nothing answers there.
    fn open_foreground(&self, found: Reach) -> Result<Option<Connected>, Failure> {
        let runtime = runtime();
        let connection = match runtime.block_on(self.open(&found, Product::Collie)) {
            Ok(connection) => connection,
            Err(Opening::Refused(error)) => {
                return Err(self
                    .refusal(error, found.remote)
                    .failure_of_a_daemon_command());
            }
            Err(
                Opening::HandOver(_)
                | Opening::Gone
                | Opening::Unreachable
                | Opening::Interrupted(_),
            ) => return Ok(None),
        };
        Ok(Some(Connected {
            runtime,
            connection,
            target: found.target,
            token: found.token,
            pid: None,
            next: 1,
        }))
    }

    /// A Connection to the foreground Daemon at `daemon.address`, which
    /// takes the persistent token, opened with that token as it is now;
    /// `None` when none answers there, or when `daemon.address` is one no
    /// Daemon can listen at.
    pub(super) fn foreground(&self) -> Result<Option<Connected>, Failure> {
        match foreground::reach(
            self.settings,
            self.environment,
            &self.files(),
            self.identity,
        ) {
            Ok(Some(found)) => self.open_foreground(found),
            Ok(None) | Err(Failure::Refused { .. }) => Ok(None),
            Err(failure) => Err(failure),
        }
    }

    /// Starts the Daemon unless it runs, and answers whether this call
    /// started it and its state.
    fn start(&self, keep_alive: bool) -> Result<(bool, DaemonState), Failure> {
        let (_, started) = self.running_or_started(keep_alive)?;
        let mut connected = self.connect(true, Product::Collie)?.ok_or_else(|| {
            Failure::Unavailable("the Daemon stopped as soon as it started".to_owned())
        })?;
        let daemon: DaemonState = connected.call("daemon.status", &serde_json::json!({}))?;
        connected.close();
        Ok((started, daemon))
    }

    /// Stops the running Daemon, waiting on `waiting` as [`Self::stop`]
    /// does, then starts the pick as [`Self::start`] does. A stop that
    /// fails starts none, which the failure's `fix` says: the Daemon it
    /// asked to stop may still end.
    fn restart(
        &self,
        waiting: &tokio::runtime::Runtime,
        keep_alive: bool,
    ) -> Result<(bool, DaemonState), Failure> {
        // Before the stop: settings the start cannot use leave the running
        // Daemon serving, with its Runs, rather than ending it and starting
        // none.
        self.settings()?;
        self.stop(waiting).map_err(|failure| {
            failure.with_fix(|fix| format!("This restart started no Daemon. {fix}"))
        })?;
        self.start(keep_alive)
    }

    /// The major's Daemon as `--json` prints it: `daemon`, or none, and the
    /// installed service.
    pub(super) fn status_of(&self, daemon: Option<&DaemonState>) -> DaemonStatus {
        DaemonStatus {
            pid: daemon.map(|daemon| daemon.pid),
            major: self.major(),
            product: daemon.map(|daemon| daemon.product),
            version: daemon.map(|daemon| daemon.product_version.clone()),
            address: daemon.map(|daemon| daemon.endpoint.to_string()),
            service: self.files().service().ok().flatten(),
        }
    }
}

/// Where a Client reaches the Daemon, and the token its `hello` carries,
/// which nothing prints.
pub(super) struct Reach {
    pub(super) target: DaemonTarget,
    token: DaemonToken,
    /// Whether it is the installed service's socket, which starts the
    /// Daemon at its first connection.
    service: bool,
    /// Whether it is a remote Daemon `GOODFETCH_URL` names, which no
    /// command starts, waits for or falls back from.
    remote: bool,
}

impl From<DaemonRuntimeFile> for Reach {
    fn from(found: DaemonRuntimeFile) -> Self {
        Self {
            target: DaemonTarget::Plain(found.endpoint),
            token: found.token,
            service: false,
            remote: false,
        }
    }
}

/// A Daemon found on the machine (or remotely) and its process ID when
/// discovered through a local runtime file.
struct FoundDaemon {
    reach: Reach,
    pid: Option<u32>,
}

impl From<DaemonRuntimeFile> for FoundDaemon {
    fn from(found: DaemonRuntimeFile) -> Self {
        let pid = found.pid;
        Self {
            reach: Reach::from(found),
            pid: Some(pid),
        }
    }
}

/// Identity of the Daemon instance `Machine::stop` just asked to stop.
struct StoppedDaemon {
    target: DaemonTarget,
    token: DaemonToken,
    pid: Option<u32>,
}

impl StoppedDaemon {
    /// Whether `current` names the same Daemon instance.
    fn matches(&self, current: &DaemonRuntimeFile) -> bool {
        self.pid == Some(current.pid)
            && self.token == current.token
            && self.target.plain_endpoint() == Some(&current.endpoint)
    }
}

/// Outcome of waiting for the Daemon `Machine::stop` just asked to stop.
enum StopWait {
    /// The stopped Daemon released its serving lock (or no lock file exists).
    Released,
    /// A different Daemon already holds the serving lock and published its
    /// runtime file after a fast handover.
    Replaced,
}

/// Which Daemon a Client looks for.
pub(super) struct Wanted {
    /// Whether it starts the major's pick when no Daemon runs.
    pub(super) start: bool,
    /// Whether the remote Daemon `GOODFETCH_URL` names comes first, as it
    /// does for a command's call; the `daemon` commands ask the major's.
    pub(super) remote: bool,
    /// The Product its `hello` needs.
    pub(super) needs: Product,
}

/// Why the one Daemon client opened no Link.
pub(super) enum NotOpened {
    /// The Daemon refused this Client's `hello` by Product or protocol
    /// version and cannot hand over, its `fix` naming this executable's
    /// `daemon restart`.
    RefusedByProductOrVersion(ErrorObject),
    /// The Daemon refused this Client's `hello` otherwise, or a remote
    /// Daemon refused it.
    Refused(ErrorObject),
    /// The command was interrupted first.
    Interrupted(Interrupt),
    /// No Daemon could be found, started or reached, as its Error code says.
    Failed(Failure),
}

impl NotOpened {
    /// How a `daemon` command fails on it. Such a command opens its Link
    /// with [`Interrupts::none`], which hears no interrupt.
    fn failure_of_a_daemon_command(self) -> Failure {
        match self {
            Self::RefusedByProductOrVersion(error) => Failure::DaemonRefused(error),
            Self::Refused(error) => Failure::of(error),
            Self::Failed(failure) => failure,
            Self::Interrupted(_) => {
                unreachable!("invariant: `Interrupts::none` listens to no interrupt")
            }
        }
    }
}

/// A Client's open Connection to the Daemon.
pub(super) struct Connected {
    runtime: tokio::runtime::Runtime,
    connection: Link,
    target: DaemonTarget,
    token: DaemonToken,
    pid: Option<u32>,
    next: i64,
}

impl Connected {
    /// Identity of the connected Daemon instance for stop-wait comparison.
    fn identity(&self) -> StoppedDaemon {
        StoppedDaemon {
            target: self.target.clone(),
            token: self.token.clone(),
            pid: self.pid,
        }
    }
    /// Calls `method` with `params`, and reads its result.
    pub(super) fn call<R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: &impl Serialize,
    ) -> Result<R, Failure> {
        let id = self.next;
        self.next += 1;
        let params = serde_json::to_value(params).expect("invariant: params encode");
        let answered = self
            .runtime
            .block_on(self.connection.request(id, method, params));
        let failed = |error| Failure::Refused {
            error,
            operation: Some(method.to_owned()),
        };
        match answered {
            Ok(result) => serde_json::from_value(result).map_err(|error| {
                failed(exit_codes::internal(format!(
                    "The Daemon answered `{method}` with no result of it: {error}."
                )))
            }),
            Err(None) => Err(failed(connection_lost_at(&self.target, method))),
            Err(Some(error)) => Err(failed(error)),
        }
    }

    /// Closes the Connection.
    pub(super) fn close(mut self) {
        self.runtime.block_on(self.connection.close());
    }
}

/// `daemon start`.
pub(super) fn start(
    machine: &Machine<'_>,
    keep_alive: bool,
    json: bool,
    human: &Human,
) -> ExitCode {
    report_start(machine, machine.start(keep_alive), json, human)
}

fn report_start(
    machine: &Machine<'_>,
    started: Result<(bool, DaemonState), Failure>,
    json: bool,
    human: &Human,
) -> ExitCode {
    match started {
        Ok((started, daemon)) => {
            if json {
                output::json(&machine.status_of(Some(&daemon)));
            } else {
                let verb = if started { "started" } else { "already ran" };
                output::line(&format!(
                    "The Daemon of major {} {verb}: {}",
                    machine.major(),
                    describe(&daemon)
                ));
            }
            ExitCode::SUCCESS
        }
        Err(failure) => failure.print(json, human),
    }
}

/// `daemon stop`.
pub(super) fn stop(machine: &Machine<'_>, json: bool, human: &Human) -> ExitCode {
    match machine.stop(&runtime()) {
        Ok(stopped) => {
            report_stop(machine, json, stopped.as_ref());
            ExitCode::SUCCESS
        }
        Err(failure) => failure.print(json, human),
    }
}

fn report_stop(machine: &Machine<'_>, json: bool, stopped: Option<&DaemonStopping>) {
    if json {
        output::json(&machine.status_of(None));
        return;
    }
    match stopped {
        Some(stopped) => output::line(&format!(
            "The Daemon of major {} stopped, and its {} live Runs with it",
            machine.major(),
            stopped.live_runs
        )),
        None => output::line(&format!("No Daemon of major {} runs", machine.major())),
    }
}

/// `daemon restart`: stops the running Daemon, then starts the pick.
pub(super) fn restart(
    machine: &Machine<'_>,
    keep_alive: bool,
    json: bool,
    human: &Human,
) -> ExitCode {
    let restarted = machine.restart(&runtime(), keep_alive);
    report_start(machine, restarted, json, human)
}

/// `daemon status`.
pub(super) fn status(machine: &Machine<'_>, json: bool, human: &Human) -> ExitCode {
    let daemon = match machine.connect(false, Product::Collie) {
        Ok(Some(mut connected)) => {
            let status = connected.call::<DaemonState>("daemon.status", &serde_json::json!({}));
            connected.close();
            match status {
                Ok(status) => Some(status),
                Err(failure) => return failure.print(json, human),
            }
        }
        Ok(None) => None,
        Err(failure) => return failure.print(json, human),
    };
    let service = machine.files().service().ok().flatten();
    if json {
        output::json(&machine.status_of(daemon.as_ref()));
    } else {
        match &daemon {
            Some(status) => output::line(&format!(
                "The Daemon of major {}: {}",
                machine.major(),
                describe(status)
            )),
            None => output::line(&format!("No Daemon of major {} runs", machine.major())),
        }
        if let Some(service) = &service {
            output::line(&describe_service(service));
        }
    }
    ExitCode::SUCCESS
}

/// `daemon health`: whether the Daemon is ready, or live when `live`.
pub(super) fn health(machine: &Machine<'_>, live: bool, json: bool, human: &Human) -> ExitCode {
    let daemon = match machine.health() {
        Ok(daemon) => daemon,
        Err(failure) => return failure.print(json, human),
    };
    let probe = if live {
        HealthProbe::Live
    } else {
        HealthProbe::Ready
    };
    let healthy = daemon.as_ref().is_some_and(|daemon| match probe {
        HealthProbe::Live => daemon.live,
        HealthProbe::Ready => daemon.ready,
    });
    if json {
        output::json(&DaemonHealthOutput {
            probe,
            healthy,
            daemon,
        });
    } else {
        let major = machine.major();
        output::line(&match (&daemon, probe) {
            (None, _) => format!("No Daemon of major {major} answers"),
            (Some(_), HealthProbe::Live) if healthy => {
                format!("The Daemon of major {major} is live")
            }
            (Some(_), HealthProbe::Live) => format!("The Daemon of major {major} is not live"),
            (Some(_), HealthProbe::Ready) if healthy => {
                format!("The Daemon of major {major} is ready to take a run")
            }
            (Some(daemon), HealthProbe::Ready) => format!(
                "The Daemon of major {major} is not ready to take a run: {}",
                daemon
                    .unready
                    .iter()
                    .map(|reason| match reason {
                        Unready::Draining => "it drains",
                        Unready::RunStateNotWritable => "its run state cannot be written",
                        Unready::BrowsersMissing => "a browser it uses is not installed",
                        Unready::GovernorLastResort => {
                            "its memory stayed critical at the governor's floor"
                        }
                        Unready::StorageCritical => {
                            "the filesystem holding its run state is at the critical storage level"
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        });
    }
    if healthy {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn describe(status: &DaemonState) -> String {
    let idle = if status.kept_alive {
        "kept alive".to_owned()
    } else {
        format!(
            "stops after {} s with no Client",
            status.idle_timeout / 1000
        )
    };
    format!(
        "{} {} (PID {}) at {}, {} Clients, {} live Runs, {idle}",
        status.product.name(),
        status.product_version,
        status.pid,
        status.endpoint,
        status.clients,
        status.live_runs,
    )
}

/// What `daemon status` and `daemon install` say of `service`.
pub(super) fn describe_service(service: &InstalledService) -> String {
    match (&service.socket, service.manager) {
        (Some(socket), ServiceManager::Launchd) => format!(
            "Installed as the launch agent {}: the first connection to {} starts the Daemon",
            service.name,
            socket.display()
        ),
        (Some(socket), _) => format!(
            "Installed as the systemd user units {}: the first connection to {} starts the Daemon",
            service.name,
            socket.display()
        ),
        (None, _) => format!(
            "Installed as the logon task {}, which starts the Daemon at each logon",
            service.name
        ),
    }
}

/// Wall time now on `clock`.
pub(super) fn now_of(clock: Clock) -> jiff::Timestamp {
    clock.timestamp()
}

/// A runtime of its own for a command's blocking step: what its system Clock
/// waits on.
pub(super) fn runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the OS gives the runtime its thread")
}
