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
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use goodfetch_collie_client::transport::{Endpoint, ExposedDaemon};
use goodfetch_collie_client::{Error, ErrorCode};
use goodfetch_engine::Channel;
use goodfetch_engine::daemon::files::DaemonFiles;
use goodfetch_engine::home::Home;
use goodfetch_engine::settings::deployment_variable;
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product, ProtocolVersion};
use goodfetch_protocol::connection::{DaemonEndpoint, ProductVersion};
use goodfetch_protocol::daemon::DaemonToken;
use goodfetch_protocol::settings::{SettingInvalidDetails, TOKEN_VARIABLE, URL_VARIABLE};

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
    /// A remote one, at `url`, which `source` named, `engine` or
    /// `GOODFETCH_URL`: an Exposed Daemon at `exposed`.
    Remote {
        url: String,
        source: &'static str,
        exposed: ExposedDaemon,
    },
}

impl DaemonReach {
    /// Where the connection reaches it: the endpoint of the Daemon running
    /// in the home, or a remote one's WebSocket.
    pub(crate) fn endpoint(&self) -> Endpoint {
        match &self.whose {
            Whose::Home { endpoint, .. } => Endpoint::Daemon(endpoint.clone()),
            Whose::Remote { exposed, .. } => Endpoint::Exposed(exposed.clone()),
        }
    }

    /// Its kind.
    pub(crate) fn kind(&self) -> EngineKind {
        match self.whose {
            Whose::Home { .. } => EngineKind::Daemon,
            Whose::Remote { .. } => EngineKind::Remote,
        }
    }

    /// The process ID of the Daemon running in the home; `None` for a
    /// remote Daemon.
    pub(crate) fn pid(&self) -> Option<u32> {
        match self.whose {
            Whose::Home { pid, .. } => Some(pid),
            Whose::Remote { .. } => None,
        }
    }

    /// The Goodfetch home it runs in, as [`EngineInfo::home`] gives it:
    /// `home`, whose Daemon it is, or `None` for a remote Daemon.
    pub(crate) fn home(&self, home: Option<&Home>) -> Option<PathBuf> {
        match self.whose {
            Whose::Home { .. } => home.map(|home| home.root().to_owned()),
            Whose::Remote { .. } => None,
        }
    }

    /// Where it listens, as [`EngineInfo::url`] gives it.
    pub(crate) fn url(&self) -> String {
        match &self.whose {
            Whose::Home { endpoint, .. } => endpoint.to_string(),
            Whose::Remote { url, .. } => url.clone(),
        }
    }

    /// The remote Daemon's source, `engine` or `GOODFETCH_URL`; `None` for
    /// the Daemon running in the home.
    fn remote_source(&self) -> Option<&'static str> {
        match self.whose {
            Whose::Home { .. } => None,
            Whose::Remote { source, .. } => Some(source),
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
            (Whose::Remote { source, .. }, false) => (
                format!(
                    "No Daemon at {url}, which {source} names, opened a WebSocket of subprotocol {}: nothing listens there, it refused the handshake, or it speaks another protocol major",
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
        EngineChoice::Remote(remote) => remote_reach(remote, "engine", ca_file),
        EngineChoice::Daemon => {
            let Some(home) = home else {
                return Err(Error::daemon_unreachable(
                    "No Goodfetch home names where the Daemon is found".to_owned(),
                    "Set GOODFETCH_HOME to the Goodfetch home, or a home folder the OS knows."
                        .to_owned(),
                ));
            };
            running(home, version)?
                .map(Reach::Daemon)
                .ok_or_else(|| none_running(home, product, version))
        }
        EngineChoice::Auto => {
            if let Some(remote) = remote_of_environment(environment)? {
                return remote_reach(remote, URL_VARIABLE, ca_file);
            }
            match home {
                Some(home) => Ok(running(home, version)?.map_or(Reach::Linked, Reach::Daemon)),
                None => Ok(Reach::Linked),
            }
        }
    }
}

/// Extra PEM CA bundle named by `SSL_CERT_FILE` in `environment`, if set.
pub(crate) fn ca_file_of(environment: &BTreeMap<OsString, OsString>) -> Option<PathBuf> {
    deployment_variable(environment, "SSL_CERT_FILE").map(PathBuf::from)
}

/// The remote Daemon `GOODFETCH_URL` names with `GOODFETCH_TOKEN`'s token;
/// `None` when it is unset or empty. Its URL is judged first, as the CLI
/// judges it.
fn remote_of_environment(
    environment: &BTreeMap<OsString, OsString>,
) -> Result<Option<RemoteDaemon>, Error> {
    let Some(url) = deployment_variable(environment, URL_VARIABLE) else {
        return Ok(None);
    };
    let url = url.to_string_lossy().into_owned();
    remote_address(&url, URL_VARIABLE, None)?;
    let Some(token) = deployment_variable(environment, TOKEN_VARIABLE) else {
        return Err(Error::setting_invalid(
            format!("{URL_VARIABLE} names a Daemon, and {TOKEN_VARIABLE} holds no token for it"),
            &SettingInvalidDetails {
                key: TOKEN_VARIABLE.to_owned(),
                layer: None,
                reason: format!("{URL_VARIABLE} names a Daemon, and it holds no token"),
                limit: None,
                fix: Some(format!(
                    "Set {TOKEN_VARIABLE} to the token the Daemon {URL_VARIABLE} names takes, or unset {URL_VARIABLE} to use this machine's engine."
                )),
            },
        ));
    };
    Ok(Some(RemoteDaemon::new(url, token.to_string_lossy())))
}

/// The remote Daemon `remote`, which `source` named, once its URL is
/// checked.
fn remote_reach(
    remote: RemoteDaemon,
    source: &'static str,
    ca_file: Option<PathBuf>,
) -> Result<Reach, Error> {
    let exposed = remote_address(&remote.url, source, ca_file)?;
    Ok(Reach::Daemon(DaemonReach {
        token: remote.token,
        whose: Whose::Remote {
            url: remote.url,
            source,
            exposed,
        },
    }))
}

/// Canonical error from [`parse_remote_url`]: `why` explains the refusal and
/// `shown` says whether the input URL is safe to echo (false when it may hold
/// credentials).
pub(crate) struct RemoteUrlError {
    pub(crate) why: &'static str,
    pub(crate) shown: bool,
}

/// Parses a remote Daemon URL (`wss://<host>[:<port>]` on any host, port 443
/// when omitted, or loopback `ws://<address>:<port>`) into an [`ExposedDaemon`].
pub(crate) fn parse_remote_url(
    url: &str,
    ca_file: Option<PathBuf>,
) -> Result<ExposedDaemon, RemoteUrlError> {
    let refused = |why: &'static str, shown: bool| RemoteUrlError { why, shown };
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(refused("is no URL", false));
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.contains(['@', '?', '#', '/']) {
        return Err(refused(
            "holds more than an address: a Daemon's address has no user, password, path, query or fragment, and its token goes in its own setting",
            false,
        ));
    }
    if scheme.eq_ignore_ascii_case("wss") {
        let (host, port) = parse_wss_authority(authority)?;
        let lower = host.to_ascii_lowercase();
        let bracketed = if lower.contains(':') {
            format!("[{lower}]")
        } else {
            lower.clone()
        };
        let normalized = if port == 443 {
            bracketed
        } else {
            format!("{bracketed}:{port}")
        };
        return Ok(ExposedDaemon {
            host: lower,
            port,
            authority: normalized,
            tls: true,
            ca_file,
        });
    }
    if !scheme.eq_ignore_ascii_case("ws") {
        return Err(refused(
            "names no Daemon: give wss://<host>[:<port>] or ws://<address>:<port>",
            true,
        ));
    }
    let no_port = || {
        refused(
            "has no port, where a ws:// Daemon's address has a port",
            true,
        )
    };
    let address = match authority.rsplit_once(':') {
        Some((host, port)) if host.eq_ignore_ascii_case("localhost") => port
            .parse::<u16>()
            .map(|port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
            .map_err(|_| no_port())?,
        Some(_) => authority.parse::<SocketAddr>().map_err(|_| {
            refused(
                "has no IP address or `localhost` with a port, such as ws://127.0.0.1:7878",
                true,
            )
        })?,
        None => return Err(no_port()),
    };
    if !address.ip().is_loopback() {
        return Err(refused(
            "names an address beyond loopback over plain ws://, where its token would cross the network in the clear: use wss:// or a loopback forwarder",
            true,
        ));
    }
    Ok(ExposedDaemon {
        host: address.ip().to_string(),
        port: address.port(),
        authority: authority.to_ascii_lowercase(),
        tls: false,
        ca_file: None,
    })
}

/// Splits a `wss://` authority (`host`, `host:port`, `[ipv6]`, `[ipv6]:port`)
/// into `(host_without_brackets, port)` with default port 443.
fn parse_wss_authority(authority: &str) -> Result<(&str, u16), RemoteUrlError> {
    let invalid = |why: &'static str| RemoteUrlError { why, shown: true };
    if authority.is_empty() {
        return Err(invalid("has no host"));
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(invalid("has an invalid IPv6 host"));
        };
        if ipv6.parse::<IpAddr>().is_err() {
            return Err(invalid("has an invalid IPv6 host"));
        }
        if tail.is_empty() {
            return Ok((ipv6, 443));
        }
        let Some(port_text) = tail.strip_prefix(':') else {
            return Err(invalid("has an invalid port"));
        };
        let port = port_text
            .parse::<u16>()
            .map_err(|_| invalid("has an invalid port"))?;
        return Ok((ipv6, port));
    }
    if let Some((host, port_text)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err(invalid("has no host"));
        }
        if host.contains(':') {
            return Err(invalid("has an invalid IPv6 host"));
        }
        let port = port_text
            .parse::<u16>()
            .map_err(|_| invalid("has an invalid port"))?;
        return Ok((host, port));
    }
    Ok((authority, 443))
}

/// The Exposed Daemon a remote Daemon's URL, which `source` gave, names:
/// `wss://<host>[:<port>]` (default port 443) or `ws://` with a loopback IP
/// address or `localhost` and a port, and nothing else, so no credential in
/// it reaches a log, an error or [`EngineInfo`].
///
/// # Errors
///
/// `setting_invalid` naming `source` otherwise, without the URL when it is
/// no URL or holds more than a scheme and an address: a user, a password,
/// a path, a query or a fragment, which may be a secret.
fn remote_address(
    url: &str,
    source: &str,
    ca_file: Option<PathBuf>,
) -> Result<ExposedDaemon, Error> {
    parse_remote_url(url, ca_file).map_err(|error| {
        let what = if error.shown {
            format!("{url} {}", error.why)
        } else {
            error.why.to_owned()
        };
        Error::setting_invalid(
            format!("{source} {what}"),
            &SettingInvalidDetails {
                key: source.to_owned(),
                layer: None,
                reason: what,
                limit: None,
                fix: Some(format!(
                    "Give {source} a TLS Daemon's address, wss://<host>[:<port>], or a loopback Daemon's address, ws://<address>:<port> (such as ws://127.0.0.1:7878)."
                )),
            },
        )
    })
}

/// The Daemon of `version`'s major running in `home`, whose runtime file
/// names it and which holds its serving lock; `None` when none runs.
///
/// # Errors
///
/// `daemon_unreachable` when its files cannot be read.
pub(crate) fn running(home: &Home, version: &ProductVersion) -> Result<Option<DaemonReach>, Error> {
    let files = DaemonFiles::of(home, version);
    match files.running() {
        Ok(found) => Ok(found.map(|found| DaemonReach {
            token: found.token,
            whose: Whose::Home {
                pid: found.pid,
                endpoint: found.endpoint,
            },
        })),
        Err(error) => {
            let file = files.runtime_file();
            Err(Error::daemon_unreachable(
                format!(
                    "The Daemon's runtime file {} cannot be read: {error}",
                    file.display()
                ),
                format!(
                    "Stop the Daemon with `daemon stop`, or remove {} when none runs, then connect again.",
                    file.display()
                ),
            ))
        }
    }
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
