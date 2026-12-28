//! Stream Usage and Run-trace accounting for Plugin `net.connect` and
//! `proxy_tcp` streams (ADRs 0033 and 0140).

use std::fmt;

use goodfetch_protocol::usage::{PLUGIN_STREAM_BYTES, PLUGIN_STREAM_TIME};
use serde::Serialize;

use crate::ledger::RunCharging;
use crate::run_trace::RunTrace;

/// Which transport carried a Plugin's opaque stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamTransport {
    /// Opened directly via `net.connect` / `net.stream.*` on stdio.
    NetConnect,
    /// Opened through the per-instance `proxy_tcp` HTTP/SOCKS5 proxy.
    ProxyTcp,
}

/// Completed stream record reported once when a stream closes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StreamRecord {
    /// The Plugin's name.
    pub plugin: String,
    /// Destination formatted as `host:port`.
    pub destination: String,
    /// Which transport carried the stream.
    pub transport: StreamTransport,
    /// Total bytes sent and received over the stream.
    pub bytes: u64,
    /// Total time the stream stayed open, in milliseconds.
    pub duration_ms: u64,
}

/// Records completed Plugin stream Usage (`plugin_stream_bytes` and
/// `plugin_stream_time`) through optional [`RunCharging`] and writes stream
/// and proxy-refusal entries through [`RunTrace`] (ADRs 0033 and 0140).
#[derive(Clone)]
pub struct StreamAccountant {
    charging: Option<RunCharging>,
    trace: RunTrace,
}

impl fmt::Debug for StreamAccountant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamAccountant")
            .finish_non_exhaustive()
    }
}

impl StreamAccountant {
    /// Creates a stream accountant backed by a live Run's `charging` and `trace`.
    #[must_use]
    pub fn new(charging: RunCharging, trace: RunTrace) -> Self {
        Self {
            charging: Some(charging),
            trace,
        }
    }

    /// Creates a stream accountant recording into `trace` without Usage ledger
    /// charging (used by standalone `proxy_tcp` and `net.connect` harnesses).
    #[must_use]
    pub fn trace_only(trace: RunTrace) -> Self {
        Self {
            charging: None,
            trace,
        }
    }

    /// The attached [`RunTrace`].
    #[must_use]
    pub fn trace(&self) -> &RunTrace {
        &self.trace
    }

    /// Records one completed stream once it closes.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may skip remaining ledger charges or the Run trace
    /// entry for the closed stream.
    pub async fn record(&self, record: StreamRecord) {
        if let Some(charging) = &self.charging {
            if record.bytes > 0
                && let Err(error) = charging
                    .charge_part(PLUGIN_STREAM_BYTES, &record.destination, record.bytes, None)
                    .await
            {
                tracing::warn!(
                    plugin = %record.plugin,
                    destination = %record.destination,
                    %error,
                    "failed to charge `plugin_stream_bytes`"
                );
            }
            if record.duration_ms > 0
                && let Err(error) = charging
                    .charge_part(
                        PLUGIN_STREAM_TIME,
                        &record.destination,
                        record.duration_ms,
                        None,
                    )
                    .await
            {
                tracing::warn!(
                    plugin = %record.plugin,
                    destination = %record.destination,
                    %error,
                    "failed to charge `plugin_stream_time`"
                );
            }
        }
        if let Err(error) = self.trace.plugin_stream(&record).await {
            tracing::warn!(
                plugin = %record.plugin,
                destination = %record.destination,
                %error,
                "failed to write Plugin stream entry to Run trace"
            );
        }
    }
}
