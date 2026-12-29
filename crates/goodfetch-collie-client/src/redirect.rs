//! Follows a `run_moved` redirect to the named Group member's `advertise_url`
//! once over WebSocket, greeting with the Connection's `hello` (ADR 0055).

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_protocol::connection::HelloParams;
use goodfetch_protocol::log::LogLevel;
use goodfetch_rpc_client::call_bounds::CallBounds;
use goodfetch_rpc_client::error::RedirectDialError;
use goodfetch_rpc_client::redirect::{
    DialFuture, HELLO_ID, RedirectDialer, RedirectOrchestrator, SharedRedirectDialer,
};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio_util::task::TaskTracker;

use crate::error::Error;
use crate::handler::Streams;
use crate::logging;
use crate::rpc::{CallId, Deadline, Heard, Outgoing, OutgoingParams, Sender, start_from_id};
use crate::transport::{self, AdvertiseDialError, Link, Network};

/// Shared, once-initialised slot holding a Connection's [`Redirector`] once
/// `hello` completes on a Daemon connection (ADR 0055).
#[derive(Clone, Debug, Default)]
pub(crate) struct RedirectSlot(Arc<OnceLock<Arc<Redirector>>>);

impl RedirectSlot {
    /// An empty slot to which a [`Redirector`] may be attached after `hello`.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Attaches a [`Redirector`] built from `config` once, ignoring later calls.
    pub(crate) fn attach(&self, config: RedirectConfig) {
        let _already = self.0.set(Arc::new(Redirector::new(config)));
    }

    /// Whether a [`Redirector`] has been attached.
    pub(crate) fn is_enabled(&self) -> bool {
        self.0.get().is_some()
    }

    /// Opens a temporary WebSocket channel to `advertise_url` when a redirector
    /// is attached, or returns `original`.
    pub(crate) async fn open_channel(
        &self,
        advertise_url: &str,
        timeout: Option<Deadline>,
        original: Error,
    ) -> Result<CloseOnDrop, Error> {
        let Some(redirector) = self.0.get() else {
            return Err(original);
        };
        redirector
            .open_channel(advertise_url, timeout, original)
            .await
    }

    /// Follows a `run_moved` redirect once when a redirector is attached, or
    /// returns `original`.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal redirect forwarding passes call metadata without allocating a wrapper"
    )]
    pub(crate) async fn follow_once(
        &self,
        advertise_url: &str,
        method: Arc<str>,
        params: OutgoingParams,
        timeout: Option<Deadline>,
        engine_cancels: bool,
        resend: bool,
        original: Error,
    ) -> Result<Value, Error> {
        let Some(redirector) = self.0.get() else {
            return Err(original);
        };
        redirector
            .follow_once(
                advertise_url,
                method,
                params,
                timeout,
                engine_cancels,
                resend,
                original,
            )
            .await
    }

    /// Spawns a single-hop streaming redirect when a redirector is attached, or
    /// returns `original`.
    pub(crate) fn spawn_stream_redirect(
        &self,
        advertise_url: String,
        method: Arc<str>,
        params: Arc<Value>,
        queue_capacity: usize,
        original: Error,
    ) -> Result<oneshot::Receiver<Result<RedirectedStream, Error>>, Error> {
        let Some(redirector) = self.0.get() else {
            return Err(original);
        };
        Ok(redirector.spawn_stream_redirect(
            advertise_url,
            method,
            params,
            queue_capacity,
            original,
        ))
    }
}

/// Reads the current engine log level without coupling `redirect` to `sync`.
pub(crate) type ReadLogLevel = Arc<dyn Fn() -> LogLevel + Send + Sync>;

/// Parameters needed to construct a [`Redirector`].
pub(crate) struct RedirectConfig {
    pub(crate) network: Network,
    pub(crate) hello: HelloParams,
    pub(crate) log_level: ReadLogLevel,
    pub(crate) streams: Streams,
    pub(crate) bounds: CallBounds,
    pub(crate) ca_file: Option<PathBuf>,
    pub(crate) connect_timeout: Option<Duration>,
    pub(crate) runtime: Handle,
    pub(crate) tracker: TaskTracker,
}

/// A redirected streaming call opened on a temporary WebSocket connection.
pub(crate) struct RedirectedStream {
    pub(crate) sender: Sender,
    pub(crate) call: CallId,
    pub(crate) heard: mpsc::Receiver<Heard>,
    pub(crate) reply: oneshot::Receiver<Result<Value, Error>>,
}

/// Closes a temporary redirected [`Sender`] on drop unless ownership was
/// transferred (e.g. to a redirected [`crate::EventStream`]).
pub(crate) struct CloseOnDrop(Option<Sender>);

impl CloseOnDrop {
    fn new(sender: Sender) -> Self {
        Self(Some(sender))
    }

    pub(crate) fn sender(&self) -> &Sender {
        self.0
            .as_ref()
            .expect("invariant: CloseOnDrop holds its sender until consumed")
    }

    fn into_inner(mut self) -> Sender {
        self.0
            .take()
            .expect("invariant: CloseOnDrop holds its sender until consumed")
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            sender.close();
        }
    }
}

/// Adapts `goodfetch-collie-client`'s `Network` + `transport::open` to
/// `goodfetch-rpc-client`'s transport-agnostic [`RedirectDialer`] seam
/// (ADRs 0055 and 0060).
struct ClientRedirectDialer {
    network: Network,
    ca_file: Option<PathBuf>,
}

impl RedirectDialer for ClientRedirectDialer {
    fn dial<'a>(&'a self, advertise_url: &'a str) -> DialFuture<'a> {
        let network = self.network.clone();
        let ca_file = self.ca_file.clone();
        let target = advertise_url.to_owned();
        Box::pin(async move {
            transport::open_advertise_on(&network, &target, ca_file)
                .await
                .map_err(|err| match err {
                    AdvertiseDialError::InvalidUrl => RedirectDialError::InvalidUrl,
                    AdvertiseDialError::Io(io_err) => {
                        RedirectDialError::Transport(io_err.to_string())
                    }
                })
        })
    }
}

/// Cancels a redirected call with `$/cancel` if its future is dropped before
/// the redirected member answers.
struct CancelOnDrop {
    sender: Sender,
    call: CallId,
    replied: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.replied {
            self.sender.cancel_call(&self.call);
        }
    }
}

/// Follows a `run_moved` redirect to the named Group member's `advertise_url`
/// once over WebSocket, greeting with the Connection's `hello` (ADR 0055).
struct Redirector {
    orchestrator: RedirectOrchestrator,
    hello: HelloParams,
    log_level: ReadLogLevel,
    streams: Streams,
    bounds: CallBounds,
    runtime: Handle,
    tracker: TaskTracker,
}

impl fmt::Debug for Redirector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redirector").finish_non_exhaustive()
    }
}

impl Redirector {
    fn new(config: RedirectConfig) -> Self {
        let dialer = SharedRedirectDialer::new(ClientRedirectDialer {
            network: config.network,
            ca_file: config.ca_file,
        });
        Self {
            orchestrator: RedirectOrchestrator::new(dialer, config.connect_timeout),
            hello: config.hello,
            log_level: config.log_level,
            streams: config.streams,
            bounds: config.bounds,
            runtime: config.runtime,
            tracker: config.tracker,
        }
    }

    /// Opens a WebSocket to `advertise_url` over the Connection's `network`,
    /// greets with `hello` (`id = 1`) within the handshake budget via
    /// [`RedirectOrchestrator::open_greeted`], and starts a temporary
    /// correlation actor with subsequent request IDs starting at `2`. The
    /// returned [`CloseOnDrop`] closes the temporary connection on every exit
    /// or cancellation path.
    async fn open_channel(
        &self,
        advertise_url: &str,
        timeout: Option<Deadline>,
        original: Error,
    ) -> Result<CloseOnDrop, Error> {
        let mut hello = self.hello.clone();
        let told = (self.log_level)();
        if told != hello.log_level.unwrap_or_default() {
            hello.log_level = Some(told);
        }
        let greeted = self
            .orchestrator
            .open_greeted(
                advertise_url,
                &hello,
                timeout.and_then(Deadline::explicit_after),
                &self.runtime,
                &self.tracker,
                Some(logging::relay),
            )
            .await
            .map_err(|err| Error::from_redirect_error(err, original))?;

        let sender = start_from_id(
            Link::new(greeted.reader, greeted.writer),
            &self.runtime,
            &self.tracker,
            self.streams.clone(),
            self.bounds,
            None,
            HELLO_ID,
        );
        sender.greeted(greeted.hello.max_calls_in_flight, greeted.hello.timeouts);
        Ok(CloseOnDrop::new(sender))
    }

    /// Follows a `run_moved` redirect to `advertise_url` once for `(method, params)`.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal redirect forwarding passes call metadata without allocating a wrapper"
    )]
    async fn follow_once(
        &self,
        advertise_url: &str,
        method: Arc<str>,
        params: OutgoingParams,
        timeout: Option<Deadline>,
        engine_cancels: bool,
        resend: bool,
        original: Error,
    ) -> Result<Value, Error> {
        let guard = self.open_channel(advertise_url, timeout, original).await?;
        let sender = guard.sender();
        let (reply_tx, reply_rx) = oneshot::channel();
        // Declared after `guard` so dropping the future mid-redirect sends
        // `$/cancel` first and closes the temporary connection second.
        let mut waiting = CancelOnDrop {
            call: sender.call_noted(
                Outgoing {
                    method,
                    params,
                    timeout,
                    reply: reply_tx,
                    notified: None,
                    on_sent: None,
                    dispatched: None,
                    streams_itself: false,
                    resend,
                },
                engine_cancels,
            ),
            sender: sender.clone(),
            replied: false,
        };
        let answered = reply_rx.await.map_err(|_| Error::closed())?;
        waiting.replied = true;
        answered
    }

    /// Opens a redirected streaming call on `advertise_url` once, returning a
    /// [`RedirectedStream`] whose sender the caller owns and closes when done.
    async fn open_stream(
        &self,
        advertise_url: &str,
        method: Arc<str>,
        params: Arc<Value>,
        queue_capacity: usize,
        original: Error,
    ) -> Result<RedirectedStream, Error> {
        let guard = self.open_channel(advertise_url, None, original).await?;
        let (notified, heard) = mpsc::channel(queue_capacity);
        let (reply_tx, reply_rx) = oneshot::channel();
        let call = guard.sender().stream(Outgoing {
            method,
            params: OutgoingParams::Shared(params),
            timeout: None,
            reply: reply_tx,
            notified: Some(notified),
            on_sent: None,
            dispatched: None,
            streams_itself: true,
            resend: true,
        });
        Ok(RedirectedStream {
            sender: guard.into_inner(),
            call,
            heard,
            reply: reply_rx,
        })
    }

    /// Spawns a single-hop streaming redirect onto the Connection's runtime and
    /// returns a `Send + Sync` oneshot receiver for [`crate::EventStream`].
    /// Dropping the receiver cancels the in-flight redirect cleanly.
    fn spawn_stream_redirect(
        self: &Arc<Self>,
        advertise_url: String,
        method: Arc<str>,
        params: Arc<Value>,
        queue_capacity: usize,
        original: Error,
    ) -> oneshot::Receiver<Result<RedirectedStream, Error>> {
        let (ready_tx, ready_rx) = oneshot::channel();
        let redirector = Arc::clone(self);
        self.tracker.spawn_on(
            async move {
                let mut ready_tx = ready_tx;
                tokio::select! {
                    biased;
                    () = ready_tx.closed() => {}
                    opened = redirector.open_stream(&advertise_url, method, params, queue_capacity, original) => {
                        if let Err(Ok(stream)) = ready_tx.send(opened) {
                            stream.sender.cancel_call(&stream.call);
                            stream.sender.close();
                        }
                    }
                }
            },
            &self.runtime,
        );
        ready_rx
    }
}
