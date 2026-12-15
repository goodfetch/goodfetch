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
//!
//! Size: one concern, every OS and in-memory transport endpoint the engine
//! opens, including the Windows stdio thread bridge.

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
    /// A process takes it once.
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
    ) -> io::Result<Option<(DaemonListener, DaemonEndpoint)>> {
        match self {
            Self::InMemory(_) => Ok(None),
            #[cfg(unix)]
            Self::Os => activated_os(environment),
            #[cfg(not(unix))]
            Self::Os => {
                let _ = environment;
                Ok(None)
            }
        }
    }
}

#[cfg(unix)]
fn activated_os(
    environment: &BTreeMap<OsString, OsString>,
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
    let path = listener
        .local_addr()?
        .as_pathname()
        .map(Path::to_owned)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the service manager's socket is not at a path",
            )
        })?;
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

    use rustls::pki_types::pem::PemObject as _;
    use rustls::pki_types::{CertificateDer, ServerName};
    use rustls::{ClientConfig, RootCertStore};
    use tokio_rustls::TlsConnector;

    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens sockets (ADR 0060)"
    )]
    let stream = tokio::net::TcpStream::connect((dial_host, port)).await?;
    stream.set_nodelay(true)?;
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = ca_file {
        let certs = CertificateDer::pem_file_iter(path).map_err(io::Error::other)?;
        for cert in certs {
            let cert = cert.map_err(io::Error::other)?;
            roots.add(cert).map_err(io::Error::other)?;
        }
    }
    #[expect(
        deprecated,
        reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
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
    bridge_windows_stdio(stdin, stdout)
}

/// Bytes read per synchronous OS `ReadFile` call on Windows stdio (matches RPC `READ_CHUNK`).
#[cfg(windows)]
const WINDOWS_STDIO_CHUNK_BYTES: usize = 8 * 1024;
/// Bounded chunks in flight per direction so a slow reader exerts backpressure.
#[cfg(windows)]
const WINDOWS_STDIO_CHANNEL_CAPACITY: usize = 16;
/// Win32 `ERROR_OPERATION_ABORTED`: I/O cancelled by `CancelIoEx`.
#[cfg(windows)]
const WINDOWS_ERROR_OPERATION_ABORTED: i32 = 995;
/// Win32 `ERROR_NOT_FOUND`: no pending I/O on the handle yet when `CancelIoEx` ran.
#[cfg(windows)]
const WINDOWS_ERROR_NOT_FOUND: i32 = 1168;
/// Bounded retry count covering the narrow window between checking `cancel`
/// and entering `ReadFile`/`WriteFile`.
#[cfg(windows)]
const WINDOWS_STDIO_CANCEL_ATTEMPTS: usize = 64;

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "CancelIoEx unblocks a dedicated Windows stdio thread when its Connection drops (#3498)"
)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CancelIoEx(
        file: std::os::windows::io::RawHandle,
        overlapped: *const std::ffi::c_void,
    ) -> i32;
}

/// Cancels every pending I/O operation on `handle` issued by this process.
///
/// # Safety
///
/// `handle` must be a live, open Windows handle owned by this process
/// that cannot be closed or reused until this call returns.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "CancelIoEx unblocks a dedicated Windows stdio thread when its Connection drops (#3498)"
)]
unsafe fn cancel_all_windows_io(handle: std::os::windows::io::RawHandle) -> io::Result<()> {
    if handle.is_null() || handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return Ok(());
    }
    // SAFETY: The caller keeps `handle` open and un-reused across this call;
    // passing a null `LPOVERLAPPED` cancels all pending I/O on `handle` for the
    // current process per Microsoft's `CancelIoEx` contract.
    let ok = unsafe { CancelIoEx(handle, std::ptr::null()) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn bridge_windows_stdio<R, W>(reader: R, writer: W) -> io::Result<Connection>
where
    R: std::os::windows::io::AsRawHandle + Send + Sync + 'static,
    W: std::os::windows::io::AsRawHandle + Send + Sync + 'static,
    for<'a> &'a R: io::Read,
    for<'a> &'a W: io::Write,
{
    let reader = spawn_windows_pipe_reader(reader, "goodfetch-stdio-in")?;
    let writer = spawn_windows_pipe_writer(writer, "goodfetch-stdio-out")?;
    Ok(Connection::new(reader, writer))
}

#[cfg(windows)]
fn stop_windows_io_thread<H: std::os::windows::io::AsRawHandle>(
    io: &H,
    cancel: &tokio_util::sync::CancellationToken,
    done: &std::sync::mpsc::Receiver<()>,
    thread: Option<std::thread::JoinHandle<()>>,
) {
    cancel.cancel();
    let Some(thread) = thread else {
        return;
    };
    if !matches!(done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
        let _ = thread.join();
        return;
    }
    for _ in 0..WINDOWS_STDIO_CANCEL_ATTEMPTS {
        #[expect(
            unsafe_code,
            reason = "calls cancel_all_windows_io with a live Arc-held OS handle"
        )]
        // SAFETY: `io` is held alive by the caller's `Arc<H>` until after
        // `stop_windows_io_thread` returns, preventing close or handle reuse during `CancelIoEx`.
        let cancelled = unsafe { cancel_all_windows_io(io.as_raw_handle()) };
        match cancelled {
            Ok(()) => {
                if !matches!(
                    done.recv_timeout(std::time::Duration::from_millis(50)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    let _ = thread.join();
                    return;
                }
            }
            Err(error) if error.raw_os_error() == Some(WINDOWS_ERROR_NOT_FOUND) => {
                if !matches!(done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                    let _ = thread.join();
                    return;
                }
                std::thread::yield_now();
            }
            Err(_) => break,
        }
    }
    if !matches!(done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
        let _ = thread.join();
    }
}

#[cfg(windows)]
struct WindowsPipeReader<H: std::os::windows::io::AsRawHandle + Send + Sync + 'static> {
    rx: Option<mpsc::Receiver<io::Result<bytes::Bytes>>>,
    buffered: bytes::Bytes,
    io: std::sync::Arc<H>,
    cancel: tokio_util::sync::CancellationToken,
    done: std::sync::mpsc::Receiver<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
fn spawn_windows_pipe_reader<H>(io: H, name: &str) -> io::Result<WindowsPipeReader<H>>
where
    H: std::os::windows::io::AsRawHandle + Send + Sync + 'static,
    for<'a> &'a H: io::Read,
{
    let io = std::sync::Arc::new(io);
    let worker_io = std::sync::Arc::clone(&io);
    let (tx, rx) = mpsc::channel(WINDOWS_STDIO_CHANNEL_CAPACITY);
    let cancel = tokio_util::sync::CancellationToken::new();
    let worker_cancel = cancel.clone();
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel(0);
    #[expect(
        clippy::disallowed_methods,
        reason = "Windows Attached-engine stdin runs on a dedicated thread outside Tokio's blocking pool (#3498)"
    )]
    let thread = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let _done = done_tx;
            let mut scratch = vec![0_u8; WINDOWS_STDIO_CHUNK_BYTES];
            while !worker_cancel.is_cancelled() {
                match io::Read::read(&mut &*worker_io, &mut scratch) {
                    Ok(0) => break,
                    Ok(read) => {
                        let chunk = bytes::Bytes::copy_from_slice(&scratch[..read]);
                        if tx.blocking_send(Ok(chunk)).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error)
                        if worker_cancel.is_cancelled()
                            && error.raw_os_error() == Some(WINDOWS_ERROR_OPERATION_ABORTED) =>
                    {
                        break;
                    }
                    Err(error) => {
                        let _ = tx.blocking_send(Err(error));
                        break;
                    }
                }
            }
        })?;
    Ok(WindowsPipeReader {
        rx: Some(rx),
        buffered: bytes::Bytes::new(),
        io,
        cancel,
        done: done_rx,
        thread: Some(thread),
    })
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsRawHandle + Send + Sync + 'static> AsyncRead
    for WindowsPipeReader<H>
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        use bytes::Buf as _;

        if buffer.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if !self.buffered.is_empty() {
            let take = self.buffered.len().min(buffer.remaining());
            buffer.put_slice(&self.buffered[..take]);
            self.buffered.advance(take);
            return Poll::Ready(Ok(()));
        }
        let Some(rx) = self.rx.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        match rx.poll_recv(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(Ok(())),
            Poll::Ready(Some(Err(error))) => Poll::Ready(Err(error)),
            Poll::Ready(Some(Ok(mut chunk))) => {
                let take = chunk.len().min(buffer.remaining());
                buffer.put_slice(&chunk[..take]);
                chunk.advance(take);
                self.buffered = chunk;
                Poll::Ready(Ok(()))
            }
        }
    }
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsRawHandle + Send + Sync + 'static> Drop for WindowsPipeReader<H> {
    fn drop(&mut self) {
        self.rx = None;
        stop_windows_io_thread(&*self.io, &self.cancel, &self.done, self.thread.take());
    }
}

#[cfg(windows)]
enum WindowsWriteCommand {
    Bytes(bytes::Bytes),
    Flush(tokio::sync::oneshot::Sender<io::Result<()>>),
    Shutdown(tokio::sync::oneshot::Sender<io::Result<()>>),
}

#[cfg(windows)]
type WindowsReserveFuture = Pin<
    Box<
        dyn std::future::Future<Output = Result<mpsc::OwnedPermit<WindowsWriteCommand>, ()>> + Send,
    >,
>;

#[cfg(windows)]
struct WindowsPipeWriter<H: std::os::windows::io::AsRawHandle + Send + Sync + 'static> {
    sender: Option<mpsc::Sender<WindowsWriteCommand>>,
    reserve: Option<WindowsReserveFuture>,
    pending_reply: Option<tokio::sync::oneshot::Receiver<io::Result<()>>>,
    error_rx: tokio::sync::oneshot::Receiver<io::Error>,
    io: std::sync::Arc<H>,
    cancel: tokio_util::sync::CancellationToken,
    done: std::sync::mpsc::Receiver<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
fn spawn_windows_pipe_writer<H>(io: H, name: &str) -> io::Result<WindowsPipeWriter<H>>
where
    H: std::os::windows::io::AsRawHandle + Send + Sync + 'static,
    for<'a> &'a H: io::Write,
{
    let io = std::sync::Arc::new(io);
    let worker_io = std::sync::Arc::clone(&io);
    let (tx, mut rx) = mpsc::channel::<WindowsWriteCommand>(WINDOWS_STDIO_CHANNEL_CAPACITY);
    let (error_tx, error_rx) = tokio::sync::oneshot::channel();
    let cancel = tokio_util::sync::CancellationToken::new();
    let worker_cancel = cancel.clone();
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel(0);
    #[expect(
        clippy::disallowed_methods,
        reason = "Windows Attached-engine stdout runs on a dedicated thread outside Tokio's blocking pool (#3498)"
    )]
    let thread = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let _done = done_tx;
            let mut error_tx = Some(error_tx);
            while let Some(command) = rx.blocking_recv() {
                if worker_cancel.is_cancelled() {
                    break;
                }
                match command {
                    WindowsWriteCommand::Bytes(bytes) => {
                        if let Err(error) = io::Write::write_all(&mut &*worker_io, &bytes) {
                            if let Some(tx) = error_tx.take() {
                                let _ = tx.send(error);
                            }
                            break;
                        }
                    }
                    WindowsWriteCommand::Flush(reply) => {
                        let result = io::Write::flush(&mut &*worker_io);
                        let failed = result.is_err();
                        let _ = reply.send(result);
                        if failed {
                            break;
                        }
                    }
                    WindowsWriteCommand::Shutdown(reply) => {
                        let result = io::Write::flush(&mut &*worker_io);
                        let _ = reply.send(result);
                        break;
                    }
                }
            }
        })?;
    Ok(WindowsPipeWriter {
        sender: Some(tx),
        reserve: None,
        pending_reply: None,
        error_rx,
        io,
        cancel,
        done: done_rx,
        thread: Some(thread),
    })
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsRawHandle + Send + Sync + 'static> WindowsPipeWriter<H> {
    fn take_error(&mut self) -> io::Error {
        self.error_rx
            .try_recv()
            .unwrap_or_else(|_| io::Error::new(io::ErrorKind::BrokenPipe, "stdio writer closed"))
    }

    fn poll_permit(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<io::Result<mpsc::OwnedPermit<WindowsWriteCommand>>> {
        if let Some(reserve) = self.reserve.as_mut() {
            return match reserve.as_mut().poll(context) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(permit)) => {
                    self.reserve = None;
                    Poll::Ready(Ok(permit))
                }
                Poll::Ready(Err(())) => {
                    self.reserve = None;
                    Poll::Ready(Err(self.take_error()))
                }
            };
        }
        let Some(sender) = self.sender.as_ref() else {
            return Poll::Ready(Err(self.take_error()));
        };
        match sender.clone().try_reserve_owned() {
            Ok(permit) => Poll::Ready(Ok(permit)),
            Err(mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(self.take_error())),
            Err(mpsc::error::TrySendError::Full(owned)) => {
                let mut future: WindowsReserveFuture =
                    Box::pin(async move { owned.reserve_owned().await.map_err(|_| ()) });
                match future.as_mut().poll(context) {
                    Poll::Pending => {
                        self.reserve = Some(future);
                        Poll::Pending
                    }
                    Poll::Ready(Ok(permit)) => Poll::Ready(Ok(permit)),
                    Poll::Ready(Err(())) => Poll::Ready(Err(self.take_error())),
                }
            }
        }
    }

    fn poll_reply(&mut self, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(reply) = self.pending_reply.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        match Pin::new(reply).poll(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(result)) => {
                self.pending_reply = None;
                Poll::Ready(result)
            }
            Poll::Ready(Err(_)) => {
                self.pending_reply = None;
                Poll::Ready(Err(self.take_error()))
            }
        }
    }
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsRawHandle + Send + Sync + 'static> AsyncWrite
    for WindowsPipeWriter<H>
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buffer.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if let Ok(error) = self.error_rx.try_recv() {
            self.sender = None;
            self.reserve = None;
            return Poll::Ready(Err(error));
        }
        match self.poll_permit(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Ready(Ok(permit)) => {
                permit.send(WindowsWriteCommand::Bytes(bytes::Bytes::copy_from_slice(
                    buffer,
                )));
                Poll::Ready(Ok(buffer.len()))
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending_reply.is_some() {
            return self.poll_reply(context);
        }
        match self.poll_permit(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Ready(Ok(permit)) => {
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                permit.send(WindowsWriteCommand::Flush(reply_tx));
                self.pending_reply = Some(reply_rx);
                self.poll_reply(context)
            }
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.sender.is_none() {
            return self.poll_reply(context);
        }
        self.pending_reply = None;
        match self.poll_permit(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => {
                self.sender = None;
                Poll::Ready(Err(error))
            }
            Poll::Ready(Ok(permit)) => {
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                permit.send(WindowsWriteCommand::Shutdown(reply_tx));
                self.sender = None;
                self.pending_reply = Some(reply_rx);
                self.poll_reply(context)
            }
        }
    }
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsRawHandle + Send + Sync + 'static> Drop for WindowsPipeWriter<H> {
    fn drop(&mut self) {
        self.reserve = None;
        self.sender = None;
        if let Some(thread) = self.thread.take() {
            if !matches!(
                self.done.recv_timeout(std::time::Duration::from_millis(20)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                let _ = thread.join();
                return;
            }
            stop_windows_io_thread(&*self.io, &self.cancel, &self.done, Some(thread));
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::io::{Read as _, Write as _};
    #[cfg(windows)]
    use std::num::NonZeroUsize;
    #[cfg(windows)]
    use std::time::Duration;

    #[cfg(windows)]
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[cfg(windows)]
    use super::bridge_windows_stdio;

    #[cfg(windows)]
    #[test]
    fn bridged_pipes_progress_on_one_blocking_thread_while_blocking_pool_is_busy() {
        let (stdin_read, mut stdin_write) = std::io::pipe().unwrap();
        let (mut stdout_read, stdout_write) = std::io::pipe().unwrap();
        let one = NonZeroUsize::MIN;
        let runtime = goodfetch_runtime::named(goodfetch_runtime::Threads {
            workers: Some(one),
            blocking: one,
        })
        .unwrap();

        runtime.block_on(async {
            let connection = bridge_windows_stdio(stdin_read, stdout_write).unwrap();
            let (mut reader, mut writer) = connection.split();

            // Hold the sole Tokio blocking thread occupied throughout the
            // round trip to prove neither reads nor writes depend on it.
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
        let (stdin_read, _stdin_write_kept_open) = std::io::pipe().unwrap();
        let (_stdout_read, stdout_write) = std::io::pipe().unwrap();
        let one = NonZeroUsize::MIN;
        let runtime = goodfetch_runtime::named(goodfetch_runtime::Threads {
            workers: Some(one),
            blocking: one,
        })
        .unwrap();

        runtime.block_on(async {
            let connection = bridge_windows_stdio(stdin_read, stdout_write).unwrap();
            let (mut reader, writer) = connection.split();
            let mut buf = [0_u8; 16];
            // Start a read while the write end stays open, then drop it.
            let timed =
                tokio::time::timeout(Duration::from_millis(25), reader.read(&mut buf)).await;
            assert!(timed.is_err(), "expected read to block while pipe is open");

            let dropped = tokio::time::timeout(Duration::from_secs(5), async move {
                drop(reader);
                drop(writer);
            })
            .await;
            assert!(dropped.is_ok(), "dropping reader mid-read must not hang");
        });
    }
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
