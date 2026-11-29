//! Follows a `run_moved` redirect to the named Group member's `advertise_url`
//! once over WebSocket, greeting with the Connection's `hello` (ADR 0055).

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use goodfetch_protocol::connection::{HELLO, HelloParams};
use goodfetch_protocol::log::LogLevel;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use crate::call_bounds::CallBounds;
use crate::error::Error;
use crate::handler::Streams;
use crate::transport::{self, Endpoint, ExposedDaemon, Network};

use super::{Deadline, Outgoing, start};

/// Reads the current engine log level without coupling `rpc` to `sync`.
pub(crate) type ReadLogLevel = Arc<dyn Fn() -> LogLevel + Send + Sync>;

/// Follows a `run_moved` redirect to the named Group member's `advertise_url`
/// once over WebSocket, greeting with the Connection's `hello` (ADR 0055).
pub(crate) struct Redirector {
    hello: HelloParams,
    log_level: ReadLogLevel,
    streams: Streams,
    bounds: CallBounds,
    ca_file: Option<PathBuf>,
    runtime: Handle,
    tracker: TaskTracker,
}

impl fmt::Debug for Redirector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redirector").finish_non_exhaustive()
    }
}

impl Redirector {
    pub(crate) fn new(
        hello: HelloParams,
        log_level: ReadLogLevel,
        streams: Streams,
        bounds: CallBounds,
        ca_file: Option<PathBuf>,
        runtime: Handle,
        tracker: TaskTracker,
    ) -> Self {
        Self {
            hello,
            log_level,
            streams,
            bounds,
            ca_file,
            runtime,
            tracker,
        }
    }

    /// Follows a `run_moved` redirect to `advertise_url` once for `(method, params)`.
    pub(crate) async fn follow_once(
        &self,
        advertise_url: &str,
        method: String,
        params: Value,
        timeout: Option<Deadline>,
        original: Error,
    ) -> Result<Value, Error> {
        let Some(exposed) = ExposedDaemon::parse_advertise_url(advertise_url, self.ca_file.clone())
        else {
            return Err(original);
        };
        let opened = transport::open(&Network::Os, &Endpoint::Exposed(exposed))
            .await
            .map_err(|error| {
                Error::daemon_unreachable(
                    format!("No Group member at {advertise_url} opened a WebSocket: {error}"),
                    "Check that the target Group member is running and reachable at its advertise_url."
                        .to_owned(),
                )
            })?;
        let sender = start(
            opened.link,
            &self.runtime,
            &self.tracker,
            self.streams.clone(),
            self.bounds,
            None,
        );
        let mut hello = self.hello.clone();
        let told = (self.log_level)();
        if told != hello.log_level.unwrap_or_default() {
            hello.log_level = Some(told);
        }
        let hello_value = serde_json::to_value(&hello).map_err(Error::shape)?;
        let (hello_tx, hello_rx) = oneshot::channel();
        sender.call(Outgoing {
            method: HELLO.to_owned(),
            params: hello_value,
            timeout: None,
            reply: hello_tx,
            notified: None,
            streams_itself: false,
        });
        let greeted = hello_rx.await.map_err(|_| Error::closed())?;
        if let Err(error) = greeted {
            sender.close();
            return Err(error);
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        sender.call(Outgoing {
            method,
            params,
            timeout,
            reply: reply_tx,
            notified: None,
            streams_itself: false,
        });
        let answered = reply_rx.await.map_err(|_| Error::closed())?;
        sender.close();
        answered
    }
}
