//! The Politeness file's wake endpoints (ADR 0053): where an engine waiting
//! for a Permit is woken by the engine that gave one back, with no polling.
//! A Unix socket, readable and writable by its owner alone, on macOS and
//! Linux, and a named pipe on Windows. Each wake is one short message on a
//! connection of its own.

use std::io;
use std::path::Path;

/// The most bytes one wake carries.
const LONGEST_WAKE: u64 = 4096;

/// A wake endpoint's listener.
pub(crate) struct WakeListener(Listening);

#[cfg(unix)]
#[expect(
    clippy::disallowed_types,
    reason = "the transport module is the one place that opens sockets (ADR 0060)"
)]
struct Listening(tokio::net::UnixListener);

#[cfg(windows)]
struct Listening {
    name: String,
    #[expect(
        clippy::disallowed_types,
        reason = "the transport module is the one place that opens pipes (ADR 0060)"
    )]
    server: tokio::net::windows::named_pipe::NamedPipeServer,
}

/// Listens for wakes: on a Unix socket at `place` on macOS and Linux, and
/// on a fresh host-unique named pipe on Windows. Answers the endpoint a
/// waiter's row names.
///
/// It blocks on the file system, so it runs as its owner's blocking work
/// ([`crate::tasks::TaskOwner::blocking`]), in the runtime's context, which
/// registers the listener: inline under
/// [`crate::tasks::BlockingPolicy::Inline`], so a run replays from its seed
/// whatever the host's load, where the runtime's own blocking pool let the
/// other tasks run for as long as its thread took.
///
/// # Errors
///
/// When the OS refuses the socket or the pipe.
#[cfg(unix)]
pub(crate) fn listen_wakes(place: &Path) -> io::Result<(WakeListener, String)> {
    let listener = super::bind_private_unix(place)?;
    let endpoint = place.to_str().map(str::to_owned).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "a wake endpoint's path is not Unicode",
        )
    })?;
    Ok((WakeListener(Listening(listener)), endpoint))
}

/// Process-wide monotonic counter for Windows wake pipe names so two
/// listeners in the same process never share a pipe name even if a prior
/// folder dropped before its listener handle closed.
#[cfg(windows)]
static NEXT_WAKE_PIPE: goodfetch_sync::StaticAtomicU64 = goodfetch_sync::StaticAtomicU64::new(0);

/// Options shared by the first and every replacement instance of a Windows
/// wake pipe: inbound-only (clients write wakes; non-owners who only hold the
/// default pipe DACL's read permission cannot open the pipe) and local-only
/// (rejects remote clients).
#[cfg(windows)]
fn wake_pipe_options() -> tokio::net::windows::named_pipe::ServerOptions {
    let mut options = tokio::net::windows::named_pipe::ServerOptions::new();
    options
        .access_inbound(true)
        .access_outbound(false)
        .reject_remote_clients(true);
    options
}

/// Builds a host-unique, unguessable, lowercase Windows named-pipe path for a
/// wake endpoint. Windows named pipes share a host-global, case-insensitive
/// namespace (`\\.\pipe\`), so deriving the name from a temporary folder's
/// 6-character suffix risks `ERROR_ACCESS_DENIED` (`FILE_FLAG_FIRST_PIPE_INSTANCE`)
/// collisions across parallel processes, isolated `TEMP` directories, or a
/// dropped folder whose listener handle has not yet closed.
#[cfg(windows)]
fn next_wake_pipe_name() -> io::Result<String> {
    let seq = NEXT_WAKE_PIPE.fetch_add(1, goodfetch_sync::Ordering::Relaxed);
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
    let token = u128::from_be_bytes(random);
    Ok(format!(
        r"\\.\pipe\goodfetch-wake-{}-{seq}-{token:032x}",
        std::process::id()
    ))
}

/// Listens for wakes on a fresh host-unique named pipe, as blocking work as
/// on Unix. A pipe's name is global and case-insensitive on Windows, so each
/// listener gets its own PID, monotonic counter, and 128-bit OS-random hex
/// token rather than sharing `place`'s folder name, and holds it exclusively
/// via `first_pipe_instance(true)` while rejecting remote and read-only
/// clients.
///
/// # Errors
///
/// When the OS refuses the pipe or cannot supply randomness.
#[cfg(windows)]
pub(crate) fn listen_wakes(place: &Path) -> io::Result<(WakeListener, String)> {
    let _ = place;
    let name = next_wake_pipe_name()?;
    let server = wake_pipe_options()
        .first_pipe_instance(true)
        .create(&name)?;
    Ok((
        WakeListener(Listening {
            name: name.clone(),
            server,
        }),
        name,
    ))
}

impl WakeListener {
    /// The next wake's message.
    ///
    /// # Errors
    ///
    /// When the OS fails to accept a connection or read it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses at most the wake it was reading; its
    /// waiter is woken again by the next Permit given back, or by its own
    /// deadline.
    pub(crate) async fn accept(&mut self) -> io::Result<Vec<u8>> {
        use tokio::io::AsyncReadExt as _;
        let mut message = Vec::new();
        #[cfg(unix)]
        {
            let (stream, _) = self.0.0.accept().await?;
            stream.take(LONGEST_WAKE).read_to_end(&mut message).await?;
        }
        #[cfg(windows)]
        {
            self.0.server.connect().await?;
            let next = wake_pipe_options().create(&self.0.name)?;
            let connected = std::mem::replace(&mut self.0.server, next);
            connected
                .take(LONGEST_WAKE)
                .read_to_end(&mut message)
                .await?;
        }
        Ok(message)
    }
}

/// Wakes the waiter whose wake endpoint is `endpoint` with `message`.
///
/// # Errors
///
/// `NotFound` or `ConnectionRefused` when nothing listens there any more,
/// such as the endpoint of an engine that ended; another error when the OS
/// failed otherwise.
///
/// # Cancel safety
///
/// Dropping the future sends at most a partial message, which the listener
/// reads as no wake.
pub(crate) async fn wake(endpoint: &str, message: &[u8]) -> io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    #[cfg(unix)]
    {
        #[expect(
            clippy::disallowed_types,
            reason = "the transport module is the one place that opens sockets (ADR 0060)"
        )]
        let mut stream = tokio::net::UnixStream::connect(endpoint).await?;
        stream.write_all(message).await?;
        stream.shutdown().await
    }
    #[cfg(windows)]
    {
        let mut pipe = tokio::net::windows::named_pipe::ClientOptions::new()
            .read(false)
            .write(true)
            .open(endpoint)?;
        pipe.write_all(message).await?;
        pipe.shutdown().await
    }
}

/// Whether a wake's failure says nothing listens at its endpoint any more.
pub(crate) fn is_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

#[cfg(test)]
mod tests;
