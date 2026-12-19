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
/// Windows stdio teardown `CancelIoEx` waits derived from the `timeout.close`
/// catalog default (ADR 0059: 5 ms retry on `ERROR_NOT_FOUND` and 50 ms
/// post-cancel wait at the 30 s default).
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowsCancelWaits {
    retry_interval: std::time::Duration,
    ok_wait: std::time::Duration,
}

#[cfg(any(windows, test))]
fn windows_stdio_cancel_waits() -> WindowsCancelWaits {
    let millis = (goodfetch_protocol::settings::TIMEOUT_CLOSE.default)()
        .as_u64()
        .unwrap_or(30_000);
    let base = std::time::Duration::from_millis(millis);
    let one_ms = std::time::Duration::from_millis(1);
    WindowsCancelWaits {
        retry_interval: (base / 6_000).max(one_ms),
        ok_wait: (base / 600).max(one_ms),
    }
}
/// Maximum teardown retry iterations (`1000 * 5 ms = 5 s` on `ERROR_NOT_FOUND`),
/// covering slow Windows thread startup, scheduler quanta, and Wine overhead.
#[cfg(windows)]
const WINDOWS_STDIO_CANCEL_ATTEMPTS: usize = 1000;

// `Win32_System_IO` is omitted from `goodfetch-engine/Cargo.toml` to avoid
// manifest conflicts with active branches; `BOOL`, `HANDLE`, `ERROR_NOT_FOUND`,
// `ERROR_OPERATION_ABORTED`, and `INVALID_HANDLE_VALUE` come from the existing
// `windows-sys` `Win32_Foundation` feature.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "CancelIoEx unblocks a dedicated Windows stdio thread when its Connection drops (#3498)"
)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CancelIoEx(
        hfile: windows_sys::Win32::Foundation::HANDLE,
        lpoverlapped: *const core::ffi::c_void,
    ) -> windows_sys::core::BOOL;
}

/// Returns whether `error` carries the Win32 error code `expected`.
#[cfg(windows)]
fn is_windows_error(
    error: &io::Error,
    expected: windows_sys::Win32::Foundation::WIN32_ERROR,
) -> bool {
    error.raw_os_error().and_then(|raw| u32::try_from(raw).ok()) == Some(expected)
}

/// Cancels every pending I/O operation on `handle` issued by this process.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "CancelIoEx unblocks a dedicated Windows stdio thread when its Connection drops (#3498)"
)]
fn cancel_all_windows_io(handle: std::os::windows::io::BorrowedHandle<'_>) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;

    let raw: windows_sys::Win32::Foundation::HANDLE = handle.as_raw_handle();
    if raw.is_null() || raw == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return Ok(());
    }
    // SAFETY: `BorrowedHandle<'_>` enforces I/O safety (RFC 3128): `raw` is a
    // live, open Windows handle owned by this process that cannot be closed or
    // reused for the duration of this borrow. Passing a null `LPOVERLAPPED`
    // cancels every pending I/O on `raw` for the current process per Microsoft's
    // `CancelIoEx` contract; `CancelIoEx` is thread-safe, cannot unwind, and
    // returns `BOOL` (`0` on failure with last error set).
    let ok = unsafe { CancelIoEx(raw, std::ptr::null()) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn bridge_windows_stdio<R, W>(reader: R, writer: W) -> io::Result<Connection>
where
    R: std::os::windows::io::AsHandle + Send + Sync + 'static,
    W: std::os::windows::io::AsHandle + Send + Sync + 'static,
    for<'a> &'a R: io::Read,
    for<'a> &'a W: io::Write,
{
    let reader = spawn_windows_pipe_reader(reader, "goodfetch-stdio-in")?;
    let writer = spawn_windows_pipe_writer(writer, "goodfetch-stdio-out")?;
    Ok(Connection::new(reader, writer))
}

#[cfg(windows)]
fn join_windows_io_thread(name: &'static str, thread: std::thread::JoinHandle<()>) {
    if thread.join().is_err() {
        tracing::error!(
            thread = name,
            "Windows stdio bridge thread panicked during join"
        );
    }
}

#[cfg(windows)]
fn reap_windows_io_thread<H: std::os::windows::io::AsHandle + Send + Sync + 'static>(
    name: &'static str,
    io: &H,
    stop: &tokio_util::sync::CancellationToken,
    done: &std::sync::mpsc::Receiver<()>,
    thread: std::thread::JoinHandle<()>,
    reaped: &tokio_util::sync::CancellationToken,
) {
    let cancel_waits = windows_stdio_cancel_waits();
    stop.cancel();
    let mut exited = !matches!(done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
    if !exited {
        for _ in 0..WINDOWS_STDIO_CANCEL_ATTEMPTS {
            match cancel_all_windows_io(io.as_handle()) {
                Ok(()) => {
                    if !matches!(
                        done.recv_timeout(cancel_waits.ok_wait),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ) {
                        exited = true;
                        break;
                    }
                }
                Err(error)
                    if is_windows_error(
                        &error,
                        windows_sys::Win32::Foundation::ERROR_NOT_FOUND,
                    ) =>
                {
                    if !matches!(
                        done.recv_timeout(cancel_waits.retry_interval),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ) {
                        exited = true;
                        break;
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        thread = name,
                        %error,
                        "CancelIoEx on Windows stdio handle failed during teardown"
                    );
                    if !matches!(
                        done.recv_timeout(cancel_waits.ok_wait),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ) {
                        exited = true;
                    }
                    break;
                }
            }
        }
    }
    if exited {
        join_windows_io_thread(name, thread);
        reaped.cancel();
    } else {
        tracing::warn!(
            thread = name,
            "Windows stdio bridge thread did not exit within teardown budget; detaching"
        );
    }
}

/// Dedicated Windows stdio worker thread with non-blocking teardown.
///
/// `transport` is a leaf module (`transport = []` in `modules.toml`), so it
/// cannot import `crate::tasks`; dedicated OS threads are intentional here to
/// keep blocking stdio completely off Tokio's blocking pool (#3498). Panics are
/// caught and logged at `error` per ADR 0148, and `Drop` never blocks Tokio
/// async workers.
#[cfg(windows)]
struct WindowsIoThread<H: std::os::windows::io::AsHandle + Send + Sync + 'static> {
    name: &'static str,
    io: std::sync::Arc<H>,
    stop: tokio_util::sync::CancellationToken,
    done: Option<std::sync::mpsc::Receiver<()>>,
    reaped: tokio_util::sync::CancellationToken,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsHandle + Send + Sync + 'static> WindowsIoThread<H> {
    fn spawn<F>(name: &'static str, io: H, body: F) -> io::Result<Self>
    where
        F: FnOnce(&H, &tokio_util::sync::CancellationToken) + Send + 'static,
    {
        let io = std::sync::Arc::new(io);
        let worker_io = std::sync::Arc::clone(&io);
        let stop = tokio_util::sync::CancellationToken::new();
        let worker_stop = stop.clone();
        let reaped = tokio_util::sync::CancellationToken::new();
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(0);
        #[expect(
            clippy::disallowed_methods,
            reason = "Windows Attached-engine stdio runs on a dedicated thread outside Tokio's blocking pool (#3498)"
        )]
        let thread = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let _done = done_tx;
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    body(&worker_io, &worker_stop);
                })) {
                    let message = payload
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("non-string panic payload");
                    tracing::error!(
                        thread = name,
                        panic = message,
                        "Windows stdio bridge thread panicked"
                    );
                }
            })?;
        Ok(Self {
            name,
            io,
            stop,
            done: Some(done_rx),
            reaped,
            thread: Some(thread),
        })
    }

    #[cfg(test)]
    fn reaped_token(&self) -> tokio_util::sync::CancellationToken {
        self.reaped.clone()
    }

    /// Signals stop, issues one non-blocking `CancelIoEx`, and finishes any
    /// retry/join work off the calling thread so `Drop` never stalls a Tokio
    /// async worker.
    fn stop_nonblocking(&mut self) {
        self.stop.cancel();
        let Some(thread) = self.thread.take() else {
            return;
        };
        let Some(done) = self.done.take() else {
            return;
        };
        if thread.is_finished() {
            join_windows_io_thread(self.name, thread);
            self.reaped.cancel();
            return;
        }
        let _ = cancel_all_windows_io(self.io.as_handle());
        let name = self.name;
        let io = std::sync::Arc::clone(&self.io);
        let stop = self.stop.clone();
        let reaped = self.reaped.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "reaps a cancelled Windows stdio thread off Tokio's async worker without blocking Drop (#3498)"
        )]
        let spawned = std::thread::Builder::new()
            .name(format!("{name}-reap"))
            .spawn(move || {
                reap_windows_io_thread(name, &*io, &stop, &done, thread, &reaped);
            });
        if let Err(error) = spawned {
            tracing::warn!(
                thread = name,
                %error,
                "failed to spawn Windows stdio teardown thread"
            );
        }
    }
}

#[cfg(windows)]
struct WindowsPipeReader<H: std::os::windows::io::AsHandle + Send + Sync + 'static> {
    rx: Option<mpsc::Receiver<io::Result<bytes::Bytes>>>,
    buffered: bytes::Bytes,
    worker: WindowsIoThread<H>,
}

#[cfg(windows)]
fn spawn_windows_pipe_reader<H>(io: H, name: &'static str) -> io::Result<WindowsPipeReader<H>>
where
    H: std::os::windows::io::AsHandle + Send + Sync + 'static,
    for<'a> &'a H: io::Read,
{
    let (tx, rx) = mpsc::channel(WINDOWS_STDIO_CHANNEL_CAPACITY);
    let worker = WindowsIoThread::spawn(name, io, move |worker_io, stop| {
        let mut scratch = vec![0_u8; WINDOWS_STDIO_CHUNK_BYTES];
        while !stop.is_cancelled() {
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
                    if stop.is_cancelled()
                        && is_windows_error(
                            &error,
                            windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED,
                        ) =>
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
        worker,
    })
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsHandle + Send + Sync + 'static> AsyncRead for WindowsPipeReader<H> {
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
impl<H: std::os::windows::io::AsHandle + Send + Sync + 'static> Drop for WindowsPipeReader<H> {
    fn drop(&mut self) {
        self.rx = None;
        self.worker.stop_nonblocking();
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
enum WriterState {
    Open {
        sender: mpsc::Sender<WindowsWriteCommand>,
        reserve: Option<WindowsReserveFuture>,
        pending_flush: Option<tokio::sync::oneshot::Receiver<io::Result<()>>>,
    },
    ShuttingDown(tokio::sync::oneshot::Receiver<io::Result<()>>),
    ShutDown,
    Failed {
        kind: io::ErrorKind,
        message: String,
    },
}

#[cfg(windows)]
struct WindowsPipeWriter<H: std::os::windows::io::AsHandle + Send + Sync + 'static> {
    state: WriterState,
    error_rx: tokio::sync::oneshot::Receiver<io::Error>,
    worker: WindowsIoThread<H>,
}

#[cfg(windows)]
fn write_all_or_stop<H>(
    io: &H,
    mut bytes: &[u8],
    stop: &tokio_util::sync::CancellationToken,
) -> io::Result<()>
where
    for<'a> &'a H: io::Write,
{
    while !bytes.is_empty() {
        if stop.is_cancelled() {
            return Ok(());
        }
        match io::Write::write(&mut &*io, bytes) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole buffer to Windows stdio pipe",
                ));
            }
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn send_worker_error(
    error_tx: &mut Option<tokio::sync::oneshot::Sender<io::Error>>,
    error: io::Error,
) {
    if let Some(tx) = error_tx.take() {
        let _ = tx.send(error);
    }
}

#[cfg(windows)]
fn spawn_windows_pipe_writer<H>(io: H, name: &'static str) -> io::Result<WindowsPipeWriter<H>>
where
    H: std::os::windows::io::AsHandle + Send + Sync + 'static,
    for<'a> &'a H: io::Write,
{
    let (tx, mut rx) = mpsc::channel::<WindowsWriteCommand>(WINDOWS_STDIO_CHANNEL_CAPACITY);
    let (error_tx, error_rx) = tokio::sync::oneshot::channel();
    let worker = WindowsIoThread::spawn(name, io, move |worker_io, stop| {
        let mut error_tx = Some(error_tx);
        while let Some(command) = rx.blocking_recv() {
            if stop.is_cancelled() {
                break;
            }
            match command {
                WindowsWriteCommand::Bytes(bytes) => {
                    if let Err(error) = write_all_or_stop(worker_io, &bytes, stop) {
                        if !stop.is_cancelled()
                            || !is_windows_error(
                                &error,
                                windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED,
                            )
                        {
                            send_worker_error(&mut error_tx, error);
                        }
                        break;
                    }
                }
                WindowsWriteCommand::Flush(reply) => match io::Write::flush(&mut &*worker_io) {
                    Ok(()) => {
                        let _ = reply.send(Ok(()));
                    }
                    Err(error) => {
                        if let Err(Err(unsent)) = reply.send(Err(error)) {
                            send_worker_error(&mut error_tx, unsent);
                        }
                        break;
                    }
                },
                WindowsWriteCommand::Shutdown(reply) => {
                    let result = io::Write::flush(&mut &*worker_io);
                    if let Err(Err(unsent)) = reply.send(result) {
                        send_worker_error(&mut error_tx, unsent);
                    }
                    break;
                }
            }
        }
    })?;
    Ok(WindowsPipeWriter {
        state: WriterState::Open {
            sender: tx,
            reserve: None,
            pending_flush: None,
        },
        error_rx,
        worker,
    })
}

#[cfg(windows)]
fn poll_write_permit(
    sender: &mpsc::Sender<WindowsWriteCommand>,
    reserve: &mut Option<WindowsReserveFuture>,
    context: &mut Context<'_>,
) -> Poll<Result<mpsc::OwnedPermit<WindowsWriteCommand>, ()>> {
    if let Some(pending) = reserve.as_mut() {
        return match pending.as_mut().poll(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                *reserve = None;
                Poll::Ready(result)
            }
        };
    }
    match sender.clone().try_reserve_owned() {
        Ok(permit) => Poll::Ready(Ok(permit)),
        Err(mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(())),
        Err(mpsc::error::TrySendError::Full(owned)) => {
            let mut future: WindowsReserveFuture =
                Box::pin(async move { owned.reserve_owned().await.map_err(|_| ()) });
            match future.as_mut().poll(context) {
                Poll::Pending => {
                    *reserve = Some(future);
                    Poll::Pending
                }
                Poll::Ready(result) => Poll::Ready(result),
            }
        }
    }
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsHandle + Send + Sync + 'static> WindowsPipeWriter<H> {
    fn take_worker_error(&mut self) -> io::Error {
        self.error_rx
            .try_recv()
            .unwrap_or_else(|_| io::Error::new(io::ErrorKind::BrokenPipe, "stdio writer closed"))
    }

    fn record_failure(&mut self, error: io::Error) -> io::Error {
        self.state = WriterState::Failed {
            kind: error.kind(),
            message: error.to_string(),
        };
        error
    }

    fn check_worker_error(&mut self) -> Option<io::Error> {
        self.error_rx
            .try_recv()
            .ok()
            .map(|error| self.record_failure(error))
    }

    fn finish_reply_outcome(
        &mut self,
        outcome: Result<(), Option<io::Error>>,
    ) -> Poll<io::Result<()>> {
        match outcome {
            Ok(()) => {
                self.state = WriterState::ShutDown;
                Poll::Ready(Ok(()))
            }
            Err(Some(error)) => Poll::Ready(Err(self.record_failure(error))),
            Err(None) => {
                let error = self.take_worker_error();
                Poll::Ready(Err(self.record_failure(error)))
            }
        }
    }
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsHandle + Send + Sync + 'static> AsyncWrite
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
        if let Some(error) = self.check_worker_error() {
            return Poll::Ready(Err(error));
        }
        match &mut self.state {
            WriterState::Open {
                sender,
                reserve,
                pending_flush,
            } => match poll_write_permit(sender, reserve, context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(permit)) => {
                    *pending_flush = None;
                    permit.send(WindowsWriteCommand::Bytes(bytes::Bytes::copy_from_slice(
                        buffer,
                    )));
                    return Poll::Ready(Ok(buffer.len()));
                }
                Poll::Ready(Err(())) => {}
            },
            WriterState::Failed { kind, message } => {
                return Poll::Ready(Err(io::Error::new(*kind, message.clone())));
            }
            WriterState::ShuttingDown(_) | WriterState::ShutDown => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stdio writer shut down",
                )));
            }
        }
        let error = self.take_worker_error();
        Poll::Ready(Err(self.record_failure(error)))
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(error) = self.check_worker_error() {
            return Poll::Ready(Err(error));
        }
        let outcome = match &mut self.state {
            WriterState::Open {
                sender,
                reserve,
                pending_flush,
            } => {
                let mut closed = false;
                if pending_flush.is_none() {
                    match poll_write_permit(sender, reserve, context) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Ok(permit)) => {
                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                            permit.send(WindowsWriteCommand::Flush(reply_tx));
                            *pending_flush = Some(reply_rx);
                        }
                        Poll::Ready(Err(())) => closed = true,
                    }
                }
                if closed {
                    Err(None)
                } else {
                    match pending_flush.as_mut() {
                        None => return Poll::Ready(Ok(())),
                        Some(reply) => match Pin::new(reply).poll(context) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Ok(Ok(()))) => {
                                *pending_flush = None;
                                return Poll::Ready(Ok(()));
                            }
                            Poll::Ready(Ok(Err(error))) => Err(Some(error)),
                            Poll::Ready(Err(_)) => Err(None),
                        },
                    }
                }
            }
            WriterState::ShuttingDown(reply) => match Pin::new(reply).poll(context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(Ok(()))) => Ok(()),
                Poll::Ready(Ok(Err(error))) => Err(Some(error)),
                Poll::Ready(Err(_)) => Err(None),
            },
            WriterState::ShutDown => return Poll::Ready(Ok(())),
            WriterState::Failed { kind, message } => {
                return Poll::Ready(Err(io::Error::new(*kind, message.clone())));
            }
        };
        self.finish_reply_outcome(outcome)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(error) = self.check_worker_error() {
            return Poll::Ready(Err(error));
        }
        if let WriterState::Open {
            sender, reserve, ..
        } = &mut self.state
        {
            match poll_write_permit(sender, reserve, context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(permit)) => {
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    permit.send(WindowsWriteCommand::Shutdown(reply_tx));
                    self.state = WriterState::ShuttingDown(reply_rx);
                }
                Poll::Ready(Err(())) => {
                    let error = self.take_worker_error();
                    return Poll::Ready(Err(self.record_failure(error)));
                }
            }
        }
        let outcome = match &mut self.state {
            WriterState::ShuttingDown(reply) => match Pin::new(reply).poll(context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(Ok(()))) => Ok(()),
                Poll::Ready(Ok(Err(error))) => Err(Some(error)),
                Poll::Ready(Err(_)) => Err(None),
            },
            WriterState::ShutDown => return Poll::Ready(Ok(())),
            WriterState::Failed { kind, message } => {
                return Poll::Ready(Err(io::Error::new(*kind, message.clone())));
            }
            WriterState::Open { .. } => Err(None),
        };
        self.finish_reply_outcome(outcome)
    }
}

#[cfg(windows)]
impl<H: std::os::windows::io::AsHandle + Send + Sync + 'static> Drop for WindowsPipeWriter<H> {
    fn drop(&mut self) {
        self.state = WriterState::ShutDown;
        self.worker.stop_nonblocking();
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
    use super::{bridge_windows_stdio, spawn_windows_pipe_reader, spawn_windows_pipe_writer};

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
        let waits = super::windows_stdio_cancel_waits();
        assert_eq!(waits.retry_interval, std::time::Duration::from_millis(5));
        assert_eq!(waits.ok_wait, std::time::Duration::from_millis(50));
    }
}
