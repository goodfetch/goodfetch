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

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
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

use crate::cdp::driver::{
    LentTargetsGuard, PageDriver, PendingLentAttach, PendingLentCreate, RawCdpTarget,
};
use crate::errors::Call;
use crate::sessions::{LendTeardownGuard, OpenPage};
use crate::trace;

/// The maximum WebSocket frame / message size for a lent CDP connection
/// (matching Chromium's large snapshots and screenshots).
const MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

/// Upper bound on pipelined client WebSocket frames buffered while an in-flight
/// CDP command awaits completion and watches for client disconnect. Beyond this
/// bound, reading pauses so TCP backpressure applies instead of unbounded
/// buffering.
const MAX_BUFFERED_WS_MESSAGES: usize = 1024;

/// Maximum time allowed for a single incoming TCP connection to complete the
/// WebSocket upgrade handshake before the listener drops it (ADR 0067).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Poll interval while waiting for Chromium to finish destroying targets closed
/// by `Target.closeTarget` (macOS Cocoa `WebContents` teardown finishes
/// asynchronously after `Target.closeTarget` returns `{"success": true}`).
const TARGET_CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Re-issue `Target.closeTarget` for targets still listed after this many
/// consecutive polls (250 ms at [`TARGET_CLOSE_POLL_INTERVAL`]) in case a
/// previous close raced with an in-flight navigation or detach.
const TARGET_CLOSE_REISSUE_POLLS: usize = 10;

/// Upper bound on waiting for closed loan targets to disappear from
/// `Target.getTargets` during teardown.
const TARGET_CLOSE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on flushing teardown or lease-cut WebSocket frames (and close
/// handshake) so a permanently stalled TCP reader can never hang
/// `cdp_endpoint.close()`, `page.close()`, `run.finish()`, or lease cuts
/// (ADR 0059, ADR 0089).
const WS_TEARDOWN_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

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
    /// History-navigation commands (`Page.reload`, `Page.navigateToHistoryEntry`)
    /// under `shared_host`: inspect `Page.getNavigationHistory` and refuse
    /// non-HTTP(S) targets before forwarding.
    CheckHistory,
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

/// Validates the history entry targeted by `Page.reload` or
/// `Page.navigateToHistoryEntry` under `shared_host` against a raw
/// `Page.getNavigationHistory` response, failing closed when the history or
/// matching entry is missing or non-HTTP(S).
pub(crate) fn refused_history_entry(
    method: &str,
    params: &Value,
    history: &Value,
) -> Option<&'static str> {
    let Some(entries) = history.get("entries").and_then(Value::as_array) else {
        return Some("navigation history is unavailable under shared_host");
    };
    match method {
        "Page.reload" => {
            let url = history
                .get("currentIndex")
                .and_then(Value::as_i64)
                .and_then(|idx| usize::try_from(idx).ok())
                .and_then(|idx| entries.get(idx))
                .and_then(|entry| entry.get("url"))
                .and_then(Value::as_str);
            match url {
                Some(url) if table::shared_host_url_allowed(url) => None,
                Some(_) => Some("reloading a non-HTTP history entry is refused under shared_host"),
                None => Some("current navigation history entry is unavailable under shared_host"),
            }
        }
        "Page.navigateToHistoryEntry" => {
            let Some(entry_id) = params.get("entryId").and_then(Value::as_i64) else {
                return Some(
                    "Page.navigateToHistoryEntry requires an integer entryId under shared_host",
                );
            };
            let url = entries
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_i64) == Some(entry_id))
                .and_then(|entry| entry.get("url"))
                .and_then(Value::as_str);
            match url {
                Some(url) if table::shared_host_url_allowed(url) => None,
                Some(_) => {
                    Some("navigating to a non-HTTP history entry is refused under shared_host")
                }
                None => Some("navigation history entry was not found under shared_host"),
            }
        }
        _ => Some("history-checked CDP command is refused under shared_host"),
    }
}

/// Queries `Page.getNavigationHistory` on `target` and refuses non-HTTP(S)
/// targets (or unreadable history) under `shared_host`.
pub(crate) async fn check_shared_host_history(
    driver: &PageDriver,
    target: RawCdpTarget<'_>,
    method: &str,
    params: &Value,
    call: &Call,
) -> Result<(), &'static str> {
    let history = driver
        .send_raw_cdp(
            target,
            "Page.getNavigationHistory".to_owned(),
            json!({}),
            call,
        )
        .await
        .map_err(|_| "failed to inspect navigation history under shared_host")?;
    if let Some(reason) = refused_history_entry(method, params, &history) {
        return Err(reason);
    }
    Ok(())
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

/// Async callback invoked with closed library-created target IDs during step
/// `(a)` teardown so their Session `Page`s are evicted immediately without
/// waiting for `ending::QUIT_WINDOW` (ADR 0089).
pub(crate) type TargetsClosedCallback =
    Arc<dyn Fn(BTreeSet<String>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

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
    /// Callback awaited at the end of step `(a)` teardown with every closed
    /// library-created target ID so its Session `Page` is evicted synchronously
    /// from `session.pages()` (ADR 0089).
    pub(crate) on_created_targets_closed: TargetsClosedCallback,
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
        let deadline = signal.as_ref().and_then(|rx| match &*rx.borrow() {
            AttachLeaseSignal::Active { remaining } => Some(clock.now() + *remaining),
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
            match rx.borrow_and_update().clone() {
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
                    match rx.borrow_and_update().clone() {
                        AttachLeaseSignal::Active { remaining } => {
                            let next = self.clock.now() + remaining;
                            self.deadline = Some(self.deadline.map_or(next, |prev| prev.max(next)));
                        }
                        AttachLeaseSignal::Ended(reason) => return reason,
                    }
                }
                () = sleep_fut => {
                    if let AttachLeaseSignal::Ended(reason) = rx.borrow_and_update().clone() {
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
    let endpoint_id = params.endpoint_id;
    let shared_host = params.shared_host;
    let on_detached = Arc::clone(&params.on_detached);
    let on_target_detached = Arc::clone(&params.on_target_detached);
    let on_lent_target_closed = Arc::clone(&params.on_lent_target_closed);
    let on_created_targets_closed = Arc::clone(&params.on_created_targets_closed);
    let mut lease_guard = LeaseGuard::new(
        page.clock,
        page.lease(),
        params.lease_signal,
        params.work_item_id,
    );

    let owner = page.owner.clone();
    owner.spawn_task(async move {
        let mut ended_connection = None;
        let mut page_end_reason = None;
        let mut lease_ended_before_accept = None;
        let page_ended = page.life.wait_ended();
        tokio::pin!(page_ended);
        loop {
            let accept = tokio::select! {
                biased;
                () = task_shutdown.cancelled() => break,
                () = page.owner.cancelled() => {
                    page_end_reason = Some(owner_cancel_cut_reason(&page));
                    break;
                }
                reason = lease_guard.ended() => {
                    lease_ended_before_accept = Some(AttachCutReason::from(reason));
                    break;
                }
                ended = &mut page_ended => {
                    page_end_reason = Some(page_end_cut_reason(&page, &ended));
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
                () = page.owner.cancelled() => {
                    page_end_reason = Some(owner_cancel_cut_reason(&page));
                    break;
                }
                reason = lease_guard.ended() => {
                    lease_ended_before_accept = Some(AttachCutReason::from(reason));
                    break;
                }
                ended = &mut page_ended => {
                    page_end_reason = Some(page_end_cut_reason(&page, &ended));
                    break;
                }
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
                    &endpoint_id,
                    shared_host,
                    &mut lease_guard,
                    task_shutdown.clone(),
                    Arc::clone(&task_close_reason),
                    Arc::clone(&on_target_detached),
                    Arc::clone(&on_lent_target_closed),
                    Arc::clone(&on_created_targets_closed),
                )
                .await,
            );
            break;
        }
        // Teardown ordering:
        // (a) `serve_connection` already engaged `page.lend_teardown`, fenced
        //     `lent_targets_guard`, reaped any in-flight create/attach RPCs,
        //     awaited in-flight adoptions, ran CDP cleanup (`Runtime.disable`,
        //     `Target.detachFromTarget`, `Target.closeTarget`), evicted closed
        //     loan pages from `session.pages()`, and dropped
        //     `lent_targets_guard`.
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
            // (d) Now send any deferred `Browser.close` `{}` reply, deferred
            //     `attach_ended` error for an interrupted in-flight command,
            //     and deferred RFC 6455 `CloseFrame` for `Closed`/`PageClosed`/
            //     `RunEnded`, then flush a clean WebSocket close bounded by
            //     `WS_TEARDOWN_WRITE_TIMEOUT` and drop the socket (ADR 0089;
            //     #4748/#921).
            if let Some(mut ws_tx) = ended.ws_tx.take() {
                let pending_close_reply = ended.pending_close_reply.take();
                let pending_attach_ended_error = ended.pending_attach_ended_error.take();
                let pending_close_frame = ended.pending_close_frame.take();
                tokio::select! {
                    biased;
                    () = page.clock.sleep(WS_TEARDOWN_WRITE_TIMEOUT) => {
                        tracing::debug!(
                            page_id = %page_id.0,
                            "timed out draining lending WebSocket teardown frames; dropping stalled socket"
                        );
                    }
                    () = finish_ws_teardown(
                        &mut ws_tx,
                        pending_close_reply,
                        pending_attach_ended_error,
                        pending_close_frame,
                    ) => {}
                }
                drop(ws_tx);
            }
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
                task_close_reason.lock().unwrap_or_else(|| {
                    page_end_reason.unwrap_or_else(|| {
                        if page.run.identity.owner().is_cancelled() {
                            AttachCutReason::RunEnded
                        } else {
                            AttachCutReason::Closed
                        }
                    })
                })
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

/// Deferred `attach_ended` JSON-RPC error for a command interrupted by a
/// non-lease attach end (`closed`, `page_closed`, `run_ended`), sent in step
/// `(d)` after cleanup, listener revocation, and `on_detached` (ADR 0089;
/// #4748/#921).
struct PendingAttachEndedError {
    id: Value,
    session_id: Option<String>,
    reason: AttachEndReason,
    work_item_id: Option<String>,
}

/// Deferred reply, error, close frame, and WebSocket handles kept open across
/// teardown so the client only observes `Browser.close` `{}`, a non-lease
/// `attach_ended` error, or WebSocket close after cleanup, listener
/// revocation, Fingerprint re-apply, and `Session` `Lent -> Open` have
/// completed (ADR 0089; #4748/#921).
struct ConnectionEnded<S> {
    reason: AttachCutReason,
    pending_close_reply: Option<(Value, Option<String>)>,
    pending_attach_ended_error: Option<Box<PendingAttachEndedError>>,
    pending_close_frame: Option<AttachEndReason>,
    ws_tx: Option<futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>>,
    _ws_rx: Option<futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>>,
    teardown_guard: Option<LendTeardownGuard>,
}

/// Result of Phase 1 command execution, produced before any JSON-RPC reply
/// frame for `id` enters `ws_tx`. Because command handlers cannot write a
/// reply for `id`, interrupting Phase 1 provably leaves zero reply bytes for
/// `id` in `ws_tx` so `attach_ended` is emitted at most once.
enum CommandReply {
    Result(Value),
    Error(String),
}

impl CommandReply {
    fn from_cdp(res: Result<Value, CallError>) -> Self {
        match res {
            Ok(value) => Self::Result(value),
            Err(error) => Self::Error(error.to_string()),
        }
    }

    fn refused(reason: &str) -> Self {
        Self::Error(format!("cdp_command_refused: {reason}"))
    }

    fn is_result(&self) -> bool {
        matches!(self, Self::Result(_))
    }

    fn into_json(self, id: &Value, session_id: Option<&str>) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), id.clone());
        if let Some(sid) = session_id {
            obj.insert("sessionId".to_owned(), Value::String(sid.to_owned()));
        }
        match self {
            Self::Result(result) => {
                obj.insert("result".to_owned(), result);
            }
            Self::Error(message) => {
                obj.insert(
                    "error".to_owned(),
                    json!({ "code": CDP_REFUSED_CODE, "message": message }),
                );
            }
        }
        Value::Object(obj)
    }
}

/// Reads client WebSocket frames while allowing in-flight CDP command awaits
/// to observe client close/disconnect immediately without dropping pipelined
/// messages.
struct WsInbox<S> {
    ws_rx: futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
    buffered: VecDeque<Message>,
}

impl<S> WsInbox<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    fn new(
        ws_rx: futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
    ) -> Self {
        Self {
            ws_rx,
            buffered: VecDeque::new(),
        }
    }

    async fn next_message(&mut self) -> Option<Message> {
        if let Some(message) = self.buffered.pop_front() {
            return Some(message);
        }
        match self.ws_rx.next().await {
            Some(Ok(message)) => Some(message),
            Some(Err(_)) | None => None,
        }
    }

    async fn wait_for_close(&mut self) {
        loop {
            if self.buffered.len() >= MAX_BUFFERED_WS_MESSAGES {
                std::future::pending::<()>().await;
            }
            match self.ws_rx.next().await {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(message)) => self.buffered.push_back(message),
            }
        }
    }

    fn into_stream(
        self,
    ) -> futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>> {
        self.ws_rx
    }
}

/// Why an attach or in-flight CDP command was cut.
enum CommandInterrupt {
    /// Urgent handler lease cut (ADR 0003): send `attach_ended` error and
    /// WebSocket `CloseFrame` immediately before teardown.
    Lease(AttachEndReason),
    /// Non-lease attach end (`closed`, `page_closed`, `run_ended`): defer
    /// `attach_ended` error and `CloseFrame` until teardown step `(d)` after
    /// cleanup, listener revocation, and `on_detached` (ADR 0089; #4748/#921).
    Deferred {
        cut: AttachCutReason,
        close: AttachEndReason,
    },
    /// Client closed or dropped the WebSocket while the command was in flight.
    ClientDisconnected,
}

/// Resolved outcome of an interrupted command or WebSocket write.
struct CutOutcome {
    reason: AttachCutReason,
    pending_error: Option<Box<PendingAttachEndedError>>,
    pending_close_frame: Option<AttachEndReason>,
    /// True when the underlying WebSocket transport failed or timed out on a
    /// bounded write, so teardown immediately drops the socket instead of
    /// waiting another [`WS_TEARDOWN_WRITE_TIMEOUT`].
    ws_aborted: bool,
}

/// Bundles all five attach-cut signals monitored while a CDP command or
/// WebSocket write is in flight (`shutdown`, `lease_guard`, `page.owner`,
/// `page_ended`, and client WebSocket close).
struct CommandCutWatch<'a, S, F> {
    shutdown: &'a CancellationToken,
    lease_guard: &'a mut LeaseGuard,
    page: &'a OpenPage,
    close_reason: &'a crate::sync::Mutex<Option<AttachCutReason>>,
    page_ended: Pin<&'a mut F>,
    ws_inbox: &'a mut WsInbox<S>,
}

impl<S, F> CommandCutWatch<'_, S, F>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Future<Output = CallError>,
{
    fn clock(&self) -> Clock {
        self.page.clock
    }

    fn work_item_id(&self) -> Option<&str> {
        self.lease_guard.work_item_id.as_deref()
    }

    fn resolve_default_cut(&mut self, default: AttachCutReason) -> AttachCutReason {
        resolve_cut_reason(self.lease_guard, self.page, self.close_reason, default)
    }

    async fn wait_for_interrupt(&mut self, watch_lifecycle: bool) -> CommandInterrupt {
        tokio::select! {
            biased;
            () = self.shutdown.cancelled(), if watch_lifecycle => {
                classify_cut_for_interrupt(resolve_cut_reason(
                    self.lease_guard,
                    self.page,
                    self.close_reason,
                    AttachCutReason::Closed,
                ))
            }
            reason = self.lease_guard.ended() => CommandInterrupt::Lease(reason),
            () = self.page.owner.cancelled(), if watch_lifecycle => {
                classify_cut_for_interrupt(resolve_cut_reason(
                    self.lease_guard,
                    self.page,
                    self.close_reason,
                    owner_cancel_cut_reason(self.page),
                ))
            }
            ended = self.page_ended.as_mut(), if watch_lifecycle => {
                let default = page_end_cut_reason(self.page, &ended);
                classify_cut_for_interrupt(resolve_cut_reason(
                    self.lease_guard,
                    self.page,
                    self.close_reason,
                    default,
                ))
            }
            () = self.ws_inbox.wait_for_close() => CommandInterrupt::ClientDisconnected,
        }
    }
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
    endpoint_id: &str,
    shared_host: bool,
    lease_guard: &mut LeaseGuard,
    shutdown: CancellationToken,
    close_reason: Arc<crate::sync::Mutex<Option<AttachCutReason>>>,
    on_target_detached: AsyncCallback,
    on_lent_target_closed: AsyncCallback,
    on_created_targets_closed: TargetsClosedCallback,
) -> ConnectionEnded<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut ws_tx, ws_rx) = ws.split();
    let mut ws_inbox = WsInbox::new(ws_rx);
    let driver = &page.driver;
    // Scope per-target correlation for this Lent page so only tabs the library
    // creates via Target.createTarget are taken under the Session's Fetch
    // interception and NavigationGate before running, without sweeping other
    // owners' tabs in a Borrowed browser's default context (ADR 0056, ADR 0089).
    let lent_targets_guard = driver.begin_lent_targets();
    let ctx_id = driver.access_info().browser_context_id.to_owned();
    let lent_target_id = driver.main_frame().clone();

    let mut visible_targets: BTreeSet<String> = BTreeSet::new();
    visible_targets.insert(lent_target_id.clone());
    let mut created_targets: BTreeSet<String> = BTreeSet::new();
    let mut created_ancestors: BTreeSet<String> = BTreeSet::new();
    let mut destroyed_targets: BTreeSet<String> = BTreeSet::new();
    let mut announced_targets: BTreeSet<String> = BTreeSet::new();
    let mut visible_windows: BTreeSet<i64> = BTreeSet::new();
    let mut client_sessions: BTreeMap<String, String> = BTreeMap::new();
    let mut runtime_enabled: BTreeSet<String> = BTreeSet::new();
    let mut discover_targets = false;
    let mut auto_attach_browser = false;
    let mut pending_create: Option<PendingLentCreate> = None;
    let mut pending_attach: Option<PendingLentAttach> = None;
    let mut pending_close_reply: Option<(Value, Option<String>)> = None;
    let mut pending_attach_ended_error: Option<Box<PendingAttachEndedError>> = None;
    let mut pending_close_frame: Option<AttachEndReason> = None;
    let mut ws_aborted = false;

    let mut browser_events = driver.subscribe_raw_cdp(RawCdpTarget::Browser);
    let (event_tx, mut event_rx) = mpsc::channel::<SessionEventMsg>(256);
    let connection_stop = shutdown.child_token();
    let page_ended = page.life.wait_ended();
    tokio::pin!(page_ended);

    let end_reason = loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                let reason = resolve_cut_reason(lease_guard, page, &close_reason, AttachCutReason::Closed);
                break finish_idle_cut(
                    &mut ws_tx,
                    &page.clock,
                    &mut pending_close_frame,
                    &mut ws_aborted,
                    reason,
                )
                .await;
            }
            reason = lease_guard.ended() => {
                ws_aborted = send_ws_close_bounded(&mut ws_tx, &reason, &page.clock)
                    .await
                    .is_err();
                break AttachCutReason::from(reason);
            }
            () = page.owner.cancelled() => {
                let reason = resolve_cut_reason(
                    lease_guard,
                    page,
                    &close_reason,
                    owner_cancel_cut_reason(page),
                );
                break finish_idle_cut(
                    &mut ws_tx,
                    &page.clock,
                    &mut pending_close_frame,
                    &mut ws_aborted,
                    reason,
                )
                .await;
            }
            ended = &mut page_ended => {
                let default = page_end_cut_reason(page, &ended);
                let reason = resolve_cut_reason(lease_guard, page, &close_reason, default);
                break finish_idle_cut(
                    &mut ws_tx,
                    &page.clock,
                    &mut pending_close_frame,
                    &mut ws_aborted,
                    reason,
                )
                .await;
            }
            Some(msg) = event_rx.recv() => {
                if !client_sessions.contains_key(&msg.session_id) {
                    continue;
                }
                if let Some(child_sid) = track_session_event(
                    &msg,
                    &mut visible_targets,
                    &mut created_targets,
                    &mut created_ancestors,
                    &mut client_sessions,
                    &mut runtime_enabled,
                ) {
                    spawn_session_forwarder(
                        driver,
                        page,
                        child_sid,
                        event_tx.clone(),
                        connection_stop.clone(),
                    );
                }

                let frame = json!({
                    "sessionId": msg.session_id,
                    "method": msg.method,
                    "params": msg.params,
                });
                let Ok(text) = serde_json::to_string(&frame) else {
                    ws_aborted = true;
                    break AttachCutReason::ClientDisconnected;
                };
                let mut cut_watch = CommandCutWatch {
                    shutdown: &shutdown,
                    lease_guard,
                    page,
                    close_reason: &close_reason,
                    page_ended: page_ended.as_mut(),
                    ws_inbox: &mut ws_inbox,
                };
                if let Err(cut) = send_non_reply_message_with_cut_watch(
                    &mut ws_tx,
                    &mut cut_watch,
                    Message::Text(Utf8Bytes::from(text)),
                )
                .await
                {
                    pending_close_frame = cut.pending_close_frame;
                    ws_aborted = cut.ws_aborted;
                    break cut.reason;
                }
            }
            next = browser_events.next() => {
                let Some(event) = next else {
                    break AttachCutReason::BrowserClose;
                };
                let mut cut_watch = CommandCutWatch {
                    shutdown: &shutdown,
                    lease_guard,
                    page,
                    close_reason: &close_reason,
                    page_ended: page_ended.as_mut(),
                    ws_inbox: &mut ws_inbox,
                };
                let raw_params = event.raw_params();
                let outcome = tokio::select! {
                    biased;
                    interrupt = cut_watch.wait_for_interrupt(true) => Err(interrupt),
                    res = handle_browser_event(
                        &event.method,
                        &raw_params,
                        &ctx_id,
                        &mut visible_targets,
                        &mut created_targets,
                        &mut created_ancestors,
                        &mut destroyed_targets,
                        &mut announced_targets,
                        &mut client_sessions,
                        &mut runtime_enabled,
                        &mut pending_attach,
                        discover_targets,
                        auto_attach_browser,
                        driver,
                        page,
                        &event_tx,
                        &connection_stop,
                        &mut ws_tx,
                    ) => Ok(res),
                };
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(())) => {
                        ws_aborted = true;
                        break AttachCutReason::ClientDisconnected;
                    }
                    Err(interrupt) => {
                        let cut =
                            finish_non_reply_interrupt(&mut ws_tx, &page.clock, interrupt).await;
                        pending_close_frame = cut.pending_close_frame;
                        ws_aborted = cut.ws_aborted;
                        break cut.reason;
                    }
                }
            }
            incoming = ws_inbox.next_message() => {
                let Some(message) = incoming else {
                    break AttachCutReason::ClientDisconnected;
                };
                match message {
                    Message::Close(_) => break AttachCutReason::ClientDisconnected,
                    Message::Ping(payload) => {
                        let mut cut_watch = CommandCutWatch {
                            shutdown: &shutdown,
                            lease_guard,
                            page,
                            close_reason: &close_reason,
                            page_ended: page_ended.as_mut(),
                            ws_inbox: &mut ws_inbox,
                        };
                        if let Err(cut) = send_non_reply_message_with_cut_watch(
                            &mut ws_tx,
                            &mut cut_watch,
                            Message::Pong(payload),
                        )
                        .await
                        {
                            pending_close_frame = cut.pending_close_frame;
                            ws_aborted = cut.ws_aborted;
                            break cut.reason;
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
                            let cut = cut_ws_on_lease_end_bounded(
                                &mut ws_tx,
                                &page.clock,
                                &id,
                                session_id,
                                reason,
                                lease_guard.work_item_id.as_deref(),
                            )
                            .await;
                            ws_aborted = cut.ws_aborted;
                            break cut.reason;
                        }
                        if let Some(lease) = page.lease()
                            && let Err(ended) = lease.check()
                        {
                            let cut = cut_ws_on_lease_end_bounded(
                                &mut ws_tx,
                                &page.clock,
                                &id,
                                session_id,
                                ended.as_attach_reason(),
                                lease_guard.work_item_id.as_deref(),
                            )
                            .await;
                            ws_aborted = cut.ws_aborted;
                            break cut.reason;
                        }

                        // Verify session_id belongs to this client's visible targets.
                        if let Some(sid) = session_id
                            && !client_sessions.contains_key(sid)
                        {
                            record_refused(page, page_id, method, "unknown or out-of-scope sessionId").await;
                            let mut cut_watch = CommandCutWatch {
                                shutdown: &shutdown,
                                lease_guard,
                                page,
                                close_reason: &close_reason,
                                page_ended: page_ended.as_mut(),
                                ws_inbox: &mut ws_inbox,
                            };
                            if let Err(cut) = send_reply_with_cut_watch(
                                &mut ws_tx,
                                &mut cut_watch,
                                &id,
                                session_id,
                                CommandReply::refused("unknown or out-of-scope sessionId"),
                                true,
                            )
                            .await
                            {
                                pending_attach_ended_error = cut.pending_error;
                                pending_close_frame = cut.pending_close_frame;
                                ws_aborted = cut.ws_aborted;
                                break cut.reason;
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
                                let mut cut_watch = CommandCutWatch {
                                    shutdown: &shutdown,
                                    lease_guard,
                                    page,
                                    close_reason: &close_reason,
                                    page_ended: page_ended.as_mut(),
                                    ws_inbox: &mut ws_inbox,
                                };
                                if let Err(cut) = send_reply_with_cut_watch(
                                    &mut ws_tx,
                                    &mut cut_watch,
                                    &id,
                                    session_id,
                                    CommandReply::Result(json!({})),
                                    true,
                                )
                                .await
                                {
                                    pending_attach_ended_error = cut.pending_error;
                                    pending_close_frame = cut.pending_close_frame;
                                    ws_aborted = cut.ws_aborted;
                                    break cut.reason;
                                }
                            }
                            CommandDecision::Refuse(reason) => {
                                record_refused(page, page_id, method, reason).await;
                                let mut cut_watch = CommandCutWatch {
                                    shutdown: &shutdown,
                                    lease_guard,
                                    page,
                                    close_reason: &close_reason,
                                    page_ended: page_ended.as_mut(),
                                    ws_inbox: &mut ws_inbox,
                                };
                                if let Err(cut) = send_reply_with_cut_watch(
                                    &mut ws_tx,
                                    &mut cut_watch,
                                    &id,
                                    session_id,
                                    CommandReply::refused(reason),
                                    true,
                                )
                                .await
                                {
                                    pending_attach_ended_error = cut.pending_error;
                                    pending_close_frame = cut.pending_close_frame;
                                    ws_aborted = cut.ws_aborted;
                                    break cut.reason;
                                }
                            }
                            CommandDecision::RescopeContext => {
                                let mut rescoped = params;
                                if !ctx_id.is_empty()
                                    && let Some(obj) = rescoped.as_object_mut()
                                {
                                    obj.insert("browserContextId".to_owned(), Value::String(ctx_id.clone()));
                                }
                                let mut cut_watch = CommandCutWatch {
                                    shutdown: &shutdown,
                                    lease_guard,
                                    page,
                                    close_reason: &close_reason,
                                    page_ended: page_ended.as_mut(),
                                    ws_inbox: &mut ws_inbox,
                                };
                                if let Err(cut) = forward_raw_while_leased(
                                    driver,
                                    &mut ws_tx,
                                    &mut cut_watch,
                                    &id,
                                    session_id,
                                    method,
                                    rescoped,
                                )
                                .await
                                {
                                    pending_attach_ended_error = cut.pending_error;
                                    pending_close_frame = cut.pending_close_frame;
                                    ws_aborted = cut.ws_aborted;
                                    break cut.reason;
                                }
                            }
                            CommandDecision::HandleTargets => {
                                let closing_lent_target = method == "Target.closeTarget"
                                    && params.get("targetId").and_then(Value::as_str)
                                        == Some(lent_target_id.as_str());
                                let mut state = TargetHandlerState {
                                    ctx_id: &ctx_id,
                                    lent_target_id: &lent_target_id,
                                    lent_targets: &lent_targets_guard,
                                    visible_targets: &mut visible_targets,
                                    created_targets: &mut created_targets,
                                    created_ancestors: &mut created_ancestors,
                                    destroyed_targets: &mut destroyed_targets,
                                    announced_targets: &mut announced_targets,
                                    visible_windows: &mut visible_windows,
                                    client_sessions: &mut client_sessions,
                                    runtime_enabled: &mut runtime_enabled,
                                    pending_create: &mut pending_create,
                                    pending_attach: &mut pending_attach,
                                    discover_targets: &mut discover_targets,
                                    auto_attach_browser: &mut auto_attach_browser,
                                    event_tx: &event_tx,
                                    connection_stop: &connection_stop,
                                    on_target_detached: &on_target_detached,
                                    on_lent_target_closed: &on_lent_target_closed,
                                };
                                let mut cut_watch = CommandCutWatch {
                                    shutdown: &shutdown,
                                    lease_guard,
                                    page,
                                    close_reason: &close_reason,
                                    page_ended: page_ended.as_mut(),
                                    ws_inbox: &mut ws_inbox,
                                };
                                // Phase 1: `handle_target_command` has no `id`
                                // parameter and returns `CommandReply`, so
                                // interrupting it leaves zero reply bytes for
                                // `id` in `ws_tx`.
                                let phase1 = tokio::select! {
                                    biased;
                                    interrupt = cut_watch.wait_for_interrupt(!closing_lent_target) => {
                                        Err(interrupt)
                                    }
                                    res = handle_target_command(
                                        driver,
                                        page,
                                        page_id,
                                        &mut ws_tx,
                                        session_id,
                                        method,
                                        params,
                                        &mut state,
                                    ) => Ok(res),
                                };
                                let reply = match phase1 {
                                    Err(interrupt) => {
                                        let cut = finish_command_interrupt(
                                            &mut ws_tx,
                                            &page.clock,
                                            &id,
                                            session_id,
                                            cut_watch.work_item_id(),
                                            interrupt,
                                        )
                                        .await;
                                        pending_attach_ended_error = cut.pending_error;
                                        pending_close_frame = cut.pending_close_frame;
                                        ws_aborted = cut.ws_aborted;
                                        break cut.reason;
                                    }
                                    Ok(Err(())) => {
                                        ws_aborted = true;
                                        break AttachCutReason::ClientDisconnected;
                                    }
                                    Ok(Ok(reply)) => reply,
                                };
                                // Phase 2: two-phase `feed` + interruptible `flush`.
                                if let Err(cut) = send_reply_with_cut_watch(
                                    &mut ws_tx,
                                    &mut cut_watch,
                                    &id,
                                    session_id,
                                    reply,
                                    !closing_lent_target,
                                )
                                .await
                                {
                                    pending_attach_ended_error = cut.pending_error;
                                    pending_close_frame = cut.pending_close_frame;
                                    ws_aborted = cut.ws_aborted;
                                    break cut.reason;
                                }
                            }
                            CommandDecision::CheckHistory => {
                                let call = Call::Action {
                                    operation: "page.lend",
                                };
                                let mut cut_watch = CommandCutWatch {
                                    shutdown: &shutdown,
                                    lease_guard,
                                    page,
                                    close_reason: &close_reason,
                                    page_ended: page_ended.as_mut(),
                                    ws_inbox: &mut ws_inbox,
                                };
                                let history_check = match session_id {
                                    Some(sid) => {
                                        let outcome = tokio::select! {
                                            biased;
                                            interrupt = cut_watch.wait_for_interrupt(true) => Err(interrupt),
                                            res = check_shared_host_history(
                                                driver,
                                                RawCdpTarget::Session(sid),
                                                method,
                                                &params,
                                                &call,
                                            ) => Ok(res),
                                        };
                                        match outcome {
                                            Err(interrupt) => {
                                                let cut = finish_command_interrupt(
                                                    &mut ws_tx,
                                                    &page.clock,
                                                    &id,
                                                    session_id,
                                                    cut_watch.work_item_id(),
                                                    interrupt,
                                                )
                                                .await;
                                                pending_attach_ended_error = cut.pending_error;
                                                pending_close_frame = cut.pending_close_frame;
                                                ws_aborted = cut.ws_aborted;
                                                break cut.reason;
                                            }
                                            Ok(res) => res,
                                        }
                                    }
                                    None => Err(
                                        "browser-level command is not allowed on a Lent page endpoint",
                                    ),
                                };
                                if let Err(reason) = history_check {
                                    record_refused(page, page_id, method, reason).await;
                                    if let Err(cut) = send_reply_with_cut_watch(
                                        &mut ws_tx,
                                        &mut cut_watch,
                                        &id,
                                        session_id,
                                        CommandReply::refused(reason),
                                        true,
                                    )
                                    .await
                                    {
                                        pending_attach_ended_error = cut.pending_error;
                                        pending_close_frame = cut.pending_close_frame;
                                        ws_aborted = cut.ws_aborted;
                                        break cut.reason;
                                    }
                                    continue;
                                }
                                if let Err(cut) = forward_raw_while_leased(
                                    driver,
                                    &mut ws_tx,
                                    &mut cut_watch,
                                    &id,
                                    session_id,
                                    method,
                                    params,
                                )
                                .await
                                {
                                    pending_attach_ended_error = cut.pending_error;
                                    pending_close_frame = cut.pending_close_frame;
                                    ws_aborted = cut.ws_aborted;
                                    break cut.reason;
                                }
                            }
                            CommandDecision::Pass => {
                                if let Some(sid) = session_id
                                    && method == "Runtime.enable"
                                {
                                    runtime_enabled.insert(sid.to_owned());
                                }
                                let mut cut_watch = CommandCutWatch {
                                    shutdown: &shutdown,
                                    lease_guard,
                                    page,
                                    close_reason: &close_reason,
                                    page_ended: page_ended.as_mut(),
                                    ws_inbox: &mut ws_inbox,
                                };
                                match forward_raw_while_leased(
                                    driver,
                                    &mut ws_tx,
                                    &mut cut_watch,
                                    &id,
                                    session_id,
                                    method,
                                    params,
                                )
                                .await
                                {
                                    Ok(reply_ok) => {
                                        if reply_ok
                                            && method == "Runtime.disable"
                                            && let Some(sid) = session_id
                                        {
                                            runtime_enabled.remove(sid);
                                        }
                                    }
                                    Err(cut) => {
                                        pending_attach_ended_error = cut.pending_error;
                                        pending_close_frame = cut.pending_close_frame;
                                        ws_aborted = cut.ws_aborted;
                                        break cut.reason;
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    };

    // If the WebSocket transport already broke or timed out on a bounded lease
    // write, drop both halves immediately to sever TCP and skip a second
    // timeout in step (d).
    let (kept_sink, kept_stream) = if ws_aborted {
        drop(ws_tx);
        drop(ws_inbox);
        (None, None)
    } else {
        (Some(ws_tx), Some(ws_inbox.into_stream()))
    };

    // Step (a): engage the page's teardown gate so any concurrent or subsequent
    // engine action waits until detach cleanup, Identity profile re-apply, and
    // Provenance finish (ADR 0089; #921).
    let teardown_guard = page.lend_teardown.begin();

    // (a.1) Stop all per-session forwarders, drain queued session/browser
    // events, and drop `event_rx` right after draining so any full-channel
    // forwarder exits promptly.
    connection_stop.cancel();
    while let Ok(msg) = event_rx.try_recv() {
        if client_sessions.contains_key(&msg.session_id) {
            let _ = track_session_event(
                &msg,
                &mut visible_targets,
                &mut created_targets,
                &mut created_ancestors,
                &mut client_sessions,
                &mut runtime_enabled,
            );
        }
    }
    drop(event_rx);
    while let Some(Some(event)) = browser_events.next().now_or_never() {
        track_browser_event_for_cleanup(
            &event.method,
            &event.raw_params(),
            &ctx_id,
            &mut visible_targets,
            &mut created_targets,
            &mut created_ancestors,
            &mut destroyed_targets,
            &mut client_sessions,
            &mut runtime_enabled,
        );
    }

    // (a.2) Fence this loan so unclaimed targets become `Reject` and any
    // in-flight `handle_popup_attach` adoptions cancel.
    lent_targets_guard.begin_teardown();

    // (a.3) Reap any cancelled in-flight `Target.createTarget` RPC so its
    // `targetId` enters `LentLoan.created_targets` (and `Reject`).
    if let Some(pending) = pending_create.take() {
        pending
            .reap_for_teardown(&page.clock, TARGET_CLOSE_WAIT_TIMEOUT)
            .await;
    }

    // (a.4) Reap any cancelled in-flight `Target.attachToTarget` RPC so its
    // `sessionId` is detached in cleanup.
    if let Some(pending) = pending_attach.take()
        && let Some((sid, tid)) = pending
            .reap_for_teardown(&page.clock, TARGET_CLOSE_WAIT_TIMEOUT)
            .await
    {
        client_sessions.insert(sid, tid);
    }

    // (a.5) Wait until every in-flight `handle_popup_attach` adoption for this
    // loan exits before closing created targets and evicting session pages.
    lent_targets_guard
        .wait_for_in_flight_adoptions(
            &page.clock,
            TARGET_CLOSE_WAIT_TIMEOUT,
            driver.browser_closing(),
        )
        .await;

    // (a.6) Merge monotonically recorded created `targetId`s into lineage and
    // cleanup sets (respecting explicitly destroyed targets so the
    // `live_infos == None` fallback stays clean).
    let guard_created = lent_targets_guard.created_target_ids();
    for tid in &guard_created {
        if tid != &lent_target_id {
            created_ancestors.insert(tid.clone());
            if !destroyed_targets.contains(tid) {
                created_targets.insert(tid.clone());
            }
        }
    }

    // (a.7) Disable `Runtime`, detach client CDP sessions, and close all live
    // created targets + transitive descendants until Chromium confirms gone.
    let mut closed_targets = cleanup_lent_connection(
        page,
        page_id,
        endpoint_id,
        CleanupState {
            ctx_id: &ctx_id,
            lent_target_id: &lent_target_id,
            runtime_enabled: &runtime_enabled,
            client_sessions: &client_sessions,
            created_targets: &created_targets,
            created_ancestors: &created_ancestors,
        },
    )
    .await;
    for tid in guard_created {
        if tid != lent_target_id {
            closed_targets.insert(tid);
        }
    }

    // (a.8) Evict closed library-created pages from `session.pages()`
    // synchronously without waiting for `ending::QUIT_WINDOW`.
    if !closed_targets.is_empty() {
        (on_created_targets_closed)(closed_targets).await;
    }

    // (a.9) Drop `lent_targets_guard` strictly after `wait_for_targets_closed`
    // so no late `Target.attachedToTarget` can `LetGo` a dying loan tab.
    drop(lent_targets_guard);
    ConnectionEnded {
        reason: end_reason,
        pending_close_reply,
        pending_attach_ended_error,
        pending_close_frame,
        ws_tx: kept_sink,
        _ws_rx: kept_stream,
        teardown_guard: Some(teardown_guard),
    }
}

struct CleanupState<'a> {
    ctx_id: &'a str,
    lent_target_id: &'a str,
    runtime_enabled: &'a BTreeSet<String>,
    client_sessions: &'a BTreeMap<String, String>,
    created_targets: &'a BTreeSet<String>,
    created_ancestors: &'a BTreeSet<String>,
}

/// Disables `Runtime`, detaches client CDP sessions, and closes only still-live
/// targets created as part of this loan (including transitive `openerId`
/// descendants) using unleased raw CDP commands so teardown still reaches the
/// browser after an attempt's lease ends (ADR 0089; #913).
async fn cleanup_lent_connection(
    page: &OpenPage,
    page_id: &PageId,
    endpoint_id: &str,
    state: CleanupState<'_>,
) -> BTreeSet<String> {
    let cleanup_call = Call::Action {
        operation: "cdp_endpoint.close",
    };
    let live_targets = page
        .driver
        .send_raw_cdp_unleased(
            RawCdpTarget::Browser,
            "Target.getTargets".to_owned(),
            json!({}),
            &cleanup_call,
        )
        .await
        .ok();
    let live_infos = live_targets
        .as_ref()
        .and_then(|answer| answer.get("targetInfos"))
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let live_ids: Option<BTreeSet<&str>> = live_infos.map(|infos| {
        infos
            .iter()
            .filter_map(|info| info.get("targetId").and_then(Value::as_str))
            .collect()
    });

    disable_runtime_sessions(
        page,
        page_id,
        endpoint_id,
        &state,
        live_ids.as_ref(),
        &cleanup_call,
    )
    .await;

    for (sid, tid) in state.client_sessions {
        if live_ids
            .as_ref()
            .is_some_and(|live| !live.contains(tid.as_str()))
        {
            continue;
        }
        let res = page
            .driver
            .send_raw_cdp_unleased(
                RawCdpTarget::Browser,
                "Target.detachFromTarget".to_owned(),
                json!({ "sessionId": sid }),
                &cleanup_call,
            )
            .await;
        if let Err(error) = res
            && target_is_still_live(page, tid, &cleanup_call).await
        {
            record_cleanup_failed(
                page,
                page_id,
                endpoint_id,
                CleanupFailure {
                    method: "Target.detachFromTarget",
                    target_id: None,
                    cdp_session_id: Some(sid),
                    error: &error.to_string(),
                },
            )
            .await;
        }
    }

    close_created_targets(
        page,
        page_id,
        endpoint_id,
        state.ctx_id,
        state.lent_target_id,
        state.created_targets,
        state.created_ancestors,
        live_infos,
        &cleanup_call,
    )
    .await
}

async fn disable_runtime_sessions(
    page: &OpenPage,
    page_id: &PageId,
    endpoint_id: &str,
    state: &CleanupState<'_>,
    live_ids: Option<&BTreeSet<&str>>,
    cleanup_call: &Call,
) {
    for sid in state.runtime_enabled {
        let target_id = state.client_sessions.get(sid).map(String::as_str);
        if target_id.is_some_and(|tid| live_ids.is_some_and(|live| !live.contains(tid))) {
            continue;
        }
        let res = page
            .driver
            .send_raw_cdp_unleased(
                RawCdpTarget::Session(sid),
                "Runtime.disable".to_owned(),
                json!({}),
                cleanup_call,
            )
            .await;
        if let Err(error) = res {
            let still_live = match target_id {
                Some(tid) => target_is_still_live(page, tid, cleanup_call).await,
                None => true,
            };
            if still_live {
                record_cleanup_failed(
                    page,
                    page_id,
                    endpoint_id,
                    CleanupFailure {
                        method: "Runtime.disable",
                        target_id: None,
                        cdp_session_id: Some(sid),
                        error: &error.to_string(),
                    },
                )
                .await;
            }
        }
    }
}

/// Returns `true` when `target_id` is still reported by `Target.getTargets`
/// (or when `Target.getTargets` itself fails, failing closed so real teardown
/// errors are never masked). Returns `false` only when `Target.getTargets`
/// positively confirms `target_id` is already gone.
async fn target_is_still_live(page: &OpenPage, target_id: &str, cleanup_call: &Call) -> bool {
    let Ok(answer) = page
        .driver
        .send_raw_cdp_unleased(
            RawCdpTarget::Browser,
            "Target.getTargets".to_owned(),
            json!({}),
            cleanup_call,
        )
        .await
    else {
        return true;
    };
    let Some(infos) = answer.get("targetInfos").and_then(Value::as_array) else {
        return true;
    };
    infos
        .iter()
        .any(|info| info.get("targetId").and_then(Value::as_str) == Some(target_id))
}

/// Closes only still-live targets created by the library (and popups opened
/// from them); never closes the lent page itself, popups opened from it, or
/// another owner's tabs.
#[expect(
    clippy::too_many_arguments,
    reason = "reconciles live targets and records cleanup provenance per target"
)]
async fn close_created_targets(
    page: &OpenPage,
    page_id: &PageId,
    endpoint_id: &str,
    ctx_id: &str,
    lent_target_id: &str,
    created_targets: &BTreeSet<String>,
    created_ancestors: &BTreeSet<String>,
    live_infos: Option<&[Value]>,
    cleanup_call: &Call,
) -> BTreeSet<String> {
    let to_close = reconcile_targets_to_close(
        created_targets,
        created_ancestors,
        lent_target_id,
        ctx_id,
        live_infos,
    );
    let mut closed_ok = BTreeSet::new();
    for tid in &to_close {
        let error = match page
            .driver
            .send_raw_cdp_unleased(
                RawCdpTarget::Browser,
                "Target.closeTarget".to_owned(),
                json!({ "targetId": tid }),
                cleanup_call,
            )
            .await
        {
            Ok(result) if target_close_succeeded(&result) => {
                closed_ok.insert(tid.as_str());
                None
            }
            Ok(result) => Some(if result.get("success") == Some(&Value::Bool(false)) {
                "Target.closeTarget returned success=false".to_owned()
            } else {
                "Target.closeTarget returned an invalid success field".to_owned()
            }),
            Err(error) => Some(error.to_string()),
        };
        if let Some(error) = error
            && target_is_still_live(page, tid, cleanup_call).await
        {
            record_cleanup_failed(
                page,
                page_id,
                endpoint_id,
                CleanupFailure {
                    method: "Target.closeTarget",
                    target_id: Some(tid),
                    cdp_session_id: None,
                    error: &error,
                },
            )
            .await;
        }
    }
    if !closed_ok.is_empty() {
        wait_for_targets_closed(page, &closed_ok, cleanup_call).await;
    }
    to_close
}

/// Polls `Target.getTargets` until every target in `closed_ids` has left
/// `targetInfos` or [`TARGET_CLOSE_WAIT_TIMEOUT`] elapses on the page's
/// clock, re-issuing `Target.closeTarget` periodically for stubborn targets
/// and retrying transient `Target.getTargets` errors. Chromium's macOS Cocoa
/// `WebContents` destruction completes asynchronously after
/// `Target.closeTarget` returns `{"success": true}`.
async fn wait_for_targets_closed(
    page: &OpenPage,
    closed_ids: &BTreeSet<&str>,
    cleanup_call: &Call,
) {
    let remaining = wait_for_targets_closed_with(
        &page.clock,
        closed_ids,
        || async {
            page.driver
                .send_raw_cdp_unleased(
                    RawCdpTarget::Browser,
                    "Target.getTargets".to_owned(),
                    json!({}),
                    cleanup_call,
                )
                .await
                .map_err(|error| matches!(error.code(), "closed" | "page_crashed"))
        },
        |tid| {
            let target_id = tid.to_owned();
            async move {
                let _ = page
                    .driver
                    .send_raw_cdp_unleased(
                        RawCdpTarget::Browser,
                        "Target.closeTarget".to_owned(),
                        json!({ "targetId": target_id }),
                        cleanup_call,
                    )
                    .await;
            }
        },
    )
    .await;
    if !remaining.is_empty() {
        tracing::warn!(
            target_ids = ?remaining,
            "lent targets still open after closing them"
        );
    }
}

/// Core polling loop for [`wait_for_targets_closed`]: `get_targets` returns
/// `Err(true)` when the browser connection itself is closed (unrecoverable)
/// and `Err(false)` for transient errors that should be retried until
/// [`TARGET_CLOSE_WAIT_TIMEOUT`]. Returns any targets still open at exit.
async fn wait_for_targets_closed_with<G, GFut, C, CFut>(
    clock: &goodfetch_engine::clock::Clock,
    closed_ids: &BTreeSet<&str>,
    mut get_targets: G,
    mut close_target: C,
) -> Vec<String>
where
    G: FnMut() -> GFut,
    GFut: Future<Output = Result<Value, bool>>,
    C: FnMut(&str) -> CFut,
    CFut: Future<Output = ()>,
{
    let deadline = clock.now() + TARGET_CLOSE_WAIT_TIMEOUT;
    let mut remaining: BTreeSet<String> = closed_ids.iter().map(|&tid| tid.to_owned()).collect();
    let mut polls_since_reissue = 0_usize;
    loop {
        let answer = tokio::select! {
            answer = get_targets() => answer,
            () = clock.sleep_until(deadline) => break,
        };
        match answer {
            Ok(answer) => {
                if let Some(infos) = answer.get("targetInfos").and_then(Value::as_array) {
                    let live: BTreeSet<&str> = infos
                        .iter()
                        .filter_map(|info| info.get("targetId").and_then(Value::as_str))
                        .collect();
                    remaining.retain(|tid| live.contains(tid.as_str()));
                    if remaining.is_empty() {
                        return Vec::new();
                    }
                    polls_since_reissue += 1;
                    if polls_since_reissue >= TARGET_CLOSE_REISSUE_POLLS {
                        polls_since_reissue = 0;
                        let stubborn: Vec<String> = remaining.iter().cloned().collect();
                        for tid in &stubborn {
                            let timed_out = tokio::select! {
                                () = close_target(tid) => false,
                                () = clock.sleep_until(deadline) => true,
                            };
                            if timed_out {
                                return remaining.into_iter().collect();
                            }
                        }
                    }
                }
            }
            Err(true) => break,
            Err(false) => {}
        }
        tokio::select! {
            () = clock.sleep(TARGET_CLOSE_POLL_INTERVAL) => {}
            () = clock.sleep_until(deadline) => break,
        }
    }
    remaining.into_iter().collect()
}

fn target_is_closable_page(info: &Value) -> bool {
    info.get("type")
        .and_then(Value::as_str)
        .is_none_or(|kind| kind == "page")
}

fn target_close_succeeded(result: &Value) -> bool {
    matches!(result.get("success"), None | Some(Value::Bool(true)))
}

fn same_target_context(info: &Value, ctx_id: &str) -> bool {
    ctx_id.is_empty()
        || info
            .get("browserContextId")
            .and_then(Value::as_str)
            .is_some_and(|c| c == ctx_id)
}

fn non_blank_create_target_url(params: &Value) -> Option<String> {
    let url = params.get("url").and_then(Value::as_str)?;
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank") {
        None
    } else {
        Some(url.to_owned())
    }
}

/// Records a target discovered from a browser-level `Target.targetCreated`,
/// `Target.attachedToTarget`, or `Target.getTargets` info entry when its
/// `openerId` is already visible in this loan or belongs to a (possibly
/// already closed) library-created ancestor. Returns `Some(target_id)` when
/// the target newly entered `visible_targets`.
///
/// Popups opened from the original lent page become visible to the library and
/// stay Pages of the Session after teardown; popups (and nested popups) opened
/// from library-created tabs also enter `created_targets` and
/// `created_ancestors` so teardown closes them even if the parent launcher
/// closed early (ADR 0089).
fn track_discovered_target(
    info: &Value,
    ctx_id: &str,
    visible_targets: &mut BTreeSet<String>,
    created_targets: &mut BTreeSet<String>,
    created_ancestors: &mut BTreeSet<String>,
) -> Option<String> {
    let tid = info.get("targetId").and_then(Value::as_str)?;
    if !same_target_context(info, ctx_id) {
        return None;
    }
    let opener = info.get("openerId").and_then(Value::as_str)?;
    let opener_created = created_targets.contains(opener) || created_ancestors.contains(opener);
    if !visible_targets.contains(opener) && !opener_created {
        return None;
    }
    if opener_created && target_is_closable_page(info) {
        created_targets.insert(tid.to_owned());
        created_ancestors.insert(tid.to_owned());
    }
    visible_targets
        .insert(tid.to_owned())
        .then(|| tid.to_owned())
}

/// Transitively folds `infos` (from `Target.getTargets`) into `visible_targets`,
/// `created_targets`, and `created_ancestors` so popup chains whose attach
/// events arrived out of order, late, or after their launcher closed are
/// tracked. Returns the `targetInfo` entries that newly entered
/// `visible_targets`, in discovery order.
fn reconcile_target_descendants(
    infos: &[Value],
    ctx_id: &str,
    visible_targets: &mut BTreeSet<String>,
    created_targets: &mut BTreeSet<String>,
    created_ancestors: &mut BTreeSet<String>,
) -> Vec<Value> {
    let mut newly_visible = Vec::new();
    loop {
        let mut changed = false;
        for info in infos {
            let prev_created = created_targets.len();
            let prev_ancestors = created_ancestors.len();
            if track_discovered_target(
                info,
                ctx_id,
                visible_targets,
                created_targets,
                created_ancestors,
            )
            .is_some()
            {
                newly_visible.push(info.clone());
                changed = true;
            } else if created_targets.len() != prev_created
                || created_ancestors.len() != prev_ancestors
            {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    newly_visible
}

/// Computes the exact set of still-live library-created targets (and their
/// transitive `openerId` descendants, including descendants of closed
/// `created_ancestors`) to close during teardown:
/// - When `live_infos` is `Some` (from `Target.getTargets`), adds any late
///   still-live descendants opened from `created_targets` or
///   `created_ancestors` in `ctx_id`, then prunes targets that are already
///   gone (e.g. `window.close()` or externally closed) so teardown does not
///   emit spurious `lent_cleanup_failed` records.
/// - When `live_infos` is `None` (`Target.getTargets` failed), falls back to
///   `created_targets` minus `lent_target_id` (excluding already-closed tabs).
fn reconcile_targets_to_close(
    created_targets: &BTreeSet<String>,
    created_ancestors: &BTreeSet<String>,
    lent_target_id: &str,
    ctx_id: &str,
    live_infos: Option<&[Value]>,
) -> BTreeSet<String> {
    let mut targets = created_targets.clone();
    targets.remove(lent_target_id);
    if let Some(infos) = live_infos {
        let mut ancestors = created_ancestors.clone();
        ancestors.extend(targets.iter().cloned());
        ancestors.remove(lent_target_id);
        let mut visible = ancestors.clone();
        let _ =
            reconcile_target_descendants(infos, ctx_id, &mut visible, &mut targets, &mut ancestors);
        let live_ids: BTreeSet<&str> = infos
            .iter()
            .filter_map(|info| info.get("targetId").and_then(Value::as_str))
            .collect();
        targets.retain(|tid| tid != lent_target_id && live_ids.contains(tid.as_str()));
    }
    targets
}

fn target_has_client_session(client_sessions: &BTreeMap<String, String>, target_id: &str) -> bool {
    client_sessions.values().any(|tid| tid == target_id)
}

fn track_session_event(
    msg: &SessionEventMsg,
    visible_targets: &mut BTreeSet<String>,
    created_targets: &mut BTreeSet<String>,
    created_ancestors: &mut BTreeSet<String>,
    client_sessions: &mut BTreeMap<String, String>,
    runtime_enabled: &mut BTreeSet<String>,
) -> Option<String> {
    if msg.method == "Target.attachedToTarget"
        && let Some(child_sid) = msg.params.get("sessionId").and_then(Value::as_str)
        && let Some(info) = msg.params.get("targetInfo")
        && let Some(child_tid) = info.get("targetId").and_then(Value::as_str)
    {
        let parent_is_created = client_sessions
            .get(&msg.session_id)
            .is_some_and(|parent_tid| {
                created_targets.contains(parent_tid) || created_ancestors.contains(parent_tid)
            });
        visible_targets.insert(child_tid.to_owned());
        if parent_is_created && target_is_closable_page(info) {
            created_targets.insert(child_tid.to_owned());
            created_ancestors.insert(child_tid.to_owned());
        }
        if !client_sessions.contains_key(child_sid) {
            client_sessions.insert(child_sid.to_owned(), child_tid.to_owned());
            return Some(child_sid.to_owned());
        }
    } else if msg.method == "Target.detachedFromTarget"
        && let Some(child_sid) = msg.params.get("sessionId").and_then(Value::as_str)
    {
        client_sessions.remove(child_sid);
        runtime_enabled.remove(child_sid);
    }
    None
}

fn drop_target_sessions(
    target_id: &str,
    client_sessions: &mut BTreeMap<String, String>,
    runtime_enabled: &mut BTreeSet<String>,
) {
    client_sessions.retain(|sid, tid| {
        if tid == target_id {
            runtime_enabled.remove(sid);
            false
        } else {
            true
        }
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "updates target visibility, created lineage, and active session cleanup state"
)]
fn track_browser_event_for_cleanup(
    method: &str,
    params: &Value,
    ctx_id: &str,
    visible_targets: &mut BTreeSet<String>,
    created_targets: &mut BTreeSet<String>,
    created_ancestors: &mut BTreeSet<String>,
    destroyed_targets: &mut BTreeSet<String>,
    client_sessions: &mut BTreeMap<String, String>,
    runtime_enabled: &mut BTreeSet<String>,
) {
    match method {
        "Target.targetCreated" | "Target.attachedToTarget" => {
            if let Some(info) = params.get("targetInfo") {
                let _ = track_discovered_target(
                    info,
                    ctx_id,
                    visible_targets,
                    created_targets,
                    created_ancestors,
                );
            }
        }
        "Target.targetDestroyed" => {
            if let Some(tid) = params.get("targetId").and_then(Value::as_str) {
                destroyed_targets.insert(tid.to_owned());
                if visible_targets.remove(tid) {
                    created_targets.remove(tid);
                    drop_target_sessions(tid, client_sessions, runtime_enabled);
                }
            }
        }
        "Target.detachedFromTarget" => {
            if let Some(sid) = params.get("sessionId").and_then(Value::as_str)
                && client_sessions.remove(sid).is_some()
            {
                runtime_enabled.remove(sid);
            }
        }
        _ => {}
    }
}

struct TargetHandlerState<'a> {
    ctx_id: &'a str,
    lent_target_id: &'a str,
    lent_targets: &'a LentTargetsGuard,
    visible_targets: &'a mut BTreeSet<String>,
    created_targets: &'a mut BTreeSet<String>,
    created_ancestors: &'a mut BTreeSet<String>,
    destroyed_targets: &'a mut BTreeSet<String>,
    announced_targets: &'a mut BTreeSet<String>,
    visible_windows: &'a mut BTreeSet<i64>,
    client_sessions: &'a mut BTreeMap<String, String>,
    runtime_enabled: &'a mut BTreeSet<String>,
    pending_create: &'a mut Option<PendingLentCreate>,
    pending_attach: &'a mut Option<PendingLentAttach>,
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
    session_id: Option<&str>,
    method: &str,
    params: Value,
    state: &mut TargetHandlerState<'_>,
) -> Result<CommandReply, ()>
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
            Ok(CommandReply::Result(
                json!({ "browserContextIds": contexts }),
            ))
        }
        "Target.getTargets" => {
            match driver
                .send_raw_cdp(RawCdpTarget::Browser, method.to_owned(), params, &call)
                .await
            {
                Ok(mut answer) => {
                    let newly_visible = if let Some(infos) =
                        answer.get_mut("targetInfos").and_then(Value::as_array_mut)
                    {
                        let added = reconcile_target_descendants(
                            infos,
                            state.ctx_id,
                            state.visible_targets,
                            state.created_targets,
                            state.created_ancestors,
                        );
                        infos.retain(|info| {
                            info.get("targetId")
                                .and_then(Value::as_str)
                                .is_some_and(|tid| state.visible_targets.contains(tid))
                        });
                        added
                    } else {
                        Vec::new()
                    };
                    notify_reconciled_targets(driver, page, &newly_visible, state, ws_tx).await?;
                    Ok(CommandReply::Result(answer))
                }
                Err(error) => Ok(CommandReply::Error(error.to_string())),
            }
        }
        "Target.getTargetInfo" => {
            let requested = match params.get("targetId") {
                Some(raw) => {
                    if let Some(tid) = raw.as_str() {
                        Some(tid)
                    } else {
                        record_refused(page, page_id, method, "targetId must be a string").await;
                        return Ok(CommandReply::refused("targetId must be a string"));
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
                    return Ok(CommandReply::refused(
                        "target is outside the Lent page's scope",
                    ));
                }
            } else if session_id.is_none() {
                // Playwright's `connectOverCDP` sends browser-level
                // `Target.getTargetInfo` with no `targetId` immediately after
                // `Target.setAutoAttach` as a synchronization barrier. Answer
                // with a scoped synthetic browser `targetInfo` so no real
                // browser target ID or other Session leaks (ADR 0089).
                return Ok(CommandReply::Result(json!({
                    "targetInfo": {
                        "targetId": "",
                        "type": "browser",
                        "title": "",
                        "url": "",
                        "attached": true,
                        "canAccessOpener": false,
                    }
                })));
            }
            Ok(call_raw_cdp(driver, session_id, method, params).await)
        }
        "Target.createTarget" => {
            let mut create_params = params;
            let requested_url = (!driver.is_local_cdp())
                .then(|| non_blank_create_target_url(&create_params))
                .flatten();
            if let Some(obj) = create_params.as_object_mut() {
                if !state.ctx_id.is_empty() {
                    obj.insert(
                        "browserContextId".to_owned(),
                        Value::String(state.ctx_id.to_owned()),
                    );
                }
                if requested_url.is_some() {
                    obj.insert("url".to_owned(), Value::String("about:blank".to_owned()));
                }
            }
            let pending = match driver
                .start_lent_target_create(state.lent_targets, create_params, &call)
                .await
            {
                Ok(pending) => pending,
                Err(error) => return Ok(CommandReply::Error(error.to_string())),
            };
            *state.pending_create = Some(pending);
            let rpc = state
                .pending_create
                .as_mut()
                .expect("invariant: pending_create stored immediately before wait_rpc")
                .wait_rpc()
                .await;
            let pending = state
                .pending_create
                .take()
                .expect("invariant: pending_create remains stored until wait_rpc resolves");
            let started = match pending.complete(rpc).await {
                Ok(started) => started,
                Err(error) => return Ok(CommandReply::Error(error.to_string())),
            };
            match driver
                .finish_lent_target_create(started, requested_url.as_deref(), &call)
                .await
            {
                Ok(answer) => {
                    if let Some(tid) = answer.get("targetId").and_then(Value::as_str) {
                        state.visible_targets.insert(tid.to_owned());
                        state.created_targets.insert(tid.to_owned());
                        state.created_ancestors.insert(tid.to_owned());
                        if *state.auto_attach_browser {
                            attach_visible_target(
                                driver,
                                page,
                                tid,
                                state.pending_attach,
                                state.client_sessions,
                                state.event_tx,
                                state.connection_stop,
                                ws_tx,
                            )
                            .await?;
                        }
                    }
                    Ok(CommandReply::Result(answer))
                }
                Err(error) => Ok(CommandReply::Error(error.to_string())),
            }
        }
        "Target.attachToTarget" => {
            let Some(tid) = params.get("targetId").and_then(Value::as_str) else {
                return Ok(CommandReply::refused("targetId required"));
            };
            if !state.visible_targets.contains(tid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "cannot attach to target outside Lent page",
                )
                .await;
                return Ok(CommandReply::refused(
                    "cannot attach to target outside Lent page",
                ));
            }
            match attach_lent_target_tracked(driver, tid, &call, state.pending_attach).await {
                Ok(sid) => {
                    state.client_sessions.insert(sid.clone(), tid.to_owned());
                    spawn_session_forwarder(
                        driver,
                        page,
                        sid.clone(),
                        state.event_tx.clone(),
                        state.connection_stop.clone(),
                    );
                    emit_attached_to_target(driver, tid, &sid, &call, ws_tx).await?;
                    Ok(CommandReply::Result(json!({ "sessionId": sid })))
                }
                Err(error) => Ok(CommandReply::Error(error.to_string())),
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
                return Ok(CommandReply::refused(
                    "Target.detachFromTarget by targetId is refused; pass a lent sessionId",
                ));
            }
            let Some(sid) = params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                record_refused(page, page_id, method, "sessionId required").await;
                return Ok(CommandReply::refused(
                    "sessionId required for Target.detachFromTarget",
                ));
            };
            if !state.client_sessions.contains_key(&sid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "cannot detach session outside Lent page",
                )
                .await;
                return Ok(CommandReply::refused(
                    "cannot detach session outside Lent page",
                ));
            }
            let target = session_id.map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
            match driver
                .send_raw_cdp(target, method.to_owned(), params, &call)
                .await
            {
                Ok(result) => {
                    let detached_lent = state
                        .client_sessions
                        .remove(&sid)
                        .is_some_and(|tid| tid == state.lent_target_id);
                    state.runtime_enabled.remove(&sid);
                    if detached_lent {
                        let _guard = page.lend_teardown.begin();
                        (state.on_target_detached)().await;
                    }
                    Ok(CommandReply::Result(result))
                }
                Err(error) => Ok(CommandReply::Error(error.to_string())),
            }
        }
        "Target.closeTarget" | "Target.activateTarget" => {
            let Some(tid) = params
                .get("targetId")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return Ok(CommandReply::refused("targetId required"));
            };
            if !state.visible_targets.contains(&tid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "target is outside the Lent page's scope",
                )
                .await;
                return Ok(CommandReply::refused(
                    "target is outside the Lent page's scope",
                ));
            }
            let closing_target = method == "Target.closeTarget";
            let closing_lent = closing_target && tid == state.lent_target_id;
            let target = session_id.map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
            match driver
                .send_raw_cdp(target, method.to_owned(), params, &call)
                .await
            {
                Ok(result) => {
                    if closing_target && target_close_succeeded(&result) {
                        state.visible_targets.remove(&tid);
                        state.created_targets.remove(&tid);
                        state.destroyed_targets.insert(tid.clone());
                        state.announced_targets.remove(&tid);
                        drop_target_sessions(&tid, state.client_sessions, state.runtime_enabled);
                        if closing_lent {
                            (state.on_lent_target_closed)().await;
                        }
                    }
                    Ok(CommandReply::Result(result))
                }
                Err(error) => Ok(CommandReply::Error(error.to_string())),
            }
        }
        "Target.setDiscoverTargets" => {
            let discover = params
                .get("discover")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let turning_on = discover && !*state.discover_targets;
            *state.discover_targets = discover;
            if !discover {
                state.announced_targets.clear();
            } else if let Ok(answer) = driver
                .send_raw_cdp(
                    RawCdpTarget::Browser,
                    "Target.getTargets".to_owned(),
                    json!({}),
                    &call,
                )
                .await
                && let Some(infos) = answer.get("targetInfos").and_then(Value::as_array)
            {
                if turning_on {
                    state.announced_targets.clear();
                }
                let newly_visible = reconcile_target_descendants(
                    infos,
                    state.ctx_id,
                    state.visible_targets,
                    state.created_targets,
                    state.created_ancestors,
                );
                for info in infos {
                    if let Some(tid) = info.get("targetId").and_then(Value::as_str)
                        && state.visible_targets.contains(tid)
                        && state.announced_targets.insert(tid.to_owned())
                    {
                        let evt = json!({
                            "method": "Target.targetCreated",
                            "params": { "targetInfo": info },
                        });
                        send_ws_json(ws_tx, &evt).await?;
                    }
                }
                notify_reconciled_targets(driver, page, &newly_visible, state, ws_tx).await?;
            }
            Ok(CommandReply::Result(json!({})))
        }
        "Target.setAutoAttach" => {
            if session_id.is_some() {
                // On an already-verified visible target's session, forward so
                // its OOPIFs and dedicated workers auto-attach.
                return Ok(call_raw_cdp(driver, session_id, method, params).await);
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
                        state.pending_attach,
                        state.client_sessions,
                        state.event_tx,
                        state.connection_stop,
                        ws_tx,
                    )
                    .await?;
                }
            }
            Ok(CommandReply::Result(json!({})))
        }
        "Browser.getWindowForTarget" => {
            let requested = match params.get("targetId") {
                Some(raw) => {
                    if let Some(tid) = raw.as_str() {
                        Some(tid.to_owned())
                    } else {
                        record_refused(page, page_id, method, "targetId must be a string").await;
                        return Ok(CommandReply::refused("targetId must be a string"));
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
                return Ok(CommandReply::refused(
                    "Browser.getWindowForTarget requires a visible targetId",
                ));
            };
            if !state.visible_targets.contains(&tid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "target is outside the Lent page's scope",
                )
                .await;
                return Ok(CommandReply::refused(
                    "target is outside the Lent page's scope",
                ));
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
                    Ok(CommandReply::Result(result))
                }
                Err(error) => Ok(CommandReply::Error(error.to_string())),
            }
        }
        "Browser.getWindowBounds" | "Browser.setWindowBounds" => {
            let Some(wid) = params.get("windowId").and_then(Value::as_i64) else {
                record_refused(page, page_id, method, "windowId required").await;
                return Ok(CommandReply::refused("windowId required"));
            };
            if !state.visible_windows.contains(&wid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "windowId is outside the Lent page's scope",
                )
                .await;
                return Ok(CommandReply::refused(
                    "windowId is outside the Lent page's scope",
                ));
            }
            Ok(call_raw_cdp(driver, session_id, method, params).await)
        }
        _ => {
            record_refused(page, page_id, method, "target command refused").await;
            Ok(CommandReply::refused("target command refused"))
        }
    }
}

/// Executes `Target.attachToTarget` via the cancel-safe two-step API, storing
/// [`PendingLentAttach`] in `pending_attach` across the RPC `.await` so
/// teardown can reap and detach it if cancelled mid-RPC.
async fn attach_lent_target_tracked(
    driver: &PageDriver,
    target_id: &str,
    call: &Call,
    pending_attach: &mut Option<PendingLentAttach>,
) -> Result<String, CallError> {
    let pending = driver.start_attach_lent_target(target_id, call).await?;
    *pending_attach = Some(pending);
    let rpc = pending_attach
        .as_mut()
        .expect("invariant: pending_attach stored immediately before wait_rpc")
        .wait_rpc()
        .await;
    let pending = pending_attach
        .take()
        .expect("invariant: pending_attach remains stored until wait_rpc resolves");
    pending.complete(rpc).await
}

/// Attaches the library to a visible target and emits `Target.attachedToTarget`.
#[expect(
    clippy::too_many_arguments,
    reason = "attaches a visible target using tracked pending_attach and forwards notifications"
)]
async fn attach_visible_target<S>(
    driver: &PageDriver,
    page: &OpenPage,
    target_id: &str,
    pending_attach: &mut Option<PendingLentAttach>,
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
    let Ok(sid) = attach_lent_target_tracked(driver, target_id, &call, pending_attach).await else {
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
    emit_attached_to_target(driver, target_id, &sid, &call, ws_tx).await
}

/// Emits `Target.attachedToTarget` for a newly attached visible target session
/// (matching Chromium's CDP contract for both `Target.setAutoAttach` and
/// explicit `Target.attachToTarget`, required by Playwright and Browser Use).
async fn emit_attached_to_target<S>(
    driver: &PageDriver,
    target_id: &str,
    session_id: &str,
    call: &Call,
    ws_tx: &mut S,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let target_info = driver
        .send_raw_cdp(
            RawCdpTarget::Browser,
            "Target.getTargetInfo".to_owned(),
            json!({ "targetId": target_id }),
            call,
        )
        .await
        .ok()
        .and_then(|v| v.get("targetInfo").cloned())
        .unwrap_or_else(|| json!({ "targetId": target_id, "type": "page", "attached": true }));

    let evt = json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": session_id,
            "targetInfo": target_info,
            "waitingForDebugger": false,
        },
    });
    send_ws_json(ws_tx, &evt).await
}

/// Announces and auto-attaches targets that newly entered `visible_targets` via
/// `Target.getTargets` / `Target.setDiscoverTargets` reconciliation when
/// `discover_targets` or `auto_attach_browser` is enabled.
async fn notify_reconciled_targets<S>(
    driver: &PageDriver,
    page: &OpenPage,
    newly_visible: &[Value],
    state: &mut TargetHandlerState<'_>,
    ws_tx: &mut S,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    for info in newly_visible {
        let Some(tid) = info.get("targetId").and_then(Value::as_str) else {
            continue;
        };
        if *state.discover_targets && state.announced_targets.insert(tid.to_owned()) {
            let evt = json!({
                "method": "Target.targetCreated",
                "params": { "targetInfo": info },
            });
            send_ws_json(ws_tx, &evt).await?;
        }
        if *state.auto_attach_browser && !target_has_client_session(state.client_sessions, tid) {
            attach_visible_target(
                driver,
                page,
                tid,
                state.pending_attach,
                state.client_sessions,
                state.event_tx,
                state.connection_stop,
                ws_tx,
            )
            .await?;
        }
    }
    Ok(())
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
    created_ancestors: &mut BTreeSet<String>,
    destroyed_targets: &mut BTreeSet<String>,
    announced_targets: &mut BTreeSet<String>,
    client_sessions: &mut BTreeMap<String, String>,
    runtime_enabled: &mut BTreeSet<String>,
    pending_attach: &mut Option<PendingLentAttach>,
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
        "Target.targetCreated" | "Target.attachedToTarget" => {
            let Some(info) = params.get("targetInfo") else {
                return Ok(());
            };
            let Some(tid) = info.get("targetId").and_then(Value::as_str) else {
                return Ok(());
            };
            if track_discovered_target(
                info,
                ctx_id,
                visible_targets,
                created_targets,
                created_ancestors,
            )
            .is_some()
            {
                if discover_targets && announced_targets.insert(tid.to_owned()) {
                    // Browser-level `Target.attachedToTarget` carries the
                    // engine's own internal `sessionId`, so synthesize
                    // `Target.targetCreated` for the library rather than
                    // leaking the engine session.
                    let evt = json!({
                        "method": "Target.targetCreated",
                        "params": { "targetInfo": info },
                    });
                    send_ws_json(ws_tx, &evt).await?;
                }
                if auto_attach_browser && !target_has_client_session(client_sessions, tid) {
                    attach_visible_target(
                        driver,
                        page,
                        tid,
                        pending_attach,
                        client_sessions,
                        event_tx,
                        connection_stop,
                        ws_tx,
                    )
                    .await?;
                }
            } else if visible_targets.contains(tid)
                && discover_targets
                && announced_targets.insert(tid.to_owned())
            {
                let evt = json!({
                    "method": "Target.targetCreated",
                    "params": { "targetInfo": info },
                });
                send_ws_json(ws_tx, &evt).await?;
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
            destroyed_targets.insert(tid.to_owned());
            if visible_targets.remove(tid) {
                created_targets.remove(tid);
                announced_targets.remove(tid);
                drop_target_sessions(tid, client_sessions, runtime_enabled);
                if discover_targets {
                    send_ws_json(ws_tx, &json!({ "method": method, "params": params })).await?;
                }
            }
        }
        "Target.detachedFromTarget" => {
            if let Some(sid) = params.get("sessionId").and_then(Value::as_str)
                && client_sessions.remove(sid).is_some()
            {
                runtime_enabled.remove(sid);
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
    owner.spawn_task(async move {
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
            let msg = SessionEventMsg {
                session_id: session_id.clone(),
                method: event.method.clone(),
                params: event.raw_params(),
            };
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                sent = event_tx.send(msg) => {
                    if sent.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn classify_cut_for_interrupt(reason: AttachCutReason) -> CommandInterrupt {
    match reason {
        AttachCutReason::LeaseLost => CommandInterrupt::Lease(AttachEndReason::LeaseLost),
        AttachCutReason::LeaseReleased => CommandInterrupt::Lease(AttachEndReason::LeaseReleased),
        AttachCutReason::Unconfirmed => CommandInterrupt::Lease(AttachEndReason::Unconfirmed),
        AttachCutReason::Closed => CommandInterrupt::Deferred {
            cut: AttachCutReason::Closed,
            close: AttachEndReason::Closed,
        },
        AttachCutReason::PageClosed => CommandInterrupt::Deferred {
            cut: AttachCutReason::PageClosed,
            close: AttachEndReason::PageClosed,
        },
        AttachCutReason::RunEnded => CommandInterrupt::Deferred {
            cut: AttachCutReason::RunEnded,
            close: AttachEndReason::RunEnded,
        },
        AttachCutReason::BrowserClose | AttachCutReason::ClientDisconnected => {
            CommandInterrupt::ClientDisconnected
        }
    }
}

async fn finish_idle_cut<S>(
    ws_tx: &mut S,
    clock: &Clock,
    pending_close_frame: &mut Option<AttachEndReason>,
    ws_aborted: &mut bool,
    reason: AttachCutReason,
) -> AttachCutReason
where
    S: futures_util::Sink<Message> + Unpin,
{
    match classify_cut_for_interrupt(reason) {
        CommandInterrupt::Lease(attach_reason) => {
            *ws_aborted = send_ws_close_bounded(ws_tx, &attach_reason, clock)
                .await
                .is_err();
            reason
        }
        CommandInterrupt::Deferred { cut, close } => {
            *pending_close_frame = Some(close);
            cut
        }
        CommandInterrupt::ClientDisconnected => reason,
    }
}

async fn finish_command_interrupt<S>(
    ws_tx: &mut S,
    clock: &Clock,
    id: &Value,
    session_id: Option<&str>,
    work_item_id: Option<&str>,
    interrupt: CommandInterrupt,
) -> CutOutcome
where
    S: futures_util::Sink<Message> + Unpin,
{
    match interrupt {
        CommandInterrupt::Lease(reason) => {
            cut_ws_on_lease_end_bounded(ws_tx, clock, id, session_id, reason, work_item_id).await
        }
        CommandInterrupt::Deferred { cut, close } => CutOutcome {
            reason: cut,
            pending_error: Some(Box::new(PendingAttachEndedError {
                id: id.clone(),
                session_id: session_id.map(str::to_owned),
                reason: close.clone(),
                work_item_id: work_item_id.map(str::to_owned),
            })),
            pending_close_frame: Some(close),
            ws_aborted: false,
        },
        CommandInterrupt::ClientDisconnected => CutOutcome {
            reason: AttachCutReason::ClientDisconnected,
            pending_error: None,
            pending_close_frame: None,
            ws_aborted: false,
        },
    }
}

/// Resolves an interrupt observed either after a reply for `id` was already
/// committed via `Sink::start_send` (`feed`) or during a non-reply write
/// (`event_rx`, `handle_browser_event`, `Pong`). Never emits an `attach_ended`
/// error so a committed reply for `id` can never be duplicated.
async fn finish_non_reply_interrupt<S>(
    ws_tx: &mut S,
    clock: &Clock,
    interrupt: CommandInterrupt,
) -> CutOutcome
where
    S: futures_util::Sink<Message> + Unpin,
{
    match interrupt {
        CommandInterrupt::Lease(reason) => {
            let ws_aborted = send_ws_close_bounded(ws_tx, &reason, clock).await.is_err();
            CutOutcome {
                reason: AttachCutReason::from(reason),
                pending_error: None,
                pending_close_frame: None,
                ws_aborted,
            }
        }
        CommandInterrupt::Deferred { cut, close } => CutOutcome {
            reason: cut,
            pending_error: None,
            pending_close_frame: Some(close),
            ws_aborted: false,
        },
        CommandInterrupt::ClientDisconnected => CutOutcome {
            reason: AttachCutReason::ClientDisconnected,
            pending_error: None,
            pending_close_frame: None,
            ws_aborted: false,
        },
    }
}

async fn cut_ws_on_lease_end_bounded<S>(
    ws_tx: &mut S,
    clock: &Clock,
    id: &Value,
    session_id: Option<&str>,
    reason: AttachEndReason,
    work_item_id: Option<&str>,
) -> CutOutcome
where
    S: futures_util::Sink<Message> + Unpin,
{
    let ws_aborted = tokio::select! {
        biased;
        () = clock.sleep(WS_TEARDOWN_WRITE_TIMEOUT) => {
            tracing::debug!(
                reason = reason.as_str(),
                "timed out writing lease-end attach_ended/CloseFrame to stalled lending WebSocket"
            );
            true
        }
        res = async {
            send_attach_ended_error(ws_tx, id, session_id, &reason, work_item_id).await?;
            send_ws_close(ws_tx, &reason).await
        } => res.is_err(),
    };
    CutOutcome {
        reason: AttachCutReason::from(reason),
        pending_error: None,
        pending_close_frame: None,
        ws_aborted,
    }
}

async fn send_ws_close_bounded<S>(
    ws_tx: &mut S,
    reason: &AttachEndReason,
    clock: &Clock,
) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    tokio::select! {
        biased;
        () = clock.sleep(WS_TEARDOWN_WRITE_TIMEOUT) => {
            tracing::debug!(
                reason = reason.as_str(),
                "timed out writing CloseFrame to stalled lending WebSocket"
            );
            Err(())
        }
        res = send_ws_close(ws_tx, reason) => res,
    }
}

/// Drains any deferred teardown reply, `attach_ended` error, and `CloseFrame`
/// followed by `ws_tx.close()` (run under [`WS_TEARDOWN_WRITE_TIMEOUT`] in
/// step `(d)` so a permanently stalled TCP reader never hangs teardown).
async fn finish_ws_teardown<S>(
    ws_tx: &mut S,
    pending_close_reply: Option<(Value, Option<String>)>,
    pending_attach_ended_error: Option<Box<PendingAttachEndedError>>,
    pending_close_frame: Option<AttachEndReason>,
) where
    S: futures_util::Sink<Message> + Unpin,
{
    if let Some((id, session_id)) = pending_close_reply
        && send_ws_result(ws_tx, &id, session_id.as_deref(), json!({}))
            .await
            .is_err()
    {
        return;
    }
    if let Some(err) = pending_attach_ended_error
        && send_attach_ended_error(
            ws_tx,
            &err.id,
            err.session_id.as_deref(),
            &err.reason,
            err.work_item_id.as_deref(),
        )
        .await
        .is_err()
    {
        return;
    }
    if let Some(close_reason) = pending_close_frame
        && send_ws_close(ws_tx, &close_reason).await.is_err()
    {
        return;
    }
    let _ = ws_tx.close().await;
}

/// Writes one JSON-RPC command reply in two phases:
/// - **Sub-step 2a (Commit — `feed`)**: awaits `poll_ready` (flushing any prior
///   frame) and runs `start_send(reply_msg)` synchronously. If interrupted
///   before `feed` resolves, zero reply bytes for `id` entered `ws_tx`, so
///   `attach_ended` is emitted uniquely for `id`.
/// - **Sub-step 2b (Flush — `flush`)**: once `feed` returned `Ok(())`,
///   `reply_msg` is irrevocably buffered in `ws_tx`. Interrupting `flush` never
///   emits `attach_ended` for `id`, letting step `(d)` (or a bounded lease
///   close) drain the committed reply followed by `CloseFrame`.
async fn send_reply_with_cut_watch<S, IO, F>(
    ws_tx: &mut S,
    cut_watch: &mut CommandCutWatch<'_, IO, F>,
    id: &Value,
    session_id: Option<&str>,
    reply: CommandReply,
    watch_lifecycle: bool,
) -> Result<(), CutOutcome>
where
    S: futures_util::Sink<Message> + Unpin,
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Future<Output = CallError>,
{
    let text = serde_json::to_string(&reply.into_json(id, session_id)).map_err(|_| CutOutcome {
        reason: AttachCutReason::ClientDisconnected,
        pending_error: None,
        pending_close_frame: None,
        ws_aborted: true,
    })?;
    let reply_msg = Message::Text(Utf8Bytes::from(text));
    let clock = cut_watch.clock();

    let feed_outcome = tokio::select! {
        biased;
        interrupt = cut_watch.wait_for_interrupt(watch_lifecycle) => Err(Some(interrupt)),
        () = clock.sleep(WS_TEARDOWN_WRITE_TIMEOUT), if !watch_lifecycle => Err(None),
        res = ws_tx.feed(reply_msg) => Ok(res),
    };
    match feed_outcome {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            return Err(CutOutcome {
                reason: AttachCutReason::ClientDisconnected,
                pending_error: None,
                pending_close_frame: None,
                ws_aborted: true,
            });
        }
        Err(Some(interrupt)) => {
            return Err(finish_command_interrupt(
                ws_tx,
                &clock,
                id,
                session_id,
                cut_watch.work_item_id(),
                interrupt,
            )
            .await);
        }
        Err(None) => {
            let reason = cut_watch.resolve_default_cut(AttachCutReason::PageClosed);
            return Err(CutOutcome {
                reason,
                pending_error: None,
                pending_close_frame: None,
                ws_aborted: true,
            });
        }
    }

    let flush_outcome = tokio::select! {
        biased;
        interrupt = cut_watch.wait_for_interrupt(true) => Err(interrupt),
        res = ws_tx.flush() => Ok(res),
    };
    match flush_outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(CutOutcome {
            reason: AttachCutReason::ClientDisconnected,
            pending_error: None,
            pending_close_frame: None,
            ws_aborted: true,
        }),
        Err(interrupt) => Err(finish_non_reply_interrupt(ws_tx, &clock, interrupt).await),
    }
}

/// Sends a non-reply WebSocket message (forwarded CDP event or `Pong`) under
/// `cut_watch` so a stalled TCP reader never blocks lifecycle or lease cuts.
async fn send_non_reply_message_with_cut_watch<S, IO, F>(
    ws_tx: &mut S,
    cut_watch: &mut CommandCutWatch<'_, IO, F>,
    msg: Message,
) -> Result<(), CutOutcome>
where
    S: futures_util::Sink<Message> + Unpin,
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Future<Output = CallError>,
{
    let clock = cut_watch.clock();
    let outcome = tokio::select! {
        biased;
        interrupt = cut_watch.wait_for_interrupt(true) => Err(interrupt),
        res = ws_tx.send(msg) => Ok(res),
    };
    match outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(CutOutcome {
            reason: AttachCutReason::ClientDisconnected,
            pending_error: None,
            pending_close_frame: None,
            ws_aborted: true,
        }),
        Err(interrupt) => Err(finish_non_reply_interrupt(ws_tx, &clock, interrupt).await),
    }
}

/// Executes a raw CDP command in Phase 1 (cancellable, zero reply bytes written
/// for `id`) and sends its [`CommandReply`] in Phase 2 via two-phase
/// `feed`/`flush`. Returns `Ok(true)` when the CDP reply succeeded (`result`).
async fn forward_raw_while_leased<S, IO, F>(
    driver: &PageDriver,
    ws_tx: &mut S,
    cut_watch: &mut CommandCutWatch<'_, IO, F>,
    id: &Value,
    session_id: Option<&str>,
    method: &str,
    params: Value,
) -> Result<bool, CutOutcome>
where
    S: futures_util::Sink<Message> + Unpin,
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Future<Output = CallError>,
{
    let clock = cut_watch.clock();
    let phase1 = tokio::select! {
        biased;
        interrupt = cut_watch.wait_for_interrupt(true) => Err(interrupt),
        reply = call_raw_cdp(driver, session_id, method, params) => Ok(reply),
    };
    let reply = match phase1 {
        Ok(reply) => reply,
        Err(interrupt) => {
            return Err(finish_command_interrupt(
                ws_tx,
                &clock,
                id,
                session_id,
                cut_watch.work_item_id(),
                interrupt,
            )
            .await);
        }
    };
    let reply_ok = reply.is_result();
    send_reply_with_cut_watch(ws_tx, cut_watch, id, session_id, reply, true).await?;
    Ok(reply_ok)
}

async fn call_raw_cdp(
    driver: &PageDriver,
    session_id: Option<&str>,
    method: &str,
    params: Value,
) -> CommandReply {
    let call = Call::Action {
        operation: "page.lend",
    };
    let target = session_id.map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
    CommandReply::from_cdp(
        driver
            .send_raw_cdp(target, method.to_owned(), params, &call)
            .await,
    )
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
    send_ws_json(
        ws_tx,
        &CommandReply::Result(result).into_json(id, session_id),
    )
    .await
}

async fn send_attach_ended_error<S>(
    ws_tx: &mut S,
    id: &Value,
    session_id: Option<&str>,
    reason: &AttachEndReason,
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

fn owner_cancel_cut_reason(page: &OpenPage) -> AttachCutReason {
    if page.run.identity.owner().is_cancelled() {
        AttachCutReason::RunEnded
    } else {
        AttachCutReason::PageClosed
    }
}

/// Classifies why a page ended while lent (`run_ended` when the Run itself
/// stopped or was cancelled, otherwise `page_closed`; ADR 0089).
fn page_end_cut_reason(page: &OpenPage, ended: &CallError) -> AttachCutReason {
    let run_closed = page.run.identity.owner().is_cancelled()
        || ended.code() == goodfetch_protocol::usage::LIMIT_REACHED.name
        || ended
            .details()
            .and_then(|details| details.get("closed"))
            .and_then(Value::as_str)
            == Some("run");
    if run_closed {
        AttachCutReason::RunEnded
    } else {
        AttachCutReason::PageClosed
    }
}

fn resolve_cut_reason(
    lease_guard: &mut LeaseGuard,
    page: &OpenPage,
    close_reason: &crate::sync::Mutex<Option<AttachCutReason>>,
    default: AttachCutReason,
) -> AttachCutReason {
    lease_guard
        .check_now()
        .or_else(|| {
            page.lease()
                .and_then(|l| l.check().err())
                .map(goodfetch_engine::lease::LeaseEnded::as_attach_reason)
        })
        .map(AttachCutReason::from)
        .or_else(|| *close_reason.lock())
        .unwrap_or(default)
}

async fn send_ws_close<S>(ws_tx: &mut S, reason: &AttachEndReason) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    ws_tx
        .send(Message::Close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: Utf8Bytes::from(reason.as_str().to_owned()),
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

struct CleanupFailure<'a> {
    method: &'a str,
    target_id: Option<&'a str>,
    cdp_session_id: Option<&'a str>,
    error: &'a str,
}

async fn record_cleanup_failed(
    page: &OpenPage,
    page_id: &PageId,
    endpoint_id: &str,
    failure: CleanupFailure<'_>,
) {
    tracing::warn!(
        page_id = %page_id.0,
        session_id = %page.session.0,
        cdp_endpoint_id = endpoint_id,
        method = failure.method,
        target_id = failure.target_id.unwrap_or(""),
        cdp_session_id = failure.cdp_session_id.unwrap_or(""),
        error = failure.error,
        "lent page cleanup command failed"
    );
    let mut entry = Map::new();
    entry.insert("action".to_owned(), json!("lent_cleanup_failed"));
    entry.insert("page_id".to_owned(), json!(page_id));
    entry.insert("session_id".to_owned(), json!(page.session));
    entry.insert("cdp_endpoint_id".to_owned(), json!(endpoint_id));
    entry.insert("method".to_owned(), json!(failure.method));
    if let Some(tid) = failure.target_id {
        entry.insert("target_id".to_owned(), json!(tid));
    }
    if let Some(sid) = failure.cdp_session_id {
        entry.insert("cdp_session_id".to_owned(), json!(sid));
    }
    entry.insert("error".to_owned(), json!(failure.error));
    trace::provenance(&page.run.trace, Value::Object(entry)).await;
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

#[cfg(test)]
mod cleanup_tests {
    use super::*;

    fn target_info(tid: &str, opener: Option<&str>, ctx: &str) -> Value {
        let mut obj = Map::new();
        obj.insert("targetId".to_owned(), json!(tid));
        obj.insert("type".to_owned(), json!("page"));
        obj.insert("browserContextId".to_owned(), json!(ctx));
        if let Some(opener) = opener {
            obj.insert("openerId".to_owned(), json!(opener));
        }
        Value::Object(obj)
    }

    #[test]
    fn browser_attached_to_target_tracks_popup_chains_without_marking_lent_popup_created() {
        let mut visible = BTreeSet::from(["lent-1".to_owned(), "loan-child".to_owned()]);
        let mut created = BTreeSet::from(["loan-child".to_owned()]);
        let mut ancestors = created.clone();
        let mut destroyed = BTreeSet::new();
        let mut sessions = BTreeMap::new();
        let mut runtime = BTreeSet::new();

        // Popup opened directly from lent page: visible, NOT created (survives teardown).
        track_browser_event_for_cleanup(
            "Target.attachedToTarget",
            &json!({
                "sessionId": "engine-sid-1",
                "targetInfo": target_info("lent-popup", Some("lent-1"), "ctx-1"),
            }),
            "ctx-1",
            &mut visible,
            &mut created,
            &mut ancestors,
            &mut destroyed,
            &mut sessions,
            &mut runtime,
        );
        // Popup + nested grandchild opened from loan_child: visible AND created.
        track_browser_event_for_cleanup(
            "Target.attachedToTarget",
            &json!({
                "sessionId": "engine-sid-2",
                "targetInfo": target_info("child-popup", Some("loan-child"), "ctx-1"),
            }),
            "ctx-1",
            &mut visible,
            &mut created,
            &mut ancestors,
            &mut destroyed,
            &mut sessions,
            &mut runtime,
        );
        track_browser_event_for_cleanup(
            "Target.attachedToTarget",
            &json!({
                "sessionId": "engine-sid-3",
                "targetInfo": target_info("grandchild-popup", Some("child-popup"), "ctx-1"),
            }),
            "ctx-1",
            &mut visible,
            &mut created,
            &mut ancestors,
            &mut destroyed,
            &mut sessions,
            &mut runtime,
        );
        // Unrelated owner tab in the same default context: ignored.
        track_browser_event_for_cleanup(
            "Target.attachedToTarget",
            &json!({
                "sessionId": "engine-sid-4",
                "targetInfo": target_info("other-owner-popup", Some("other-tab"), "ctx-1"),
            }),
            "ctx-1",
            &mut visible,
            &mut created,
            &mut ancestors,
            &mut destroyed,
            &mut sessions,
            &mut runtime,
        );

        assert!(visible.contains("lent-popup"));
        assert!(!created.contains("lent-popup"));
        assert!(!ancestors.contains("lent-popup"));
        assert!(visible.contains("child-popup"));
        assert!(created.contains("child-popup"));
        assert!(ancestors.contains("child-popup"));
        assert!(visible.contains("grandchild-popup"));
        assert!(created.contains("grandchild-popup"));
        assert!(ancestors.contains("grandchild-popup"));
        assert!(!visible.contains("other-owner-popup"));
        assert!(!created.contains("other-owner-popup"));
    }

    #[test]
    fn reconcile_targets_to_close_discovers_late_descendants_and_prunes_closed_tabs() {
        let created = BTreeSet::from(["loan-child".to_owned(), "self-closed".to_owned()]);
        let ancestors = created.clone();
        // Out-of-order targetInfos: grandchild appears before child; self-closed is absent;
        // lent-popup and other-owner must never be closed.
        let live_infos = vec![
            target_info("lent-1", None, "ctx-1"),
            target_info("lent-popup", Some("lent-1"), "ctx-1"),
            target_info("grandchild-popup", Some("child-popup"), "ctx-1"),
            target_info("child-popup", Some("loan-child"), "ctx-1"),
            target_info("orphan-of-self-closed", Some("self-closed"), "ctx-1"),
            target_info("loan-child", None, "ctx-1"),
            target_info("other-owner", None, "ctx-1"),
        ];

        let to_close =
            reconcile_targets_to_close(&created, &ancestors, "lent-1", "ctx-1", Some(&live_infos));
        assert_eq!(
            to_close,
            BTreeSet::from([
                "loan-child".to_owned(),
                "child-popup".to_owned(),
                "grandchild-popup".to_owned(),
                "orphan-of-self-closed".to_owned(),
            ])
        );

        // When Target.getTargets fails (None), fall back to tracked created_targets minus lent_target_id.
        let fallback = reconcile_targets_to_close(&created, &ancestors, "lent-1", "ctx-1", None);
        assert_eq!(fallback, created);
    }

    #[test]
    fn non_blank_create_target_url_detects_non_blank_urls_only() {
        assert_eq!(non_blank_create_target_url(&json!({})), None);
        assert_eq!(non_blank_create_target_url(&json!({ "url": "" })), None);
        assert_eq!(
            non_blank_create_target_url(&json!({ "url": "about:blank" })),
            None
        );
        assert_eq!(
            non_blank_create_target_url(&json!({ "url": " ABOUT:BLANK " })),
            None
        );
        assert_eq!(
            non_blank_create_target_url(&json!({ "url": "http://1.access-policy.test/catalog/8" })),
            Some("http://1.access-policy.test/catalog/8".to_owned())
        );
    }

    #[test]
    fn closed_created_parent_retains_lineage_for_orphan_descendants() {
        let mut visible = BTreeSet::from(["lent-1".to_owned(), "loan-launcher".to_owned()]);
        let mut created = BTreeSet::from(["loan-launcher".to_owned()]);
        let mut ancestors = BTreeSet::from(["loan-launcher".to_owned()]);
        let mut destroyed = BTreeSet::new();
        let mut sessions = BTreeMap::new();
        let mut runtime = BTreeSet::new();

        // Launcher tab closes before its popup is observed by browser_events.
        track_browser_event_for_cleanup(
            "Target.targetDestroyed",
            &json!({ "targetId": "loan-launcher" }),
            "ctx-1",
            &mut visible,
            &mut created,
            &mut ancestors,
            &mut destroyed,
            &mut sessions,
            &mut runtime,
        );
        assert!(destroyed.contains("loan-launcher"));
        assert!(
            !created.contains("loan-launcher"),
            "closed launcher must be pruned from created_targets for live_infos == None fallback"
        );
        assert!(
            ancestors.contains("loan-launcher"),
            "closed launcher must remain in created_ancestors for descendant reconciliation"
        );

        // Popup arrives in Target.getTargets at teardown with openerId == loan-launcher.
        let live_infos = vec![
            target_info("lent-1", None, "ctx-1"),
            target_info("orphan-popup-c", Some("loan-launcher"), "ctx-1"),
            target_info("orphan-grandchild-d", Some("orphan-popup-c"), "ctx-1"),
        ];
        let to_close =
            reconcile_targets_to_close(&created, &ancestors, "lent-1", "ctx-1", Some(&live_infos));
        assert_eq!(
            to_close,
            BTreeSet::from([
                "orphan-popup-c".to_owned(),
                "orphan-grandchild-d".to_owned(),
            ]),
            "closed loan-launcher must retain lineage so live orphan descendants close on teardown"
        );

        // When Target.getTargets fails (None), fallback stays clean of the closed launcher.
        let fallback = reconcile_targets_to_close(&created, &ancestors, "lent-1", "ctx-1", None);
        assert!(
            fallback.is_empty(),
            "live_infos == None fallback must not re-attempt closing already-closed launcher"
        );
    }

    #[test]
    fn reconcile_target_descendants_returns_newly_visible_in_discovery_order() {
        let mut visible = BTreeSet::from(["lent-1".to_owned()]);
        let mut created = BTreeSet::new();
        let mut ancestors = BTreeSet::from(["closed-launcher".to_owned()]);
        let infos = vec![
            target_info("lent-1", None, "ctx-1"),
            target_info("grandchild", Some("child"), "ctx-1"),
            target_info("child", Some("closed-launcher"), "ctx-1"),
            target_info("lent-popup", Some("lent-1"), "ctx-1"),
            target_info("other-owner", None, "ctx-1"),
        ];

        let newly = reconcile_target_descendants(
            &infos,
            "ctx-1",
            &mut visible,
            &mut created,
            &mut ancestors,
        );
        let ids: Vec<&str> = newly
            .iter()
            .filter_map(|info| info.get("targetId").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["child", "lent-popup", "grandchild"]);
        assert!(created.contains("child"));
        assert!(created.contains("grandchild"));
        assert!(!created.contains("lent-popup"));

        // Re-running with the same infos reports zero newly visible targets.
        let again = reconcile_target_descendants(
            &infos,
            "ctx-1",
            &mut visible,
            &mut created,
            &mut ancestors,
        );
        assert_eq!(again, Vec::<Value>::new());
    }

    #[test]
    fn wait_for_targets_closed_retries_transient_errors_and_reissues_close_for_stubborn_target() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("paused runtime");
        rt.block_on(async {
            #[expect(
                clippy::disallowed_methods,
                reason = "unit test runs on Clock::paused() (ADR 0059)"
            )]
            let clock = goodfetch_engine::clock::Clock::paused(std::time::UNIX_EPOCH);
            let closed_ids = BTreeSet::from(["tab-fast", "tab-stubborn"]);
            let polls = std::cell::Cell::new(0_usize);
            let reissued = std::cell::RefCell::new(Vec::<String>::new());

            let remaining = wait_for_targets_closed_with(
                &clock,
                &closed_ids,
                || {
                    let poll = polls.get() + 1;
                    polls.set(poll);
                    let reissued_stubborn = reissued.borrow().iter().any(|t| t == "tab-stubborn");
                    async move {
                        // First poll hits a transient `Target.getTargets` error;
                        // polling must continue instead of returning early.
                        if poll == 1 {
                            return Err(false);
                        }
                        if reissued_stubborn {
                            Ok(json!({ "targetInfos": [target_info("lent-1", None, "")] }))
                        } else {
                            // `tab-fast` disappears immediately; `tab-stubborn`
                            // stays open until `Target.closeTarget` is re-issued.
                            Ok(json!({
                                "targetInfos": [
                                    target_info("lent-1", None, ""),
                                    target_info("tab-stubborn", None, ""),
                                ]
                            }))
                        }
                    }
                },
                |tid| {
                    reissued.borrow_mut().push(tid.to_owned());
                    async {}
                },
            )
            .await;

            assert!(
                remaining.is_empty(),
                "expected all targets closed after transient error + reissue, remaining={remaining:?}"
            );
            assert_eq!(reissued.borrow().as_slice(), &["tab-stubborn"]);
            assert!(
                polls.get() >= TARGET_CLOSE_REISSUE_POLLS + 2,
                "expected retry after transient error and poll after reissue, got {} polls",
                polls.get()
            );
        });
    }

    #[test]
    fn teardown_and_lease_cut_writes_are_bounded_on_stalled_sink() {
        use std::task::{Context, Poll};

        struct StalledSink;
        impl futures_util::Sink<Message> for StalledSink {
            type Error = ();
            fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
                Poll::Pending
            }
            fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), ()> {
                Ok(())
            }
            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
                Poll::Pending
            }
            fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
                Poll::Pending
            }
        }

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("paused runtime");
        rt.block_on(async {
            #[expect(
                clippy::disallowed_methods,
                reason = "unit test runs on Clock::paused() (ADR 0059)"
            )]
            let clock = goodfetch_engine::clock::Clock::paused(std::time::UNIX_EPOCH);
            let mut sink = StalledSink;

            let start = clock.now();
            let cut = cut_ws_on_lease_end_bounded(
                &mut sink,
                &clock,
                &json!(7),
                Some("sid-1"),
                AttachEndReason::LeaseLost,
                Some("wi-1"),
            )
            .await;
            assert!(cut.ws_aborted);
            assert_eq!(cut.reason, AttachCutReason::LeaseLost);
            assert!(clock.now().saturating_duration_since(start) >= WS_TEARDOWN_WRITE_TIMEOUT);

            let start2 = clock.now();
            let close_res =
                send_ws_close_bounded(&mut sink, &AttachEndReason::LeaseReleased, &clock).await;
            assert!(close_res.is_err());
            assert!(clock.now().saturating_duration_since(start2) >= WS_TEARDOWN_WRITE_TIMEOUT);

            let start3 = clock.now();
            tokio::select! {
                biased;
                () = clock.sleep(WS_TEARDOWN_WRITE_TIMEOUT) => {}
                () = finish_ws_teardown(
                    &mut sink,
                    Some((json!(9), None)),
                    None,
                    Some(AttachEndReason::Closed),
                ) => panic!("stalled sink must not finish teardown"),
            }
            assert!(clock.now().saturating_duration_since(start3) >= WS_TEARDOWN_WRITE_TIMEOUT);
        });
    }
}
