//! Transport-agnostic single-hop `run_moved` redirect orchestrator (ADRs 0055
//! and 0060).
//!
//! `goodfetch-rpc-client` performs no socket or WebSocket dialing itself:
//! callers inject a [`RedirectDialer`] (such as `goodfetch-collie-client`'s
//! WebSocket opener or an in-memory duplex dialer in tests) that opens raw
//! `(AsyncRead, AsyncWrite)` halves to a Group member's `advertise_url`.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::connection::{HELLO, HelloParams, HelloResult};
use goodfetch_protocol::group::RUN_MOVED;
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, RequestId};
use goodfetch_protocol::log::LOG;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use crate::deadline::{now, resolve_expires_at};
use crate::error::{RedirectDialError, RedirectError};
use crate::wire;

/// Wire `hello` request ID consumed by [`open_greeted`] on every redirected
/// temporary link. Subsequent redirected calls start above `HELLO_ID` (e.g.
/// `id = 2` in `goodfetch-collie-client`, `id = 3` in `goodfetch-mcp`).
pub const HELLO_ID: i64 = 1;

/// Detail field name carrying the target Group member's address on `run_moved`.
pub const ADVERTISE_URL_DETAIL: &str = "advertise_url";

/// Type-erased async read half returned by a [`RedirectDialer`].
pub type BoxedRead = Box<dyn AsyncRead + Send + Unpin>;

/// Type-erased async write half returned by a [`RedirectDialer`].
pub type BoxedWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// Boxed future returned by [`RedirectDialer::dial`].
pub type DialFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(BoxedRead, BoxedWrite), RedirectDialError>> + Send + 'a>>;

/// Transport-agnostic dialer opening a byte stream to a Group member's
/// `advertise_url` for a single-hop `run_moved` redirect.
pub trait RedirectDialer: Send + Sync + 'static {
    /// Opens a byte stream to `advertise_url`.
    ///
    /// Return [`RedirectDialError::InvalidUrl`] when `advertise_url` is
    /// malformed or disallowed by transport policy so callers surface the
    /// original `run_moved` error unchanged.
    fn dial<'a>(&'a self, advertise_url: &'a str) -> DialFuture<'a>;
}

/// Cloneable newtype hiding dynamic dispatch for a [`RedirectDialer`]
/// (STYLE.md).
#[derive(Clone)]
pub struct SharedRedirectDialer(Arc<dyn RedirectDialer>);

impl fmt::Debug for SharedRedirectDialer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SharedRedirectDialer")
            .finish_non_exhaustive()
    }
}

impl SharedRedirectDialer {
    /// Wraps `dialer` in a cheaply cloneable [`SharedRedirectDialer`].
    #[must_use]
    pub fn new(dialer: impl RedirectDialer) -> Self {
        Self(Arc::new(dialer))
    }

    /// Dials `advertise_url` through the wrapped [`RedirectDialer`].
    pub fn dial<'a>(&'a self, advertise_url: &'a str) -> DialFuture<'a> {
        self.0.dial(advertise_url)
    }
}

/// A newly dialed and `hello`-greeted temporary redirect link.
///
/// `reader` wraps the underlying [`BufReader`] used during `hello` so any bytes
/// buffered past `hello`'s newline are preserved seamlessly for the caller's
/// correlation loop.
pub struct GreetedRedirect {
    /// Buffered read half preserving any post-`hello` bytes.
    pub reader: BoxedRead,
    /// Write half after `hello` (`id = 1`) was written and flushed.
    pub writer: BoxedWrite,
    /// Validated `HelloResult` answered by the target Group member.
    pub hello: HelloResult,
}

impl fmt::Debug for GreetedRedirect {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GreetedRedirect")
            .field("hello", &self.hello)
            .finish_non_exhaustive()
    }
}

/// Aborts an in-flight dial task immediately if the redirect future is dropped.
struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Extracts a non-empty `advertise_url` from a `run_moved` [`ErrorObject`].
#[must_use]
pub fn run_moved_advertise_url(error: &ErrorObject) -> Option<&str> {
    if error.data.code != RUN_MOVED.name {
        return None;
    }
    error
        .data
        .details
        .get(ADVERTISE_URL_DETAIL)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
}

/// Builds a canonical `run_moved` [`ErrorObject`] representing a
/// `StreamRedirect` that could not be followed (invalid/disallowed `url`,
/// redirector unavailable, or a second consecutive `StreamRedirect`, ADR 0055).
#[must_use]
pub fn stream_redirect_error_object(
    run_id: Option<&str>,
    owner: &str,
    url: &str,
    message: String,
) -> ErrorObject {
    let mut details = serde_json::Map::new();
    if let Some(run_id) = run_id {
        details.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    }
    if !owner.is_empty() {
        details.insert("owner".to_owned(), Value::String(owner.to_owned()));
    }
    if !url.is_empty() {
        details.insert(
            ADVERTISE_URL_DETAIL.to_owned(),
            Value::String(url.to_owned()),
        );
    }
    ErrorObject::from_definition(&RUN_MOVED, message, details)
}

/// Returns the tighter of `connect_timeout` and `call_timeout` for bounding a
/// redirect dial + `hello` handshake.
#[must_use]
pub fn handshake_timeout(
    connect_timeout: Option<Duration>,
    call_timeout: Option<Duration>,
) -> Option<Duration> {
    match (connect_timeout, call_timeout) {
        (Some(connect), Some(call)) => Some(connect.min(call)),
        (Some(connect), None) => Some(connect),
        (None, Some(call)) => Some(call),
        (None, None) => None,
    }
}

/// Converts an optional handshake budget into a Tokio [`Instant`] on `runtime`,
/// returning `None` (skipping `timeout_at` without panicking) when `timeout`
/// exceeds [`crate::deadline::MAX_LOCAL_DEADLINE_MS`] or overflows [`Instant`].
#[must_use]
pub fn bounded_expiry(runtime: &Handle, timeout: Option<Duration>) -> Option<Instant> {
    let after = timeout?;
    let _entered = runtime.enter();
    resolve_expires_at(now(), after)
}

/// Shared single-hop `run_moved` redirect orchestrator holding a
/// [`SharedRedirectDialer`] and optional `timeout.connect`.
#[derive(Clone, Debug)]
pub struct RedirectOrchestrator {
    dialer: SharedRedirectDialer,
    connect_timeout: Option<Duration>,
}

impl RedirectOrchestrator {
    /// Creates an orchestrator dialing via `dialer` with optional
    /// `connect_timeout`.
    #[must_use]
    pub const fn new(dialer: SharedRedirectDialer, connect_timeout: Option<Duration>) -> Self {
        Self {
            dialer,
            connect_timeout,
        }
    }

    /// Returns the configured `timeout.connect`, if any.
    #[must_use]
    pub const fn connect_timeout(&self) -> Option<Duration> {
        self.connect_timeout
    }

    /// Computes the handshake timeout clamping `connect_timeout` against
    /// `call_timeout`.
    #[must_use]
    pub fn handshake_timeout(&self, call_timeout: Option<Duration>) -> Option<Duration> {
        handshake_timeout(self.connect_timeout, call_timeout)
    }

    /// Dials `advertise_url` on `runtime` (tracked in `tracker`, aborted on
    /// drop), sends `hello` (`id = 1`), validates [`HelloResult`] within the
    /// clamped handshake deadline, and returns the greeted stream.
    ///
    /// # Errors
    ///
    /// Returns [`RedirectError::InvalidAdvertiseUrl`] when `advertise_url` is
    /// blank or rejected by the dialer, or the typed transport/handshake error.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future aborts any in-flight dial task and drops the
    /// temporary stream.
    pub async fn open_greeted(
        &self,
        advertise_url: &str,
        hello: &HelloParams,
        call_timeout: Option<Duration>,
        runtime: &Handle,
        tracker: &TaskTracker,
        on_log: Option<fn(Option<Value>)>,
    ) -> Result<GreetedRedirect, RedirectError> {
        let trimmed = advertise_url.trim();
        if trimmed.is_empty() {
            return Err(RedirectError::InvalidAdvertiseUrl);
        }
        let budget = self.handshake_timeout(call_timeout);
        let expiry = bounded_expiry(runtime, budget);

        let dialer = self.dialer.clone();
        let target_url = trimmed.to_owned();
        let dial_task = tracker.spawn_on(
            async move {
                let dial_fut = dialer.dial(&target_url);
                let result = match expiry {
                    Some(expiry) => match tokio::time::timeout_at(expiry, dial_fut).await {
                        Ok(inner) => inner,
                        Err(_) => return Err(RedirectError::TimedOut),
                    },
                    None => dial_fut.await,
                };
                match result {
                    Ok(stream) => Ok(stream),
                    Err(RedirectDialError::InvalidUrl) => Err(RedirectError::InvalidAdvertiseUrl),
                    Err(RedirectDialError::Transport(reason)) => Err(RedirectError::Unreachable {
                        advertise_url: target_url,
                        reason,
                    }),
                }
            },
            runtime,
        );
        let mut abort_dial = AbortOnDrop(Some(dial_task));
        let joined = abort_dial
            .0
            .as_mut()
            .expect("invariant: dial handle present")
            .await;
        abort_dial.0 = None;
        let (reader, writer) = match joined {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(RedirectError::Closed),
        };

        let greet_fut = perform_hello(reader, writer, hello, on_log);
        match expiry {
            Some(expiry) => {
                let timed = {
                    let _entered = runtime.enter();
                    tokio::time::timeout_at(expiry, greet_fut)
                };
                timed.await.map_err(|_| RedirectError::TimedOut)?
            }
            None => greet_fut.await,
        }
    }

    /// Convenience helper for `ErrorObject`-based callers: checks that
    /// `original` is `run_moved` carrying a non-empty `advertise_url`, opens
    /// and greets the temporary link once, and surfaces `original` unchanged
    /// when `advertise_url` is absent or rejected by the dialer.
    ///
    /// # Errors
    ///
    /// Returns `original` unchanged if not redirectable or if `advertise_url`
    /// is invalid; otherwise returns the mapped handshake [`ErrorObject`].
    ///
    /// # Cancel safety
    ///
    /// Dropping this future aborts any in-flight dial task and drops the
    /// temporary stream.
    pub async fn open_for_run_moved(
        &self,
        original: ErrorObject,
        hello: &HelloParams,
        call_timeout: Option<Duration>,
        runtime: &Handle,
        tracker: &TaskTracker,
        on_log: Option<fn(Option<Value>)>,
    ) -> Result<GreetedRedirect, ErrorObject> {
        let Some(advertise_url) = run_moved_advertise_url(&original) else {
            return Err(original);
        };
        let advertise_url = advertise_url.to_owned();
        match self
            .open_greeted(
                &advertise_url,
                hello,
                call_timeout,
                runtime,
                tracker,
                on_log,
            )
            .await
        {
            Ok(greeted) => Ok(greeted),
            Err(error) => Err(error.into_error_object(original)),
        }
    }
}

/// Outcome of inspecting a single newline-delimited JSON-RPC frame while
/// waiting for the `hello` handshake response.
#[derive(Debug)]
pub enum HelloLine {
    /// Target engine answered `hello` with a valid [`HelloResult`].
    Greeted(HelloResult),
    /// Target engine refused `hello` with a JSON-RPC [`ErrorObject`].
    Refused(Box<ErrorObject>),
    /// Target engine emitted a `$/log` notification before `hello` completed.
    Log(Option<Value>),
    /// Line was empty, a non-`hello` JSON-RPC frame, or non-JSON chatter.
    Ignored,
    /// `hello` response payload failed to deserialize into [`HelloResult`].
    InvalidResult(String),
}

/// Classifies one line received while awaiting a `hello` reply matching
/// `expected_id`, shared by both primary and redirected links.
#[must_use]
pub fn classify_hello_line(line: &str, expected_id: &RequestId) -> HelloLine {
    if line.trim().is_empty() {
        return HelloLine::Ignored;
    }
    match serde_json::from_str::<Message>(line) {
        Ok(Message::Response(response)) if &response.id == expected_id => {
            match serde_json::from_value::<HelloResult>(response.result) {
                Ok(said) => HelloLine::Greeted(said),
                Err(err) => HelloLine::InvalidResult(err.to_string()),
            }
        }
        Ok(Message::Error(failure))
            if failure.id.is_none() || failure.id.as_ref() == Some(expected_id) =>
        {
            HelloLine::Refused(Box::new(failure.error))
        }
        Ok(Message::Notification(notification)) if notification.method == LOG => {
            HelloLine::Log(notification.params)
        }
        Ok(_) => {
            tracing::debug!("ignoring non-hello message before hello completed");
            HelloLine::Ignored
        }
        Err(error) => {
            tracing::debug!(%error, "ignoring non-JSON line before hello completed");
            HelloLine::Ignored
        }
    }
}

async fn perform_hello(
    reader: BoxedRead,
    mut writer: BoxedWrite,
    hello: &HelloParams,
    on_log: Option<fn(Option<Value>)>,
) -> Result<GreetedRedirect, RedirectError> {
    let hello_value =
        serde_json::to_value(hello).map_err(|err| RedirectError::InvalidHello(err.to_string()))?;
    let hello_line = wire::encode_request_line(HELLO_ID, HELLO, &hello_value)
        .map_err(|err| RedirectError::InvalidHello(err.to_string()))?;

    writer
        .write_all(&hello_line)
        .await
        .map_err(|_| RedirectError::Closed)?;
    writer.flush().await.map_err(|_| RedirectError::Closed)?;

    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    let expected_id = RequestId::Number(HELLO_ID);

    loop {
        line.clear();
        let read = buf_reader
            .read_line(&mut line)
            .await
            .map_err(|_| RedirectError::Closed)?;
        if read == 0 {
            return Err(RedirectError::Closed);
        }
        match classify_hello_line(&line, &expected_id) {
            HelloLine::Greeted(said) => {
                return Ok(GreetedRedirect {
                    reader: Box::new(buf_reader),
                    writer,
                    hello: said,
                });
            }
            HelloLine::Refused(error) => return Err(RedirectError::HelloRefused(error)),
            HelloLine::Log(params) => {
                if let Some(relay) = on_log {
                    relay(params);
                }
            }
            HelloLine::Ignored => {}
            HelloLine::InvalidResult(err) => return Err(RedirectError::InvalidHello(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{
        EngineInstance, HelloParams, HelloResult, ProductVersion, Surface,
    };
    use goodfetch_protocol::group::RUN_MOVED;
    use goodfetch_protocol::jsonrpc::{ErrorObject, Message, RequestId, Response, Version};
    use serde_json::{Map, Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::Notify;
    use tokio_util::task::TaskTracker;

    use super::{
        DialFuture, HELLO_ID, RedirectDialer, RedirectOrchestrator, SharedRedirectDialer,
        handshake_timeout, run_moved_advertise_url,
    };
    use crate::deadline::MAX_LOCAL_DEADLINE_MS;
    use crate::error::{RedirectDialError, RedirectError};
    use crate::sync::{AtomicUsize, Ordering};
    use crate::wire;

    fn sample_hello_params() -> HelloParams {
        HelloParams::new(
            Surface::Mcp,
            ProductVersion::parse("0.1.0").expect("valid version"),
        )
    }

    fn sample_hello_result() -> HelloResult {
        HelloResult {
            protocol_version: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
            product: Product::Collie,
            product_version: ProductVersion::parse("0.1.0").expect("valid version"),
            engine_instance: EngineInstance::new("eng-target"),
            private_endpoint: None,
            max_calls_in_flight: None,
            timeouts: Vec::new(),
        }
    }

    fn run_moved_error(advertise_url: Option<&str>) -> ErrorObject {
        let mut details = Map::new();
        details.insert("run_id".to_owned(), Value::String("run-1".to_owned()));
        if let Some(url) = advertise_url {
            details.insert("advertise_url".to_owned(), Value::String(url.to_owned()));
        }
        ErrorObject::from_definition(
            &RUN_MOVED,
            "run moved to another member".to_owned(),
            details,
        )
    }

    type DialHandler = Arc<
        dyn Fn(String) -> Result<(super::BoxedRead, super::BoxedWrite), RedirectDialError>
            + Send
            + Sync,
    >;

    struct DuplexDialer {
        dials: Arc<AtomicUsize>,
        handler: DialHandler,
    }

    impl RedirectDialer for DuplexDialer {
        fn dial<'a>(&'a self, advertise_url: &'a str) -> DialFuture<'a> {
            self.dials.fetch_add(1, Ordering::AcqRel);
            let url = advertise_url.to_owned();
            let handler = Arc::clone(&self.handler);
            Box::pin(async move { handler(url) })
        }
    }

    #[test]
    fn open_greeted_completes_hello_preserves_pipelined_bytes_and_closes_on_drop() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let tracker = TaskTracker::new();
            let dials = Arc::new(AtomicUsize::new(0));
            let peer_eof = Arc::new(Notify::new());
            let peer_eof_task = Arc::clone(&peer_eof);
            let tracker_for_peer = tracker.clone();

            let dialer = SharedRedirectDialer::new(DuplexDialer {
                dials: Arc::clone(&dials),
                handler: Arc::new(move |url| {
                    assert_eq!(url, "ws://127.0.0.1:9002");
                    let (client, server) = tokio::io::duplex(4096);
                    let (client_r, client_w) = tokio::io::split(client);
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let eof = Arc::clone(&peer_eof_task);
                    tracker_for_peer.spawn(async move {
                        let mut lines = BufReader::new(server_r).lines();
                        let hello_line = lines.next_line().await.unwrap().unwrap();
                        let msg: Message = serde_json::from_str(&hello_line).unwrap();
                        let Message::Request(req) = msg else {
                            panic!("expected hello request");
                        };
                        assert_eq!(req.id, RequestId::Number(HELLO_ID));
                        assert_eq!(req.method, "hello");

                        // Write hello response AND a pipelined post-hello notification in one write.
                        let mut combined = wire::encode_line(&Response {
                            jsonrpc: Version,
                            id: req.id,
                            result: serde_json::to_value(sample_hello_result()).unwrap(),
                        })
                        .unwrap();
                        combined.extend_from_slice(b"{\"pipelined\":true}\n");
                        server_w.write_all(&combined).await.unwrap();
                        server_w.flush().await.unwrap();

                        // Wait until the client drops the temporary GreetedRedirect.
                        assert!(lines.next_line().await.unwrap().is_none());
                        eof.notify_one();
                    });
                    Ok((Box::new(client_r), Box::new(client_w)))
                }),
            });

            let orchestrator = RedirectOrchestrator::new(dialer, Some(Duration::from_secs(5)));
            let mut greeted = orchestrator
                .open_for_run_moved(
                    run_moved_error(Some("ws://127.0.0.1:9002")),
                    &sample_hello_params(),
                    Some(Duration::from_millis(MAX_LOCAL_DEADLINE_MS + 100)),
                    &tokio::runtime::Handle::current(),
                    &tracker,
                    None,
                )
                .await
                .expect("redirect hello succeeds");

            assert_eq!(dials.load(Ordering::Acquire), 1);
            assert_eq!(greeted.hello.engine_instance.as_str(), "eng-target");

            // Buffered post-hello bytes must still be readable through `greeted.reader`.
            let mut post_hello = String::new();
            let mut buf = [0_u8; 64];
            let n = greeted.reader.read(&mut buf).await.unwrap();
            post_hello.push_str(std::str::from_utf8(&buf[..n]).unwrap());
            assert_eq!(post_hello, "{\"pipelined\":true}\n");

            // Dropping the temporary redirect closes the peer's stream.
            drop(greeted);
            peer_eof.notified().await;
            tracker.close();
            tracker.wait().await;
        });
    }

    struct DropMark(Arc<AtomicUsize>);

    impl Drop for DropMark {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    struct HangingDialer {
        dropped: Arc<AtomicUsize>,
    }

    impl RedirectDialer for HangingDialer {
        fn dial<'a>(&'a self, _advertise_url: &'a str) -> DialFuture<'a> {
            let mark = DropMark(Arc::clone(&self.dropped));
            Box::pin(async move {
                let _mark = mark;
                std::future::pending().await
            })
        }
    }

    #[test]
    fn handshake_budget_clamps_timeout_and_skips_timer_above_max_local_deadline() {
        assert_eq!(
            handshake_timeout(Some(Duration::from_secs(5)), Some(Duration::from_secs(2))),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            handshake_timeout(Some(Duration::from_secs(5)), Some(Duration::from_secs(10))),
            Some(Duration::from_secs(5))
        );

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            // Huge timeout above MAX_LOCAL_DEADLINE_MS must not panic timeout_at.
            assert!(
                super::bounded_expiry(
                    &tokio::runtime::Handle::current(),
                    Some(Duration::from_millis(MAX_LOCAL_DEADLINE_MS + 1)),
                )
                .is_none()
            );

            let tracker = TaskTracker::new();
            let dropped = Arc::new(AtomicUsize::new(0));
            let orchestrator = RedirectOrchestrator::new(
                SharedRedirectDialer::new(HangingDialer {
                    dropped: Arc::clone(&dropped),
                }),
                Some(Duration::from_secs(5)),
            );

            // 1) Timeout clamps to call_timeout (50ms < 5s).
            let err = orchestrator
                .open_greeted(
                    "ws://127.0.0.1:9999",
                    &sample_hello_params(),
                    Some(Duration::from_millis(50)),
                    &tokio::runtime::Handle::current(),
                    &tracker,
                    None,
                )
                .await
                .unwrap_err();
            assert_eq!(err, RedirectError::TimedOut);

            // 2) Dropping the future mid-dial aborts the spawned dial task.
            let prev_drops = dropped.load(Ordering::Acquire);
            {
                let hello = sample_hello_params();
                let handle = tokio::runtime::Handle::current();
                let fut = orchestrator.open_greeted(
                    "ws://127.0.0.1:9999",
                    &hello,
                    None,
                    &handle,
                    &tracker,
                    None,
                );
                let mut pinned = std::pin::pin!(fut);
                let _ = tokio::time::timeout(Duration::from_millis(10), &mut pinned).await;
            }
            tokio::task::yield_now().await;
            assert!(
                dropped.load(Ordering::Acquire) > prev_drops,
                "dropping open_greeted must abort the spawned dial task"
            );

            tracker.close();
            tracker.wait().await;
        });
    }

    #[test]
    fn missing_or_invalid_advertise_url_surfaces_original_run_moved_unchanged() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let tracker = TaskTracker::new();
            let dials = Arc::new(AtomicUsize::new(0));
            let dialer = SharedRedirectDialer::new(DuplexDialer {
                dials: Arc::clone(&dials),
                handler: Arc::new(|_| Err(RedirectDialError::InvalidUrl)),
            });
            let orchestrator = RedirectOrchestrator::new(dialer, None);

            // Missing advertise_url -> never dials, returns original run_moved.
            let missing = run_moved_error(None);
            assert!(run_moved_advertise_url(&missing).is_none());
            let err = orchestrator
                .open_for_run_moved(
                    missing.clone(),
                    &sample_hello_params(),
                    None,
                    &tokio::runtime::Handle::current(),
                    &tracker,
                    None,
                )
                .await
                .unwrap_err();
            assert_eq!(err, missing);
            assert_eq!(dials.load(Ordering::Acquire), 0);

            // Rejected advertise_url -> dialer returns InvalidUrl, returns original run_moved.
            let bad = run_moved_error(Some("ws://remote.example:7878"));
            let err = orchestrator
                .open_for_run_moved(
                    bad.clone(),
                    &sample_hello_params(),
                    None,
                    &tokio::runtime::Handle::current(),
                    &tracker,
                    None,
                )
                .await
                .unwrap_err();
            assert_eq!(err, bad);
            assert_eq!(dials.load(Ordering::Acquire), 1);

            // Non-run_moved error is never redirected.
            let other = ErrorObject::from_definition(
                &goodfetch_protocol::connection::INTERNAL,
                "boom".to_owned(),
                json!({ "advertise_url": "ws://127.0.0.1:9002" })
                    .as_object()
                    .cloned()
                    .unwrap(),
            );
            assert!(run_moved_advertise_url(&other).is_none());
        });
    }
}
