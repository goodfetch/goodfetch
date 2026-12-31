//! Follows a `run_moved` redirect to the named Group member's `advertise_url`
//! once over WebSocket, greeting with the Connection's `hello` (ADR 0055).

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_protocol::connection::{EngineInstance, HelloParams};
use goodfetch_protocol::log::LogLevel;
use goodfetch_rpc_client::call_bounds::CallBounds;
#[doc(hidden)]
pub use goodfetch_rpc_client::deadline::{now, resolve_expires_at};
use goodfetch_rpc_client::deadline::{now_on, redirect_engine_deadline, remaining_client_budget};
use goodfetch_rpc_client::error::RedirectDialError;
use goodfetch_rpc_client::redirect::{
    DialFuture, RedirectDialer, RedirectOrchestrator, SharedRedirectDialer,
};
#[doc(hidden)]
pub use goodfetch_rpc_client::redirect::{
    HELLO_ID, run_moved_advertise_url, stream_redirect_error_object,
};
use goodfetch_rpc_client::wire::patch_params_timeout;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use crate::error::Error;
use crate::handler::Streams;
use crate::logging;
use crate::rpc::{
    CallFailure, CallId, Deadline, Heard, Outgoing, OutgoingParams, Sender, start_from_id,
};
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

    /// Returns the primary Connection's latest observed [`EngineInstance`], if any.
    pub(crate) fn primary_engine_instance(&self) -> Option<EngineInstance> {
        self.0
            .get()
            .and_then(|redirector| (redirector.engine_instance)())
    }

    /// Opens a temporary WebSocket channel to `advertise_url` when a redirector
    /// is attached, returning the guarded temporary sender and the target
    /// member's [`EngineInstance`], or returns `original`.
    pub(crate) async fn open_channel_with_instance(
        &self,
        advertise_url: &str,
        handshake_timeout: Option<Duration>,
        original: Error,
    ) -> Result<(CloseOnDrop, EngineInstance), Error> {
        let Some(redirector) = self.0.get() else {
            return Err(original);
        };
        redirector
            .open_channel(advertise_url, handshake_timeout, original)
            .await
    }

    /// Opens a temporary WebSocket channel for a `KeptBy::Client` file/folder
    /// save redirect, enforcing remaining wall budget (`expires_at - now`,
    /// floored at 1 ms) before dialing and after `hello` so already-expired
    /// saves fail closed with `deadline_exceeded` without dialing (ADR 0038).
    pub(crate) async fn open_channel_for_save(
        &self,
        advertise_url: &str,
        client_expires_at: Option<Instant>,
        fallback_timeout: Option<Duration>,
        method: &str,
        original: Error,
    ) -> Result<(CloseOnDrop, Option<Deadline>), Error> {
        let Some(redirector) = self.0.get() else {
            return Err(original);
        };
        redirector
            .open_channel_for_save(
                advertise_url,
                client_expires_at,
                fallback_timeout,
                method,
                original,
            )
            .await
    }

    /// Follows a `run_moved` redirect once when a redirector is attached, or
    /// returns `request.original`.
    pub(crate) async fn follow_once(&self, request: FollowOnceRequest<'_>) -> Result<Value, Error> {
        let Some(redirector) = self.0.get() else {
            return Err(request.original);
        };
        redirector.follow_once(request).await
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

/// Reads the primary link's latest observed [`EngineInstance`] without
/// coupling `redirect` to `sync`.
pub(crate) type ReadEngineInstance = Arc<dyn Fn() -> Option<EngineInstance> + Send + Sync>;

/// Metadata for a single-hop unary `run_moved` redirect follow.
pub(crate) struct FollowOnceRequest<'a> {
    pub(crate) advertise_url: &'a str,
    pub(crate) method: Arc<str>,
    pub(crate) params: OutgoingParams,
    pub(crate) timeout: Option<Deadline>,
    pub(crate) first_dispatched_timeout_ms: Option<u64>,
    pub(crate) client_expires_at: Option<Instant>,
    pub(crate) engine_cancels: bool,
    pub(crate) resend: bool,
    pub(crate) original: Error,
}

/// Parameters needed to construct a [`Redirector`].
pub(crate) struct RedirectConfig {
    pub(crate) network: Network,
    pub(crate) hello: HelloParams,
    pub(crate) log_level: ReadLogLevel,
    pub(crate) engine_instance: ReadEngineInstance,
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
    pub(crate) reply: oneshot::Receiver<Result<Value, CallFailure>>,
    pub(crate) engine_instance: EngineInstance,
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
    engine_instance: ReadEngineInstance,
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
            engine_instance: config.engine_instance,
            streams: config.streams,
            bounds: config.bounds,
            runtime: config.runtime,
            tracker: config.tracker,
        }
    }

    /// Opens a WebSocket to `advertise_url` over the Connection's `network`,
    /// greets with `hello` (`id = 1`) within `handshake_timeout` clamped
    /// against `timeout.connect` via [`RedirectOrchestrator::open_greeted`],
    /// and starts a temporary correlation actor with subsequent request IDs
    /// starting at `2`. The returned [`CloseOnDrop`] closes the temporary
    /// connection on every exit or cancellation path.
    async fn open_channel(
        &self,
        advertise_url: &str,
        handshake_timeout: Option<Duration>,
        original: Error,
    ) -> Result<(CloseOnDrop, EngineInstance), Error> {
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
                handshake_timeout,
                &self.runtime,
                &self.tracker,
                Some(logging::relay),
            )
            .await
            .map_err(|err| Error::from_redirect_error(err, original))?;

        let engine_instance = greeted.hello.engine_instance;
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
        Ok((CloseOnDrop::new(sender), engine_instance))
    }

    async fn open_channel_for_save(
        &self,
        advertise_url: &str,
        client_expires_at: Option<Instant>,
        fallback_timeout: Option<Duration>,
        method: &str,
        original: Error,
    ) -> Result<(CloseOnDrop, Option<Deadline>), Error> {
        if let Some(expires_at) = client_expires_at {
            let Some(remaining_before) = remaining_client_budget(expires_at, now_on(&self.runtime))
            else {
                return Err(Error::timed_out().in_call(method));
            };
            let (guard, _) = self
                .open_channel(advertise_url, Some(remaining_before), original)
                .await?;
            let Some(remaining_after) = remaining_client_budget(expires_at, now_on(&self.runtime))
            else {
                return Err(Error::timed_out().in_call(method));
            };
            Ok((guard, Some(Deadline::Client(remaining_after))))
        } else {
            let (guard, _) = self
                .open_channel(advertise_url, fallback_timeout, original)
                .await?;
            Ok((guard, fallback_timeout.map(Deadline::Client)))
        }
    }

    /// Follows a `run_moved` redirect to `request.advertise_url` once for
    /// `(request.method, request.params)`.
    async fn follow_once(&self, request: FollowOnceRequest<'_>) -> Result<Value, Error> {
        let FollowOnceRequest {
            advertise_url,
            method,
            params,
            timeout,
            first_dispatched_timeout_ms,
            client_expires_at,
            engine_cancels,
            resend,
            original,
        } = request;
        let (guard, redirect_timeout, call_params) = if matches!(timeout, Some(Deadline::Client(_)))
            && let Some(expires_at) = client_expires_at
        {
            let Some(remaining_before) = remaining_client_budget(expires_at, now_on(&self.runtime))
            else {
                return Err(Error::timed_out().in_call(&method));
            };
            let (guard, _) = self
                .open_channel(advertise_url, Some(remaining_before), original)
                .await?;
            let Some(remaining_after) = remaining_client_budget(expires_at, now_on(&self.runtime))
            else {
                return Err(Error::timed_out().in_call(&method));
            };
            (guard, Some(Deadline::Client(remaining_after)), params)
        } else {
            let (redirect_timeout, handshake_timeout) =
                redirect_engine_deadline(timeout, first_dispatched_timeout_ms);
            let call_params = if let Some(reduced_ms) = first_dispatched_timeout_ms {
                let mut owned = match params {
                    OutgoingParams::Owned(value) => value,
                    OutgoingParams::Shared(shared) => Arc::unwrap_or_clone(shared),
                };
                patch_params_timeout(&mut owned, reduced_ms);
                OutgoingParams::Owned(owned)
            } else {
                params
            };
            let (guard, _) = self
                .open_channel(advertise_url, handshake_timeout, original)
                .await?;
            // On a single-call temporary redirect link, engine-kept deadlines
            // are already stamped in `call_params` (preserving first-dispatched
            // T1); passing an engine-kept `Deadline` here would re-run
            // `apply_queued_wire_timeout` and subtract task-wakeup jitter under
            // CPU load (ADR 0038 / #5219). Client-kept deadlines without
            // `client_expires_at` remain client-enforced.
            let temp_link_timeout = match redirect_timeout {
                Some(Deadline::Client(after)) => Some(Deadline::Client(after)),
                _ => None,
            };
            (guard, temp_link_timeout, call_params)
        };
        let sender = guard.sender();
        let (reply_tx, reply_rx) = oneshot::channel();
        // Declared after `guard` so dropping the future mid-redirect sends
        // `$/cancel` first and closes the temporary connection second.
        let mut waiting = CancelOnDrop {
            call: sender.call_noted(
                Outgoing {
                    method,
                    params: call_params,
                    timeout: redirect_timeout,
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
        let answered = reply_rx
            .await
            .map_err(|_| Error::closed())?
            .map_err(|failure| failure.error);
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
        let (guard, engine_instance) = self.open_channel(advertise_url, None, original).await?;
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
            engine_instance,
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
