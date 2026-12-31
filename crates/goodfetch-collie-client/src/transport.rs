//! Every byte stream the client opens to an engine, taken from a network
//! value (ADR 0060): the OS's, or the in-memory one through which tests and
//! each Product's SDK crate reach an engine in the same process. On the OS's
//! network an Attached engine is a child process the client starts and
//! talks to over its stdio; a Daemon is the Unix socket or loopback TCP
//! address its endpoint names (ADR 0024), never a named pipe; an Exposed
//! Daemon is a WebSocket on loopback TCP (ADR 0049). This is the
//! one module on the client side that opens a socket or starts a process
//! (spec #606). An Attached engine's stderr is never the program's: each
//! line it writes is logged at warning and its last 64 KiB kept, which
//! `engine_exited` carries with how it ended (ADR 0078).

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;

use goodfetch_protocol::cli::ATTACHED_ENGINE;
use goodfetch_protocol::connection::{DaemonEndpoint, EngineExitedDetails};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, BufReader};
use tokio::process::Child;
#[cfg(not(windows))]
use tokio::process::ChildStderr;
use tokio::sync::oneshot;
use tokio_rustls::TlsConnector;

use crate::logging;

mod websocket;

/// The most of an Attached engine's stderr `engine_exited` carries (ADR
/// 0078).
const STDERR_TAIL_BYTES: usize = 64 * 1024;

/// How a Connection's engine ended, once it has.
pub(crate) type Exit = Pin<Box<dyn Future<Output = EngineExitedDetails> + Send>>;

/// One Connection's bytes, both ways.
pub struct Link {
    reader: Box<dyn AsyncRead + Send + Unpin>,
    writer: Box<dyn AsyncWrite + Send + Unpin>,
    exit: Option<Exit>,
}

impl Link {
    /// The Connection that reads from `reader` and writes to `writer`.
    pub fn new(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        Self {
            reader: Box::new(reader),
            writer: Box::new(writer),
            exit: None,
        }
    }

    /// The same Connection to an engine that ending ends it, as an Attached
    /// or a linked engine does, and `exit` tells how once it has: when the
    /// engine ends the Connection before the Client closes it, each call
    /// still unanswered, and every later one, fails with `engine_exited`
    /// and what `exit` yields (ADR 0078).
    ///
    /// ```
    /// use goodfetch_collie_client::transport::Link;
    /// use goodfetch_protocol::connection::EngineExitedDetails;
    ///
    /// let (client_end, _engine_end) = tokio::io::duplex(1024);
    /// let (reader, writer) = tokio::io::split(client_end);
    /// let ended = std::future::ready(EngineExitedDetails::without_evidence());
    /// let _link = Link::new(reader, writer).ending_with(ended);
    /// ```
    #[must_use]
    pub fn ending_with(
        mut self,
        exit: impl Future<Output = EngineExitedDetails> + Send + 'static,
    ) -> Self {
        self.exit = Some(Box::pin(exit));
        self
    }

    /// Its two directions, and how its engine ended when it is one that
    /// ending ends the Connection.
    pub(crate) fn split(
        self,
    ) -> (
        Box<dyn AsyncRead + Send + Unpin>,
        Box<dyn AsyncWrite + Send + Unpin>,
        Option<Exit>,
    ) {
        (self.reader, self.writer, self.exit)
    }
}

impl fmt::Debug for Link {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Link")
    }
}

/// What opens a Connection on an in-memory network: area 3's dialer, which
/// the engine's `transport` module hands out with the engine's end.
pub trait Dial: Send + Sync + 'static {
    /// Opens a Connection to the network's engine.
    ///
    /// # Errors
    ///
    /// When the engine no longer takes Connections.
    fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>>;
}

/// The network a Connection reaches its engine over.
#[derive(Clone)]
#[non_exhaustive]
pub enum Network {
    /// The OS's: processes, Unix sockets and loopback TCP.
    Os,
    /// An in-memory one, whose dialer reaches the one engine on it,
    /// whatever endpoint the Connection names.
    InMemory(Arc<dyn Dial>),
}

impl Network {
    /// The in-memory network `dial` opens Connections on.
    pub fn in_memory(dial: impl Dial) -> Self {
        Self::InMemory(Arc::new(dial))
    }
}

impl fmt::Debug for Network {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Os => formatter.write_str("Os"),
            Self::InMemory(_) => formatter.write_str("InMemory"),
        }
    }
}

/// Where an engine takes its Connection.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Endpoint {
    /// The engine on an in-memory network, which only that network reaches.
    InMemory,
    /// An Attached engine the Connection starts and owns.
    Attached(AttachedEngine),
    /// A running Daemon.
    Daemon(DaemonEndpoint),
    /// An Exposed Daemon, reached over WebSocket.
    Exposed(ExposedDaemon),
}

/// Host part of an [`ExposedDaemon`] address: a parsed IP literal or a
/// lowercase DNS hostname.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExposedHost {
    /// An IPv4 or IPv6 literal address.
    Ip(IpAddr),
    /// A lowercase DNS hostname.
    Name(String),
}

impl ExposedHost {
    /// Returns the parsed [`IpAddr`] when this host is an IP literal.
    #[must_use]
    pub const fn as_ip(&self) -> Option<IpAddr> {
        match self {
            Self::Ip(ip) => Some(*ip),
            Self::Name(_) => None,
        }
    }
}

impl fmt::Display for ExposedHost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(ip) => fmt::Display::fmt(ip, formatter),
            Self::Name(name) => formatter.write_str(name),
        }
    }
}

impl From<IpAddr> for ExposedHost {
    fn from(ip: IpAddr) -> Self {
        Self::Ip(ip)
    }
}

/// An Exposed Daemon's address, reached over WebSocket with the
/// subprotocol `goodfetch.v<major>` of the protocol version the client
/// speaks (ADR 0049; spec #606's Transports), its handshake carrying the
/// Daemon's own `Host` and `Origin` (`https://` over TLS, `http://` over
/// plain loopback `ws://`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExposedDaemon {
    /// The host to dial (typed IP address or lowercase DNS hostname).
    pub host: ExposedHost,
    /// The TCP port (443 when omitted on `wss://`).
    pub port: u16,
    /// The `host:port` (or bare `host` at port 443 over TLS) its URL names,
    /// lowercase, which its handshake carries.
    pub authority: String,
    /// Whether the connection uses TLS (`wss://`).
    pub tls: bool,
    /// Optional PEM bundle of extra trusted root certificates (`SSL_CERT_FILE`).
    pub ca_file: Option<PathBuf>,
}

/// Canonical error from [`ExposedDaemon::parse_remote_url`]: `why` explains the
/// refusal and `shown` says whether the URL is safe to echo in the error
/// message (false when it may hold credentials or query parameters).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteUrlError {
    /// Human-readable reason the URL was refused.
    pub why: &'static str,
    /// Whether the URL itself may appear in the formatted error message.
    pub shown: bool,
}

impl ExposedDaemon {
    /// Parses a remote Daemon URL (`wss://<host>[:<port>]` on any host, port 443
    /// when omitted, or loopback `ws://<address>:<port>`) into an [`ExposedDaemon`].
    ///
    /// # Errors
    ///
    /// Returns [`RemoteUrlError`] when the URL is invalid, carries credentials,
    /// path, query or fragment, uses an unsupported scheme, or names a
    /// non-loopback address over plain `ws://`.
    #[doc(hidden)]
    pub fn parse_remote_url(url: &str, ca_file: Option<PathBuf>) -> Result<Self, RemoteUrlError> {
        Self::parse_url(url, ca_file, false)
    }

    /// Parses a Group member's `advertise_url` into an [`ExposedDaemon`]
    /// address, accepting `wss://` / `https://` on any host and `ws://` /
    /// `http://` on loopback with an explicit port (ADRs 0049 and 0055).
    #[must_use]
    pub(crate) fn parse_advertise_url(url: &str, ca_file: Option<PathBuf>) -> Option<Self> {
        Self::parse_url(url, ca_file, true).ok()
    }

    /// Canonical parser shared by remote Daemon URLs (`allow_http = false`) and
    /// Group member `advertise_url` redirects (`allow_http = true`).
    fn parse_url(
        url: &str,
        ca_file: Option<PathBuf>,
        allow_http: bool,
    ) -> Result<Self, RemoteUrlError> {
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
        let is_tls = scheme.eq_ignore_ascii_case("wss")
            || (allow_http && scheme.eq_ignore_ascii_case("https"));
        if is_tls {
            let (host, port) = parse_tls_authority(authority)?;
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
            let typed_host = match lower.parse::<IpAddr>() {
                Ok(ip) => ExposedHost::Ip(ip),
                Err(_) => ExposedHost::Name(lower),
            };
            return Ok(Self {
                host: typed_host,
                port,
                authority: normalized,
                tls: true,
                ca_file,
            });
        }
        let is_plain = scheme.eq_ignore_ascii_case("ws")
            || (allow_http && scheme.eq_ignore_ascii_case("http"));
        if !is_plain {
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
        Ok(Self {
            host: ExposedHost::Ip(address.ip()),
            port: address.port(),
            authority: authority.to_ascii_lowercase(),
            tls: false,
            ca_file: None,
        })
    }
}

/// Splits a TLS authority (`host`, `host:port`, `[ipv6]`, `[ipv6]:port`) into
/// `(host_without_brackets, port)` with default port 443, validating IPv6
/// literals via [`IpAddr`].
fn parse_tls_authority(authority: &str) -> Result<(&str, u16), RemoteUrlError> {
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

/// A Product's executable, started as an Attached engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedEngine {
    /// The executable.
    pub executable: PathBuf,
    /// Its whole environment: it inherits none of the program's.
    pub environment: BTreeMap<OsString, OsString>,
}

/// An opened Connection, and the Attached engine's process when the
/// Connection started one.
pub(crate) struct Opened {
    pub(crate) link: Link,
    pub(crate) process: Option<Process>,
}

/// Failure opening a Group member's `advertise_url` over WebSocket (ADRs 0055
/// and 0060).
#[doc(hidden)]
#[derive(Debug)]
pub enum AdvertiseDialError {
    /// `advertise_url` is malformed or disallowed by transport policy.
    InvalidUrl,
    /// Opening the WebSocket stream failed with an I/O error.
    Io(io::Error),
}

impl fmt::Display for AdvertiseDialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl => formatter.write_str("invalid or disallowed advertise_url"),
            Self::Io(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for AdvertiseDialError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidUrl => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// Type-erased split async halves of an opened advertise-URL WebSocket link.
#[doc(hidden)]
pub type AdvertiseStream = (
    Box<dyn AsyncRead + Send + Unpin>,
    Box<dyn AsyncWrite + Send + Unpin>,
);

/// Parses `advertise_url` via [`ExposedDaemon::parse_advertise_url`] (with
/// optional `ca_file`) and opens the WebSocket link over `network`, returning
/// its split async reader and writer halves (ADRs 0055 and 0060).
pub(crate) async fn open_advertise_on(
    network: &Network,
    advertise_url: &str,
    ca_file: Option<PathBuf>,
) -> Result<AdvertiseStream, AdvertiseDialError> {
    let Some(exposed) = ExposedDaemon::parse_advertise_url(advertise_url, ca_file) else {
        return Err(AdvertiseDialError::InvalidUrl);
    };
    let opened = open(network, &Endpoint::Exposed(exposed))
        .await
        .map_err(AdvertiseDialError::Io)?;
    let (reader, writer, _exit) = opened.link.split();
    Ok((reader, writer))
}

/// Parses a Group member's `advertise_url` via
/// [`ExposedDaemon::parse_advertise_url`] (with optional `ca_file`) and opens
/// the WebSocket connection over [`Network::Os`] via [`open`], returning its
/// split async reader and writer halves (ADRs 0055 and 0060).
///
/// # Errors
///
/// Returns [`AdvertiseDialError::InvalidUrl`] when `advertise_url` is
/// malformed or disallowed, or [`AdvertiseDialError::Io`] when dialing fails.
///
/// # Cancel safety
///
/// Dropping the future closes the partially opened connection.
#[doc(hidden)]
pub async fn open_advertise_websocket(
    advertise_url: &str,
    ca_file: Option<PathBuf>,
) -> Result<AdvertiseStream, AdvertiseDialError> {
    open_advertise_on(&Network::Os, advertise_url, ca_file).await
}

/// Opens a Connection to the engine at `endpoint` over `network`. An
/// in-memory network reaches its one engine whatever the endpoint, so a
/// test stands it in for the OS's under the endpoint the code names.
///
/// # Errors
///
/// When the engine cannot be reached: an Attached engine's executable that
/// does not start, a Daemon's endpoint where nothing listens, an Exposed
/// Daemon's WebSocket whose handshake fails, an in-memory network whose
/// engine is gone, or the in-memory endpoint on the OS's network.
///
/// # Cancel safety
///
/// Dropping the future closes what it was opening, and kills an Attached
/// engine it started.
pub(crate) async fn open(network: &Network, endpoint: &Endpoint) -> io::Result<Opened> {
    match (network, endpoint) {
        (Network::InMemory(dial), _) => Ok(Opened {
            link: dial.dial().await?,
            process: None,
        }),
        #[cfg(not(windows))]
        (Network::Os, Endpoint::Attached(engine)) => attached(engine),
        #[cfg(windows)]
        (Network::Os, Endpoint::Attached(engine)) => attached(engine).await,
        (Network::Os, Endpoint::Daemon(endpoint)) => Ok(Opened {
            link: daemon(endpoint).await?,
            process: None,
        }),
        (Network::Os, Endpoint::Exposed(exposed)) => Ok(Opened {
            link: websocket::open(tcp_exposed(exposed).await?, exposed).await?,
            process: None,
        }),
        (Network::Os, Endpoint::InMemory) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the in-memory endpoint is on no OS network",
        )),
    }
}

/// Starts `engine` with exactly its environment, in a process group of its
/// own so a signal sent to the program's group never reaches it, killed if
/// the Connection is dropped with it still running (spec #606), its stderr
/// piped and never inherited.
#[cfg(not(windows))]
fn attached(engine: &AttachedEngine) -> io::Result<Opened> {
    let mut command = tokio::process::Command::new(&engine.executable);
    command
        .arg(ATTACHED_ENGINE)
        .env_clear()
        .envs(&engine.environment)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0060: the client's transport module starts the Attached engine it talks to"
    )]
    let mut child = command.spawn()?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(io::Error::other("the Attached engine's stdio is not piped"));
    };
    let stderr = child.stderr.take();
    Ok(opened_attached(child, stdout, stdin, stderr))
}

/// Starts `engine` on Windows over three overlapped named pipes registered on
/// Tokio's IOCP driver (`stdin`, `stdout`, `stderr`) so child stdio never
/// occupies Tokio's blocking thread pool (#3498): with `blocking: 1`
/// (`governor.blocking_threads = 1`), Tokio's default `Stdio::piped()` wraps
/// each pipe in blocking-pool I/O, letting pending reads starve writes.
#[cfg(windows)]
async fn attached(engine: &AttachedEngine) -> io::Result<Opened> {
    /// `CREATE_NEW_PROCESS_GROUP`: Ctrl+C sent to the program's group
    /// never reaches the engine.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let prefix = format!(
        r"\\.\pipe\goodfetch-attached-{}-{:032x}",
        std::process::id(),
        random_pipe_token()?
    );
    let (stdin_server, stdin_child) = attached_pipe(&format!("{prefix}-in"), true)?;
    let (stdout_server, stdout_child) = attached_pipe(&format!("{prefix}-out"), false)?;
    let (stderr_server, stderr_child) = attached_pipe(&format!("{prefix}-err"), false)?;
    // Each child end is already open, so `connect()` completes immediately
    // (`ERROR_PIPE_CONNECTED`) and leaves the server end ready for IOCP I/O.
    stdin_server.connect().await?;
    stdout_server.connect().await?;
    stderr_server.connect().await?;

    let mut command = tokio::process::Command::new(&engine.executable);
    command
        .arg(ATTACHED_ENGINE)
        .env_clear()
        .envs(&engine.environment)
        .stdin(Stdio::from(stdin_child))
        .stdout(Stdio::from(stdout_child))
        .stderr(Stdio::from(stderr_child))
        .kill_on_drop(true)
        .creation_flags(CREATE_NEW_PROCESS_GROUP);
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0060: the client's transport module starts the Attached engine it talks to"
    )]
    let child = command.spawn()?;
    Ok(opened_attached(
        child,
        stdout_server,
        stdin_server,
        Some(stderr_server),
    ))
}

#[cfg(windows)]
fn attached_pipe(name: &str, parent_writes: bool) -> io::Result<(AttachedPipe, std::fs::File)> {
    use std::os::windows::fs::OpenOptionsExt as _;

    use tokio::net::windows::named_pipe::ServerOptions;

    /// Win32 `GENERIC_READ` (`Win32::Foundation::GENERIC_READ`).
    const GENERIC_READ: u32 = 0x8000_0000;
    /// Win32 `GENERIC_WRITE` (`Win32::Foundation::GENERIC_WRITE`).
    const GENERIC_WRITE: u32 = 0x4000_0000;
    /// Win32 `FILE_READ_ATTRIBUTES` (`Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES`).
    /// Matches Rust `std::sys::process::windows::child_pipe` so child handle
    /// attribute/pipe-state queries succeed on write-only stdout/stderr pipes.
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    /// Win32 `SECURITY_SQOS_PRESENT` (`Win32::Storage::FileSystem::SECURITY_SQOS_PRESENT`).
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    /// Win32 `SECURITY_ANONYMOUS` (`Win32::Storage::FileSystem::SECURITY_ANONYMOUS`).
    /// Prevents pipe impersonation of the client's security context.
    const SECURITY_ANONYMOUS: u32 = 0x0000_0000;

    let server = ServerOptions::new()
        .access_inbound(!parent_writes)
        .access_outbound(parent_writes)
        .first_pipe_instance(true)
        .max_instances(1)
        .reject_remote_clients(true)
        .create(name)?;
    let access_mode = if parent_writes {
        GENERIC_READ | FILE_READ_ATTRIBUTES
    } else {
        GENERIC_WRITE | FILE_READ_ATTRIBUTES
    };
    // Synchronous handle matching standard Windows child stdio; `Command`
    // duplicates it as inheritable and drops this parent copy after `spawn`.
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0060: opens the child end of the Attached engine's named pipe"
    )]
    let child_end = std::fs::OpenOptions::new()
        .access_mode(access_mode)
        .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS)
        .open(name)?;
    Ok((server, child_end))
}

#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[cfg(windows)]
fn random_pipe_token() -> io::Result<u128> {
    let mut bytes = [0_u8; 16];
    let provider = ring_provider();
    provider
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("CSPRNG failed to generate Windows named-pipe token"))?;
    Ok(u128::from_be_bytes(bytes))
}

fn opened_attached(
    child: Child,
    stdout: impl AsyncRead + Send + Unpin + 'static,
    stdin: impl AsyncWrite + Send + Unpin + 'static,
    stderr: Option<AttachedStderr>,
) -> Opened {
    let (exited, exit) = oneshot::channel();
    // A watch that ends without telling, its runtime shut down, leaves no
    // evidence.
    let exit = async {
        exit.await
            .unwrap_or_else(|_| EngineExitedDetails::without_evidence())
    };
    Opened {
        link: Link::new(stdout, stdin).ending_with(exit),
        process: Some(Process {
            child,
            stderr,
            exited,
        }),
    }
}

/// A Connection to the Daemon at `endpoint`.
async fn daemon(endpoint: &DaemonEndpoint) -> io::Result<Link> {
    match endpoint {
        #[cfg(unix)]
        DaemonEndpoint::Unix(path) => {
            #[expect(
                clippy::disallowed_types,
                reason = "ADR 0060: the client's transport module is the one place on the client side that opens sockets"
            )]
            let stream = tokio::net::UnixStream::connect(path).await?;
            let (reader, writer) = stream.into_split();
            Ok(Link::new(reader, writer))
        }
        #[cfg(not(unix))]
        DaemonEndpoint::Unix(path) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} is a Unix socket, which this OS's Daemon never listens on",
                path.display()
            ),
        )),
        DaemonEndpoint::Tcp(address) => tcp(*address).await,
    }
}

/// A Connection's bytes over loopback TCP to `address`.
async fn tcp(address: SocketAddr) -> io::Result<Link> {
    #[expect(
        clippy::disallowed_types,
        reason = "ADR 0060: the client's transport module is the one place on the client side that opens sockets"
    )]
    let stream = tokio::net::TcpStream::connect(address).await?;
    stream.set_nodelay(true)?;
    let (reader, writer) = stream.into_split();
    Ok(Link::new(reader, writer))
}

/// A Connection's bytes over TCP (and TLS when `exposed.tls`) to `exposed`.
async fn tcp_exposed(exposed: &ExposedDaemon) -> io::Result<Link> {
    #[expect(
        clippy::disallowed_types,
        reason = "ADR 0060: the client's transport module is the one place on the client side that opens sockets"
    )]
    let stream = match &exposed.host {
        ExposedHost::Ip(ip) => {
            tokio::net::TcpStream::connect(SocketAddr::new(*ip, exposed.port)).await?
        }
        ExposedHost::Name(name) => {
            tokio::net::TcpStream::connect((name.as_str(), exposed.port)).await?
        }
    };
    stream.set_nodelay(true)?;
    if !exposed.tls {
        let (reader, writer) = stream.into_split();
        return Ok(Link::new(reader, writer));
    }
    let config = tls_client_config(exposed.ca_file.as_deref())?;
    let server_name = match &exposed.host {
        ExposedHost::Ip(ip) => ServerName::IpAddress((*ip).into()),
        ExposedHost::Name(name) => ServerName::try_from(name.clone()).map_err(io::Error::other)?,
    };
    let tls_stream = TlsConnector::from(Arc::new(config))
        .connect(server_name, stream)
        .await?;
    let (reader, writer) = tokio::io::split(tls_stream);
    Ok(Link::new(reader, writer))
}

/// Builds a rustls client config trusting `webpki-roots` plus any PEM certs in `ca_file`.
fn tls_client_config(ca_file: Option<&Path>) -> io::Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = ca_file {
        let certs = CertificateDer::pem_file_iter(path).map_err(io::Error::other)?;
        for cert in certs {
            let cert = cert.map_err(io::Error::other)?;
            roots.add(cert).map_err(io::Error::other)?;
        }
    }
    let provider = Arc::new(ring_provider());
    ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)
        .map(|builder| builder.with_root_certificates(roots).with_no_client_auth())
}

#[cfg(not(windows))]
type AttachedStderr = ChildStderr;
#[cfg(windows)]
#[expect(
    clippy::disallowed_types,
    reason = "ADR 0060: the client's transport module opens the Attached engine's pipes"
)]
type AttachedPipe = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(windows)]
type AttachedStderr = AttachedPipe;

/// An Attached engine's process.
pub(crate) struct Process {
    child: Child,
    stderr: Option<AttachedStderr>,
    exited: oneshot::Sender<EngineExitedDetails>,
}

impl Process {
    /// Logs each line the engine writes to its stderr at warning, never on
    /// the program's own stderr, for as long as it runs, then tells its
    /// Connection how it exited, with its stderr's last 64 KiB.
    pub(crate) async fn watch(mut self) {
        let tail = match self.stderr.take() {
            Some(stderr) => read_stderr(stderr).await,
            None => Tail::default(),
        };
        let (exit_code, signal) = match self.child.wait().await {
            Ok(status) => {
                tracing::debug!(target: logging::CLIENT, %status, "the Attached engine exited");
                (status.code(), signal_of(status))
            }
            Err(error) => {
                tracing::warn!(target: logging::CLIENT, %error, "the Attached engine's exit could not be read");
                (None, None)
            }
        };
        let _unheard = self.exited.send(EngineExitedDetails {
            exit_code,
            signal,
            stderr_tail: tail.text(),
        });
    }
}

/// Reads `stderr` until the engine closes it, logging each line at
/// warning, and a line longer than the tail in pieces as long, and keeps
/// its last bytes.
async fn read_stderr(stderr: AttachedStderr) -> Tail {
    let mut stderr = BufReader::new(stderr);
    let mut tail = Tail::default();
    let mut line = Vec::new();
    loop {
        let read = match stderr.fill_buf().await {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!(target: logging::CLIENT, %error, "the Attached engine's stderr could not be read");
                break;
            }
        };
        if read.is_empty() {
            break;
        }
        let ends = read.iter().position(|byte| *byte == b'\n');
        let taken = ends.map_or(read.len(), |at| at + 1);
        line.extend_from_slice(&read[..taken]);
        tail.push(&read[..taken]);
        stderr.consume(taken);
        if ends.is_some() || line.len() >= STDERR_TAIL_BYTES {
            log_stderr(&line);
            line.clear();
        }
    }
    if !line.is_empty() {
        log_stderr(&line);
    }
    tail
}

/// Logs the line `line` the Attached engine wrote to its stderr.
fn log_stderr(line: &[u8]) {
    let line = String::from_utf8_lossy(line.strip_suffix(b"\n").unwrap_or(line));
    tracing::warn!(target: logging::CLIENT, %line, "the Attached engine wrote to its stderr");
}

/// The last bytes an Attached engine wrote to its stderr.
#[derive(Default)]
struct Tail(VecDeque<u8>);

impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        self.0.extend(bytes);
        let over = self.0.len().saturating_sub(STDERR_TAIL_BYTES);
        self.0.drain(..over);
    }

    /// Its text, from the first character that starts in it: a cut may
    /// fall inside one, whose continuation bytes are `0b10xx_xxxx`.
    fn text(mut self) -> String {
        let bytes = self.0.make_contiguous();
        let start = bytes
            .iter()
            .position(|byte| byte & 0xC0 != 0x80)
            .unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }
}

/// The name of the signal that ended the process, such as `SIGKILL`, or
/// its number past the ones named here.
#[cfg(unix)]
fn signal_of(status: std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt as _;
    let signal = status.signal()?;
    let name = match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        libc::SIGSYS => "SIGSYS",
        other => return Some(format!("signal {other}")),
    };
    Some(name.to_owned())
}

/// No signal ends a process on this OS.
#[cfg(not(unix))]
fn signal_of(_status: std::process::ExitStatus) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::path::PathBuf;

    use super::{ExposedDaemon, ExposedHost};

    #[test]
    fn advertise_url_accepts_https_wss_and_loopback_http_ws() {
        let ca = Some(PathBuf::from("/tmp/ca.pem"));

        let tls = ExposedDaemon::parse_advertise_url("https://Group.Example:8443/", ca.clone())
            .expect("https advertise_url accepted");
        assert!(tls.tls);
        assert_eq!(tls.host, ExposedHost::Name("group.example".to_owned()));
        assert_eq!(tls.port, 8443);
        assert_eq!(tls.authority, "group.example:8443");
        assert_eq!(tls.ca_file, ca);

        let upper_tls = ExposedDaemon::parse_advertise_url("HTTPS://[2001:db8::1]", None)
            .expect("uppercase HTTPS IPv6 accepted");
        assert!(upper_tls.tls);
        assert_eq!(
            upper_tls.host,
            ExposedHost::Ip("2001:db8::1".parse::<IpAddr>().unwrap())
        );
        assert_eq!(upper_tls.port, 443);
        assert_eq!(upper_tls.authority, "[2001:db8::1]");

        let upper_wss = ExposedDaemon::parse_advertise_url("WSS://daemon.example:443", None)
            .expect("uppercase WSS accepted");
        assert!(upper_wss.tls);
        assert_eq!(upper_wss.authority, "daemon.example");

        let plain_80 = ExposedDaemon::parse_advertise_url("http://127.0.0.1:80", ca.clone())
            .expect("loopback http :80 accepted");
        assert!(!plain_80.tls);
        assert_eq!(
            plain_80.host,
            ExposedHost::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
        assert_eq!(plain_80.port, 80);
        assert_eq!(plain_80.authority, "127.0.0.1:80");
        assert_eq!(plain_80.ca_file, None);

        let ipv6_loopback = ExposedDaemon::parse_advertise_url("HTTP://[::1]:7878", None)
            .expect("loopback IPv6 HTTP accepted");
        assert!(!ipv6_loopback.tls);
        assert_eq!(
            ipv6_loopback.host,
            ExposedHost::Ip(IpAddr::V6(Ipv6Addr::LOCALHOST))
        );
        assert_eq!(ipv6_loopback.port, 7878);
        assert_eq!(ipv6_loopback.authority, "[::1]:7878");

        let plain_localhost = ExposedDaemon::parse_advertise_url("WS://LOCALHOST:80", None)
            .expect("uppercase WS localhost:80 accepted");
        assert!(!plain_localhost.tls);
        assert_eq!(
            plain_localhost.host,
            ExposedHost::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
        assert_eq!(plain_localhost.port, 80);
        assert_eq!(plain_localhost.authority, "localhost:80");
    }

    #[test]
    fn advertise_url_rejects_malformed_ipv6_non_loopback_and_extra_parts() {
        for bad in [
            "wss://[not-an-ip]",
            "https://[not-an-ip]:8443",
            "wss://[::1",
            "wss://",
            "ws://127.0.0.1",
            "http://127.0.0.1",
            "ws://[::1]",
            "ws://192.168.1.10:7878",
            "http://example.com:80",
            "ws://user:pass@127.0.0.1:7878",
            "wss://user@daemon.example",
            "wss://daemon.example/path",
            "wss://daemon.example?token=secret",
            "wss://daemon.example#frag",
            "ftp://127.0.0.1:7878",
            "not-a-url",
        ] {
            assert!(
                ExposedDaemon::parse_advertise_url(bad, None).is_none(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn parse_remote_url_rejects_http_and_https_schemes() {
        assert!(ExposedDaemon::parse_remote_url("https://daemon.example", None).is_err());
        assert!(ExposedDaemon::parse_remote_url("http://127.0.0.1:7878", None).is_err());
        assert!(ExposedDaemon::parse_remote_url("wss://[not-an-ip]", None).is_err());
        assert!(ExposedDaemon::parse_remote_url("ws://127.0.0.1:80", None).is_ok());
    }

    #[test]
    fn open_advertise_websocket_distinguishes_invalid_url_from_dial_io_error() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let invalid = super::open_advertise_websocket("ws://192.0.2.1:7878", None)
                .await
                .err()
                .expect("non-loopback ws:// must be rejected");
            assert!(matches!(invalid, super::AdvertiseDialError::InvalidUrl));

            let malformed = super::open_advertise_websocket("not-a-url", None)
                .await
                .err()
                .expect("malformed URL must be rejected");
            assert!(matches!(malformed, super::AdvertiseDialError::InvalidUrl));

            // Bind and immediately release an ephemeral loopback port so dialing fails with Io.
            #[expect(
                clippy::disallowed_types,
                reason = "ephemeral closed loopback port probe in transport unit test"
            )]
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            let url = format!("ws://127.0.0.1:{port}");
            let io_err = super::open_advertise_websocket(&url, None)
                .await
                .err()
                .expect("closed loopback port must fail with Io error");
            assert!(matches!(io_err, super::AdvertiseDialError::Io(_)));
        });
    }

    #[cfg(windows)]
    #[test]
    fn windows_attached_pipe_uses_csprng_token_and_transfers_bytes() {
        use std::io::{self, Read as _, Write as _};
        use std::num::NonZeroUsize;

        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        use super::{attached_pipe, random_pipe_token};

        let first = random_pipe_token().unwrap();
        let second = random_pipe_token().unwrap();
        assert_ne!(first, second, "CSPRNG named-pipe tokens must be distinct");

        let one = NonZeroUsize::MIN;
        let runtime = goodfetch_runtime::named(goodfetch_runtime::Threads {
            workers: Some(one),
            blocking: one,
        })
        .unwrap();

        runtime.block_on(async {
            let prefix = format!(
                r"\\.\pipe\goodfetch-attached-test-{}-{first:032x}",
                std::process::id()
            );
            let (mut stdin_server, mut child_in) =
                attached_pipe(&format!("{prefix}-in"), true).unwrap();
            let (mut stdout_server, mut child_out) =
                attached_pipe(&format!("{prefix}-out"), false).unwrap();
            stdin_server.connect().await.unwrap();
            stdout_server.connect().await.unwrap();

            // `FILE_READ_ATTRIBUTES` grants handle-attribute queries on
            // write-only child stdout/stderr pipes; NPFS rejects
            // `FileAttributeTagInfo` with `ERROR_INVALID_FUNCTION`, whereas
            // missing `FILE_READ_ATTRIBUTES` fails with `PermissionDenied`.
            if let Err(err) = child_out.metadata() {
                assert_ne!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied,
                    "write-only child pipe must allow FILE_READ_ATTRIBUTES queries: {err}"
                );
            }

            stdin_server.write_all(b"ping").await.unwrap();
            let mut from_parent = [0_u8; 4];
            child_in.read_exact(&mut from_parent).unwrap();
            assert_eq!(&from_parent, b"ping");

            child_out.write_all(b"pong").unwrap();
            let mut from_child = [0_u8; 4];
            stdout_server.read_exact(&mut from_child).await.unwrap();
            assert_eq!(&from_child, b"pong");
        });
    }
}
