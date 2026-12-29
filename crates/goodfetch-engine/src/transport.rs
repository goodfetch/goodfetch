//! Every connection the engine serves, taken from a network value (ADR
//! 0060): the OS's, or the in-memory network through which each Product's
//! SDK crate embeds its engine and its tests drive it, a public product
//! adapter. An Attached engine's one Connection is the OS's stdio, or the
//! one an in-memory dialer opens. A Daemon's Connections come from its
//! listener: a `0600` Unix socket on macOS and Linux, loopback TCP on
//! Windows (ADR 0024), or every Connection an in-memory dialer opens; a
//! Client of the Daemon connects to the endpoint its runtime file names. A
//! Daemon a service manager started at the first connection takes the
//! listening socket it was handed instead (launchd's, systemd's).
//! This is the only module that opens stdin, stdout, the protocol's sockets,
//! the Stub gateway's listener, the ops listener (ADR 0050), the peer
//! listener and peer links of a Daemon group (ADR 0055) and the Politeness
//! file's wake endpoints (a Unix socket on macOS and Linux, a named pipe on
//! Windows, ADR 0053); the other listeners join here with the tickets that
//! add them.
//! The engine's own outbound connections, which the Simulation never
//! carries, open in `http_client`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use goodfetch_protocol::daemon::DaemonEndpoint;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;

#[cfg(unix)]
mod activation;
mod socket_folder;
mod wake;
mod windows_pipe;

pub use socket_folder::{LONGEST_SOCKET_PATH, socket_folder, temporary_folder_for_sockets};
pub(crate) use wake::{is_gone, listen_wakes, wake};

/// The name of the socket a launch agent's `Sockets` defines for the
/// Daemon, which it asks launchd for.
pub const LAUNCHD_SOCKETS: &str = "Listeners";

/// How many bytes an in-memory Connection buffers in each direction before
/// its writer waits.
const IN_MEMORY_BUFFER: usize = 64 * 1024;

/// A Connection's bytes, both ways.
pub struct Connection {
    reader: ConnectionReader,
    writer: ConnectionWriter,
    addresses: Option<TcpAddresses>,
}

/// The two ends of a Connection over TCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpAddresses {
    /// The listener's end: the address its Client connected to.
    pub local: SocketAddr,
    /// The Client's end.
    pub peer: SocketAddr,
}

impl Connection {
    fn new(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        Self {
            reader: ConnectionReader(Box::new(reader)),
            writer: ConnectionWriter(Box::new(writer)),
            addresses: None,
        }
    }

    /// The Connection that `stream` carries both ways, such as the TLS
    /// session a listener terminated on one of `addresses`.
    pub(crate) fn over(
        stream: impl AsyncRead + AsyncWrite + Send + 'static,
        addresses: Option<TcpAddresses>,
    ) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            addresses,
            ..Self::new(reader, writer)
        }
    }

    /// Its ends, when it runs over TCP.
    pub fn addresses(&self) -> Option<TcpAddresses> {
        self.addresses
    }

    /// Its two directions, which separate tasks may own.
    pub fn split(self) -> (ConnectionReader, ConnectionWriter) {
        (self.reader, self.writer)
    }

    /// Rejoins a split reader and writer back into a [`Connection`].
    pub fn rejoin(reader: ConnectionReader, writer: ConnectionWriter) -> Self {
        Self {
            reader,
            writer,
            addresses: None,
        }
    }
}

/// What a Connection receives.
pub struct ConnectionReader(Box<dyn AsyncRead + Send + Unpin>);

impl AsyncRead for ConnectionReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

/// What a Connection sends.
pub struct ConnectionWriter(Box<dyn AsyncWrite + Send + Unpin>);

impl AsyncWrite for ConnectionWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(context)
    }
}

/// The network an engine takes its Connections from.
pub enum Network {
    /// The operating system's: stdio, and later sockets and pipes.
    Os,
    /// The in-memory network of a Product's SDK crate or a test.
    InMemory(InMemoryNetwork),
}

/// Why the engine got no Connection.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// The in-memory network's dialer went away without connecting.
    #[error("the in-memory network's dialer closed before connecting")]
    DialerClosed,
    /// The in-memory network's engine went away.
    #[error("the in-memory network's engine is gone")]
    EngineGone,
    /// One attempt to accept a Connection failed for want of something the
    /// process may get back, such as `EMFILE` while it has no descriptor
    /// left: the listener still listens, and a later attempt may pass.
    #[error("the listener failed to accept a Connection: {0}")]
    Accept(io::Error),
    /// One accepted stream was no use and is dropped: its peer gave it up
    /// before the accept, or the OS refused its `TCP_NODELAY`. It says
    /// nothing of the listener or of the next stream.
    #[error("an accepted stream was dropped: {0}")]
    Stream(io::Error),
    /// The listener is closed for good: the OS says its descriptor is no
    /// listening socket any more, so no later attempt can pass.
    #[error("the listener is closed: {0}")]
    ListenerClosed(io::Error),
}

/// What a failed `accept` on a listener is: the listener's end when the OS
/// says its descriptor is closed or no listening socket; one stream's when
/// its peer gave it up before the accept (`ECONNABORTED`, `ECONNRESET`,
/// `ECONNREFUSED`); else that one attempt's (`EMFILE`, `ENFILE`, `ENOBUFS`,
/// `ENOMEM` and whatever else leaves the listener listening).
fn accept_failure(error: io::Error) -> TransportError {
    if error.raw_os_error().is_some_and(names_a_closed_listener) {
        return TransportError::ListenerClosed(error);
    }
    match error.kind() {
        io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionRefused => TransportError::Stream(error),
        _ => TransportError::Accept(error),
    }
}

#[cfg(unix)]
fn names_a_closed_listener(code: i32) -> bool {
    [libc::EBADF, libc::EINVAL, libc::ENOTSOCK].contains(&code)
}

#[cfg(not(unix))]
fn names_a_closed_listener(code: i32) -> bool {
    /// Winsock's `WSAEBADF`, `WSAEINVAL` and `WSAENOTSOCK`.
    const CLOSED: [i32; 3] = [10009, 10022, 10038];
    CLOSED.contains(&code)
}

impl Network {
    /// The one Connection an Attached engine serves: stdio on the OS, the
    /// first dialed Connection in memory.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves loses no Connection: an
    /// in-memory one waits for the next call.
    pub async fn attached_connection(&mut self) -> Result<Connection, TransportError> {
        match self {
            Self::Os => stdio().map_err(TransportError::Stream),
            Self::InMemory(network) => network.accept().await,
        }
    }
}

impl Network {
    /// A Daemon's listener: on the OS, a Unix socket at `socket`, readable
    /// and writable by its owner alone, on macOS and Linux, and loopback TCP
    /// on a port the OS chooses on Windows; in memory, every Connection the
    /// dialer opens. Answers the endpoint a runtime file names.
    ///
    /// It blocks on the OS's file calls, so an async caller with an owner
    /// runs it on that owner's blocking work (issue 2106); a Daemon's launch
    /// calls it before it has an owner or a task.
    ///
    /// # Errors
    ///
    /// When the OS refuses the socket, such as a path too long for it.
    ///
    /// # Panics
    ///
    /// Outside a Tokio runtime, which the listener registers with.
    pub fn listen(self, socket: &Path) -> io::Result<(DaemonListener, DaemonEndpoint)> {
        match self {
            Self::InMemory(network) => Ok((
                DaemonListener(Listening::InMemory(network)),
                DaemonEndpoint::Unix(socket.to_owned()),
            )),
            Self::Os => listen_os(socket),
        }
    }

    /// A foreground Daemon's listener (ADR 0049): TCP at `address`, whose
    /// port 0 takes a free one; in memory, every Connection the dialer
    /// opens. Answers the endpoint it listens at, with the port it bound.
    ///
    /// # Errors
    ///
    /// When the OS refuses the address, such as a port another program
    /// holds.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the listener it was opening.
    pub async fn listen_at(
        self,
        address: std::net::SocketAddr,
    ) -> io::Result<(DaemonListener, DaemonEndpoint)> {
        match self {
            Self::InMemory(network) => Ok((
                DaemonListener(Listening::InMemory(network)),
                DaemonEndpoint::Tcp(address),
            )),
            Self::Os => {
                #[expect(
                    clippy::disallowed_types,
                    reason = "the transport module is the one place that opens sockets (ADR 0060)"
                )]
                let listener = tokio::net::TcpListener::bind(address).await?;
                let bound = listener.local_addr()?;
                Ok((
                    DaemonListener(Listening::Tcp(listener)),
                    DaemonEndpoint::Tcp(bound),
                ))
            }
        }
    }
}

impl Network {
    /// The listener the OS's service manager handed this process at its
    /// start, launchd's or systemd's, with the endpoint it answers on;
    /// `None` when none started it with one, and on the in-memory network.
    /// When `known_socket` names the installed service's authoritative socket
    /// path, macOS prefers it over `getsockname()` (whose XNU pathname on
    /// `launch_activate_socket` descriptors can be non-connectable) and other
    /// Unix platforms fall back to it when `local_addr()` is not an existing
    /// absolute path. A process takes it once.
    ///
    /// # Errors
    ///
    /// When the service manager's socket cannot be taken, or is no Unix
    /// socket at a path.
    ///
    /// # Panics
    ///
    /// Outside a Tokio runtime, which the listener registers with.
    pub fn activated(
        self,
        environment: &BTreeMap<OsString, OsString>,
        known_socket: Option<&Path>,
    ) -> io::Result<Option<(DaemonListener, DaemonEndpoint)>> {
        match self {
            Self::InMemory(_) => Ok(None),
            #[cfg(unix)]
            Self::Os => activated_os(environment, known_socket),
            #[cfg(not(unix))]
            Self::Os => {
                let _ = (environment, known_socket);
                Ok(None)
            }
        }
    }
}

#[cfg(unix)]
fn activated_os(
    environment: &BTreeMap<OsString, OsString>,
    known_socket: Option<&Path>,
) -> io::Result<Option<(DaemonListener, DaemonEndpoint)>> {
    let Some(descriptor) = activation::take(environment, LAUNCHD_SOCKETS)? else {
        return Ok(None);
    };
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let listener = std::os::unix::net::UnixListener::from(descriptor);
    listener.set_nonblocking(true)?;
    let path = activated_socket_path(&listener, known_socket)?;
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let listener = tokio::net::UnixListener::from_std(listener)?;
    Ok(Some((
        DaemonListener(Listening::Unix(listener)),
        DaemonEndpoint::Unix(path),
    )))
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_types,
    reason = "the transport module inspects the activated std::os::unix::net::UnixListener before registering it with Tokio (ADR 0060)"
)]
fn activated_socket_path(
    listener: &std::os::unix::net::UnixListener,
    known_socket: Option<&Path>,
) -> io::Result<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    if let Some(known) = known_socket.filter(|path| path.is_absolute()) {
        return Ok(known.to_owned());
    }
    let local = listener
        .local_addr()
        .ok()
        .and_then(|address| address.as_pathname().map(Path::to_owned))
        .filter(|path| path.is_absolute() && path.exists());
    if let Some(path) = local {
        return Ok(path);
    }
    #[cfg(not(target_os = "macos"))]
    if let Some(known) = known_socket.filter(|path| path.is_absolute()) {
        return Ok(known.to_owned());
    }
    listener
        .local_addr()?
        .as_pathname()
        .map(Path::to_owned)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the service manager's socket is not at a path",
            )
        })
}

#[cfg(unix)]
fn listen_os(socket: &Path) -> io::Result<(DaemonListener, DaemonEndpoint)> {
    let listener = bind_private_unix(socket)?;
    Ok((
        DaemonListener(Listening::Unix(listener)),
        DaemonEndpoint::Unix(socket.to_owned()),
    ))
}

/// Binds a Unix socket at `path`, readable and writable by its owner alone,
/// once a stale socket file there is removed: the Daemon's socket and the
/// Politeness file's wake endpoint ([`wake::listen_wakes`]). It blocks on
/// the file system.
#[cfg(unix)]
#[expect(
    clippy::disallowed_types,
    reason = "the transport module is the one place that opens sockets (ADR 0060)"
)]
fn bind_private_unix(path: &Path) -> io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt as _;
    #[expect(
        clippy::disallowed_methods,
        reason = "both callers run as blocking work: Network::listen on its async caller's owner, the wake listener on the tasks module's blocking policy"
    )]
    let removed = std::fs::remove_file(path);
    match removed {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(not(unix))]
fn listen_os(_socket: &Path) -> io::Result<(DaemonListener, DaemonEndpoint)> {
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let address = listener.local_addr()?;
    Ok((
        DaemonListener(Listening::Tcp(listener)),
        DaemonEndpoint::Tcp(address),
    ))
}

/// Where a Daemon takes its Connections from.
pub struct DaemonListener(Listening);

enum Listening {
    InMemory(InMemoryNetwork),
    #[cfg(unix)]
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    Unix(tokio::net::UnixListener),
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    Tcp(tokio::net::TcpListener),
}

impl DaemonListener {
    /// The next Connection.
    ///
    /// # Errors
    ///
    /// `DialerClosed` once every in-memory dialer is gone; `Accept` when
    /// this attempt failed and the listener still listens; `Stream` when
    /// the accepted stream was dropped, one whose `TCP_NODELAY` the OS
    /// refused among them; `ListenerClosed` when the listener is closed
    /// for good.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no Connection.
    pub async fn accept(&mut self) -> Result<Connection, TransportError> {
        match &mut self.0 {
            Listening::InMemory(network) => network.accept().await,
            #[cfg(unix)]
            Listening::Unix(listener) => {
                let (stream, _) = listener.accept().await.map_err(accept_failure)?;
                let (reader, writer) = stream.into_split();
                Ok(Connection::new(reader, writer))
            }
            Listening::Tcp(listener) => {
                let (stream, peer) = listener.accept().await.map_err(accept_failure)?;
                // The stream's own failure, whatever its code, never the
                // listener's.
                stream.set_nodelay(true).map_err(TransportError::Stream)?;
                let local = stream.local_addr().map_err(TransportError::Stream)?;
                let (reader, writer) = stream.into_split();
                Ok(Connection {
                    addresses: Some(TcpAddresses { local, peer }),
                    ..Connection::new(reader, writer)
                })
            }
        }
    }
}

/// A Client's Connection to the Daemon at `endpoint`, as its runtime file
/// names it.
///
/// # Errors
///
/// When nothing listens there.
///
/// # Cancel safety
///
/// Dropping the future closes any connection it was opening.
pub async fn connect_daemon(endpoint: &DaemonEndpoint) -> io::Result<Connection> {
    match endpoint {
        #[cfg(unix)]
        DaemonEndpoint::Unix(path) => {
            #[expect(
                clippy::disallowed_types,
                reason = "the transport module is the one place that opens sockets (ADR 0060)"
            )]
            let stream = tokio::net::UnixStream::connect(path).await?;
            let (reader, writer) = stream.into_split();
            Ok(Connection::new(reader, writer))
        }
        #[cfg(not(unix))]
        DaemonEndpoint::Unix(path) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} is a Unix socket, which this OS's Daemon never listens on",
                path.display()
            ),
        )),
        DaemonEndpoint::Tcp(address) => {
            #[expect(
                clippy::disallowed_types,
                reason = "the transport module is the one place that opens sockets (ADR 0060)"
            )]
            let stream = tokio::net::TcpStream::connect(address).await?;
            stream.set_nodelay(true)?;
            let (reader, writer) = stream.into_split();
            Ok(Connection::new(reader, writer))
        }
    }
}

/// A Client's TLS-wrapped newline-delimited JSON-RPC Connection to an Exposed
/// Daemon (ADR 0049), trusting `webpki-roots` plus any PEM certificates in
/// `ca_file`.
///
/// # Errors
///
/// When the host cannot be reached, the certificate file cannot be read, or
/// the TLS handshake fails.
pub async fn connect_daemon_tls(
    dial_host: &str,
    port: u16,
    sni_host: &str,
    ca_file: Option<&Path>,
) -> io::Result<Connection> {
    use std::sync::Arc;

    use rustls::pki_types::ServerName;
    use tokio_rustls::TlsConnector;

    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let stream = tokio::net::TcpStream::connect((dial_host, port)).await?;
    stream.set_nodelay(true)?;
    let config = crate::tls_provider::default_client_config(ca_file)?;
    let server_name = ServerName::try_from(sni_host.to_owned()).map_err(io::Error::other)?;
    let tls_stream = TlsConnector::from(Arc::new(config))
        .connect(server_name, stream)
        .await?;
    let (reader, writer) = tokio::io::split(tls_stream);
    Ok(Connection::new(reader, writer))
}

/// The OS's stdin and stdout, the Attached engine's Connection.
#[cfg(not(windows))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches Windows stdio(), which spawns dedicated bridge threads and returns io::Result"
)]
fn stdio() -> io::Result<Connection> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the transport module is the one place that opens stdio (ADR 0060)"
    )]
    let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
    Ok(Connection::new(stdin, stdout))
}

/// The OS's stdin and stdout on Windows, bridged over dedicated OS threads so
/// an Attached engine's permanent `stdin` read never occupies Tokio's blocking
/// pool and starves `stdout` writes or blocking tasks under
/// `governor.blocking_threads = 1` (#3498).
#[cfg(windows)]
fn stdio() -> io::Result<Connection> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the transport module is the one place that opens stdio (ADR 0060)"
    )]
    let (stdin, stdout) = (io::stdin(), io::stdout());
    windows_pipe::bridge_windows_stdio(stdin, stdout)
}

/// The engine's side of an in-memory network.
pub struct InMemoryNetwork {
    incoming: mpsc::Receiver<io::Result<Connection>>,
}

impl InMemoryNetwork {
    /// The next Connection a dialer opened, or the failure one injected.
    async fn accept(&mut self) -> Result<Connection, TransportError> {
        match self.incoming.recv().await {
            Some(Ok(connection)) => Ok(connection),
            Some(Err(error)) => Err(accept_failure(error)),
            None => Err(TransportError::DialerClosed),
        }
    }
}

/// The Client's side of an in-memory network, which opens Connections to
/// its engine.
#[derive(Clone)]
pub struct InMemoryDialer {
    outgoing: mpsc::Sender<io::Result<Connection>>,
}

/// A new in-memory network and its dialer.
pub fn in_memory() -> (InMemoryNetwork, InMemoryDialer) {
    let (outgoing, incoming) = mpsc::channel(1);
    (InMemoryNetwork { incoming }, InMemoryDialer { outgoing })
}

impl InMemoryDialer {
    /// Opens a Connection to the engine and returns the Client's end.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves opens no Connection.
    pub async fn connect(&self) -> Result<Connection, TransportError> {
        let (client, engine) = tokio::io::duplex(IN_MEMORY_BUFFER);
        let (client_reader, client_writer) = tokio::io::split(client);
        let (engine_reader, engine_writer) = tokio::io::split(engine);
        self.outgoing
            .send(Ok(Connection::new(engine_reader, engine_writer)))
            .await
            .map_err(|_| TransportError::EngineGone)?;
        Ok(Connection::new(client_reader, client_writer))
    }

    /// Fails the engine's next accept with `error`, as the OS fails a
    /// listener's: the fault this adapter injects (ADR 0060), read as the
    /// OS's own, so `EMFILE` ends one attempt, `ECONNABORTED` one stream
    /// and `EBADF` the listener.
    ///
    /// # Errors
    ///
    /// `EngineGone` when the engine no longer accepts.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves fails no accept.
    pub async fn fail_accept(&self, error: io::Error) -> Result<(), TransportError> {
        self.outgoing
            .send(Err(error))
            .await
            .map_err(|_| TransportError::EngineGone)
    }
}

/// The Stub gateway's listener (ADR 0096): TCP on loopback, on which that
/// test-only executable serves each Client's WebSocket.
pub struct GatewayListener(
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    tokio::net::TcpListener,
);

/// One connection a Client opened to the Stub gateway.
pub struct GatewayStream(
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    tokio::net::TcpStream,
);

/// Listens for the Stub gateway at `address`; port 0 takes a free port,
/// which [`GatewayListener::local_address`] answers.
///
/// # Errors
///
/// When the OS refuses the address, such as a port another program holds
/// (`AddrInUse`).
///
/// # Cancel safety
///
/// Dropping the future before it resolves leaves no listener.
pub async fn listen_gateway(address: std::net::SocketAddr) -> io::Result<GatewayListener> {
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let listener = tokio::net::TcpListener::bind(address).await?;
    Ok(GatewayListener(listener))
}

impl GatewayListener {
    /// The address it listens at, its port the one the OS chose for port 0.
    ///
    /// # Errors
    ///
    /// When the OS cannot say.
    pub fn local_address(&self) -> io::Result<std::net::SocketAddr> {
        self.0.local_addr()
    }

    /// The next connection.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no connection.
    pub async fn accept(&self) -> io::Result<GatewayStream> {
        let (stream, _) = self.0.accept().await?;
        stream.set_nodelay(true)?;
        Ok(GatewayStream(stream))
    }
}

/// Reads and writes each of the TCP connections `$stream`, a newtype over
/// its socket, through that socket.
macro_rules! tcp_stream_io {
    ($($stream:ident),+) => {$(
        impl AsyncRead for $stream {
            fn poll_read(
                mut self: Pin<&mut Self>,
                context: &mut Context<'_>,
                buffer: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_read(context, buffer)
            }
        }

        impl AsyncWrite for $stream {
            fn poll_write(
                mut self: Pin<&mut Self>,
                context: &mut Context<'_>,
                buffer: &[u8],
            ) -> Poll<io::Result<usize>> {
                Pin::new(&mut self.0).poll_write(context, buffer)
            }

            fn poll_flush(
                mut self: Pin<&mut Self>,
                context: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_flush(context)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                context: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_shutdown(context)
            }
        }
    )+};
}

tcp_stream_io!(GatewayStream, OpsStream, PeerStream);

/// The ops listener (ADR 0050): TCP at `ops.address`, on which a Daemon
/// serves its probes and `/metrics` over HTTP.
pub struct OpsListener(
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    tokio::net::TcpListener,
);

/// One connection a probe or a scraper opened to the ops listener.
pub struct OpsStream(
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    tokio::net::TcpStream,
);

/// Listens for probes and scrapers at `address`; port 0 takes a free port,
/// which [`OpsListener::local_address`] answers.
///
/// # Errors
///
/// When the OS refuses the address, such as a port another program holds
/// (`AddrInUse`).
///
/// # Cancel safety
///
/// Dropping the future before it resolves leaves no listener.
pub async fn listen_ops(address: std::net::SocketAddr) -> io::Result<OpsListener> {
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let listener = tokio::net::TcpListener::bind(address).await?;
    Ok(OpsListener(listener))
}

impl OpsListener {
    /// The address it listens at, its port the one the OS chose for port 0.
    ///
    /// # Errors
    ///
    /// When the OS cannot say.
    pub fn local_address(&self) -> io::Result<std::net::SocketAddr> {
        self.0.local_addr()
    }

    /// The next connection.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no connection.
    pub(crate) async fn accept(&self) -> io::Result<OpsStream> {
        let (stream, _) = self.0.accept().await?;
        stream.set_nodelay(true)?;
        Ok(OpsStream(stream))
    }
}

/// The peer listener of a Group member (ADR 0055): TCP at the `host:port`
/// it formed or joined its Daemon group with, under the peer link's TLS.
pub(crate) struct PeerListener(
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    tokio::net::TcpListener,
);

/// One peer link, opened by another Group member or to one, before its TLS.
pub(crate) struct PeerStream(
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    tokio::net::TcpStream,
);

/// Listens for peer links at `address`, a `host:port`; port 0 takes a free
/// port, which [`PeerListener::local_address`] answers.
///
/// # Errors
///
/// When the address resolves to nothing or the OS refuses it, such as a
/// port another program holds (`AddrInUse`).
///
/// # Cancel safety
///
/// Dropping the future before it resolves leaves no listener.
pub(crate) async fn listen_peer(address: &str) -> io::Result<PeerListener> {
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let bound = tokio::net::TcpListener::bind(address).await?;
    Ok(PeerListener(bound))
}

/// Opens a peer link to the Group member listening at `address`, a
/// `host:port`.
///
/// # Errors
///
/// When the address resolves to nothing or no listener answers there.
///
/// # Cancel safety
///
/// Dropping the future before it resolves leaves no connection.
pub(crate) async fn connect_peer(address: &str) -> io::Result<PeerStream> {
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let opened = tokio::net::TcpStream::connect(address).await?;
    opened.set_nodelay(true)?;
    Ok(PeerStream(opened))
}

impl PeerListener {
    /// The address it listens at, its port the one the OS chose for port 0.
    ///
    /// # Errors
    ///
    /// When the OS cannot say.
    pub(crate) fn local_address(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    /// The next peer link another Group member opened.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no connection.
    pub(crate) async fn accept(&self) -> io::Result<PeerStream> {
        let (opened, _) = self.0.accept().await?;
        opened.set_nodelay(true)?;
        Ok(PeerStream(opened))
    }
}

/// A UDP socket bound through `transport` (ADR 0060), used by Live view
/// WebRTC peers so no other crate opens sockets directly.
pub struct UdpSocket(
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    tokio::net::UdpSocket,
);

/// Binds a UDP socket at `address`; port 0 takes a free port, which
/// [`UdpSocket::local_address`] answers.
///
/// # Errors
///
/// When the OS refuses the address.
///
/// # Cancel safety
///
/// Dropping the future before it resolves leaves no socket.
pub async fn bind_udp(address: SocketAddr) -> io::Result<UdpSocket> {
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let socket = tokio::net::UdpSocket::bind(address).await?;
    Ok(UdpSocket(socket))
}

impl UdpSocket {
    /// The address it is bound to, its port the one the OS chose for port 0.
    ///
    /// # Errors
    ///
    /// When the OS cannot say.
    pub fn local_address(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    /// Sends `datagram` to `target`.
    ///
    /// # Errors
    ///
    /// When the OS refuses to send the datagram.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves may or may not have handed the
    /// datagram to the OS.
    pub async fn send_to(&self, datagram: &[u8], target: SocketAddr) -> io::Result<usize> {
        self.0.send_to(datagram, target).await
    }

    /// Receives one datagram into `buffer`, returning its byte length and
    /// source address.
    ///
    /// # Errors
    ///
    /// When reading from the socket fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no datagram.
    pub async fn recv_from(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.0.recv_from(buffer).await
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::io::{self, Read as _, Write as _};
    #[cfg(windows)]
    use std::num::NonZeroUsize;
    #[cfg(windows)]
    use std::os::windows::io::{AsHandle, BorrowedHandle};
    #[cfg(windows)]
    use std::sync::Arc;
    #[cfg(windows)]
    use std::time::Duration;

    #[cfg(windows)]
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[cfg(windows)]
    use super::windows_pipe::{
        bridge_windows_stdio, spawn_windows_pipe_reader, spawn_windows_pipe_writer,
    };

    #[cfg(windows)]
    struct NotifyingPipeReader {
        inner: io::PipeReader,
        entered: tokio::sync::mpsc::Sender<()>,
    }

    #[cfg(windows)]
    impl AsHandle for NotifyingPipeReader {
        fn as_handle(&self) -> BorrowedHandle<'_> {
            self.inner.as_handle()
        }
    }

    #[cfg(windows)]
    impl io::Read for &NotifyingPipeReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let _ = self.entered.try_send(());
            (&self.inner).read(buf)
        }
    }

    #[cfg(windows)]
    struct GatedFlushPipeWriter {
        inner: io::PipeWriter,
        runtime: tokio::runtime::Handle,
        flush_entered: tokio::sync::mpsc::Sender<()>,
        flush_gate: Arc<tokio::sync::Notify>,
    }

    #[cfg(windows)]
    impl AsHandle for GatedFlushPipeWriter {
        fn as_handle(&self) -> BorrowedHandle<'_> {
            self.inner.as_handle()
        }
    }

    #[cfg(windows)]
    impl io::Write for &GatedFlushPipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            (&self.inner).write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            let _ = self.flush_entered.try_send(());
            self.runtime.block_on(self.flush_gate.notified());
            (&self.inner).flush()
        }
    }

    #[cfg(windows)]
    struct NotifyingPipeWriter {
        inner: io::PipeWriter,
        entered: tokio::sync::mpsc::Sender<()>,
        failed: Option<tokio::sync::mpsc::Sender<()>>,
    }

    #[cfg(windows)]
    impl AsHandle for NotifyingPipeWriter {
        fn as_handle(&self) -> BorrowedHandle<'_> {
            self.inner.as_handle()
        }
    }

    #[cfg(windows)]
    impl io::Write for &NotifyingPipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let _ = self.entered.try_send(());
            let result = (&self.inner).write(buf);
            if result.is_err()
                && let Some(failed) = self.failed.as_ref()
            {
                let _ = failed.try_send(());
            }
            result
        }

        fn flush(&mut self) -> io::Result<()> {
            (&self.inner).flush()
        }
    }

    #[cfg(windows)]
    fn single_thread_runtime() -> tokio::runtime::Runtime {
        let one = NonZeroUsize::MIN;
        goodfetch_runtime::named(goodfetch_runtime::Threads {
            workers: Some(one),
            blocking: one,
        })
        .unwrap()
    }

    #[cfg(windows)]
    async fn occupy_sole_blocking_thread()
    -> (std::sync::mpsc::SyncSender<()>, tokio::task::JoinHandle<()>) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(0);
        #[expect(
            clippy::disallowed_methods,
            reason = "test intentionally occupies the sole Tokio blocking thread"
        )]
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        entered_rx.await.unwrap();
        (release_tx, blocker)
    }

    #[cfg(windows)]
    #[test]
    fn bridged_pipes_progress_on_one_blocking_thread_while_blocking_pool_is_busy() {
        let (stdin_read, mut stdin_write) = io::pipe().unwrap();
        let (mut stdout_read, stdout_write) = io::pipe().unwrap();
        let runtime = single_thread_runtime();

        runtime.block_on(async {
            let connection = bridge_windows_stdio(stdin_read, stdout_write).unwrap();
            let (mut reader, mut writer) = connection.split();
            let (release_tx, blocker) = occupy_sole_blocking_thread().await;

            let mut read_buf = [0_u8; 5];
            let read_task = async {
                reader.read_exact(&mut read_buf).await.unwrap();
                read_buf
            };
            let write_and_feed = async {
                writer.write_all(b"reply\n").await.unwrap();
                writer.flush().await.unwrap();
                let mut got = [0_u8; 6];
                stdout_read.read_exact(&mut got).unwrap();
                assert_eq!(&got, b"reply\n");

                stdin_write.write_all(b"hello").unwrap();
                drop(stdin_write);
            };
            let (received, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(read_task, write_and_feed)
            })
            .await
            .expect("bridged stdio must not deadlock on a 1-blocking-thread runtime");
            assert_eq!(&received, b"hello");

            let mut eof = [0_u8; 8];
            assert_eq!(reader.read(&mut eof).await.unwrap(), 0);
            writer.shutdown().await.unwrap();

            drop(release_tx);
            blocker.await.unwrap();
        });
    }

    #[cfg(windows)]
    #[test]
    fn dropping_reader_mid_read_cancels_and_joins_promptly() {
        let (stdin_read, _stdin_write_kept_open) = io::pipe().unwrap();
        let (stdin_read_early, _stdin_write_early) = io::pipe().unwrap();
        let runtime = single_thread_runtime();

        runtime.block_on(async {
            let (release_tx, blocker) = occupy_sole_blocking_thread().await;

            // Case 1: drop immediately after spawn (exercises startup / ERROR_NOT_FOUND race).
            let (early_tx, _early_rx) = tokio::sync::mpsc::channel(1);
            let early_reader = spawn_windows_pipe_reader(
                NotifyingPipeReader {
                    inner: stdin_read_early,
                    entered: early_tx,
                },
                "goodfetch-stdio-in",
            )
            .unwrap();
            let early_reaped = early_reader.worker.reaped_token();
            drop(early_reader);
            tokio::time::timeout(Duration::from_secs(5), early_reaped.cancelled())
                .await
                .expect("early-dropped reader thread must cancel and join promptly");

            // Case 2: deterministically wait until worker enters ReadFile, then drop mid-read.
            let (entered_tx, mut entered_rx) = tokio::sync::mpsc::channel(1);
            let reader = spawn_windows_pipe_reader(
                NotifyingPipeReader {
                    inner: stdin_read,
                    entered: entered_tx,
                },
                "goodfetch-stdio-in",
            )
            .unwrap();
            let reaped = reader.worker.reaped_token();
            tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
                .await
                .expect("reader worker must enter blocking read")
                .expect("entered channel stays open");

            drop(reader);
            tokio::time::timeout(Duration::from_secs(5), reaped.cancelled())
                .await
                .expect("dropping reader mid-read must cancel and join without blocking worker");

            drop(release_tx);
            blocker.await.unwrap();
        });
    }

    #[cfg(windows)]
    #[test]
    fn cancelled_flush_then_write_and_flush_orders_new_bytes() {
        let (mut stdout_read, stdout_write) = io::pipe().unwrap();
        let runtime = single_thread_runtime();

        runtime.block_on(async {
            let (flush_entered_tx, mut flush_entered_rx) = tokio::sync::mpsc::channel(4);
            let flush_gate = Arc::new(tokio::sync::Notify::new());
            let mut writer = spawn_windows_pipe_writer(
                GatedFlushPipeWriter {
                    inner: stdout_write,
                    runtime: tokio::runtime::Handle::current(),
                    flush_entered: flush_entered_tx,
                    flush_gate: Arc::clone(&flush_gate),
                },
                "goodfetch-stdio-out",
            )
            .unwrap();
            let reaped = writer.worker.reaped_token();

            writer.write_all(b"first").await.unwrap();

            // Start flush #1 and cancel it as soon as the worker enters `flush()`.
            {
                let mut first_flush = Box::pin(writer.flush());
                tokio::select! {
                    biased;
                    res = &mut first_flush => {
                        panic!("first flush unexpectedly completed while gated: {res:?}");
                    }
                    entered = tokio::time::timeout(Duration::from_secs(5), flush_entered_rx.recv()) => {
                        assert!(
                            entered.expect("worker enters first flush").is_some(),
                            "flush_entered channel stays open"
                        );
                    }
                }
            }

            // Enqueue new bytes after cancelling flush #1, then release flush #1's gate.
            writer.write_all(b"second").await.unwrap();
            flush_gate.notify_one();

            // Flush #2 must NOT resolve from stale flush #1; it must wait until
            // `b"second"` is written and the worker enters flush #2.
            let mut second_flush = Box::pin(writer.flush());
            tokio::select! {
                biased;
                res = &mut second_flush => {
                    panic!("second flush returned stale flush #1 completion: {res:?}");
                }
                entered = tokio::time::timeout(Duration::from_secs(5), flush_entered_rx.recv()) => {
                    assert!(
                        entered.expect("worker enters second flush after new bytes").is_some(),
                        "flush_entered channel stays open"
                    );
                }
            }
            flush_gate.notify_one();
            tokio::time::timeout(Duration::from_secs(5), second_flush)
                .await
                .expect("second flush completes once gate opens")
                .unwrap();

            let mut got = [0_u8; 11];
            stdout_read.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"firstsecond");

            // Shutdown runs one final flush on the worker.
            let mut shutdown_fut = Box::pin(writer.shutdown());
            tokio::select! {
                biased;
                res = &mut shutdown_fut => res.unwrap(),
                entered = tokio::time::timeout(Duration::from_secs(5), flush_entered_rx.recv()) => {
                    assert!(entered.expect("shutdown enters flush").is_some());
                    flush_gate.notify_one();
                    tokio::time::timeout(Duration::from_secs(5), shutdown_fut)
                        .await
                        .expect("shutdown completes")
                        .unwrap();
                }
            }
            drop(writer);
            tokio::time::timeout(Duration::from_secs(5), reaped.cancelled())
                .await
                .expect("writer joins cleanly");
        });
    }

    #[cfg(windows)]
    #[test]
    fn poll_shutdown_after_write_error_returns_error() {
        let (stdout_read_a, stdout_write_a) = io::pipe().unwrap();
        let (stdout_read_b, stdout_write_b) = io::pipe().unwrap();
        drop(stdout_read_a);
        drop(stdout_read_b);
        let runtime = single_thread_runtime();

        runtime.block_on(async {
            // Case A: poll_write surfaces the broken-pipe error, then poll_shutdown must also fail.
            let (entered_tx, _entered_rx) = tokio::sync::mpsc::channel(4);
            let (failed_tx, mut failed_rx) = tokio::sync::mpsc::channel(4);
            let mut writer_a = spawn_windows_pipe_writer(
                NotifyingPipeWriter {
                    inner: stdout_write_a,
                    entered: entered_tx,
                    failed: Some(failed_tx),
                },
                "goodfetch-stdio-out",
            )
            .unwrap();
            let reaped_a = writer_a.worker.reaped_token();

            writer_a.write_all(b"boom").await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), failed_rx.recv())
                .await
                .expect("worker observes broken pipe")
                .expect("failed channel open");

            let write_err = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match writer_a.write(b"more").await {
                        Ok(_) => tokio::task::yield_now().await,
                        Err(err) => break err,
                    }
                }
            })
            .await
            .expect("poll_write must observe broken pipe");
            assert_eq!(write_err.kind(), io::ErrorKind::BrokenPipe);

            let shutdown_err = writer_a
                .shutdown()
                .await
                .expect_err("poll_shutdown after poll_write error must not return Ok(())");
            assert_eq!(shutdown_err.kind(), write_err.kind());

            drop(writer_a);
            tokio::time::timeout(Duration::from_secs(5), reaped_a.cancelled())
                .await
                .expect("writer A joins cleanly");

            // Case B: write fails asynchronously and caller goes directly to shutdown().
            let mut writer_b =
                spawn_windows_pipe_writer(stdout_write_b, "goodfetch-stdio-out").unwrap();
            let reaped_b = writer_b.worker.reaped_token();
            writer_b.write_all(b"boom").await.unwrap();
            let direct_err = tokio::time::timeout(Duration::from_secs(5), writer_b.shutdown())
                .await
                .expect("direct shutdown completes")
                .expect_err("direct shutdown after broken-pipe write must fail");
            assert_eq!(direct_err.kind(), io::ErrorKind::BrokenPipe);

            drop(writer_b);
            tokio::time::timeout(Duration::from_secs(5), reaped_b.cancelled())
                .await
                .expect("writer B joins cleanly");
        });
    }

    #[cfg(windows)]
    #[test]
    fn dropping_writer_mid_blocked_write_cancels_and_joins_promptly() {
        let (_stdout_read_kept_open, stdout_write) = io::pipe().unwrap();
        let runtime = single_thread_runtime();

        runtime.block_on(async {
            let (release_tx, blocker) = occupy_sole_blocking_thread().await;
            let (entered_tx, mut entered_rx) = tokio::sync::mpsc::channel(64);
            let mut writer = spawn_windows_pipe_writer(
                NotifyingPipeWriter {
                    inner: stdout_write,
                    entered: entered_tx,
                    failed: None,
                },
                "goodfetch-stdio-out",
            )
            .unwrap();
            let reaped = writer.worker.reaped_token();

            // Fill both the OS pipe buffer and the 16-slot writer channel so the
            // worker is blocked inside `WriteFile` with queued chunks pending.
            let chunk = vec![0x5A_u8; 64 * 1024];
            writer.write_all(&chunk).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
                .await
                .expect("writer worker enters WriteFile")
                .expect("entered channel open");

            let mut channel_full = false;
            for _ in 0..128 {
                if tokio::time::timeout(Duration::from_millis(50), writer.write_all(&chunk))
                    .await
                    .is_err()
                {
                    channel_full = true;
                    break;
                }
            }
            assert!(
                channel_full,
                "expected unread pipe to block worker in WriteFile and fill writer queue"
            );

            drop(writer);
            tokio::time::timeout(Duration::from_secs(5), reaped.cancelled())
                .await
                .expect("dropping writer mid-blocked-write must cancel and join promptly");

            drop(release_tx);
            blocker.await.unwrap();
        });
    }

    #[cfg(windows)]
    #[test]
    fn broken_pipe_and_eof_propagate_cleanly() {
        let (stdin_read, mut stdin_write) = io::pipe().unwrap();
        let (mut stdout_read, stdout_write) = io::pipe().unwrap();
        let runtime = single_thread_runtime();

        runtime.block_on(async {
            let (release_tx, blocker) = occupy_sole_blocking_thread().await;
            let mut reader = spawn_windows_pipe_reader(stdin_read, "goodfetch-stdio-in").unwrap();
            let mut writer =
                spawn_windows_pipe_writer(stdout_write, "goodfetch-stdio-out").unwrap();
            let reader_reaped = reader.worker.reaped_token();
            let writer_reaped = writer.worker.reaped_token();

            // Full-duplex 128 KiB payload (> 8 KiB chunk size and > pipe buffer).
            let payload: Vec<u8> = (0..128 * 1024)
                .map(|idx| u8::try_from(idx % 251).unwrap())
                .collect();
            let expected = payload.clone();

            #[expect(
                clippy::disallowed_methods,
                reason = "test drives peer pipe ends concurrently on dedicated OS threads"
            )]
            let feeder = std::thread::Builder::new()
                .name("test-pipe-feed".to_owned())
                .spawn(move || {
                    stdin_write.write_all(&expected).unwrap();
                    drop(stdin_write);
                })
                .unwrap();
            #[expect(
                clippy::disallowed_methods,
                reason = "test drains peer pipe end concurrently on a dedicated OS thread"
            )]
            let drainer = std::thread::Builder::new()
                .name("test-pipe-drain".to_owned())
                .spawn(move || {
                    let mut out = Vec::new();
                    stdout_read.read_to_end(&mut out).unwrap();
                    out
                })
                .unwrap();

            let (read_bytes, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    async {
                        let mut received = Vec::new();
                        reader.read_to_end(&mut received).await.unwrap();
                        received
                    },
                    async {
                        writer.write_all(&payload).await.unwrap();
                        writer.shutdown().await.unwrap();
                    }
                )
            })
            .await
            .expect("128 KiB full-duplex round trip must complete cleanly");

            assert_eq!(read_bytes, payload);
            feeder.join().unwrap();
            drop(reader);
            drop(writer);

            tokio::time::timeout(Duration::from_secs(5), async {
                reader_reaped.cancelled().await;
                writer_reaped.cancelled().await;
            })
            .await
            .expect("reader and writer threads must join cleanly after EOF and shutdown");

            assert_eq!(drainer.join().unwrap(), payload);

            drop(release_tx);
            blocker.await.unwrap();
        });
    }

    #[test]
    fn windows_stdio_cancel_waits_derive_from_timeout_close_catalog_default() {
        let waits = super::windows_pipe::windows_stdio_cancel_waits();
        assert_eq!(waits.retry_interval, std::time::Duration::from_millis(5));
        assert_eq!(waits.ok_wait, std::time::Duration::from_millis(50));
    }
}
