//! Dedicated Windows stdio pipe thread bridge with non-blocking `CancelIoEx`
//! teardown (#3498), keeping permanent blocking `stdin` reads off Tokio's
//! blocking pool.

#[cfg(windows)]
use std::io;
#[cfg(windows)]
use std::pin::Pin;
#[cfg(windows)]
use std::task::{Context, Poll};

#[cfg(windows)]
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
#[cfg(windows)]
use tokio::sync::mpsc;

#[cfg(windows)]
use super::Connection;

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
pub(super) struct WindowsCancelWaits {
    pub(super) retry_interval: std::time::Duration,
    pub(super) ok_wait: std::time::Duration,
}

#[cfg(any(windows, test))]
pub(super) fn windows_stdio_cancel_waits() -> WindowsCancelWaits {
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
pub(super) fn bridge_windows_stdio<R, W>(reader: R, writer: W) -> io::Result<Connection>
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
/// `transport` is a leaf module (depending only on `tls_provider` in
/// `modules.toml`), so it cannot import `crate::tasks`; dedicated OS threads
/// are intentional here to keep blocking stdio completely off Tokio's blocking
/// pool (#3498). Panics are caught and logged at `error` per ADR 0148, and
/// `Drop` never blocks Tokio async workers.
#[cfg(windows)]
pub(super) struct WindowsIoThread<H: std::os::windows::io::AsHandle + Send + Sync + 'static> {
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
    pub(super) fn reaped_token(&self) -> tokio_util::sync::CancellationToken {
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
pub(super) struct WindowsPipeReader<H: std::os::windows::io::AsHandle + Send + Sync + 'static> {
    rx: Option<mpsc::Receiver<io::Result<bytes::Bytes>>>,
    buffered: bytes::Bytes,
    pub(super) worker: WindowsIoThread<H>,
}

#[cfg(windows)]
pub(super) fn spawn_windows_pipe_reader<H>(
    io: H,
    name: &'static str,
) -> io::Result<WindowsPipeReader<H>>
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
pub(super) struct WindowsPipeWriter<H: std::os::windows::io::AsHandle + Send + Sync + 'static> {
    state: WriterState,
    error_rx: tokio::sync::oneshot::Receiver<io::Error>,
    pub(super) worker: WindowsIoThread<H>,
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
pub(super) fn spawn_windows_pipe_writer<H>(
    io: H,
    name: &'static str,
) -> io::Result<WindowsPipeWriter<H>>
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
