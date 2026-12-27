//! Bounded, redacted child-stderr reader for first-party Sink processes.
//!
//! Overflow bytes past [`MAX_STDERR_LINE_BYTES`] on a single line are drained
//! through the next `\n` without allocating so a noisy child cannot OOM the
//! host or deadlock on a full stderr pipe.

use std::io;

use goodfetch_engine::mask::{Masks, Scope as MaskScope};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, BufReader};

/// Maximum retained bytes per stderr diagnostic line from a Sink process.
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct BoundedStderrLine {
    pub(super) text: String,
    pub(super) truncated: bool,
}

/// Bounded `\n`-delimited reader for child stderr lines that caps retained
/// memory at `max_bytes` while draining any overflow bytes through `\n`.
pub(super) struct BoundedStderrReader {
    buf: Vec<u8>,
    truncated: bool,
    max_bytes: usize,
}

impl BoundedStderrReader {
    pub(super) const fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            truncated: false,
            max_bytes,
        }
    }

    pub(super) async fn next_line<R: AsyncBufRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<Option<BoundedStderrLine>> {
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                if self.buf.is_empty() && !self.truncated {
                    return Ok(None);
                }
                return Ok(Some(self.finish_line()));
            }

            let newline_pos = chunk.iter().position(|&b| b == b'\n');
            let data = &chunk[..newline_pos.unwrap_or(chunk.len())];
            if !self.truncated {
                let remaining = self.max_bytes.saturating_sub(self.buf.len());
                if data.len() <= remaining {
                    self.buf.extend_from_slice(data);
                } else {
                    self.buf.extend_from_slice(&data[..remaining]);
                    self.truncated = true;
                }
            }

            let consumed = newline_pos.map_or(chunk.len(), |pos| pos + 1);
            reader.consume(consumed);

            if newline_pos.is_some() {
                return Ok(Some(self.finish_line()));
            }
        }
    }

    fn finish_line(&mut self) -> BoundedStderrLine {
        if !self.truncated && self.buf.last() == Some(&b'\r') {
            self.buf.pop();
        }
        let text = String::from_utf8_lossy(&self.buf).into_owned();
        let truncated = self.truncated;
        self.buf.clear();
        self.truncated = false;
        BoundedStderrLine { text, truncated }
    }
}

pub(super) async fn drain_bounded_stderr<R: tokio::io::AsyncRead + Unpin>(
    stderr: R,
    sink_name: &str,
    masks: &Masks,
) {
    let mut reader = BufReader::new(stderr);
    let mut lines = BoundedStderrReader::new(MAX_STDERR_LINE_BYTES);
    while let Ok(Some(line)) = lines.next_line(&mut reader).await {
        let masked = masks.apply(&line.text, MaskScope::Kept);
        if line.truncated {
            tracing::debug!(
                sink = %sink_name,
                truncated = true,
                max_bytes = MAX_STDERR_LINE_BYTES,
                stderr = %masked,
                "sink process diagnostic (truncated)"
            );
        } else {
            tracing::debug!(sink = %sink_name, stderr = %masked, "sink process diagnostic");
        }
    }
}
