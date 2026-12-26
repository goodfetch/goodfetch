//! Non-blocking outbound write queue with RAII byte accounting for MCP engine
//! connections (ADR 0038; #4908).
//!
//! Call frames charge [`Unwritten`] upon admission and release their exact byte
//! count when dropped (either unsent on cancel/expiry or after the writer task
//! finishes writing and flushing the line). Control traffic (`$/cancel`,
//! `$/credit`, `events.subscribe`) bypasses admission refusal so cancellation
//! and credit pacing remain available even under write backpressure.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use goodfetch_protocol::connection::{CANCEL, CancelParams};
use goodfetch_protocol::events::{CREDIT, CreditParams};
use goodfetch_protocol::jsonrpc::{Notification, Request, RequestId, Version};
use serde_json::Value;
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::sync::{AtomicUsize, Ordering};

pub(super) fn encode_request(id: i64, method: &str, params: Value) -> Result<Vec<u8>, String> {
    let request = Request {
        jsonrpc: Version,
        id: RequestId::Number(id),
        method: method.to_owned(),
        params: Some(params),
    };
    encode_json_line(&request)
}

fn encode_json_line<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let mut bytes = serde_json::to_vec(value).map_err(|err| err.to_string())?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Shared counter of queued/unwritten bytes for admitted user tool calls.
#[derive(Clone, Debug)]
pub(super) struct Unwritten(Arc<AtomicUsize>);

impl Unwritten {
    /// Creates an empty byte counter.
    pub(super) fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    /// Returns the number of admitted user-call bytes not yet written.
    pub(super) fn bytes(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }

    /// Charges `line.len()` bytes and returns an RAII [`Frame`] that releases
    /// its current byte length on drop.
    pub(super) fn charge(&self, line: Vec<u8>) -> Frame {
        self.0.fetch_add(line.len(), Ordering::AcqRel);
        Frame {
            line,
            unwritten: Arc::clone(&self.0),
        }
    }
}

/// An admitted JSON-RPC request line whose byte length is tracked in
/// [`Unwritten`] for its entire lifetime.
#[derive(Debug)]
pub(super) struct Frame {
    line: Vec<u8>,
    unwritten: Arc<AtomicUsize>,
}

impl Frame {
    /// Returns the encoded wire bytes (newline-terminated JSON-RPC line).
    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.line
    }

    /// Deduct queued time from the wire timeout and adjust the charged byte count.
    pub(super) fn rewrite_timeout(&mut self, left_ms: u64) {
        let Ok(mut value) = serde_json::from_slice::<Value>(self.as_bytes()) else {
            return;
        };
        let Some(params) = value.get_mut("params").and_then(Value::as_object_mut) else {
            return;
        };
        params.insert("timeout".to_owned(), Value::from(left_ms));
        let Ok(new_line) = encode_json_line(&value) else {
            return;
        };
        let old_len = self.line.len();
        let new_len = new_line.len();
        if new_len >= old_len {
            self.unwritten
                .fetch_add(new_len - old_len, Ordering::AcqRel);
        } else {
            self.unwritten
                .fetch_sub(old_len - new_len, Ordering::AcqRel);
        }
        self.line = new_line;
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        self.unwritten.fetch_sub(self.line.len(), Ordering::AcqRel);
    }
}

/// One outbound wire message consumed by the writer task.
#[derive(Debug)]
pub(super) enum WriteItem {
    /// An admitted user call frame accounted in [`Unwritten`].
    Call(Frame),
    /// Actor-initiated control traffic (`$/cancel`, `$/credit`,
    /// `events.subscribe`) that stays available under admission pressure.
    Control(Vec<u8>),
}

/// Non-blocking sender feeding the dedicated writer task.
#[derive(Clone, Debug)]
pub(super) struct WriteQueue {
    sender: mpsc::UnboundedSender<WriteItem>,
}

/// Receiver owned exclusively by the dedicated writer task.
#[derive(Debug)]
pub(super) struct WriterRx {
    receiver: mpsc::UnboundedReceiver<WriteItem>,
}

/// Builds a linked [`WriteQueue`] and [`WriterRx`].
///
/// The channel is externally governed (STYLE.md): admitted [`WriteItem::Call`]
/// items are bounded by `Admission`'s `max_pending_calls` and
/// `max_queued_write_bytes`, and [`WriteItem::Control`] items are bounded by
/// active calls and at most one `events.subscribe` stream.
pub(super) fn channel() -> (WriteQueue, WriterRx) {
    #[expect(
        clippy::disallowed_methods,
        reason = "externally bounded by Admission (max_pending_calls, max_queued_write_bytes) and active control messages (STYLE.md)"
    )]
    let (sender, receiver) = mpsc::unbounded_channel();
    (WriteQueue { sender }, WriterRx { receiver })
}

impl WriteQueue {
    /// Queues an admitted call [`Frame`] for the writer task.
    pub(super) fn send_frame(&self, frame: Frame) -> Result<(), Frame> {
        self.sender
            .send(WriteItem::Call(frame))
            .map_err(|err| match err.0 {
                WriteItem::Call(frame) => frame,
                WriteItem::Control(_) => unreachable!("sent Call variant"),
            })
    }

    /// Queues a control line (`$/cancel`, `$/credit`, `events.subscribe`).
    pub(super) fn send_control(&self, line: Vec<u8>) -> bool {
        self.sender.send(WriteItem::Control(line)).is_ok()
    }

    pub(super) fn send_cancel(&self, id: i64) {
        let params = serde_json::to_value(CancelParams {
            id: RequestId::Number(id),
        })
        .expect("invariant: CancelParams serializes");
        self.notify(CANCEL, params);
    }

    pub(super) fn grant_credit(&self, id: i64, credits: u32) {
        let params = serde_json::to_value(CreditParams {
            id: RequestId::Number(id),
            credits,
        })
        .expect("invariant: CreditParams serializes");
        self.notify(CREDIT, params);
    }

    fn notify(&self, method: &str, params: Value) {
        let notification = Notification {
            jsonrpc: Version,
            method: method.to_owned(),
            params: Some(params),
        };
        if let Ok(line) = encode_json_line(&notification) {
            let _ = self.send_control(line);
        }
    }

    /// Resolves once the writer task has stopped and dropped its receiver.
    pub(super) async fn closed(&self) {
        self.sender.closed().await;
    }
}

/// Drains [`WriterRx`] to `write_half` in FIFO order until `shutdown` fires,
/// all senders drop, or an I/O error occurs.
pub(super) async fn run_writer<W: AsyncWrite + Unpin>(
    mut rx: WriterRx,
    mut write_half: W,
    shutdown: CancellationToken,
) {
    loop {
        let item = tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                try_flush_pending_controls(&mut rx, &mut write_half);
                return;
            }
            maybe = rx.receiver.recv() => match maybe {
                Some(item) => item,
                None => break,
            },
        };
        let bytes = match &item {
            WriteItem::Call(frame) => frame.as_bytes(),
            WriteItem::Control(bytes) => bytes.as_slice(),
        };
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            result = write_half.write_all(bytes) => {
                if let Err(error) = result {
                    tracing::debug!(%error, "engine write failed");
                    return;
                }
            }
        }
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            result = write_half.flush() => {
                if let Err(error) = result {
                    tracing::debug!(%error, "engine flush failed");
                    return;
                }
            }
        }
        // `item` drops here, releasing `Frame` bytes from `Unwritten`.
        drop(item);
    }
    tokio::select! {
        biased;
        () = shutdown.cancelled() => {}
        _ = write_half.shutdown() => {}
    }
}

/// Best-effort non-blocking flush of already-queued control frames (such as
/// `$/cancel`) on shutdown so a `cancel` followed immediately by `close()`
/// still delivers the cancellation on a ready pipe without ever blocking on a
/// stalled pipe.
fn try_flush_pending_controls<W: AsyncWrite + Unpin>(rx: &mut WriterRx, write_half: &mut W) {
    let mut cx = Context::from_waker(Waker::noop());
    while let Ok(item) = rx.receiver.try_recv() {
        let WriteItem::Control(bytes) = item else {
            continue;
        };
        let mut written = 0;
        while written < bytes.len() {
            match Pin::new(&mut *write_half).poll_write(&mut cx, &bytes[written..]) {
                Poll::Ready(Ok(0) | Err(_)) | Poll::Pending => return,
                Poll::Ready(Ok(n)) => written += n,
            }
        }
        if !matches!(
            Pin::new(&mut *write_half).poll_flush(&mut cx),
            Poll::Ready(Ok(()))
        ) {
            return;
        }
    }
}
