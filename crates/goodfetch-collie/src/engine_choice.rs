//! Which engine a connection reaches (ADRs 0024, 0078, 0083 and 0098).
//! [`EngineChoice::Auto`], the default, reaches the remote Daemon
//! `GOODFETCH_URL` names with `GOODFETCH_TOKEN`'s token, else the Daemon of
//! the SDK's major running in the Goodfetch home, else the linked engine.
//! [`EngineChoice::Linked`] and [`EngineChoice::Daemon`] choose one of the
//! two, and [`EngineChoice::Remote`] a remote Daemon, whatever the
//! environment says; there is no `GOODFETCH_ENGINE`. A program linking the
//! engine never starts the Daemon, since it cannot run as one (ADR 0098).
//! When the Daemon of the home refuses it by Product or protocol version
//! and cannot hand over, [`EngineChoice::Auto`] links its engine in the
//! Daemon's place, which [`EngineInfo::fallback`] says why
//! ([`crate::linked`]).
//!
//! A remote Daemon's address is `wss://<host>[:<port>]` (default port 443)
//! or `ws://` on loopback with an explicit port, reached over WebSocket with
//! the subprotocol `goodfetch.v<major>` (ADR 0049; spec #606's Transports):
//! plain `ws://` stays restricted to loopback so a token never crosses the
//! network in the clear. A
//! token goes into `hello` alone, never into a log, an error, a `Debug`
//! output or [`EngineInfo`] (ADR 0067).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use goodfetch_collie_client::transport::Endpoint;
use goodfetch_collie_client::{Error, ErrorCode};
use goodfetch_engine::Channel;
use goodfetch_engine::home::Home;
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product, ProtocolVersion};
use goodfetch_protocol::connection::{DaemonEndpoint, ProductVersion};
use goodfetch_protocol::daemon::DaemonToken;
use goodfetch_protocol::settings::{TOKEN_VARIABLE, URL_VARIABLE};

use crate::discovery::{
    self, AutoStartPolicy, DiscoveredDaemon, DiscoveryPolicy, RemoteValidationError,
    ValidatedRemote,
};

/// The engine a connection reaches, which
/// [`ConnectOptions::engine`](crate::ConnectOptions::engine) sets.
#[derive(Clone, Debug, Default)]
pub enum EngineChoice {
    /// The remote Daemon `GOODFETCH_URL` names, else the Daemon running in
    /// the Goodfetch home, else the linked engine.
    #[default]
    Auto,
    /// The engine linked into the program, which the connection starts in
    /// its own process.
    Linked,
    /// The Daemon of the SDK's major running in the Goodfetch home, which
    /// the connection never starts (ADR 0098).
    Daemon,
    /// A remote Daemon: an Exposed Daemon or Goodfetch Cloud.
    Remote(RemoteDaemon),
}

/// A remote Daemon and the token its `hello` takes, which nothing the SDK
/// shows holds: its `Debug` output shows neither, as the URL may hold a
/// credential until the connection refuses it.
#[derive(Clone)]
pub struct RemoteDaemon {
    url: String,
    token: DaemonToken,
}

impl RemoteDaemon {
    /// The remote Daemon at `url`, `ws://` with a loopback IP address or
    /// `localhost` and a port, such as `ws://127.0.0.1:7878`, which takes
    /// `token`. The connection checks `url`, and refuses one that names no
    /// such address with `setting_invalid`.
    #[must_use]
    pub fn new(url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            token: DaemonToken::new(token),
        }
    }
}

impl fmt::Debug for RemoteDaemon {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemoteDaemon")
            .finish_non_exhaustive()
    }
}

/// How the engine a connection reached is reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EngineKind {
    /// The engine linked into the program, which the connection started.
    Linked,
    /// The Daemon of this machine.
    Daemon,
    /// A remote Daemon.
    Remote,
}

impl EngineKind {
    /// Its name, as the other SDKs' `engine().kind` gives it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linked => "linked",
            Self::Daemon => "daemon",
            Self::Remote => "remote",
        }
    }
}

impl fmt::Display for EngineKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The engine a connection reached, fixed when it opened (G6). It never
/// holds a Daemon's token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineInfo {
    /// How it is reached.
    pub kind: EngineKind,
    /// The engine's Product: Foxhound's serves a Collie connection too
    /// (ADR 0095).
    pub product: Product,
    /// The engine's Product version, reported, never compared (ADR 0090).
    pub version: ProductVersion,
    /// The protocol version `major.minor` it speaks.
    pub protocol_version: ProtocolVersion,
    /// The project file the connection read and carries to the engine
    /// (ADR 0083), as found or named, or `None` when it read none.
    pub project_file: Option<PathBuf>,
    /// The Goodfetch home the engine runs in, or `None` for a remote
    /// Daemon, whose home is its own machine's.
    pub home: Option<PathBuf>,
    /// The engine executable the connection started, or `None` when it
    /// started none, as for the linked engine or a Daemon.
    pub engine_path: Option<PathBuf>,
    /// Where a Daemon was reached: a remote one's URL, or this machine's
    /// socket path or loopback address; `None` for the linked engine.
    pub url: Option<String>,
    /// Why `auto` reached another engine than the Daemon it found, and what
    /// to do; `None` when it reached the one it chose.
    pub fallback: Option<EngineFallback>,
}

/// Why `auto` reached another engine than the Daemon it found (ADR 0098).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineFallback {
    /// Why the Daemon was not reached.
    pub cause: String,
    /// What to do so it is.
    pub fix: String,
}

/// The engine chosen, before `hello`.
pub(crate) enum Reach {
    /// The linked engine, which the connection starts.
    Linked,
    /// A Daemon, of this machine or remote.
    Daemon(DaemonReach),
}

/// A Daemon chosen: where it listens and the token its `hello` takes.
pub(crate) struct DaemonReach {
    pub(crate) token: DaemonToken,
    whose: Whose,
}

/// Whose Daemon a connection reaches.
enum Whose {
    /// The one running in the Goodfetch home, with its process ID and the
    /// endpoint its runtime file names.
    Home { pid: u32, endpoint: DaemonEndpoint },
    /// A remote one, validated by [`crate::discovery::ValidatedRemote`].
    Remote(ValidatedRemote),
}

impl DaemonReach {
    /// Where the connection reaches it: the endpoint of the Daemon running
    /// in the home, or a remote one's WebSocket.
    pub(crate) fn endpoint(&self) -> Endpoint {
        match &self.whose {
            Whose::Home { endpoint, .. } => Endpoint::Daemon(endpoint.clone()),
            Whose::Remote(remote) => remote.endpoint(),
        }
    }

    /// Its kind.
    pub(crate) fn kind(&self) -> EngineKind {
        match self.whose {
            Whose::Home { .. } => EngineKind::Daemon,
            Whose::Remote(_) => EngineKind::Remote,
        }
    }

    /// The process ID of the Daemon running in the home; `None` for a
    /// remote Daemon.
    pub(crate) fn pid(&self) -> Option<u32> {
        match self.whose {
            Whose::Home { pid, .. } => Some(pid),
            Whose::Remote(_) => None,
        }
    }

    /// The Goodfetch home it runs in, as [`EngineInfo::home`] gives it:
    /// `home`, whose Daemon it is, or `None` for a remote Daemon.
    pub(crate) fn home(&self, home: Option<&Home>) -> Option<PathBuf> {
        match self.whose {
            Whose::Home { .. } => home.map(|home| home.root().to_owned()),
            Whose::Remote(_) => None,
        }
    }

    /// Where it listens, as [`EngineInfo::url`] gives it.
    pub(crate) fn url(&self) -> String {
        match &self.whose {
            Whose::Home { endpoint, .. } => endpoint.to_string(),
            Whose::Remote(remote) => remote.url.clone(),
        }
    }

    /// The remote Daemon's source, `engine` or `GOODFETCH_URL`; `None` for
    /// the Daemon running in the home.
    fn remote_source(&self) -> Option<&'static str> {
        match &self.whose {
            Whose::Home { .. } => None,
            Whose::Remote(remote) => Some(remote.source),
        }
    }

    /// What fails the connect when opening the connection failed with
    /// `error` before `hello` was answered: `daemon_unreachable` when
    /// nothing answered where it listens, a remote one opened no WebSocket,
    /// or it closed the connection before it answered, as a Daemon does
    /// for a token it does not take; `error` itself otherwise. `home` is
    /// the one whose Daemon it is, and `version` the client's Product
    /// version.
    pub(crate) fn unreached(
        &self,
        error: Error,
        home: Option<&Home>,
        version: &ProductVersion,
    ) -> Error {
        let closed = error.code() == ErrorCode::CLOSED;
        if !closed && error.code() != ErrorCode::CONNECTION_LOST {
            return error;
        }
        let url = self.url();
        let (message, fix) = match (&self.whose, closed) {
            (_, true) => (
                format!(
                    "The Daemon at {url} closed the connection before it answered hello, as one does for a token it does not take"
                ),
                match self.remote_source() {
                    Some(URL_VARIABLE) => {
                        format!("Set {TOKEN_VARIABLE} to the token the Daemon at {url} takes.")
                    }
                    Some(_) => format!("Give `engine` the token the Daemon at {url} takes."),
                    None => format!(
                        "Restart the Daemon with `daemon restart`, which writes a new runtime file{}.",
                        home.map_or_else(String::new, |home| format!(
                            " in {}",
                            home.root().display()
                        ))
                    ),
                },
            ),
            (Whose::Remote(remote), false) => (
                format!(
                    "No Daemon at {url}, which {} names, opened a WebSocket of subprotocol {}: nothing listens there, it refused the handshake, or it speaks another protocol major",
                    remote.source,
                    PROTOCOL_VERSION.websocket_subprotocol()
                ),
                format!(
                    "Start the Daemon {url} names with an engine of this SDK's Product version {version}, reach it through a forwarder that listens on loopback, such as an SSH tunnel, or leave `engine` at `Auto` with {URL_VARIABLE} unset to use this machine's engine."
                ),
            ),
            (Whose::Home { .. }, false) => (
                format!(
                    "Nothing answers at {url}, where the Daemon's runtime file says it listens"
                ),
                "Restart the Daemon with `daemon restart`.".to_owned(),
            ),
        };
        Error::daemon_unreachable(message, fix)
    }
}

/// Chooses the engine `choice` names for a connection whose engine is
/// `product`'s at `version`, reading `GOODFETCH_URL` and `GOODFETCH_TOKEN`
/// of `environment` at `Auto` alone, and the runtime file of the Daemon of
/// `home`.
///
/// # Errors
///
/// `setting_invalid` when a remote Daemon's URL names neither a `wss://`
/// address nor a loopback `ws://` address, or `GOODFETCH_URL` comes without
/// `GOODFETCH_TOKEN`;
/// `daemon_unreachable` when `choice` is `Daemon` and none runs, or the
/// Daemon's runtime file cannot be read.
pub(crate) fn reach(
    choice: EngineChoice,
    environment: &BTreeMap<OsString, OsString>,
    home: Option<&Home>,
    product: Product,
    version: &ProductVersion,
) -> Result<Reach, Error> {
    let ca_file = ca_file_of(environment);
    match choice {
        EngineChoice::Linked => Ok(Reach::Linked),
        EngineChoice::Remote(remote) => {
            let validated =
                ValidatedRemote::from_explicit(remote.url, remote.token, "engine", ca_file)
                    .map_err(RemoteValidationError::into_sdk_error)?;
            Ok(Reach::Daemon(DaemonReach::from_remote(validated)))
        }
        EngineChoice::Daemon => {
            let Some(home) = home else {
                return Err(Error::daemon_unreachable(
                    "No Goodfetch home names where the Daemon is found".to_owned(),
                    "Set GOODFETCH_HOME to the Goodfetch home, or a home folder the OS knows."
                        .to_owned(),
                ));
            };
            let found = discovery::discover_with_policy(
                DiscoveryPolicy {
                    auto_start: AutoStartPolicy::Forbidden,
                    check_remote_env: false,
                },
                environment,
                RemoteValidationError::into_sdk_error,
                || running(home, version),
                || unreachable!("invariant: linked SDK never auto-starts a Daemon"),
            )?;
            match found {
                Some(DiscoveredDaemon::Local(daemon)) => Ok(Reach::Daemon(daemon)),
                Some(DiscoveredDaemon::Remote(remote)) => {
                    Ok(Reach::Daemon(DaemonReach::from_remote(remote)))
                }
                None => Err(none_running(home, product, version)),
            }
        }
        EngineChoice::Auto => {
            let found = discovery::discover_with_policy(
                DiscoveryPolicy {
                    auto_start: AutoStartPolicy::Forbidden,
                    check_remote_env: true,
                },
                environment,
                RemoteValidationError::into_sdk_error,
                || match home {
                    Some(home) => running(home, version),
                    None => Ok(None),
                },
                || unreachable!("invariant: linked SDK never auto-starts a Daemon"),
            )?;
            Ok(match found {
                Some(DiscoveredDaemon::Remote(remote)) => {
                    Reach::Daemon(DaemonReach::from_remote(remote))
                }
                Some(DiscoveredDaemon::Local(daemon)) => Reach::Daemon(daemon),
                None => Reach::Linked,
            })
        }
    }
}

impl DaemonReach {
    fn from_remote(remote: ValidatedRemote) -> Self {
        Self {
            token: remote.token.clone(),
            whose: Whose::Remote(remote),
        }
    }

    pub(crate) fn from_runtime_file(found: goodfetch_protocol::daemon::DaemonRuntimeFile) -> Self {
        Self {
            token: found.token,
            whose: Whose::Home {
                pid: found.pid,
                endpoint: found.endpoint,
            },
        }
    }
}

/// Extra PEM CA bundle named by `SSL_CERT_FILE` in `environment`, if set.
#[cfg(feature = "executable")]
pub(crate) use crate::discovery::ca_file_of;

#[cfg(not(feature = "executable"))]
use crate::discovery::ca_file_of;

/// The Daemon of `version`'s major running in `home`, whose runtime file
/// names it and which holds its serving lock; `None` when none runs.
///
/// # Errors
///
/// `daemon_unreachable` when its files cannot be read.
pub(crate) fn running(home: &Home, version: &ProductVersion) -> Result<Option<DaemonReach>, Error> {
    discovery::running_local_daemon(home, version)
        .map(|found| found.map(DaemonReach::from_runtime_file))
        .map_err(|error| discovery::unreadable_runtime_file_error(home, version, &error))
}

/// `daemon_unreachable` for `Daemon` when none of `version`'s major runs in
/// `home`: a program linking the engine never starts one (ADR 0098), so
/// its fix installs the Product's executable at `version` and starts it.
fn none_running(home: &Home, product: Product, version: &ProductVersion) -> Error {
    let executable = product.executable_name();
    Error::daemon_unreachable(
        format!(
            "No Daemon of {} {} runs in {}, and a program linking the engine starts none",
            product.name(),
            version,
            home.root().display()
        ),
        format!(
            "Install {}'s executable at {version} (`{}`), start the Daemon with `{executable} daemon start`, then connect again; or leave `engine` at `Auto` to link the engine.",
            product.name(),
            Channel::CratesIo.install_command(product)
        ),
    )
}

#[cfg(test)]
mod tests;
