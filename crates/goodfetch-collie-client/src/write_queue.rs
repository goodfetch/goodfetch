//! The Connection's write queue: the lines its writer writes, in the
//! order sent, and how many of their bytes it has not written yet, which
//! `connection.max_queued_write_bytes` bounds (issue 3189).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::mpsc;

use crate::sync::AtomicUsize;

/// One count for frames awaiting dispatch, and one per writer. Replacing
/// the writer retires its count even if it finishes a write much later.
#[derive(Clone, Debug, Default)]
pub(crate) struct Unwritten(Arc<AtomicUsize>);

impl Unwritten {
    pub(crate) fn bytes(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn charge(&self, line: Vec<u8>) -> Frame {
        self.0.fetch_add(line.len(), Ordering::Relaxed);
        Frame {
            line,
            count: self.clone(),
        }
    }
}

/// A line keeps its full charge until the writer flushes it, or until
/// cancellation or a failed write discards it.
pub(crate) struct Frame {
    line: Vec<u8>,
    count: Unwritten,
}

impl Frame {
    pub(crate) fn line(&self) -> &[u8] {
        &self.line
    }

    /// Replaces the frame's encoded line and adjusts the shared unwritten byte
    /// count by the exact signed delta so `connection.max_queued_write_bytes`
    /// accounting stays exact.
    pub(crate) fn replace_line(&mut self, new_line: Vec<u8>) {
        let old_len = self.line.len();
        let new_len = new_line.len();
        if new_len > old_len {
            self.count.0.fetch_add(new_len - old_len, Ordering::Relaxed);
        } else if old_len > new_len {
            self.count.0.fetch_sub(old_len - new_len, Ordering::Relaxed);
        }
        self.line = new_line;
    }

    /// Called under the admission lock, so admission sees one charge.
    pub(crate) fn dispatch(&mut self, writer: &Unwritten) {
        writer.0.fetch_add(self.line.len(), Ordering::Relaxed);
        self.count.0.fetch_sub(self.line.len(), Ordering::Relaxed);
        self.count = writer.clone();
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        self.count.0.fetch_sub(self.line.len(), Ordering::Relaxed);
    }
}

/// What sends lines to the Connection's writer.
#[derive(Clone, Debug)]
pub(crate) struct WriteQueue {
    lines: mpsc::UnboundedSender<Frame>,
    unwritten: Unwritten,
}

/// A [`WriteQueue`] that does not keep the Connection's writer going.
#[derive(Debug)]
pub(crate) struct WeakWriteQueue {
    lines: mpsc::WeakUnboundedSender<Frame>,
    unwritten: Unwritten,
}

/// What the writer takes lines from.
#[derive(Debug)]
pub(crate) struct QueuedLines {
    lines: mpsc::UnboundedReceiver<Frame>,
}

/// A new write queue and what its writer takes lines from.
pub(crate) fn write_queue() -> (WriteQueue, QueuedLines) {
    #[expect(
        clippy::disallowed_methods,
        reason = "externally bounded by Unwritten admission limits while letting control frames pass a saturated queue (STYLE.md)"
    )]
    let (lines, taken) = mpsc::unbounded_channel();
    (
        WriteQueue {
            lines,
            unwritten: Unwritten::default(),
        },
        QueuedLines { lines: taken },
    )
}

impl WriteQueue {
    /// Control traffic and replies count towards the next admission but
    /// must always be able to pass a saturated queue.
    pub(crate) fn send(&self, line: Vec<u8>) -> Result<(), ()> {
        self.send_frame(self.unwritten.charge(line))
    }

    pub(crate) fn send_frame(&self, frame: Frame) -> Result<(), ()> {
        self.lines.send(frame).map_err(|_| ())
    }

    /// The writer can fail independently of the link's input. While a
    /// sender is live, only an early exit closes the receiver.
    pub(crate) async fn closed(&self) {
        self.lines.closed().await;
    }

    pub(crate) fn unwritten(&self) -> Unwritten {
        self.unwritten.clone()
    }

    /// The queue, without keeping the writer going.
    pub(crate) fn downgrade(&self) -> WeakWriteQueue {
        WeakWriteQueue {
            lines: self.lines.downgrade(),
            unwritten: self.unwritten.clone(),
        }
    }
}

impl WeakWriteQueue {
    /// The queue, while its writer goes on.
    pub(crate) fn upgrade(&self) -> Option<WriteQueue> {
        Some(WriteQueue {
            lines: self.lines.upgrade()?,
            unwritten: self.unwritten.clone(),
        })
    }
}

impl QueuedLines {
    /// The next line to write, once every sender is gone none.
    pub(crate) async fn next(&mut self) -> Option<Frame> {
        self.lines.recv().await
    }
}
