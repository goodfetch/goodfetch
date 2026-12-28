//! Bounded outbound JSON-RPC write queue with dual-counter RAII byte accounting
//! (`queued` and `writer`) and shared writer task (ADR 0038).
//!
//! Call frames charge an admission-side `queued` [`Unwritten`] counter until
//! dispatched, when [`Frame::dispatch`] atomically transfers ownership to the
//! active writer's [`Unwritten`] counter. Control frames (`$/cancel`,
//! `$/credit`, notifications, `events.subscribe`) are also wrapped in an RAII
//! [`Frame`] charged to `writer` while bypassing admission refusal so
//! cancellation and credit pacing always pass a saturated queue.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::sync::{AtomicUsize, Ordering};
use crate::wire;

/// Shared atomic counter of unwritten bytes.
///
/// Connections maintain one counter for frames awaiting dispatch (`queued`)
/// and one per writer task (`writer`) so replacing a writer retires its count
/// cleanly even if an earlier write finishes later.
#[derive(Clone, Debug, Default)]
pub struct Unwritten(Arc<AtomicUsize>);

impl Unwritten {
    /// Creates an empty byte counter initialized to zero.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the currently charged unwritten byte count.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }

    /// Charges `line.len()` bytes and returns an RAII [`Frame`] that releases
    /// its exact current length on drop.
    #[must_use]
    pub fn charge(&self, line: Vec<u8>) -> Frame {
        self.0.fetch_add(line.len(), Ordering::AcqRel);
        Frame {
            line,
            count: self.clone(),
        }
    }
}

/// An encoded JSON-RPC wire line whose exact byte length stays charged to an
/// [`Unwritten`] counter until dropped or transferred via [`Frame::dispatch`].
#[derive(Debug)]
pub struct Frame {
    line: Vec<u8>,
    count: Unwritten,
}

impl Frame {
    /// Returns the encoded newline-terminated JSON-RPC wire bytes.
    #[must_use]
    pub fn line(&self) -> &[u8] {
        &self.line
    }

    /// Returns the encoded line length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.line.len()
    }

    /// Returns `true` when the encoded line is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.line.is_empty()
    }

    /// Replaces the frame's encoded line and adjusts the shared [`Unwritten`]
    /// count by the exact signed delta.
    pub fn replace_line(&mut self, new_line: Vec<u8>) {
        let old_len = self.line.len();
        let new_len = new_line.len();
        if new_len > old_len {
            self.count.0.fetch_add(new_len - old_len, Ordering::AcqRel);
        } else if old_len > new_len {
            self.count.0.fetch_sub(old_len - new_len, Ordering::AcqRel);
        }
        self.line = new_line;
    }

    /// Rewrites `params["timeout"]` in place to `left_ms` and updates the
    /// charged byte count by the exact delta, returning `true` when rewritten.
    pub fn rewrite_wire_timeout(&mut self, left_ms: u64) -> bool {
        let Some(rewritten) = wire::rewrite_wire_timeout(&self.line, left_ms) else {
            return false;
        };
        self.replace_line(rewritten);
        true
    }

    /// Transfers this frame's byte charge from its current [`Unwritten`]
    /// counter (typically `queued`) to `writer`. Call under the admission lock
    /// so admission sees one continuous charge across `queued + writer`.
    pub fn dispatch(&mut self, writer: &Unwritten) {
        let len = self.line.len();
        writer.0.fetch_add(len, Ordering::AcqRel);
        self.count.0.fetch_sub(len, Ordering::AcqRel);
        self.count = writer.clone();
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        self.count.0.fetch_sub(self.line.len(), Ordering::AcqRel);
    }
}

/// Distinguishes admitted user calls from control traffic so cancellation-driven
/// non-blocking shutdown flushes only queued control frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    /// Admitted user call frame.
    Call,
    /// Control frame (`$/cancel`, `$/credit`, notifications, `events.subscribe`).
    Control,
}

#[derive(Debug)]
struct QueuedFrame {
    kind: FrameKind,
    frame: Frame,
}

/// Cloneable non-blocking sender feeding the dedicated writer task.
#[derive(Clone, Debug)]
pub struct WriteQueue {
    lines: mpsc::UnboundedSender<QueuedFrame>,
    unwritten: Unwritten,
}

/// A [`WriteQueue`] handle that does not keep the writer task alive.
#[derive(Debug)]
pub struct WeakWriteQueue {
    lines: mpsc::WeakUnboundedSender<QueuedFrame>,
    unwritten: Unwritten,
}

/// Receiver half consumed exclusively by [`run_writer`].
#[derive(Debug)]
pub struct QueuedLines {
    lines: mpsc::UnboundedReceiver<QueuedFrame>,
}

/// Creates a paired [`WriteQueue`] and [`QueuedLines`] backed by a fresh
/// writer-side [`Unwritten`] byte counter.
#[must_use]
pub fn write_queue() -> (WriteQueue, QueuedLines) {
    #[expect(
        clippy::disallowed_methods,
        reason = "externally bounded by Unwritten admission limits while letting control frames pass a saturated queue (STYLE.md)"
    )]
    let (lines, taken) = mpsc::unbounded_channel();
    (
        WriteQueue {
            lines,
            unwritten: Unwritten::new(),
        },
        QueuedLines { lines: taken },
    )
}

impl WriteQueue {
    /// Charges `line` to the writer's [`Unwritten`] counter and queues it as a
    /// [`FrameKind::Control`] frame so control traffic and replies count toward
    /// future admission checks while always passing a saturated queue.
    ///
    /// # Errors
    ///
    /// Returns the unsent [`Frame`] if the writer task has already stopped.
    pub fn send_control(&self, line: Vec<u8>) -> Result<(), Frame> {
        let frame = self.unwritten.charge(line);
        self.send_control_frame(frame)
    }

    /// Queues an already-charged [`Frame`] as [`FrameKind::Control`].
    ///
    /// # Errors
    ///
    /// Returns the unsent [`Frame`] if the writer task has already stopped.
    pub fn send_control_frame(&self, frame: Frame) -> Result<(), Frame> {
        self.lines
            .send(QueuedFrame {
                kind: FrameKind::Control,
                frame,
            })
            .map_err(|err| err.0.frame)
    }

    /// Queues an admitted [`Frame`] as [`FrameKind::Call`].
    ///
    /// # Errors
    ///
    /// Returns the unsent [`Frame`] if the writer task has already stopped.
    pub fn send_frame(&self, frame: Frame) -> Result<(), Frame> {
        self.lines
            .send(QueuedFrame {
                kind: FrameKind::Call,
                frame,
            })
            .map_err(|err| err.0.frame)
    }

    /// Encodes and queues a canonical `$/cancel` control frame for request `id`.
    pub fn send_cancel(&self, id: i64) -> bool {
        match wire::encode_cancel_line(id) {
            Ok(line) => self.send_control(line).is_ok(),
            Err(error) => {
                tracing::warn!(id, %error, "failed to encode $/cancel notification");
                false
            }
        }
    }

    /// Encodes and queues a canonical `$/credit` control frame granting
    /// `credits` items to streaming request `id`.
    pub fn grant_credit(&self, id: i64, credits: u32) -> bool {
        match wire::encode_credit_line(id, credits) {
            Ok(line) => self.send_control(line).is_ok(),
            Err(error) => {
                tracing::warn!(id, credits, %error, "failed to encode $/credit notification");
                false
            }
        }
    }

    /// Resolves once the writer task has stopped and dropped its receiver.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future only cancels the readiness wait on the
    /// underlying channel without affecting queued frames or queue closure state.
    pub async fn closed(&self) {
        self.lines.closed().await;
    }

    /// Returns a handle to the writer's [`Unwritten`] byte counter.
    #[must_use]
    pub fn unwritten(&self) -> Unwritten {
        self.unwritten.clone()
    }

    /// Downgrades to a [`WeakWriteQueue`] that does not keep the writer alive.
    #[must_use]
    pub fn downgrade(&self) -> WeakWriteQueue {
        WeakWriteQueue {
            lines: self.lines.downgrade(),
            unwritten: self.unwritten.clone(),
        }
    }
}

impl WeakWriteQueue {
    /// Upgrades back to a live [`WriteQueue`] while the writer is still running.
    #[must_use]
    pub fn upgrade(&self) -> Option<WriteQueue> {
        Some(WriteQueue {
            lines: self.lines.upgrade()?,
            unwritten: self.unwritten.clone(),
        })
    }
}

impl QueuedLines {
    /// Receives the next queued frame, or `None` once every sender has dropped.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: delegates directly to [`mpsc::UnboundedReceiver::recv`], so
    /// dropping the future before it resolves leaves every queued [`Frame`] in
    /// the channel without losing messages or corrupting [`Unwritten`] byte
    /// accounting.
    pub async fn next(&mut self) -> Option<Frame> {
        self.lines.recv().await.map(|item| item.frame)
    }
}

async fn wait_shutdown(shutdown: Option<&CancellationToken>) {
    match shutdown {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Drains [`QueuedLines`] to `writer` in FIFO order until all senders drop,
/// `shutdown` cancels (if provided), or a write/flush error occurs.
///
/// When `shutdown` fires between frames, runs [`try_flush_pending_controls`]
/// so already-queued control frames (such as `$/cancel`) still flush on a
/// ready stream without blocking on a stalled stream.
///
/// # Cancel safety
///
/// Not cancel-safe once a frame write is in progress: dropping this future (or
/// cancelling `shutdown` mid-`write_all` or mid-`flush`) can leave a partial
/// JSON-RPC line on `writer`, and any remaining queued [`Frame`]s are dropped
/// (releasing their [`Unwritten`] byte counts) without being written. Prefer
/// cancelling via `shutdown` at frame boundaries or dropping all [`WriteQueue`]
/// senders when clean frame delivery is required.
pub async fn run_writer<W: AsyncWrite + Unpin>(
    mut lines: QueuedLines,
    mut writer: W,
    shutdown: Option<CancellationToken>,
) {
    loop {
        let item = tokio::select! {
            biased;
            () = wait_shutdown(shutdown.as_ref()) => {
                try_flush_pending_controls(&mut lines, &mut writer);
                return;
            }
            maybe = lines.lines.recv() => match maybe {
                Some(item) => item,
                None => break,
            },
        };
        let bytes = item.frame.line();
        tokio::select! {
            biased;
            () = wait_shutdown(shutdown.as_ref()) => return,
            result = writer.write_all(bytes) => {
                if let Err(error) = result {
                    tracing::debug!(%error, "the Connection's output closed");
                    return;
                }
            }
        }
        tokio::select! {
            biased;
            () = wait_shutdown(shutdown.as_ref()) => return,
            result = writer.flush() => {
                if let Err(error) = result {
                    tracing::debug!(%error, "the Connection's output closed");
                    return;
                }
            }
        }
        // Dropping `item` releases its `Frame` bytes from `writer`'s `Unwritten`.
        drop(item);
    }
    tokio::select! {
        biased;
        () = wait_shutdown(shutdown.as_ref()) => {}
        result = writer.shutdown() => {
            if let Err(error) = result {
                tracing::debug!(%error, "the Connection's output was already closed");
            }
        }
    }
}

/// Best-effort non-blocking flush of already-queued [`FrameKind::Control`]
/// frames on cancellation-driven shutdown so a `cancel` followed immediately
/// by `close()` still delivers `$/cancel` on a ready stream without blocking
/// on a stalled stream.
fn try_flush_pending_controls<W: AsyncWrite + Unpin>(lines: &mut QueuedLines, writer: &mut W) {
    let mut cx = Context::from_waker(Waker::noop());
    while let Ok(item) = lines.lines.try_recv() {
        if item.kind != FrameKind::Control {
            continue;
        }
        let bytes = item.frame.line();
        let mut written = 0;
        while written < bytes.len() {
            match Pin::new(&mut *writer).poll_write(&mut cx, &bytes[written..]) {
                Poll::Ready(Ok(0) | Err(_)) | Poll::Pending => return,
                Poll::Ready(Ok(n)) => written += n,
            }
        }
        if !matches!(
            Pin::new(&mut *writer).poll_flush(&mut cx),
            Poll::Ready(Ok(()))
        ) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt as _;
    use tokio_util::sync::CancellationToken;

    use super::{Unwritten, run_writer, write_queue};
    use crate::call_bounds::CallBounds;

    #[test]
    fn frame_replace_line_dispatch_and_drop_keep_exact_byte_deltas() {
        let queued = Unwritten::new();
        let writer = Unwritten::new();

        let mut frame = queued.charge(b"12345\n".to_vec());
        assert_eq!(queued.bytes(), 6);
        assert_eq!(writer.bytes(), 0);

        // Shrink: 6 -> 4
        frame.replace_line(b"123\n".to_vec());
        assert_eq!(queued.bytes(), 4);

        // Equal length: 4 -> 4
        frame.replace_line(b"abc\n".to_vec());
        assert_eq!(queued.bytes(), 4);

        // Grow: 4 -> 10
        frame.replace_line(b"123456789\n".to_vec());
        assert_eq!(queued.bytes(), 10);

        // Dispatch transfers exact count from queued to writer.
        frame.dispatch(&writer);
        assert_eq!(queued.bytes(), 0);
        assert_eq!(writer.bytes(), 10);

        // Drop releases from writer.
        drop(frame);
        assert_eq!(queued.bytes(), 0);
        assert_eq!(writer.bytes(), 0);
    }

    #[test]
    fn control_frames_charge_writer_bytes_and_pass_admission_saturation() {
        let bounds = CallBounds::from_overrides(Some(10), Some(16)).unwrap();
        let queued = Unwritten::new();
        let (writes, mut rx) = write_queue();
        let writer_unwritten = writes.unwritten();

        // Fill admission beyond its 16-byte bound with one oversized initial call.
        let mut call = queued.charge(vec![b'x'; 32]);
        assert!(bounds.refuses_bytes(0, 32).is_none());
        call.dispatch(&writer_unwritten);
        writes.send_frame(call).unwrap();
        assert_eq!(writer_unwritten.bytes(), 32);

        // A second call is refused by admission saturation.
        let waiting = queued.bytes().saturating_add(writer_unwritten.bytes());
        assert!(bounds.refuses_bytes(waiting, 4).is_some());

        // Control traffic (`$/cancel`) still passes saturation AND charges `writer`.
        assert!(writes.send_cancel(7));
        assert!(writer_unwritten.bytes() > 32);

        // Draining both frames releases every byte back to zero.
        let rt = goodfetch_runtime::current_thread().build().unwrap();
        rt.block_on(async {
            let first = rx.next().await.unwrap();
            let second = rx.next().await.unwrap();
            drop(first);
            drop(second);
        });
        assert_eq!(queued.bytes(), 0);
        assert_eq!(writer_unwritten.bytes(), 0);
    }

    #[test]
    fn run_writer_flushes_pending_controls_on_cancellation_and_skips_calls() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (client_write, mut server_read) = tokio::io::duplex(4096);
            let (writes, rx) = write_queue();
            let writer_unwritten = writes.unwritten();
            let shutdown = CancellationToken::new();

            // Queue a call frame AND a control cancel frame, then cancel shutdown
            // before starting `run_writer` so the biased shutdown branch runs.
            let queued = Unwritten::new();
            let mut call = queued.charge(b"{\"call\":1}\n".to_vec());
            call.dispatch(&writer_unwritten);
            writes.send_frame(call).unwrap();
            assert!(writes.send_cancel(99));
            assert!(writer_unwritten.bytes() > 0);

            shutdown.cancel();
            run_writer(rx, client_write, Some(shutdown)).await;
            drop(writes);

            let mut buf = String::new();
            server_read.read_to_string(&mut buf).await.unwrap();
            assert!(
                !buf.contains("\"call\":1"),
                "call frame must be skipped on cancelled shutdown, got: {buf}"
            );
            assert!(
                buf.contains("$/cancel") && buf.contains("99"),
                "pending control frame must flush on cancelled shutdown, got: {buf}"
            );
            assert_eq!(writer_unwritten.bytes(), 0);
        });
    }

    #[test]
    fn run_writer_drains_all_frames_without_shutdown_token_and_shuts_down() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (client_write, mut server_read) = tokio::io::duplex(4096);
            let (writes, rx) = write_queue();
            let writer_unwritten = writes.unwritten();

            let queued = Unwritten::new();
            let mut call = queued.charge(b"{\"id\":1}\n".to_vec());
            call.dispatch(&writer_unwritten);
            writes.send_frame(call).unwrap();
            writes.send_control(b"{\"ctrl\":2}\n".to_vec()).unwrap();
            drop(writes);

            run_writer(rx, client_write, None).await;

            let mut buf = String::new();
            server_read.read_to_string(&mut buf).await.unwrap();
            assert_eq!(buf, "{\"id\":1}\n{\"ctrl\":2}\n");
            assert_eq!(writer_unwritten.bytes(), 0);
        });
    }
}
