//! Scoped WebSocket CDP endpoint for a Lent page (`page.lend()`, ADRs 0017,
//! 0059, 0060, 0067, 0089 and 0140).
//!
//! Opens a loopback WebSocket listener (binding port 0 and reporting its
//! address, ADR 0059), validates `Host`, `Origin` and a per-attach header
//! token on upgrade, and relays CDP commands through `goodfetch-cdp`'s single
//! browser connection (`PageDriver::send_raw_cdp`), never a second socket
//! or pipe to the browser (ADR 0140).
//!
//! **Auto-attach mechanism (ADR 0089):** Chromium's browser-level
//! `Target.setAutoAttach` attaches to every target in every browser context,
//! and `Target.autoAttachRelated` only follows targets related to one target
//! (missing tabs the library creates via `Target.createTarget`) and does not
//! filter `Target.getTargets` or `Target.setDiscoverTargets`. The endpoint
//! therefore maintains the exact visible target tree (`lent_target_id`,
//! targets created by the library via `Target.createTarget`, and child
//! targets/popups opened from either) and performs endpoint-side filtering on
//! `Target.getTargets`, `Target.setDiscoverTargets`, and browser-level
//! `Target.setAutoAttach`.
//!
//! Size: one concern, the scoped WebSocket CDP lending endpoint, its command
//! classifier, and its target-tree filter.

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::endpoint::{self, Authorities};
use goodfetch_engine::lease::AttachLeaseSignal;
use goodfetch_protocol::audit::{Listener, RefusalReason};
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::lend::{AttachCutReason, AttachEndReason};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_util::sync::CancellationToken;

use crate::cdp::driver::{PageDriver, RawCdpTarget};
use crate::errors::Call;
use crate::sessions::{LendTeardownGuard, OpenPage};
use crate::trace;

/// The maximum WebSocket frame / message size for a lent CDP connection
/// (matching Chromium's large snapshots and screenshots).
const MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

/// Maximum time allowed for a single incoming TCP connection to complete the
/// WebSocket upgrade handshake before the listener drops it (ADR 0067).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Standard CDP JSON-RPC server error code for refused commands.
const CDP_REFUSED_CODE: i64 = -32000;

/// What the endpoint decides for one incoming CDP command (ADR 0089).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CommandDecision {
    /// Forward directly to the browser on the validated session.
    Pass,
    /// Inject the lent page's `browserContextId` when omitted; refuse when
    /// another context is named.
    RescopeContext,
    /// `Browser.close`: answer `{}` and end the attach, never closing the
    /// browser.
    EndAttach,
    /// Download-behaviour commands: answer `{}` without forwarding so
    /// downloads stay the Run's.
    NoOp,
    /// Target discovery, creation, attachment and lifecycle commands handled
    /// against the endpoint's visible target tree.
    HandleTargets,
    /// Refuse as a CDP error naming `cdp_command_refused`.
    Refuse(&'static str),
}

/// Validates a WebSocket upgrade request's `Host`, `Origin`, and per-attach
/// `Authorization: Bearer <token>` header (ADRs 0017, 0067, 0089).
pub(crate) fn validate_handshake(
    host: Option<&str>,
    origin: Option<&str>,
    authorization: Option<&str>,
    authorities: &Authorities,
    expected_token: &str,
) -> Result<(), (StatusCode, &'static str, RefusalReason)> {
    let Some(host) = host else {
        return Err((
            StatusCode::FORBIDDEN,
            "Host header is required",
            RefusalReason::HostForeign,
        ));
    };
    if !authorities.admits_host(host) {
        return Err((
            StatusCode::FORBIDDEN,
            "Host header is not allowed",
            RefusalReason::HostForeign,
        ));
    }
    if let Some(origin) = origin
        && !authorities.admits_origin(origin)
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Origin header is not allowed",
            RefusalReason::OriginForeign,
        ));
    }
    let Some(auth) = authorization else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Authorization token is required",
            RefusalReason::TokenMissing,
        ));
    };
    let Some((scheme, token)) = auth.split_once(' ') else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Authorization header must use Bearer",
            RefusalReason::TokenWrong,
        ));
    };
    if !scheme.eq_ignore_ascii_case("bearer") || !endpoint::same_token(token.trim(), expected_token)
    {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Authorization token is invalid",
            RefusalReason::TokenWrong,
        ));
    }
    Ok(())
}

mod table;

/// Classifies a CDP command sent by a lent library according to ADR 0089's
/// data-driven command table (`lending/command_table.json`, fail closed at
/// browser level).
pub(crate) fn classify_command(
    method: &str,
    session_id: Option<&str>,
    params: &Value,
    browser_context_id: &str,
    shared_host: bool,
) -> CommandDecision {
    table::CommandTable::global().classify(
        method,
        session_id,
        params,
        browser_context_id,
        shared_host,
    )
}

/// Fuzz target entry point for the Lent page's CDP JSON-RPC framing and
/// command classification (ADR 0067, ADR 0089; ticket #750).
pub fn fuzz_lent_cdp_frame(data: &[u8]) {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(req) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let Some(method) = req.get("method").and_then(Value::as_str) else {
        return;
    };
    let session_id = req.get("sessionId").and_then(Value::as_str);
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
    let _ = classify_command(method, session_id, &params, "ctx-fuzz", false);
    let _ = classify_command(method, session_id, &params, "ctx-fuzz", true);
}

/// Cloneable handle to stop a lending endpoint and wait for its detach cleanup
/// and Identity profile re-apply to finish (ADR 0089; #921).
#[derive(Clone)]
pub(crate) struct LendHandle {
    shutdown: CancellationToken,
    close_reason: Arc<crate::sync::Mutex<Option<AttachCutReason>>>,
    done: watch::Receiver<bool>,
}

impl LendHandle {
    /// Stops the lending listener, disconnects any active library, and waits
    /// until detach cleanup, state/fingerprint re-apply, and Provenance finish.
    pub(crate) async fn close_and_wait(&self, reason: AttachCutReason) {
        {
            let mut slot = self.close_reason.lock();
            if slot.is_none() {
                *slot = Some(reason);
            }
        }
        self.shutdown.cancel();
        let mut done = self.done.clone();
        if *done.borrow() {
            return;
        }
        let _ = done.wait_for(|finished| *finished).await;
    }

    /// Token cancelled when this lend ends.
    pub(crate) fn cancelled(&self) -> CancellationToken {
        self.shutdown.clone()
    }
}

/// An active lending WebSocket endpoint bound to one page.
pub(crate) struct LendEndpoint {
    /// The WebSocket URL (`ws://127.0.0.1:<port>/devtools/browser/<id>`).
    pub(crate) url: String,
    /// The headers carrying the per-attach token.
    pub(crate) headers: BTreeMap<String, String>,
    handle: LendHandle,
}

impl LendEndpoint {
    /// Returns a cloneable control handle for stopping and awaiting teardown.
    pub(crate) fn handle(&self) -> LendHandle {
        self.handle.clone()
    }

    /// Token cancelled when this lend ends.
    pub(crate) fn cancelled(&self) -> CancellationToken {
        self.handle.cancelled()
    }
}

/// Async callback invoked with the [`AttachCutReason`] once detach cleanup finishes.
pub(crate) type DetachedCallback =
    Arc<dyn Fn(AttachCutReason) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Zero-argument async callback used for lend target lifecycle events.
pub(crate) type AsyncCallback =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Parameters for starting a lending endpoint.
pub(crate) struct LendStart {
    pub(crate) endpoint_id: String,
    pub(crate) page_id: PageId,
    pub(crate) page: OpenPage,
    pub(crate) shared_host: bool,
    /// Crawl work item ID whose lease bounds this attach, if any (ADR 0003).
    pub(crate) work_item_id: Option<String>,
    /// Live lease updates (initial remaining time, renewals, and termination)
    /// handed to this lending endpoint (ADR 0003).
    pub(crate) lease_signal: Option<watch::Receiver<AttachLeaseSignal>>,
    /// Callback awaited once after all client CDP sessions are detached,
    /// library-created targets are closed, and the listener is revoked, before
    /// `Browser.close` or `cdp_endpoint.close` returns (ADR 0089; #921).
    pub(crate) on_detached: DetachedCallback,
    /// Callback awaited immediately after a library explicitly detaches a CDP
    /// session from the lent page target via `Target.detachFromTarget` so the
    /// page never stays with cleared overrides while the WebSocket stays open.
    pub(crate) on_target_detached: AsyncCallback,
    /// Callback awaited immediately after the library closes the lent page
    /// target itself via `Target.closeTarget` so the program's `Page` reports
    /// `closed` before the WebSocket reply returns (ADR 0089, spec #594 P9).
    pub(crate) on_lent_target_closed: AsyncCallback,
}

/// Tracks a lease-bound attach's live termination signal and monotonic
/// fail-safe deadline (refreshed on each renewal, ADR 0003).
struct LeaseGuard {
    clock: Clock,
    lease: Option<Arc<dyn goodfetch_engine::lease::LeaseCheck>>,
    signal: Option<watch::Receiver<AttachLeaseSignal>>,
    deadline: Option<tokio::time::Instant>,
    work_item_id: Option<String>,
}

impl LeaseGuard {
    fn new(
        clock: Clock,
        lease: Option<Arc<dyn goodfetch_engine::lease::LeaseCheck>>,
        signal: Option<watch::Receiver<AttachLeaseSignal>>,
        work_item_id: Option<String>,
    ) -> Self {
        let deadline = signal.as_ref().and_then(|rx| match *rx.borrow() {
            AttachLeaseSignal::Active { remaining } => Some(clock.now() + remaining),
            AttachLeaseSignal::Ended(_) => None,
        });
        Self {
            clock,
            lease,
            signal,
            deadline,
            work_item_id,
        }
    }

    /// Resolves a fail-safe deadline expiry: in the local engine relay (where
    /// `self.lease` is present), consults the authoritative lease directly so
    /// an expiry reports `lease_lost`/`lease_released`; on a remote Browser
    /// host (where `self.lease` is `None`), reports `unconfirmed` (ADR 0003).
    fn deadline_reason(&self) -> AttachEndReason {
        if let Some(lease) = &self.lease
            && let Err(ended) = lease.check()
        {
            return ended.as_attach_reason();
        }
        AttachEndReason::Unconfirmed
    }

    /// Checks whether the lease has already ended or its fail-safe deadline
    /// elapsed.
    fn check_now(&mut self) -> Option<AttachEndReason> {
        if let Some(rx) = &mut self.signal {
            match *rx.borrow_and_update() {
                AttachLeaseSignal::Ended(reason) => return Some(reason),
                AttachLeaseSignal::Active { remaining } => {
                    if self.deadline.is_none() {
                        self.deadline = Some(self.clock.now() + remaining);
                    }
                }
            }
        }
        if let Some(deadline) = self.deadline
            && self.clock.now() >= deadline
        {
            return Some(self.deadline_reason());
        }
        None
    }

    /// Waits until the lease ends (`lease_lost` / `lease_released` /
    /// `unconfirmed`) or the monotonic fail-safe timer expires (`unconfirmed`
    /// on a Browser host, or the authoritative lease reason in the local relay).
    /// Never resolves for an unleased attach.
    async fn ended(&mut self) -> AttachEndReason {
        if let Some(reason) = self.check_now() {
            return reason;
        }
        let Some(rx) = &mut self.signal else {
            return std::future::pending().await;
        };
        loop {
            let sleep_fut = async {
                match self.deadline {
                    Some(until) => self.clock.sleep_until(until).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                changed = rx.changed() => {
                    if changed.is_err() {
                        return self.deadline_reason();
                    }
                    match *rx.borrow_and_update() {
                        AttachLeaseSignal::Active { remaining } => {
                            let next = self.clock.now() + remaining;
                            self.deadline = Some(self.deadline.map_or(next, |prev| prev.max(next)));
                        }
                        AttachLeaseSignal::Ended(reason) => return reason,
                    }
                }
                () = sleep_fut => {
                    if let AttachLeaseSignal::Ended(reason) = *rx.borrow_and_update() {
                        return reason;
                    }
                    if let Some(lease) = &self.lease {
                        if let Err(ended) = lease.check() {
                            return ended.as_attach_reason();
                        }
                        // Local relay: lease was renewed or expires momentarily; wait for signal.
                        self.deadline = None;
                        continue;
                    }
                    return AttachEndReason::Unconfirmed;
                }
            }
        }
    }
}

/// Opens a loopback WebSocket lending listener bound to port 0 (ADRs 0059,
/// 0060, 0089).
#[expect(
    clippy::too_many_lines,
    reason = "binds listener, validates WebSocket upgrade handshake, and drives accept loop"
)]
pub(crate) async fn start(params: LendStart) -> Result<LendEndpoint, CallError> {
    #[expect(
        clippy::disallowed_types,
        reason = "ADR 0060: lending WebSocket listener binds loopback port 0 only in lending"
    )]
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| {
            CallError::new(
                &goodfetch_protocol::connection::INTERNAL,
                format!("could not bind lending WebSocket listener: {error}"),
                &json!({ "kind": "lending_bind_failed" }),
            )
        })?;
    let address = listener.local_addr().map_err(|error| {
        CallError::new(
            &goodfetch_protocol::connection::INTERNAL,
            format!("could not read lending listener address: {error}"),
            &json!({ "kind": "lending_local_addr_failed" }),
        )
    })?;
    let token = endpoint::new_token().map_err(|error| {
        CallError::new(
            &goodfetch_protocol::connection::INTERNAL,
            format!("could not generate lending attach token: {error}"),
            &json!({ "kind": "lending_token_failed" }),
        )
    })?;

    let authorities = Authorities::loopback(address);
    let url = format!("ws://{address}/devtools/browser/{}", params.endpoint_id);
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));

    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();
    let close_reason: Arc<crate::sync::Mutex<Option<AttachCutReason>>> =
        Arc::new(crate::sync::Mutex::new(None));
    let task_close_reason = Arc::clone(&close_reason);
    let (done_tx, done_rx) = watch::channel(false);
    let page = params.page.clone();
    let page_id = params.page_id.clone();
    let shared_host = params.shared_host;
    let on_detached = Arc::clone(&params.on_detached);
    let on_target_detached = Arc::clone(&params.on_target_detached);
    let on_lent_target_closed = Arc::clone(&params.on_lent_target_closed);
    let mut lease_guard = LeaseGuard::new(
        page.clock,
        page.lease(),
        params.lease_signal,
        params.work_item_id,
    );

    let owner = page.owner.clone();
    owner.tasks().spawn(async move {
        let mut ended_connection = None;
        let mut lease_ended_before_accept = None;
        loop {
            let accept = tokio::select! {
                biased;
                () = task_shutdown.cancelled() => break,
                reason = lease_guard.ended() => {
                    lease_ended_before_accept = Some(AttachCutReason::from(reason));
                    break;
                }
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, _peer)) = accept else {
                break;
            };
            if task_shutdown.is_cancelled() {
                break;
            }
            let auth_check = authorities.clone();
            let expected = token.clone();
            let refusal_reason: Arc<crate::sync::Mutex<Option<RefusalReason>>> =
                Arc::new(crate::sync::Mutex::new(None));
            let callback_reason = Arc::clone(&refusal_reason);
            #[expect(
                clippy::result_large_err,
                reason = "tokio-tungstenite accept_hdr callback requires ErrorResponse"
            )]
            let callback = move |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
                let host = request
                    .headers()
                    .get("host")
                    .and_then(|v| v.to_str().ok());
                let origin = request
                    .headers()
                    .get("origin")
                    .and_then(|v| v.to_str().ok());
                let auth = request
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok());
                if let Err((status, message, reason)) =
                    validate_handshake(host, origin, auth, &auth_check, &expected)
                {
                    *callback_reason.lock() = Some(reason);
                    let mut reply = ErrorResponse::new(Some(message.to_owned()));
                    *reply.status_mut() = status;
                    reply
                        .headers_mut()
                        .insert("content-type", HeaderValue::from_static("text/plain"));
                    return Err(reply);
                }
                Ok(response)
            };

            let mut config = WebSocketConfig::default();
            config.max_message_size = Some(MAX_MESSAGE_BYTES);
            config.max_frame_size = Some(MAX_MESSAGE_BYTES);

            let upgraded = tokio::select! {
                biased;
                () = task_shutdown.cancelled() => break,
                () = page.clock.sleep(HANDSHAKE_TIMEOUT) => {
                    tracing::debug!(page_id = %page_id.0, "lending WebSocket handshake timed out");
                    continue;
                }
                result = tokio_tungstenite::accept_hdr_async_with_config(
                    stream,
                    callback,
                    Some(config),
                ) => result,
            };

            let ws = match upgraded {
                Ok(ws) => ws,
                Err(error) => {
                    let recorded = refusal_reason.lock().take();
                    if let Some(reason) = recorded {
                        page.run
                            .engine
                            .refusals()
                            .refused(Listener::LentPage, reason)
                            .await;
                    }
                    tracing::debug!(%error, page_id = %page_id.0, "lending WebSocket handshake refused or failed");
                    continue;
                }
            };

            ended_connection = Some(
                serve_connection(
                    ws,
                    &page,
                    &page_id,
                    shared_host,
                    &mut lease_guard,
                    task_shutdown.clone(),
                    Arc::clone(&task_close_reason),
                    Arc::clone(&on_target_detached),
                    Arc::clone(&on_lent_target_closed),
                )
                .await,
            );
            break;
        }
        // Teardown ordering:
        // (a) `serve_connection` already engaged `page.lend_teardown`, ran CDP
        //     cleanup (`Runtime.disable`, `Target.detachFromTarget`,
        //     `Target.closeTarget`), and dropped `lent_targets_guard`.
        // (b) Revoke the listener immediately so the per-attach token can never
        //     reconnect once the WebSocket closes.
        drop(listener);
        if let Some(mut ended) = ended_connection {
            // (c) Cancel `task_shutdown` and await `on_detached` so Session state
            //     and Fingerprint overrides re-apply, Provenance records the end,
            //     and Session transitions `Lent -> Open` before the client sees
            //     the `Browser.close` reply or WebSocket close (ADR 0089; #921).
            task_shutdown.cancel();
            (on_detached)(ended.reason).await;
            drop(ended.teardown_guard.take());
            // (d) Now send the deferred `Browser.close` `{}` reply (if any), flush a
            //     clean RFC 6455 WebSocket Close frame, and drop the socket.
            if let Some((id, session_id)) = ended.pending_close_reply.take() {
                let _ =
                    send_ws_result(&mut ended.ws_tx, &id, session_id.as_deref(), json!({})).await;
            }
            let _ = ended.ws_tx.close().await;
            drop(ended);
        } else {
            let _teardown_guard = page.lend_teardown.begin();
            let reason = if let Some(lease_reason) = lease_ended_before_accept {
                lease_reason
            } else if let Some(lease_reason) = lease_guard.check_now().or_else(|| {
                page.lease()
                    .and_then(|l| l.check().err())
                    .map(goodfetch_engine::lease::LeaseEnded::as_attach_reason)
            }) {
                AttachCutReason::from(lease_reason)
            } else {
                task_close_reason.lock().unwrap_or(AttachCutReason::Closed)
            };
            task_shutdown.cancel();
            (on_detached)(reason).await;
        }
        let _ = done_tx.send(true);
    });

    Ok(LendEndpoint {
        url,
        headers,
        handle: LendHandle {
            shutdown,
            close_reason,
            done: done_rx,
        },
    })
}

/// Deferred reply + WebSocket handles kept open across teardown so the client
/// only observes `Browser.close` `{}` or WebSocket EOF after cleanup,
/// Fingerprint re-apply, and `Session` `Lent -> Open` have completed.
struct ConnectionEnded<S> {
    reason: AttachCutReason,
    pending_close_reply: Option<(Value, Option<String>)>,
    ws_tx: futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    _ws_rx: futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
    teardown_guard: Option<LendTeardownGuard>,
}

/// An event forwarded from an attached target session back to the WS loop.
struct SessionEventMsg {
    session_id: String,
    method: String,
    params: Value,
}

/// Serves one authenticated lending WebSocket connection until it closes,
/// sends `Browser.close`, its lease expires, or `shutdown` cancels.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "single select loop multiplexing WebSocket commands, browser events, target events, lease fencing, and shutdown cleanup"
)]
async fn serve_connection<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    page: &OpenPage,
    page_id: &PageId,
    shared_host: bool,
    lease_guard: &mut LeaseGuard,
    shutdown: CancellationToken,
    close_reason: Arc<crate::sync::Mutex<Option<AttachCutReason>>>,
    on_target_detached: AsyncCallback,
    on_lent_target_closed: AsyncCallback,
) -> ConnectionEnded<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut ws_tx, mut ws_rx) = ws.split();
    let driver = &page.driver;
    // Register this Lent page's context so any tab created via Target.createTarget
    // is taken under the Session's Fetch interception and NavigationGate before running.
    let lent_targets_guard = driver.begin_lent_targets();
    let ctx_id = driver.access_info().browser_context_id.to_owned();
    let lent_target_id = driver.main_frame().clone();

    let mut visible_targets: BTreeSet<String> = BTreeSet::new();
    visible_targets.insert(lent_target_id.clone());
    let mut created_targets: BTreeSet<String> = BTreeSet::new();
    let mut visible_windows: BTreeSet<i64> = BTreeSet::new();
    let mut client_sessions: BTreeMap<String, String> = BTreeMap::new();
    let mut runtime_enabled: BTreeSet<String> = BTreeSet::new();
    let mut discover_targets = false;
    let mut auto_attach_browser = false;
    let mut pending_close_reply: Option<(Value, Option<String>)> = None;

    let mut browser_events = driver.subscribe_raw_cdp(RawCdpTarget::Browser);
    let (event_tx, mut event_rx) = mpsc::channel::<SessionEventMsg>(256);
    let connection_stop = shutdown.child_token();

    let end_reason = loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                if let Some(reason) = lease_guard.check_now().or_else(|| {
                    page.lease()
                        .and_then(|l| l.check().err())
                        .map(goodfetch_engine::lease::LeaseEnded::as_attach_reason)
                }) {
                    let _ = send_ws_close(&mut ws_tx, reason).await;
                    break AttachCutReason::from(reason);
                }
                break close_reason.lock().unwrap_or(AttachCutReason::Closed);
            }
            reason = lease_guard.ended() => {
                let _ = send_ws_close(&mut ws_tx, reason).await;
                break AttachCutReason::from(reason);
            }
            Some(msg) = event_rx.recv() => {
                if !client_sessions.contains_key(&msg.session_id) {
                    continue;
                }
                // Track child targets auto-attached on a visible target's session.
                if msg.method == "Target.attachedToTarget"
                    && let Some(child_sid) = msg.params.get("sessionId").and_then(Value::as_str)
                    && let Some(child_tid) = msg
                        .params
                        .get("targetInfo")
                        .and_then(|info| info.get("targetId"))
                        .and_then(Value::as_str)
                {
                    let parent_is_created = client_sessions
                        .get(&msg.session_id)
                        .is_some_and(|parent_tid| created_targets.contains(parent_tid));
                    visible_targets.insert(child_tid.to_owned());
                    if parent_is_created {
                        created_targets.insert(child_tid.to_owned());
                    }
                    if !client_sessions.contains_key(child_sid) {
                        client_sessions.insert(child_sid.to_owned(), child_tid.to_owned());
                        spawn_session_forwarder(
                            driver,
                            page,
                            child_sid.to_owned(),
                            event_tx.clone(),
                            connection_stop.clone(),
                        );
                    }
                } else if msg.method == "Target.detachedFromTarget"
                    && let Some(child_sid) = msg.params.get("sessionId").and_then(Value::as_str)
                {
                    client_sessions.remove(child_sid);
                    runtime_enabled.remove(child_sid);
                }

                let frame = json!({
                    "sessionId": msg.session_id,
                    "method": msg.method,
                    "params": msg.params,
                });
                if send_ws_json(&mut ws_tx, &frame).await.is_err() {
                    break AttachCutReason::ClientDisconnected;
                }
            }
            next = browser_events.next() => {
                let Some(event) = next else {
                    break AttachCutReason::BrowserClose;
                };
                if handle_browser_event(
                    &event.method,
                    &event.raw_params(),
                    &ctx_id,
                    &mut visible_targets,
                    &mut created_targets,
                    &mut client_sessions,
                    discover_targets,
                    auto_attach_browser,
                    driver,
                    page,
                    &event_tx,
                    &connection_stop,
                    &mut ws_tx,
                )
                .await
                .is_err()
                {
                    break AttachCutReason::ClientDisconnected;
                }
            }
            incoming = ws_rx.next() => {
                let Some(Ok(message)) = incoming else {
                    break AttachCutReason::ClientDisconnected;
                };
                match message {
                    Message::Close(_) => break AttachCutReason::ClientDisconnected,
                    Message::Ping(payload) => {
                        if ws_tx.send(Message::Pong(payload)).await.is_err() {
                            break AttachCutReason::ClientDisconnected;
                        }
                    }
                    Message::Text(text) => {
                        let Ok(req) = serde_json::from_str::<Value>(text.as_str()) else {
                            continue;
                        };
                        let id = req.get("id").cloned().unwrap_or(Value::Null);
                        let Some(method) = req.get("method").and_then(Value::as_str) else {
                            continue;
                        };
                        let session_id = req.get("sessionId").and_then(Value::as_str);
                        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

                        // Check handler lease before every command (ADR 0003).
                        if let Some(reason) = lease_guard.check_now() {
                            let _ = send_attach_ended_error(
                                &mut ws_tx,
                                &id,
                                session_id,
                                reason,
                                lease_guard.work_item_id.as_deref(),
                            )
                            .await;
                            let _ = send_ws_close(&mut ws_tx, reason).await;
                            break AttachCutReason::from(reason);
                        }
                        if let Some(lease) = page.lease()
                            && let Err(ended) = lease.check()
                        {
                            let reason = ended.as_attach_reason();
                            let _ = send_attach_ended_error(
                                &mut ws_tx,
                                &id,
                                session_id,
                                reason,
                                lease_guard.work_item_id.as_deref(),
                            )
                            .await;
                            let _ = send_ws_close(&mut ws_tx, reason).await;
                            break AttachCutReason::from(reason);
                        }

                        // Verify session_id belongs to this client's visible targets.
                        if let Some(sid) = session_id
                            && !client_sessions.contains_key(sid)
                        {
                            record_refused(page, page_id, method, "unknown or out-of-scope sessionId").await;
                            if send_ws_error(
                                &mut ws_tx,
                                &id,
                                session_id,
                                "cdp_command_refused: unknown or out-of-scope sessionId",
                            )
                            .await
                            .is_err()
                            {
                                break AttachCutReason::ClientDisconnected;
                            }
                            continue;
                        }

                        let decision = classify_command(method, session_id, &params, &ctx_id, shared_host);
                        match decision {
                            CommandDecision::EndAttach => {
                                // Hold the `{}` reply until detach cleanup,
                                // listener revocation, Identity profile
                                // re-apply, and Session `Lent -> Open` finish
                                // so the caller's very next action never races
                                // re-apply (#921).
                                pending_close_reply = Some((id, session_id.map(str::to_owned)));
                                break AttachCutReason::BrowserClose;
                            }
                            CommandDecision::NoOp => {
                                if send_ws_result(&mut ws_tx, &id, session_id, json!({})).await.is_err() {
                                    break AttachCutReason::ClientDisconnected;
                                }
                            }
                            CommandDecision::Refuse(reason) => {
                                record_refused(page, page_id, method, reason).await;
                                if send_ws_error(
                                    &mut ws_tx,
                                    &id,
                                    session_id,
                                    &format!("cdp_command_refused: {reason}"),
                                )
                                .await
                                .is_err()
                                {
                                    break AttachCutReason::ClientDisconnected;
                                }
                            }
                            CommandDecision::RescopeContext => {
                                let mut rescoped = params;
                                if !ctx_id.is_empty()
                                    && let Some(obj) = rescoped.as_object_mut()
                                {
                                    obj.insert("browserContextId".to_owned(), Value::String(ctx_id.clone()));
                                }
                                let forwarded = tokio::select! {
                                    biased;
                                    reason = lease_guard.ended() => {
                                        let _ = send_attach_ended_error(
                                            &mut ws_tx,
                                            &id,
                                            session_id,
                                            reason,
                                            lease_guard.work_item_id.as_deref(),
                                        )
                                        .await;
                                        let _ = send_ws_close(&mut ws_tx, reason).await;
                                        break AttachCutReason::from(reason);
                                    }
                                    res = forward_raw(driver, &mut ws_tx, &id, session_id, method, rescoped) => res,
                                };
                                if forwarded.is_err() {
                                    break AttachCutReason::ClientDisconnected;
                                }
                            }
                            CommandDecision::HandleTargets => {
                                let mut state = TargetHandlerState {
                                    ctx_id: &ctx_id,
                                    lent_target_id: &lent_target_id,
                                    visible_targets: &mut visible_targets,
                                    created_targets: &mut created_targets,
                                    visible_windows: &mut visible_windows,
                                    client_sessions: &mut client_sessions,
                                    runtime_enabled: &mut runtime_enabled,
                                    discover_targets: &mut discover_targets,
                                    auto_attach_browser: &mut auto_attach_browser,
                                    event_tx: &event_tx,
                                    connection_stop: &connection_stop,
                                    on_target_detached: &on_target_detached,
                                    on_lent_target_closed: &on_lent_target_closed,
                                };
                                if handle_target_command(
                                    driver,
                                    page,
                                    page_id,
                                    &mut ws_tx,
                                    &id,
                                    session_id,
                                    method,
                                    params,
                                    &mut state,
                                )
                                .await
                                .is_err()
                                {
                                    break AttachCutReason::ClientDisconnected;
                                }
                            }
                            CommandDecision::Pass => {
                                if let Some(sid) = session_id {
                                    if method == "Runtime.enable" {
                                        runtime_enabled.insert(sid.to_owned());
                                    } else if method == "Runtime.disable" {
                                        runtime_enabled.remove(sid);
                                    }
                                }
                                let forwarded = tokio::select! {
                                    biased;
                                    reason = lease_guard.ended() => {
                                        let _ = send_attach_ended_error(
                                            &mut ws_tx,
                                            &id,
                                            session_id,
                                            reason,
                                            lease_guard.work_item_id.as_deref(),
                                        )
                                        .await;
                                        let _ = send_ws_close(&mut ws_tx, reason).await;
                                        break AttachCutReason::from(reason);
                                    }
                                    res = forward_raw(driver, &mut ws_tx, &id, session_id, method, params) => res,
                                };
                                if forwarded.is_err() {
                                    break AttachCutReason::ClientDisconnected;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    };

    // Stop all per-session forwarders and engage the page's teardown gate so
    // any concurrent or subsequent engine action waits until detach cleanup,
    // Identity profile re-apply, and Provenance finish (ADR 0089; #921).
    let teardown_guard = page.lend_teardown.begin();
    connection_stop.cancel();

    // Cleanup on attach end (ADR 0089 & #913):
    // 1. Disable Runtime on any session where the library enabled it.
    let cleanup_call = Call::Action {
        operation: "cdp_endpoint.close",
    };
    for sid in &runtime_enabled {
        let _ = driver
            .send_raw_cdp(
                RawCdpTarget::Session(sid),
                "Runtime.disable".to_owned(),
                json!({}),
                &cleanup_call,
            )
            .await;
    }
    // 2. Detach all client CDP sessions.
    for sid in client_sessions.keys() {
        let _ = driver
            .send_raw_cdp(
                RawCdpTarget::Browser,
                "Target.detachFromTarget".to_owned(),
                json!({ "sessionId": sid }),
                &cleanup_call,
            )
            .await;
    }
    // 3. Close targets created by the library (and popups opened from them);
    //    never close the lent page itself or popups opened from it.
    for tid in &created_targets {
        if tid != &lent_target_id {
            let _ = driver
                .send_raw_cdp(
                    RawCdpTarget::Browser,
                    "Target.closeTarget".to_owned(),
                    json!({ "targetId": tid }),
                    &cleanup_call,
                )
                .await;
        }
    }

    drop(lent_targets_guard);
    ConnectionEnded {
        reason: end_reason,
        pending_close_reply,
        ws_tx,
        _ws_rx: ws_rx,
        teardown_guard: Some(teardown_guard),
    }
}

struct TargetHandlerState<'a> {
    ctx_id: &'a str,
    lent_target_id: &'a str,
    visible_targets: &'a mut BTreeSet<String>,
    created_targets: &'a mut BTreeSet<String>,
    visible_windows: &'a mut BTreeSet<i64>,
    client_sessions: &'a mut BTreeMap<String, String>,
    runtime_enabled: &'a mut BTreeSet<String>,
    discover_targets: &'a mut bool,
    auto_attach_browser: &'a mut bool,
    event_tx: &'a mpsc::Sender<SessionEventMsg>,
    connection_stop: &'a CancellationToken,
    on_target_detached: &'a AsyncCallback,
    on_lent_target_closed: &'a AsyncCallback,
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "handles scoped Target.* commands with shared target state"
)]
async fn handle_target_command<S>(
    driver: &PageDriver,
    page: &OpenPage,
    page_id: &PageId,
    ws_tx: &mut S,
    id: &Value,
    session_id: Option<&str>,
    method: &str,
    params: Value,
    state: &mut TargetHandlerState<'_>,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let call = Call::Action {
        operation: "page.lend",
    };
    match method {
        "Target.getBrowserContexts" => {
            let contexts = if state.ctx_id.is_empty() {
                Vec::<Value>::new()
            } else {
                vec![Value::String(state.ctx_id.to_owned())]
            };
            send_ws_result(
                ws_tx,
                id,
                session_id,
                json!({ "browserContextIds": contexts }),
            )
            .await
        }
        "Target.getTargets" => {
            match driver
                .send_raw_cdp(RawCdpTarget::Browser, method.to_owned(), params, &call)
                .await
            {
                Ok(mut answer) => {
                    if let Some(infos) = answer.get_mut("targetInfos").and_then(Value::as_array_mut)
                    {
                        infos.retain(|info| {
                            info.get("targetId")
                                .and_then(Value::as_str)
                                .is_some_and(|tid| state.visible_targets.contains(tid))
                        });
                    }
                    send_ws_result(ws_tx, id, session_id, answer).await
                }
                Err(error) => send_ws_error(ws_tx, id, session_id, &error.to_string()).await,
            }
        }
        "Target.getTargetInfo" => {
            let requested = match params.get("targetId") {
                Some(raw) => {
                    if let Some(tid) = raw.as_str() {
                        Some(tid)
                    } else {
                        record_refused(page, page_id, method, "targetId must be a string").await;
                        return send_ws_error(
                            ws_tx,
                            id,
                            session_id,
                            "cdp_command_refused: targetId must be a string",
                        )
                        .await;
                    }
                }
                None => None,
            };
            if let Some(tid) = requested {
                if !state.visible_targets.contains(tid) {
                    record_refused(
                        page,
                        page_id,
                        method,
                        "target is outside the Lent page's scope",
                    )
                    .await;
                    return send_ws_error(
                        ws_tx,
                        id,
                        session_id,
                        "cdp_command_refused: target is outside the Lent page's scope",
                    )
                    .await;
                }
            } else if session_id.is_none() {
                record_refused(
                    page,
                    page_id,
                    method,
                    "Target.getTargetInfo at browser level requires a visible targetId",
                )
                .await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: Target.getTargetInfo at browser level requires a visible targetId",
                )
                .await;
            }
            forward_raw(driver, ws_tx, id, session_id, method, params).await
        }
        "Target.createTarget" => {
            let mut create_params = params;
            if !state.ctx_id.is_empty()
                && let Some(obj) = create_params.as_object_mut()
            {
                obj.insert(
                    "browserContextId".to_owned(),
                    Value::String(state.ctx_id.to_owned()),
                );
            }
            match driver
                .send_raw_cdp(
                    RawCdpTarget::Browser,
                    method.to_owned(),
                    create_params,
                    &call,
                )
                .await
            {
                Ok(answer) => {
                    if let Some(tid) = answer.get("targetId").and_then(Value::as_str) {
                        state.visible_targets.insert(tid.to_owned());
                        state.created_targets.insert(tid.to_owned());
                        if *state.auto_attach_browser {
                            let _ = attach_visible_target(
                                driver,
                                page,
                                tid,
                                state.client_sessions,
                                state.event_tx,
                                state.connection_stop,
                                ws_tx,
                            )
                            .await;
                        }
                    }
                    send_ws_result(ws_tx, id, session_id, answer).await
                }
                Err(error) => send_ws_error(ws_tx, id, session_id, &error.to_string()).await,
            }
        }
        "Target.attachToTarget" => {
            let Some(tid) = params.get("targetId").and_then(Value::as_str) else {
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: targetId required",
                )
                .await;
            };
            if !state.visible_targets.contains(tid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "cannot attach to target outside Lent page",
                )
                .await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: cannot attach to target outside Lent page",
                )
                .await;
            }
            match driver.attach_lent_target(tid, &call).await {
                Ok(sid) => {
                    state.client_sessions.insert(sid.clone(), tid.to_owned());
                    spawn_session_forwarder(
                        driver,
                        page,
                        sid.clone(),
                        state.event_tx.clone(),
                        state.connection_stop.clone(),
                    );
                    send_ws_result(ws_tx, id, session_id, json!({ "sessionId": sid })).await
                }
                Err(error) => send_ws_error(ws_tx, id, session_id, &error.to_string()).await,
            }
        }
        "Target.detachFromTarget" => {
            if params.get("targetId").is_some() {
                record_refused(
                    page,
                    page_id,
                    method,
                    "Target.detachFromTarget by targetId is refused; pass a lent sessionId",
                )
                .await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: Target.detachFromTarget by targetId is refused; pass a lent sessionId",
                )
                .await;
            }
            let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
                record_refused(page, page_id, method, "sessionId required").await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: sessionId required for Target.detachFromTarget",
                )
                .await;
            };
            if !state.client_sessions.contains_key(sid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "cannot detach session outside Lent page",
                )
                .await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: cannot detach session outside Lent page",
                )
                .await;
            }
            let detached_lent = state
                .client_sessions
                .remove(sid)
                .is_some_and(|tid| tid == state.lent_target_id);
            state.runtime_enabled.remove(sid);
            let target = session_id.map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
            match driver
                .send_raw_cdp(target, method.to_owned(), params, &call)
                .await
            {
                Ok(result) => {
                    if detached_lent {
                        let _guard = page.lend_teardown.begin();
                        (state.on_target_detached)().await;
                    }
                    send_ws_result(ws_tx, id, session_id, result).await
                }
                Err(error) => send_ws_error(ws_tx, id, session_id, &error.to_string()).await,
            }
        }
        "Target.closeTarget" | "Target.activateTarget" => {
            let Some(tid) = params.get("targetId").and_then(Value::as_str) else {
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: targetId required",
                )
                .await;
            };
            if !state.visible_targets.contains(tid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "target is outside the Lent page's scope",
                )
                .await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: target is outside the Lent page's scope",
                )
                .await;
            }
            let closing_lent = method == "Target.closeTarget" && tid == state.lent_target_id;
            if method == "Target.closeTarget" {
                state.visible_targets.remove(tid);
                state.created_targets.remove(tid);
            }
            let target = session_id.map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
            match driver
                .send_raw_cdp(target, method.to_owned(), params, &call)
                .await
            {
                Ok(result) => {
                    if closing_lent {
                        (state.on_lent_target_closed)().await;
                    }
                    send_ws_result(ws_tx, id, session_id, result).await
                }
                Err(error) => send_ws_error(ws_tx, id, session_id, &error.to_string()).await,
            }
        }
        "Target.setDiscoverTargets" => {
            let discover = params
                .get("discover")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            *state.discover_targets = discover;
            if discover
                && let Ok(answer) = driver
                    .send_raw_cdp(
                        RawCdpTarget::Browser,
                        "Target.getTargets".to_owned(),
                        json!({}),
                        &call,
                    )
                    .await
                && let Some(infos) = answer.get("targetInfos").and_then(Value::as_array)
            {
                for info in infos {
                    if info
                        .get("targetId")
                        .and_then(Value::as_str)
                        .is_some_and(|tid| state.visible_targets.contains(tid))
                    {
                        let evt = json!({
                            "method": "Target.targetCreated",
                            "params": { "targetInfo": info },
                        });
                        send_ws_json(ws_tx, &evt).await?;
                    }
                }
            }
            send_ws_result(ws_tx, id, session_id, json!({})).await
        }
        "Target.setAutoAttach" => {
            if session_id.is_some() {
                // On an already-verified visible target's session, forward so
                // its OOPIFs and dedicated workers auto-attach.
                return forward_raw(driver, ws_tx, id, session_id, method, params).await;
            }
            let enable = params
                .get("autoAttach")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            *state.auto_attach_browser = enable;
            if enable {
                let already_attached: BTreeSet<String> =
                    state.client_sessions.values().cloned().collect();
                let to_attach: Vec<String> = state
                    .visible_targets
                    .iter()
                    .filter(|tid| !already_attached.contains(*tid))
                    .cloned()
                    .collect();
                for tid in to_attach {
                    attach_visible_target(
                        driver,
                        page,
                        &tid,
                        state.client_sessions,
                        state.event_tx,
                        state.connection_stop,
                        ws_tx,
                    )
                    .await?;
                }
            }
            send_ws_result(ws_tx, id, session_id, json!({})).await
        }
        "Browser.getWindowForTarget" => {
            let requested = match params.get("targetId") {
                Some(raw) => {
                    if let Some(tid) = raw.as_str() {
                        Some(tid.to_owned())
                    } else {
                        record_refused(page, page_id, method, "targetId must be a string").await;
                        return send_ws_error(
                            ws_tx,
                            id,
                            session_id,
                            "cdp_command_refused: targetId must be a string",
                        )
                        .await;
                    }
                }
                None => session_id.and_then(|sid| state.client_sessions.get(sid).cloned()),
            };
            let Some(tid) = requested else {
                record_refused(
                    page,
                    page_id,
                    method,
                    "Browser.getWindowForTarget requires a visible targetId",
                )
                .await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: Browser.getWindowForTarget requires a visible targetId",
                )
                .await;
            };
            if !state.visible_targets.contains(&tid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "target is outside the Lent page's scope",
                )
                .await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: target is outside the Lent page's scope",
                )
                .await;
            }
            let target = session_id.map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
            match driver
                .send_raw_cdp(target, method.to_owned(), params, &call)
                .await
            {
                Ok(result) => {
                    if let Some(wid) = result.get("windowId").and_then(Value::as_i64) {
                        state.visible_windows.insert(wid);
                    }
                    send_ws_result(ws_tx, id, session_id, result).await
                }
                Err(error) => send_ws_error(ws_tx, id, session_id, &error.to_string()).await,
            }
        }
        "Browser.getWindowBounds" | "Browser.setWindowBounds" => {
            let Some(wid) = params.get("windowId").and_then(Value::as_i64) else {
                record_refused(page, page_id, method, "windowId required").await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: windowId required",
                )
                .await;
            };
            if !state.visible_windows.contains(&wid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "windowId is outside the Lent page's scope",
                )
                .await;
                return send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: windowId is outside the Lent page's scope",
                )
                .await;
            }
            forward_raw(driver, ws_tx, id, session_id, method, params).await
        }
        _ => {
            record_refused(page, page_id, method, "target command refused").await;
            send_ws_error(
                ws_tx,
                id,
                session_id,
                "cdp_command_refused: target command refused",
            )
            .await
        }
    }
}

/// Attaches the library to a visible target and emits `Target.attachedToTarget`.
async fn attach_visible_target<S>(
    driver: &PageDriver,
    page: &OpenPage,
    target_id: &str,
    client_sessions: &mut BTreeMap<String, String>,
    event_tx: &mpsc::Sender<SessionEventMsg>,
    connection_stop: &CancellationToken,
    ws_tx: &mut S,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let call = Call::Action {
        operation: "page.lend",
    };
    let Ok(sid) = driver.attach_lent_target(target_id, &call).await else {
        return Ok(());
    };
    client_sessions.insert(sid.clone(), target_id.to_owned());
    spawn_session_forwarder(
        driver,
        page,
        sid.clone(),
        event_tx.clone(),
        connection_stop.clone(),
    );
    let target_info = driver
        .send_raw_cdp(
            RawCdpTarget::Browser,
            "Target.getTargetInfo".to_owned(),
            json!({ "targetId": target_id }),
            &call,
        )
        .await
        .ok()
        .and_then(|v| v.get("targetInfo").cloned())
        .unwrap_or_else(|| json!({ "targetId": target_id, "type": "page", "attached": true }));

    let evt = json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": sid,
            "targetInfo": target_info,
            "waitingForDebugger": false,
        },
    });
    send_ws_json(ws_tx, &evt).await
}

/// Filters browser-level `Target.*` events to the endpoint's visible target tree.
#[expect(
    clippy::too_many_arguments,
    reason = "routes browser-level Target events with target visibility state"
)]
async fn handle_browser_event<S>(
    method: &str,
    params: &Value,
    ctx_id: &str,
    visible_targets: &mut BTreeSet<String>,
    created_targets: &mut BTreeSet<String>,
    client_sessions: &mut BTreeMap<String, String>,
    discover_targets: bool,
    auto_attach_browser: bool,
    driver: &PageDriver,
    page: &OpenPage,
    event_tx: &mpsc::Sender<SessionEventMsg>,
    connection_stop: &CancellationToken,
    ws_tx: &mut S,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    match method {
        "Target.targetCreated" => {
            let Some(info) = params.get("targetInfo") else {
                return Ok(());
            };
            let Some(tid) = info.get("targetId").and_then(Value::as_str) else {
                return Ok(());
            };
            let same_context = ctx_id.is_empty()
                || info
                    .get("browserContextId")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c == ctx_id);
            let opened_from_visible = info
                .get("openerId")
                .and_then(Value::as_str)
                .is_some_and(|opener| visible_targets.contains(opener));
            let opened_from_created = info
                .get("openerId")
                .and_then(Value::as_str)
                .is_some_and(|opener| created_targets.contains(opener));

            if same_context && opened_from_visible && !visible_targets.contains(tid) {
                visible_targets.insert(tid.to_owned());
                if opened_from_created {
                    created_targets.insert(tid.to_owned());
                }
                if discover_targets {
                    send_ws_json(ws_tx, &json!({ "method": method, "params": params })).await?;
                }
                if auto_attach_browser {
                    attach_visible_target(
                        driver,
                        page,
                        tid,
                        client_sessions,
                        event_tx,
                        connection_stop,
                        ws_tx,
                    )
                    .await?;
                }
            } else if visible_targets.contains(tid) && discover_targets {
                send_ws_json(ws_tx, &json!({ "method": method, "params": params })).await?;
            }
        }
        "Target.targetInfoChanged" => {
            let visible = params
                .get("targetInfo")
                .and_then(|info| info.get("targetId"))
                .and_then(Value::as_str)
                .is_some_and(|tid| visible_targets.contains(tid));
            if visible && discover_targets {
                send_ws_json(ws_tx, &json!({ "method": method, "params": params })).await?;
            }
        }
        "Target.targetDestroyed" => {
            let Some(tid) = params.get("targetId").and_then(Value::as_str) else {
                return Ok(());
            };
            if visible_targets.remove(tid) {
                created_targets.remove(tid);
                if discover_targets {
                    send_ws_json(ws_tx, &json!({ "method": method, "params": params })).await?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Spawns a task under the page's `TaskOwner` that forwards raw CDP events from
/// `session_id` to `event_tx` until `stop` cancels or the session ends.
fn spawn_session_forwarder(
    driver: &PageDriver,
    page: &OpenPage,
    session_id: String,
    event_tx: mpsc::Sender<SessionEventMsg>,
    stop: CancellationToken,
) {
    let mut subscription = driver.subscribe_raw_cdp(RawCdpTarget::Session(&session_id));
    let owner = page.owner.clone();
    owner.tasks().spawn(async move {
        loop {
            let event = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                next = subscription.next() => {
                    let Some(event) = next else {
                        break;
                    };
                    event
                }
            };
            if event_tx
                .send(SessionEventMsg {
                    session_id: session_id.clone(),
                    method: event.method.clone(),
                    params: event.raw_params(),
                })
                .await
                .is_err()
            {
                break;
            }
        }
    });
}

async fn forward_raw<S>(
    driver: &PageDriver,
    ws_tx: &mut S,
    id: &Value,
    session_id: Option<&str>,
    method: &str,
    params: Value,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let call = Call::Action {
        operation: "page.lend",
    };
    let target = session_id.map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
    match driver
        .send_raw_cdp(target, method.to_owned(), params, &call)
        .await
    {
        Ok(result) => send_ws_result(ws_tx, id, session_id, result).await,
        Err(error) => send_ws_error(ws_tx, id, session_id, &error.to_string()).await,
    }
}

async fn send_ws_result<S>(
    ws_tx: &mut S,
    id: &Value,
    session_id: Option<&str>,
    result: Value,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let mut obj = Map::new();
    obj.insert("id".to_owned(), id.clone());
    if let Some(sid) = session_id {
        obj.insert("sessionId".to_owned(), Value::String(sid.to_owned()));
    }
    obj.insert("result".to_owned(), result);
    send_ws_json(ws_tx, &Value::Object(obj)).await
}

async fn send_ws_error<S>(
    ws_tx: &mut S,
    id: &Value,
    session_id: Option<&str>,
    message: &str,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let mut obj = Map::new();
    obj.insert("id".to_owned(), id.clone());
    if let Some(sid) = session_id {
        obj.insert("sessionId".to_owned(), Value::String(sid.to_owned()));
    }
    obj.insert(
        "error".to_owned(),
        json!({ "code": CDP_REFUSED_CODE, "message": message }),
    );
    send_ws_json(ws_tx, &Value::Object(obj)).await
}

async fn send_attach_ended_error<S>(
    ws_tx: &mut S,
    id: &Value,
    session_id: Option<&str>,
    reason: AttachEndReason,
    work_item_id: Option<&str>,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let mut data = Map::new();
    data.insert("code".to_owned(), json!("attach_ended"));
    data.insert("reason".to_owned(), json!(reason.as_str()));
    if let Some(wid) = work_item_id {
        data.insert("work_item_id".to_owned(), json!(wid));
    }
    let mut obj = Map::new();
    obj.insert("id".to_owned(), id.clone());
    if let Some(sid) = session_id {
        obj.insert("sessionId".to_owned(), Value::String(sid.to_owned()));
    }
    obj.insert(
        "error".to_owned(),
        json!({
            "code": CDP_REFUSED_CODE,
            "message": format!("attach_ended: {}", reason.as_str()),
            "data": Value::Object(data),
        }),
    );
    send_ws_json(ws_tx, &Value::Object(obj)).await
}

async fn send_ws_close<S>(ws_tx: &mut S, reason: AttachEndReason) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    ws_tx
        .send(Message::Close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: Utf8Bytes::from_static(reason.as_str()),
        })))
        .await
        .map_err(|_| ())
}

async fn send_ws_json<S>(ws_tx: &mut S, value: &Value) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let text = serde_json::to_string(value).map_err(|_| ())?;
    ws_tx
        .send(Message::Text(Utf8Bytes::from(text)))
        .await
        .map_err(|_| ())
}

async fn record_refused(page: &OpenPage, page_id: &PageId, method: &str, reason: &str) {
    trace::provenance(
        &page.run.trace,
        json!({
            "action": "lent_command_refused",
            "page_id": page_id,
            "session_id": page.session,
            "method": method,
            "reason": reason,
        }),
    )
    .await;
}

#[cfg(test)]
mod tests;
