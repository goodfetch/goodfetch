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

use futures_util::stream::FuturesUnordered;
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
    AdoptedLentSession, LentTargetsGuard, PageDriver, PendingLentCreate, RawCdpReply, RawCdpTarget,
};
use crate::errors::Call;
use crate::sessions::{LendTeardownGuard, OpenPage};
use crate::trace;

/// The maximum WebSocket frame / message size for a lent CDP connection
/// (matching Chromium's large snapshots and screenshots).
const MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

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

/// Standard CDP JSON-RPC server error code for refused commands.
const CDP_REFUSED_CODE: i64 = -32000;

/// Maximum number of forwarded raw CDP commands awaiting browser replies
/// concurrently on one Lent page WebSocket connection (STYLE.md: bounded
/// buffer). Backpressures `ws_rx` only when full while preventing a slow
/// Politeness permit wait on `Page.navigate` from head-of-line blocking events,
/// `Page.stopLoading`, `Browser.close`, or commands on sibling tabs (ADR 0089).
const MAX_IN_FLIGHT_COMMANDS: usize = 256;

/// Maximum number of already-buffered session events a forwarder drains into
/// `event_tx` upon cancellation before exiting during teardown (STYLE.md:
/// bounded buffer).
const MAX_FORWARDER_DRAIN: usize = 4096;

/// Cleanup obligation cleared from [`SessionTracker`] only after Chrome
/// confirms the disabling/resuming command with `Ok(_)` (ADR 0089; #775).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum OnReplyClear {
    Runtime,
    Fetch,
    Debugger,
    WaitingForDebugger,
}

/// Metadata tracked for one forwarded raw CDP command awaiting its reply in
/// [`InFlightCommands`].
struct PendingCommandMeta {
    id: Value,
    session_id: Option<String>,
    /// Target ID created during Phase 1 of `Target.createTarget({ url })`, so
    /// a non-lease `Page.navigate` error also prunes it from local visibility
    /// state after the driver closes the tab.
    created_target_id: Option<String>,
    /// Optional teardown obligation cleared from [`SessionTracker`] once
    /// Chrome answers `Ok(_)`, paired with its monotonic submission sequence
    /// so a later pipelined `*.enable` is never cleared by an earlier
    /// `*.disable` reply.
    on_reply_clear: Option<(OnReplyClear, u64)>,
}

type InFlightFuture = Pin<Box<dyn Future<Output = (u64, Result<Value, CallError>)> + Send>>;

/// Bounded set of in-flight raw CDP commands multiplexed on one Lent page
/// WebSocket connection, keeping each command's reply future paired with its
/// JSON-RPC metadata so lease cuts fail every pending command with
/// `attach_ended` (ADRs 0003, 0089; #775).
#[derive(Default)]
struct InFlightCommands {
    futures: FuturesUnordered<InFlightFuture>,
    pending: BTreeMap<u64, PendingCommandMeta>,
    next_seq: u64,
}

impl InFlightCommands {
    fn len(&self) -> usize {
        self.futures.len()
    }

    fn is_empty(&self) -> bool {
        self.futures.is_empty()
    }

    fn push(
        &mut self,
        id: Value,
        session_id: Option<String>,
        created_target_id: Option<String>,
        on_reply_clear: Option<(OnReplyClear, u64)>,
        reply: RawCdpReply,
    ) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.pending.insert(
            seq,
            PendingCommandMeta {
                id,
                session_id,
                created_target_id,
                on_reply_clear,
            },
        );
        self.futures.push(Box::pin(async move {
            let result = reply.await;
            (seq, result)
        }));
    }

    async fn next(&mut self) -> Option<(PendingCommandMeta, Result<Value, CallError>)> {
        let (seq, result) = self.futures.next().await?;
        let meta = self.pending.remove(&seq)?;
        Some((meta, result))
    }

    async fn drain_attach_ended<S>(
        &mut self,
        ws_tx: &mut S,
        reason: AttachEndReason,
        work_item_id: Option<&str>,
    ) where
        S: futures_util::Sink<Message> + Unpin,
    {
        for (_, meta) in std::mem::take(&mut self.pending) {
            let _ = send_attach_ended_error(
                ws_tx,
                &meta.id,
                meta.session_id.as_deref(),
                reason,
                work_item_id,
            )
            .await;
        }
    }
}

/// Lifecycle interrupt that cuts the Lent WebSocket loop immediately.
enum LoopInterrupt {
    Shutdown,
    LeaseEnded(AttachEndReason),
    OwnerCancelled,
    PageEnded,
}

/// Shared lifecycle and lease fence polled beside every awaited command in
/// [`serve_connection`] so neither `cdp_endpoint.close()`, `page.close()`,
/// Run cancellation, nor lease end can hang behind an in-flight command
/// (ADRs 0003, 0089; #775).
struct LoopFence<'a, P> {
    shutdown: &'a CancellationToken,
    lease_guard: &'a mut LeaseGuard,
    page: &'a OpenPage,
    close_reason: &'a crate::sync::Mutex<Option<AttachCutReason>>,
    page_ended: Pin<&'a mut P>,
}

impl<P: Future> LoopFence<'_, P> {
    fn work_item_id(&self) -> Option<&str> {
        self.lease_guard.work_item_id.as_deref()
    }

    fn lease_ended_now(&mut self) -> Option<AttachEndReason> {
        lease_ended_now(self.lease_guard, self.page)
    }

    async fn race<T>(&mut self, fut: impl Future<Output = T>) -> Result<T, LoopInterrupt> {
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Err(LoopInterrupt::Shutdown),
            reason = self.lease_guard.ended() => Err(LoopInterrupt::LeaseEnded(reason)),
            () = self.page.owner.cancelled() => Err(LoopInterrupt::OwnerCancelled),
            _ = self.page_ended.as_mut() => Err(LoopInterrupt::PageEnded),
            res = fut => Ok(res),
        }
    }

    async fn cut_on_lease_end<S>(
        &mut self,
        ws_tx: &mut S,
        in_flight: &mut InFlightCommands,
        id: &Value,
        session_id: Option<&str>,
        reason: AttachEndReason,
    ) -> AttachCutReason
    where
        S: futures_util::Sink<Message> + Unpin,
    {
        let wid = self.work_item_id().map(str::to_owned);
        in_flight
            .drain_attach_ended(ws_tx, reason, wid.as_deref())
            .await;
        cut_ws_on_lease_end(ws_tx, id, session_id, reason, wid.as_deref()).await
    }

    async fn cut_with_current<S>(
        &mut self,
        ws_tx: &mut S,
        in_flight: &mut InFlightCommands,
        id: &Value,
        session_id: Option<&str>,
        interrupt: LoopInterrupt,
    ) -> AttachCutReason
    where
        S: futures_util::Sink<Message> + Unpin,
    {
        let default = match interrupt {
            LoopInterrupt::LeaseEnded(reason) => {
                return self
                    .cut_on_lease_end(ws_tx, in_flight, id, session_id, reason)
                    .await;
            }
            LoopInterrupt::Shutdown | LoopInterrupt::OwnerCancelled => AttachCutReason::Closed,
            LoopInterrupt::PageEnded => AttachCutReason::PageClosed,
        };
        let reason = resolve_cut_reason(self.lease_guard, self.page, self.close_reason, default);
        if let Some(attach_reason) = attach_end_reason(reason) {
            let _ = self
                .cut_on_lease_end(ws_tx, in_flight, id, session_id, attach_reason)
                .await;
        }
        reason
    }
}

/// Parameters for one forwarded raw CDP command queued into [`InFlightCommands`].
struct RawCommand<'a> {
    id: Value,
    session_id: Option<&'a str>,
    method: &'a str,
    params: Value,
}

/// Follow-up work returned by [`handle_target_command`].
enum TargetCommandAction {
    /// Command already replied over WebSocket.
    Done,
    /// A driver CDP call failed; `serve_connection` checks `fence.lease_ended_now()`
    /// before replying with a plain CDP error so lease cuts always emit
    /// `attach_ended` + WS close.
    DriverError(CallError),
    /// `Target.createTarget({ url })` created, adopted, and tracked its tab
    /// in Phase 1; queue Phase 2 `Page.navigate` non-blockingly in `in_flight`.
    QueueCreateNavigate {
        adopted_session: AdoptedLentSession,
        target_id: Option<String>,
        url: String,
        answer: Value,
    },
}

/// Picks the engine [`Call`] kind for a forwarded Lent-page CDP command:
/// navigation commands use [`Call::Navigation`] (`UNBOUNDED` command limit) so
/// Politeness permit waits longer than `timeout.action` are bounded by the
/// work item's lease and the library's own timeout instead of failing early
/// (ADRs 0086, 0089).
fn lend_call(method: &str, params: &Value) -> Call {
    match method {
        "Page.navigate" => Call::Navigation {
            url: params
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        },
        "Page.reload" | "Page.navigateToHistoryEntry" => Call::Navigation { url: String::new() },
        _ => Call::Action {
            operation: "page.lend",
        },
    }
}

/// Per-connection session state tracked so teardown releases every request
/// paused via `Fetch`, every child target paused with
/// `waitingForDebugger: true`, any enabled `Debugger`, and any enabled
/// `Runtime` before detaching child and top-level client sessions (ADR 0089;
/// #775, #913).
#[derive(Default)]
struct SessionTracker {
    /// Active client CDP `sessionId -> targetId` pairs.
    sessions: BTreeMap<String, String>,
    /// Client sessions attached as children of another client session (for
    /// example, dedicated workers or out-of-process frames via
    /// `Target.setAutoAttach`), mapped to the parent CDP session that attached
    /// them (`None` when attached at browser level). Detached on their parent
    /// session before top-level sessions and never skipped based on
    /// browser-level `Target.getTargets` (which may omit dedicated workers).
    child_sessions: BTreeMap<String, Option<String>>,
    /// Sessions where the library enabled `Runtime`.
    runtime_enabled: BTreeSet<String>,
    /// Sessions where the library enabled `Fetch` (released via `Fetch.disable`
    /// on teardown so paused requests are never left hanging).
    fetch_enabled: BTreeSet<String>,
    /// Sessions where the library enabled `Target.setAutoAttach`.
    auto_attach_enabled: BTreeSet<String>,
    /// Child sessions reported with `waitingForDebugger: true` that have not
    /// yet received `Runtime.runIfWaitingForDebugger`.
    waiting_for_debugger: BTreeSet<String>,
    /// Sessions where the library enabled `Debugger`.
    debugger_enabled: BTreeSet<String>,
    /// Monotonic submission sequence for monotonic enable/disable tracking so
    /// a reply to an earlier `*.disable` never clears a later pipelined
    /// `*.enable` on the same session.
    op_seq: u64,
    latest_enable: BTreeMap<(String, OnReplyClear), u64>,
}

impl SessionTracker {
    fn contains(&self, sid: &str) -> bool {
        self.sessions.contains_key(sid)
    }

    fn target_of(&self, sid: &str) -> Option<&str> {
        self.sessions.get(sid).map(String::as_str)
    }

    fn has_target(&self, target_id: &str) -> bool {
        self.sessions.values().any(|tid| tid == target_id)
    }

    fn insert_top_level(&mut self, sid: String, target_id: String) {
        self.sessions.insert(sid, target_id);
    }

    fn next_seq(&mut self) -> u64 {
        self.op_seq = self.op_seq.wrapping_add(1);
        self.op_seq
    }

    fn note_child_attached(
        &mut self,
        parent_sid: Option<&str>,
        child_sid: &str,
        target_id: &str,
        waiting_for_debugger: bool,
    ) -> bool {
        if waiting_for_debugger {
            let seq = self.next_seq();
            self.waiting_for_debugger.insert(child_sid.to_owned());
            self.latest_enable.insert(
                (child_sid.to_owned(), OnReplyClear::WaitingForDebugger),
                seq,
            );
        }
        self.child_sessions
            .insert(child_sid.to_owned(), parent_sid.map(str::to_owned));
        if self.sessions.contains_key(child_sid) {
            false
        } else {
            self.sessions
                .insert(child_sid.to_owned(), target_id.to_owned());
            true
        }
    }

    /// Records a `Pass` command once queued onto the browser wire: enabling
    /// commands immediately record teardown obligations, while disabling /
    /// resuming commands return an [`OnReplyClear`] token applied only when
    /// Chrome confirms `Ok(_)`.
    fn note_pass_queued(&mut self, sid: &str, method: &str) -> Option<(OnReplyClear, u64)> {
        match method {
            "Runtime.enable" => {
                let seq = self.next_seq();
                self.runtime_enabled.insert(sid.to_owned());
                self.latest_enable
                    .insert((sid.to_owned(), OnReplyClear::Runtime), seq);
                None
            }
            "Runtime.disable" => Some((OnReplyClear::Runtime, self.next_seq())),
            "Runtime.runIfWaitingForDebugger" => {
                Some((OnReplyClear::WaitingForDebugger, self.next_seq()))
            }
            "Fetch.enable" => {
                let seq = self.next_seq();
                self.fetch_enabled.insert(sid.to_owned());
                self.latest_enable
                    .insert((sid.to_owned(), OnReplyClear::Fetch), seq);
                None
            }
            "Fetch.disable" => Some((OnReplyClear::Fetch, self.next_seq())),
            "Debugger.enable" => {
                let seq = self.next_seq();
                self.debugger_enabled.insert(sid.to_owned());
                self.latest_enable
                    .insert((sid.to_owned(), OnReplyClear::Debugger), seq);
                None
            }
            "Debugger.disable" => Some((OnReplyClear::Debugger, self.next_seq())),
            _ => None,
        }
    }

    /// Applies an [`OnReplyClear`] token after Chrome confirms the disabling
    /// or resuming command with `Ok(_)`, unless a newer enable superseded it.
    fn apply_reply_clear(&mut self, sid: &str, clear: OnReplyClear, seq: u64) {
        if self
            .latest_enable
            .get(&(sid.to_owned(), clear))
            .is_some_and(|&enabled_seq| enabled_seq >= seq)
        {
            return;
        }
        match clear {
            OnReplyClear::Runtime => {
                self.runtime_enabled.remove(sid);
            }
            OnReplyClear::Fetch => {
                self.fetch_enabled.remove(sid);
            }
            OnReplyClear::Debugger => {
                self.debugger_enabled.remove(sid);
            }
            OnReplyClear::WaitingForDebugger => {
                self.waiting_for_debugger.remove(sid);
            }
        }
    }

    fn set_session_auto_attach(&mut self, sid: &str, enabled: bool) {
        if enabled {
            self.auto_attach_enabled.insert(sid.to_owned());
        } else {
            self.auto_attach_enabled.remove(sid);
        }
    }

    fn remove_session(&mut self, sid: &str) -> Option<String> {
        let removed_target = self.remove_single_session(sid);
        let mut queue = vec![sid.to_owned()];
        while let Some(parent) = queue.pop() {
            let children: Vec<String> = self
                .child_sessions
                .iter()
                .filter(|(_, p)| p.as_deref() == Some(parent.as_str()))
                .map(|(child, _)| child.clone())
                .collect();
            for child in children {
                self.remove_single_session(&child);
                queue.push(child);
            }
        }
        removed_target
    }

    fn remove_single_session(&mut self, sid: &str) -> Option<String> {
        self.child_sessions.remove(sid);
        self.runtime_enabled.remove(sid);
        self.fetch_enabled.remove(sid);
        self.auto_attach_enabled.remove(sid);
        self.waiting_for_debugger.remove(sid);
        self.debugger_enabled.remove(sid);
        self.latest_enable.retain(|(session, _), _| session != sid);
        self.sessions.remove(sid)
    }

    fn drop_target(&mut self, target_id: &str) {
        let doomed: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, tid)| *tid == target_id)
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in doomed {
            self.remove_session(&sid);
        }
    }
}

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
    let endpoint_id = params.endpoint_id;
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
    owner.spawn_task(async move {
        let mut ended_connection = None;
        let mut ended_by_page = false;
        let mut lease_ended_before_accept = None;
        let page_ended = page.life.wait_ended();
        tokio::pin!(page_ended);
        loop {
            let accept = tokio::select! {
                biased;
                () = task_shutdown.cancelled() => break,
                () = page.owner.cancelled() => break,
                reason = lease_guard.ended() => {
                    lease_ended_before_accept = Some(AttachCutReason::from(reason));
                    break;
                }
                _ = &mut page_ended => {
                    ended_by_page = true;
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
                () = page.owner.cancelled() => break,
                reason = lease_guard.ended() => {
                    lease_ended_before_accept = Some(AttachCutReason::from(reason));
                    break;
                }
                _ = &mut page_ended => {
                    ended_by_page = true;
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
            } else if let Some(lease_reason) = lease_ended_now(&mut lease_guard, &page) {
                AttachCutReason::from(lease_reason)
            } else {
                task_close_reason.lock().unwrap_or_else(|| {
                    if ended_by_page {
                        AttachCutReason::PageClosed
                    } else {
                        AttachCutReason::Closed
                    }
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
    endpoint_id: &str,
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
    // Scope per-target correlation for this Lent page so only tabs the library
    // creates via Target.createTarget are taken under the Session's Fetch
    // interception and NavigationGate before running, without sweeping other
    // owners' tabs in a Borrowed browser's default context (ADR 0056, ADR 0089).
    let lent_targets_guard = driver.begin_lent_targets();
    let mut pending_create: Option<PendingLentCreate> = None;
    let ctx_id = driver.access_info().browser_context_id.to_owned();
    let lent_target_id = driver.main_frame().clone();

    let mut visible_targets: BTreeSet<String> = BTreeSet::new();
    visible_targets.insert(lent_target_id.clone());
    let mut created_targets: BTreeSet<String> = BTreeSet::new();
    let mut created_ancestors: BTreeSet<String> = BTreeSet::new();
    let mut announced_targets: BTreeSet<String> = BTreeSet::new();
    let mut visible_windows: BTreeSet<i64> = BTreeSet::new();
    let mut tracker = SessionTracker::default();
    let mut discover_targets = false;
    let mut auto_attach_browser = false;
    let mut pending_close_reply: Option<(Value, Option<String>)> = None;
    let mut in_flight = InFlightCommands::default();

    let mut browser_events = driver.subscribe_raw_cdp(RawCdpTarget::Browser);
    let (event_tx, mut event_rx) = mpsc::channel::<SessionEventMsg>(256);
    let connection_stop = shutdown.child_token();
    let page_ended = page.life.wait_ended();
    tokio::pin!(page_ended);
    let mut fence = LoopFence {
        shutdown: &shutdown,
        lease_guard,
        page,
        close_reason: &close_reason,
        page_ended,
    };

    let end_reason = loop {
        tokio::select! {
            biased;
            () = fence.shutdown.cancelled() => {
                let reason = resolve_cut_reason(fence.lease_guard, fence.page, fence.close_reason, AttachCutReason::Closed);
                if let Some(attach_reason) = attach_end_reason(reason) {
                    let wid = fence.work_item_id().map(str::to_owned);
                    let _ = cut_ws_pending_on_lease_end(
                        &mut ws_tx,
                        &mut in_flight,
                        attach_reason,
                        wid.as_deref(),
                    )
                    .await;
                }
                break reason;
            }
            reason = fence.lease_guard.ended() => {
                let wid = fence.work_item_id().map(str::to_owned);
                break cut_ws_pending_on_lease_end(
                    &mut ws_tx,
                    &mut in_flight,
                    reason,
                    wid.as_deref(),
                )
                .await;
            }
            () = fence.page.owner.cancelled() => {
                let reason = resolve_cut_reason(fence.lease_guard, fence.page, fence.close_reason, AttachCutReason::Closed);
                if let Some(attach_reason) = attach_end_reason(reason) {
                    let wid = fence.work_item_id().map(str::to_owned);
                    let _ = cut_ws_pending_on_lease_end(
                        &mut ws_tx,
                        &mut in_flight,
                        attach_reason,
                        wid.as_deref(),
                    )
                    .await;
                }
                break reason;
            }
            _ = fence.page_ended.as_mut() => {
                let reason = resolve_cut_reason(fence.lease_guard, fence.page, fence.close_reason, AttachCutReason::PageClosed);
                if let Some(attach_reason) = attach_end_reason(reason) {
                    let wid = fence.work_item_id().map(str::to_owned);
                    let _ = cut_ws_pending_on_lease_end(
                        &mut ws_tx,
                        &mut in_flight,
                        attach_reason,
                        wid.as_deref(),
                    )
                    .await;
                }
                break reason;
            }
            Some((meta, result)) = in_flight.next(), if !in_flight.is_empty() => {
                let sent = match result {
                    Ok(answer) => {
                        if let (Some(sid), Some((clear, seq))) =
                            (meta.session_id.as_deref(), meta.on_reply_clear)
                        {
                            tracker.apply_reply_clear(sid, clear, seq);
                        }
                        send_ws_result(&mut ws_tx, &meta.id, meta.session_id.as_deref(), answer)
                            .await
                    }
                    Err(error) => {
                        if let Some(reason) = fence.lease_ended_now() {
                            break fence
                                .cut_on_lease_end(
                                    &mut ws_tx,
                                    &mut in_flight,
                                    &meta.id,
                                    meta.session_id.as_deref(),
                                    reason,
                                )
                                .await;
                        }
                        if let Some(tid) = meta.created_target_id {
                            visible_targets.remove(&tid);
                            created_targets.remove(&tid);
                            announced_targets.remove(&tid);
                            tracker.drop_target(&tid);
                        }
                        send_ws_error(
                            &mut ws_tx,
                            &meta.id,
                            meta.session_id.as_deref(),
                            &error.to_string(),
                        )
                        .await
                    }
                };
                if sent.is_err() {
                    break AttachCutReason::ClientDisconnected;
                }
            }
            Some(msg) = event_rx.recv() => {
                if !tracker.contains(&msg.session_id) {
                    continue;
                }
                if let Some(child_sid) = track_session_event(
                    &msg,
                    &mut visible_targets,
                    &mut created_targets,
                    &mut created_ancestors,
                    &mut tracker,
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
                if send_ws_json(&mut ws_tx, &frame).await.is_err() {
                    break AttachCutReason::ClientDisconnected;
                }
            }
            next = browser_events.next() => {
                let Some(event) = next else {
                    break AttachCutReason::BrowserClose;
                };
                match handle_browser_event(
                    &event.method,
                    &event.raw_params(),
                    &ctx_id,
                    &mut visible_targets,
                    &mut created_targets,
                    &mut created_ancestors,
                    &mut announced_targets,
                    &mut tracker,
                    discover_targets,
                    auto_attach_browser,
                    driver,
                    page,
                    &event_tx,
                    &connection_stop,
                    &mut ws_tx,
                )
                .await
                {
                    Err(()) => break AttachCutReason::ClientDisconnected,
                    Ok(Some(_)) => {
                        if let Some(reason) = fence.lease_ended_now() {
                            let wid = fence.work_item_id().map(str::to_owned);
                            break cut_ws_pending_on_lease_end(
                                &mut ws_tx,
                                &mut in_flight,
                                reason,
                                wid.as_deref(),
                            )
                            .await;
                        }
                    }
                    Ok(None) => {}
                }
            }
            incoming = ws_rx.next(), if in_flight.len() < MAX_IN_FLIGHT_COMMANDS => {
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
                        if let Some(reason) = fence.lease_ended_now() {
                            break fence
                                .cut_on_lease_end(&mut ws_tx, &mut in_flight, &id, session_id, reason)
                                .await;
                        }

                        // Verify session_id belongs to this client's visible targets.
                        if let Some(sid) = session_id
                            && !tracker.contains(sid)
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
                                if let Err(cut) = queue_raw_while_leased(
                                    driver,
                                    &mut ws_tx,
                                    &mut fence,
                                    &mut in_flight,
                                    &mut tracker,
                                    RawCommand {
                                        id,
                                        session_id,
                                        method,
                                        params: rescoped,
                                    },
                                )
                                .await
                                {
                                    break cut;
                                }
                            }
                            CommandDecision::HandleTargets => {
                                let outcome = {
                                    let mut state = TargetHandlerState {
                                        ctx_id: &ctx_id,
                                        lent_target_id: &lent_target_id,
                                        lent_targets: &lent_targets_guard,
                                        visible_targets: &mut visible_targets,
                                        created_targets: &mut created_targets,
                                        created_ancestors: &mut created_ancestors,
                                        announced_targets: &mut announced_targets,
                                        visible_windows: &mut visible_windows,
                                        tracker: &mut tracker,
                                        discover_targets: &mut discover_targets,
                                        auto_attach_browser: &mut auto_attach_browser,
                                        event_tx: &event_tx,
                                        connection_stop: &connection_stop,
                                        on_target_detached: &on_target_detached,
                                        on_lent_target_closed: &on_lent_target_closed,
                                    };
                                    fence
                                        .race(handle_target_command(
                                            driver,
                                            page,
                                            page_id,
                                            &mut ws_tx,
                                            &id,
                                            session_id,
                                            method,
                                            params,
                                            &mut state,
                                            &mut pending_create,
                                        ))
                                        .await
                                };
                                if let Some(tid) = pending_create
                                    .as_mut()
                                    .and_then(PendingLentCreate::take_settled_target_id)
                                {
                                    created_targets.insert(tid.clone());
                                    created_ancestors.insert(tid);
                                    pending_create = None;
                                }
                                match outcome {
                                    Err(interrupt) => {
                                        break fence
                                            .cut_with_current(
                                                &mut ws_tx,
                                                &mut in_flight,
                                                &id,
                                                session_id,
                                                interrupt,
                                            )
                                            .await;
                                    }
                                    Ok(Err(())) => break AttachCutReason::ClientDisconnected,
                                    Ok(Ok(TargetCommandAction::DriverError(error))) => {
                                        if let Some(reason) = fence.lease_ended_now() {
                                            break fence
                                                .cut_on_lease_end(
                                                    &mut ws_tx,
                                                    &mut in_flight,
                                                    &id,
                                                    session_id,
                                                    reason,
                                                )
                                                .await;
                                        }
                                        if send_ws_error(
                                            &mut ws_tx,
                                            &id,
                                            session_id,
                                            &error.to_string(),
                                        )
                                        .await
                                        .is_err()
                                        {
                                            break AttachCutReason::ClientDisconnected;
                                        }
                                    }
                                    Ok(Ok(TargetCommandAction::Done)) => {
                                        if let Some(reason) = fence.lease_ended_now() {
                                            let wid = fence.work_item_id().map(str::to_owned);
                                            break cut_ws_pending_on_lease_end(
                                                &mut ws_tx,
                                                &mut in_flight,
                                                reason,
                                                wid.as_deref(),
                                            )
                                            .await;
                                        }
                                    }
                                    Ok(Ok(TargetCommandAction::QueueCreateNavigate {
                                        adopted_session,
                                        target_id,
                                        url,
                                        answer,
                                    })) => {
                                        let queued = fence
                                            .race(driver.start_lent_target_navigate(
                                                &adopted_session,
                                                target_id.clone(),
                                                url,
                                                answer,
                                            ))
                                            .await;
                                        match queued {
                                            Err(interrupt) => {
                                                break fence
                                                    .cut_with_current(
                                                        &mut ws_tx,
                                                        &mut in_flight,
                                                        &id,
                                                        session_id,
                                                        interrupt,
                                                    )
                                                    .await;
                                            }
                                            Ok(Ok(reply)) => {
                                                in_flight.push(
                                                    id,
                                                    session_id.map(str::to_owned),
                                                    target_id,
                                                    None,
                                                    reply,
                                                );
                                            }
                                            Ok(Err(error)) => {
                                                if let Some(reason) = fence.lease_ended_now() {
                                                    break fence
                                                        .cut_on_lease_end(
                                                            &mut ws_tx,
                                                            &mut in_flight,
                                                            &id,
                                                            session_id,
                                                            reason,
                                                        )
                                                        .await;
                                                }
                                                if let Some(tid) = target_id {
                                                    visible_targets.remove(&tid);
                                                    created_targets.remove(&tid);
                                                    announced_targets.remove(&tid);
                                                    tracker.drop_target(&tid);
                                                }
                                                if send_ws_error(
                                                    &mut ws_tx,
                                                    &id,
                                                    session_id,
                                                    &error.to_string(),
                                                )
                                                .await
                                                .is_err()
                                                {
                                                    break AttachCutReason::ClientDisconnected;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            CommandDecision::CheckHistory => {
                                let call = Call::Action {
                                    operation: "page.lend",
                                };
                                let history_check = match session_id {
                                    Some(sid) => {
                                        let outcome = fence
                                            .race(check_shared_host_history(
                                                driver,
                                                RawCdpTarget::Session(sid),
                                                method,
                                                &params,
                                                &call,
                                            ))
                                            .await;
                                        match outcome {
                                            Err(interrupt) => {
                                                break fence
                                                    .cut_with_current(
                                                        &mut ws_tx,
                                                        &mut in_flight,
                                                        &id,
                                                        session_id,
                                                        interrupt,
                                                    )
                                                    .await;
                                            }
                                            Ok(res) => res,
                                        }
                                    }
                                    None => Err(
                                        "browser-level command is not allowed on a Lent page endpoint",
                                    ),
                                };
                                if let Err(reason) = history_check {
                                    if let Some(lease_reason) = fence.lease_ended_now() {
                                        break fence
                                            .cut_on_lease_end(
                                                &mut ws_tx,
                                                &mut in_flight,
                                                &id,
                                                session_id,
                                                lease_reason,
                                            )
                                            .await;
                                    }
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
                                    continue;
                                }
                                if let Err(cut) = queue_raw_while_leased(
                                    driver,
                                    &mut ws_tx,
                                    &mut fence,
                                    &mut in_flight,
                                    &mut tracker,
                                    RawCommand {
                                        id,
                                        session_id,
                                        method,
                                        params,
                                    },
                                )
                                .await
                                {
                                    break cut;
                                }
                            }
                            CommandDecision::Pass => {
                                if let Err(cut) = queue_raw_while_leased(
                                    driver,
                                    &mut ws_tx,
                                    &mut fence,
                                    &mut in_flight,
                                    &mut tracker,
                                    RawCommand {
                                        id,
                                        session_id,
                                        method,
                                        params,
                                    },
                                )
                                .await
                                {
                                    break cut;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    };

    drop(in_flight);

    // Engage the page's teardown gate so any concurrent or subsequent engine
    // action waits until detach cleanup, Identity profile re-apply, and
    // Provenance finish (ADR 0089; #921).
    let teardown_guard = page.lend_teardown.begin();

    // Resolve any abandoned Phase-1 `Target.createTarget` BEFORE cleanup and
    // BEFORE dropping `lent_targets_guard` so parked attaches for that exact
    // `targetId` close instead of running (`CloseLentTab`) and teardown closes
    // it cleanly without touching other owners' tabs (ADR 0056, ADR 0089; #775).
    if let Some(pending) = pending_create.take()
        && let Some(tid) = pending.resolve_abandoned().await
    {
        created_targets.insert(tid.clone());
        created_ancestors.insert(tid);
    }

    // Disable session-level `Target.setAutoAttach` BEFORE cancelling session
    // forwarders so any child target pausing with `waitingForDebugger: true`
    // before Chromium processes `autoAttach: false` is already in each
    // forwarder's subscription; drop our `event_tx`, cancel forwarders so each
    // drains its ready buffer into `event_tx`, and consume until `event_rx`
    // closes (ADR 0089; #775).
    let cleanup_call = Call::Action {
        operation: "cdp_endpoint.close",
    };
    disable_auto_attach_sessions(page, &tracker, &cleanup_call).await;
    drop(event_tx);
    connection_stop.cancel();

    let drain_deadline = page.clock.now() + TARGET_CLOSE_WAIT_TIMEOUT;
    loop {
        let next = tokio::select! {
            biased;
            msg = event_rx.recv() => msg,
            () = page.clock.sleep_until(drain_deadline) => break,
        };
        let Some(msg) = next else {
            break;
        };
        if tracker.contains(&msg.session_id) {
            let _ = track_session_event(
                &msg,
                &mut visible_targets,
                &mut created_targets,
                &mut created_ancestors,
                &mut tracker,
            );
        }
    }
    while let Some(Some(event)) = browser_events.next().now_or_never() {
        track_browser_event_for_cleanup(
            &event.method,
            &event.raw_params(),
            &ctx_id,
            &mut visible_targets,
            &mut created_targets,
            &mut created_ancestors,
            &mut tracker,
        );
    }

    cleanup_lent_connection(
        page,
        page_id,
        endpoint_id,
        CleanupState {
            ctx_id: &ctx_id,
            lent_target_id: &lent_target_id,
            tracker: &tracker,
            created_targets: &created_targets,
            created_ancestors: &created_ancestors,
        },
    )
    .await;

    drop(lent_targets_guard);
    ConnectionEnded {
        reason: end_reason,
        pending_close_reply,
        ws_tx,
        _ws_rx: ws_rx,
        teardown_guard: Some(teardown_guard),
    }
}

struct CleanupState<'a> {
    ctx_id: &'a str,
    lent_target_id: &'a str,
    tracker: &'a SessionTracker,
    created_targets: &'a BTreeSet<String>,
    created_ancestors: &'a BTreeSet<String>,
}

/// Releases paused requests (`Fetch.disable`) and paused child targets
/// (`Target.setAutoAttach(false)`, `Runtime.runIfWaitingForDebugger`,
/// `Debugger.disable`), disables `Runtime`, detaches child and top-level
/// client CDP sessions, and closes only still-live targets created as part of
/// this loan (including transitive `openerId` descendants) using unleased raw
/// CDP commands so teardown still reaches the browser after an attempt's lease
/// ends (ADR 0089; #775, #913).
async fn cleanup_lent_connection(
    page: &OpenPage,
    page_id: &PageId,
    endpoint_id: &str,
    state: CleanupState<'_>,
) {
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

    release_paused_sessions(page, &state, live_ids.as_ref(), &cleanup_call).await;

    disable_runtime_sessions(
        page,
        page_id,
        endpoint_id,
        &state,
        live_ids.as_ref(),
        &cleanup_call,
    )
    .await;

    detach_tracked_sessions(
        page,
        page_id,
        endpoint_id,
        &state,
        live_ids.as_ref(),
        &cleanup_call,
    )
    .await;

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
    .await;
}

/// Returns tracked child sessions ordered deepest-first (descending parent
/// chain depth, tie-broken lexicographically by session ID) so nested child
/// sessions (e.g. Page -> OOPIF -> child OOPIF/worker) detach before their
/// parent session.
fn ordered_child_sessions(
    child_sessions: &BTreeMap<String, Option<String>>,
) -> Vec<(String, Option<String>)> {
    let max_steps = child_sessions.len();
    let depth = |sid: &str| -> usize {
        let mut steps = 0;
        let mut cur = sid;
        while steps < max_steps {
            let Some(Some(parent)) = child_sessions.get(cur) else {
                break;
            };
            steps += 1;
            cur = parent.as_str();
        }
        steps
    };
    let mut ordered: Vec<(usize, String, Option<String>)> = child_sessions
        .iter()
        .map(|(sid, parent)| (depth(sid), sid.clone(), parent.clone()))
        .collect();
    ordered.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ordered
        .into_iter()
        .map(|(_, sid, parent)| (sid, parent))
        .collect()
}

/// Detaches child sessions (e.g. dedicated workers, OOPIFs) deepest-first on
/// their parent session before detaching top-level client sessions. When
/// `parent_sid` is itself a tracked session detached immediately afterwards,
/// renderer-owned child sessions can return `-32602: No session with given id`
/// on `Target.detachFromTarget` and are detached automatically when their
/// parent detaches, so only orphan/browser-level child detach failures (or a
/// parent detach failure below) record `lent_cleanup_failed`.
async fn detach_tracked_sessions(
    page: &OpenPage,
    page_id: &PageId,
    endpoint_id: &str,
    state: &CleanupState<'_>,
    live_ids: Option<&BTreeSet<&str>>,
    cleanup_call: &Call,
) {
    for (sid, parent_sid) in ordered_child_sessions(&state.tracker.child_sessions) {
        let tid = state.tracker.target_of(&sid);
        let parent_will_detach = parent_sid
            .as_deref()
            .is_some_and(|parent| state.tracker.sessions.contains_key(parent));
        let target = parent_sid
            .as_deref()
            .map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
        let res = page
            .driver
            .send_raw_cdp_unleased(
                target,
                "Target.detachFromTarget".to_owned(),
                json!({ "sessionId": sid }),
                cleanup_call,
            )
            .await;
        if let Err(error) = res
            && !parent_will_detach
            && tid.is_some_and(|tid| live_ids.is_none_or(|live| live.contains(tid)))
            && let Some(tid) = tid
            && target_is_still_live(page, tid, cleanup_call).await
        {
            record_cleanup_failed(
                page,
                page_id,
                endpoint_id,
                CleanupFailure {
                    method: "Target.detachFromTarget",
                    target_id: None,
                    cdp_session_id: Some(&sid),
                    error: &error.to_string(),
                },
            )
            .await;
        }
    }

    for (sid, tid) in &state.tracker.sessions {
        if state.tracker.child_sessions.contains_key(sid) {
            continue;
        }
        if live_ids.is_some_and(|live| !live.contains(tid.as_str())) {
            continue;
        }
        let res = page
            .driver
            .send_raw_cdp_unleased(
                RawCdpTarget::Browser,
                "Target.detachFromTarget".to_owned(),
                json!({ "sessionId": sid }),
                cleanup_call,
            )
            .await;
        if let Err(error) = res
            && target_is_still_live(page, tid, cleanup_call).await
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
}

/// Whether top-level session `sid` can be skipped because `Target.getTargets`
/// positively confirmed its target is already gone. Child sessions (such as
/// dedicated workers) are never skipped based on browser-level `live_ids`.
fn session_target_is_gone(
    tracker: &SessionTracker,
    sid: &str,
    live_ids: Option<&BTreeSet<&str>>,
) -> bool {
    if tracker.child_sessions.contains_key(sid) {
        return false;
    }
    tracker
        .target_of(sid)
        .is_some_and(|tid| live_ids.is_some_and(|live| !live.contains(tid)))
}

/// Turns off session-level `Target.setAutoAttach` before session forwarders
/// are cancelled so no new child pauses mid-teardown and any child that paused
/// right before Chromium handled `autoAttach: false` is still captured in
/// `event_rx` (ADR 0089; #775).
async fn disable_auto_attach_sessions(
    page: &OpenPage,
    tracker: &SessionTracker,
    cleanup_call: &Call,
) {
    for sid in &tracker.auto_attach_enabled {
        let _ = page
            .driver
            .send_raw_cdp_unleased(
                RawCdpTarget::Session(sid),
                "Target.setAutoAttach".to_owned(),
                json!({ "autoAttach": false, "waitForDebuggerOnStart": false }),
                cleanup_call,
            )
            .await;
    }
}

/// Releases every request and child target paused by the library before
/// detaching its sessions (ADR 0089; #775):
/// 1. (`Target.setAutoAttach(false)` already sent before stopping forwarders.)
/// 2. Disables `Fetch` so requests paused in `Fetch.requestPaused` proceed.
/// 3. Sends `Runtime.runIfWaitingForDebugger` to every child target paused on
///    attach (`waitingForDebugger: true`) and disables `Debugger`.
async fn release_paused_sessions(
    page: &OpenPage,
    state: &CleanupState<'_>,
    live_ids: Option<&BTreeSet<&str>>,
    cleanup_call: &Call,
) {
    for sid in &state.tracker.fetch_enabled {
        if session_target_is_gone(state.tracker, sid, live_ids) {
            continue;
        }
        let _ = page
            .driver
            .send_raw_cdp_unleased(
                RawCdpTarget::Session(sid),
                "Fetch.disable".to_owned(),
                json!({}),
                cleanup_call,
            )
            .await;
    }
    for sid in &state.tracker.waiting_for_debugger {
        if session_target_is_gone(state.tracker, sid, live_ids) {
            continue;
        }
        let _ = page
            .driver
            .send_raw_cdp_unleased(
                RawCdpTarget::Session(sid),
                "Runtime.runIfWaitingForDebugger".to_owned(),
                json!({}),
                cleanup_call,
            )
            .await;
    }
    for sid in &state.tracker.debugger_enabled {
        if session_target_is_gone(state.tracker, sid, live_ids) {
            continue;
        }
        let _ = page
            .driver
            .send_raw_cdp_unleased(
                RawCdpTarget::Session(sid),
                "Debugger.disable".to_owned(),
                json!({}),
                cleanup_call,
            )
            .await;
    }
}

async fn disable_runtime_sessions(
    page: &OpenPage,
    page_id: &PageId,
    endpoint_id: &str,
    state: &CleanupState<'_>,
    live_ids: Option<&BTreeSet<&str>>,
    cleanup_call: &Call,
) {
    for sid in &state.tracker.runtime_enabled {
        if session_target_is_gone(state.tracker, sid, live_ids) {
            continue;
        }
        let target_id = state.tracker.target_of(sid);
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
) {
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

fn track_session_event(
    msg: &SessionEventMsg,
    visible_targets: &mut BTreeSet<String>,
    created_targets: &mut BTreeSet<String>,
    created_ancestors: &mut BTreeSet<String>,
    tracker: &mut SessionTracker,
) -> Option<String> {
    if msg.method == "Target.attachedToTarget"
        && let Some(child_sid) = msg.params.get("sessionId").and_then(Value::as_str)
        && let Some(info) = msg.params.get("targetInfo")
        && let Some(child_tid) = info.get("targetId").and_then(Value::as_str)
    {
        let parent_is_created = tracker
            .target_of(&msg.session_id)
            .is_some_and(|parent_tid| {
                created_targets.contains(parent_tid) || created_ancestors.contains(parent_tid)
            });
        visible_targets.insert(child_tid.to_owned());
        if parent_is_created && target_is_closable_page(info) {
            created_targets.insert(child_tid.to_owned());
            created_ancestors.insert(child_tid.to_owned());
        }
        let waiting = msg
            .params
            .get("waitingForDebugger")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if tracker.note_child_attached(Some(&msg.session_id), child_sid, child_tid, waiting) {
            return Some(child_sid.to_owned());
        }
    } else if msg.method == "Target.detachedFromTarget"
        && let Some(child_sid) = msg.params.get("sessionId").and_then(Value::as_str)
    {
        tracker.remove_session(child_sid);
    }
    None
}

fn track_browser_event_for_cleanup(
    method: &str,
    params: &Value,
    ctx_id: &str,
    visible_targets: &mut BTreeSet<String>,
    created_targets: &mut BTreeSet<String>,
    created_ancestors: &mut BTreeSet<String>,
    tracker: &mut SessionTracker,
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
            if let Some(tid) = params.get("targetId").and_then(Value::as_str)
                && visible_targets.remove(tid)
            {
                created_targets.remove(tid);
                tracker.drop_target(tid);
            }
        }
        "Target.detachedFromTarget" => {
            if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                tracker.remove_session(sid);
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
    announced_targets: &'a mut BTreeSet<String>,
    visible_windows: &'a mut BTreeSet<i64>,
    tracker: &'a mut SessionTracker,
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
    pending_create: &mut Option<PendingLentCreate>,
) -> Result<TargetCommandAction, ()>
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
            .await?;
            Ok(TargetCommandAction::Done)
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
                    if let Some(error) =
                        notify_reconciled_targets(driver, page, &newly_visible, state, ws_tx)
                            .await?
                    {
                        return Ok(TargetCommandAction::DriverError(error));
                    }
                    send_ws_result(ws_tx, id, session_id, answer).await?;
                }
                Err(error) => return Ok(TargetCommandAction::DriverError(error)),
            }
            Ok(TargetCommandAction::Done)
        }
        "Target.getTargetInfo" => {
            let requested = match params.get("targetId") {
                Some(raw) => {
                    if let Some(tid) = raw.as_str() {
                        Some(tid)
                    } else {
                        record_refused(page, page_id, method, "targetId must be a string").await;
                        send_ws_error(
                            ws_tx,
                            id,
                            session_id,
                            "cdp_command_refused: targetId must be a string",
                        )
                        .await?;
                        return Ok(TargetCommandAction::Done);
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
                    send_ws_error(
                        ws_tx,
                        id,
                        session_id,
                        "cdp_command_refused: target is outside the Lent page's scope",
                    )
                    .await?;
                    return Ok(TargetCommandAction::Done);
                }
            } else if session_id.is_none() {
                // Playwright's `connectOverCDP` sends browser-level
                // `Target.getTargetInfo` with no `targetId` right after
                // `Target.setAutoAttach` as a synchronization barrier. Answer
                // with a synthetic browser target without querying or leaking
                // any other Session's targets.
                send_ws_result(
                    ws_tx,
                    id,
                    session_id,
                    json!({
                        "targetInfo": {
                            "targetId": "browser",
                            "type": "browser",
                            "title": "",
                            "url": "",
                            "attached": true,
                            "canAccessOpener": false,
                        }
                    }),
                )
                .await?;
                return Ok(TargetCommandAction::Done);
            }
            forward_raw(driver, ws_tx, id, session_id, method, params).await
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
            match driver
                .create_and_adopt_lent_target(
                    state.lent_targets,
                    create_params,
                    &call,
                    pending_create,
                )
                .await
            {
                Ok(created) => {
                    if let Some(tid) = created.target_id.as_deref() {
                        state.visible_targets.insert(tid.to_owned());
                        state.created_targets.insert(tid.to_owned());
                        state.created_ancestors.insert(tid.to_owned());
                    }
                    if let Some(pending) = pending_create.take() {
                        pending.disarm();
                    }
                    if let Some(tid) = created.target_id.as_deref()
                        && *state.auto_attach_browser
                        && let Some(error) = attach_visible_target(
                            driver,
                            page,
                            tid,
                            state.tracker,
                            state.event_tx,
                            state.connection_stop,
                            ws_tx,
                        )
                        .await?
                    {
                        return Ok(TargetCommandAction::DriverError(error));
                    }
                    if let (Some(url), Some(adopted_session)) =
                        (requested_url, created.adopted_session)
                    {
                        return Ok(TargetCommandAction::QueueCreateNavigate {
                            adopted_session,
                            target_id: created.target_id,
                            url,
                            answer: created.answer,
                        });
                    }
                    send_ws_result(ws_tx, id, session_id, created.answer).await?;
                }
                Err(error) => return Ok(TargetCommandAction::DriverError(error)),
            }
            Ok(TargetCommandAction::Done)
        }
        "Target.attachToTarget" => {
            let Some(tid) = params.get("targetId").and_then(Value::as_str) else {
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: targetId required",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
            };
            if !state.visible_targets.contains(tid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "cannot attach to target outside Lent page",
                )
                .await;
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: cannot attach to target outside Lent page",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
            }
            match driver.attach_lent_target(tid, &call).await {
                Ok(sid) => {
                    state.tracker.insert_top_level(sid.clone(), tid.to_owned());
                    spawn_session_forwarder(
                        driver,
                        page,
                        sid.clone(),
                        state.event_tx.clone(),
                        state.connection_stop.clone(),
                    );
                    send_ws_result(ws_tx, id, session_id, json!({ "sessionId": sid })).await?;
                }
                Err(error) => return Ok(TargetCommandAction::DriverError(error)),
            }
            Ok(TargetCommandAction::Done)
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
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: Target.detachFromTarget by targetId is refused; pass a lent sessionId",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
            }
            let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
                record_refused(page, page_id, method, "sessionId required").await;
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: sessionId required for Target.detachFromTarget",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
            };
            if !state.tracker.contains(sid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "cannot detach session outside Lent page",
                )
                .await;
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: cannot detach session outside Lent page",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
            }
            let detach_sid = sid.to_owned();
            let target = session_id.map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
            match driver
                .send_raw_cdp(target, method.to_owned(), params, &call)
                .await
            {
                Ok(result) => {
                    let detached_lent = state
                        .tracker
                        .remove_session(&detach_sid)
                        .is_some_and(|tid| tid == state.lent_target_id);
                    if detached_lent {
                        let _guard = page.lend_teardown.begin();
                        (state.on_target_detached)().await;
                    }
                    send_ws_result(ws_tx, id, session_id, result).await?;
                }
                Err(error) => return Ok(TargetCommandAction::DriverError(error)),
            }
            Ok(TargetCommandAction::Done)
        }
        "Target.closeTarget" | "Target.activateTarget" => {
            let Some(tid) = params
                .get("targetId")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: targetId required",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
            };
            if !state.visible_targets.contains(&tid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "target is outside the Lent page's scope",
                )
                .await;
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: target is outside the Lent page's scope",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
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
                        state.announced_targets.remove(&tid);
                        state.tracker.drop_target(&tid);
                        if closing_lent {
                            (state.on_lent_target_closed)().await;
                        }
                    }
                    send_ws_result(ws_tx, id, session_id, result).await?;
                }
                Err(error) => return Ok(TargetCommandAction::DriverError(error)),
            }
            Ok(TargetCommandAction::Done)
        }
        "Target.setDiscoverTargets" => {
            let discover = params
                .get("discover")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let turning_on = discover && !*state.discover_targets;
            *state.discover_targets = discover;
            if discover {
                match driver
                    .send_raw_cdp(
                        RawCdpTarget::Browser,
                        "Target.getTargets".to_owned(),
                        json!({}),
                        &call,
                    )
                    .await
                {
                    Ok(answer) => {
                        if let Some(infos) = answer.get("targetInfos").and_then(Value::as_array) {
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
                            if let Some(error) = notify_reconciled_targets(
                                driver,
                                page,
                                &newly_visible,
                                state,
                                ws_tx,
                            )
                            .await?
                            {
                                return Ok(TargetCommandAction::DriverError(error));
                            }
                        }
                    }
                    Err(error) => {
                        if page.lease().is_some_and(|l| l.check().is_err()) {
                            return Ok(TargetCommandAction::DriverError(error));
                        }
                        tracing::debug!(
                            %error,
                            "Target.getTargets failed while enabling Target.setDiscoverTargets"
                        );
                    }
                }
            } else {
                state.announced_targets.clear();
            }
            send_ws_result(ws_tx, id, session_id, json!({})).await?;
            Ok(TargetCommandAction::Done)
        }
        "Target.setAutoAttach" => {
            let enable = params
                .get("autoAttach")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(sid) = session_id {
                // Record auto-attach on dispatch when enabling so teardown
                // still disables it on mid-flight cancel, and clear it only
                // after Chrome confirms `autoAttach: false` with `Ok`.
                if enable {
                    state.tracker.set_session_auto_attach(sid, true);
                }
                let action = forward_raw(driver, ws_tx, id, session_id, method, params).await?;
                if !enable && matches!(action, TargetCommandAction::Done) {
                    state.tracker.set_session_auto_attach(sid, false);
                }
                return Ok(action);
            }
            *state.auto_attach_browser = enable;
            if enable {
                let already_attached: BTreeSet<String> =
                    state.tracker.sessions.values().cloned().collect();
                let to_attach: Vec<String> = state
                    .visible_targets
                    .iter()
                    .filter(|tid| !already_attached.contains(*tid))
                    .cloned()
                    .collect();
                for tid in to_attach {
                    if let Some(error) = attach_visible_target(
                        driver,
                        page,
                        &tid,
                        state.tracker,
                        state.event_tx,
                        state.connection_stop,
                        ws_tx,
                    )
                    .await?
                    {
                        return Ok(TargetCommandAction::DriverError(error));
                    }
                }
            }
            send_ws_result(ws_tx, id, session_id, json!({})).await?;
            Ok(TargetCommandAction::Done)
        }
        "Browser.getWindowForTarget" => {
            let requested = match params.get("targetId") {
                Some(raw) => {
                    if let Some(tid) = raw.as_str() {
                        Some(tid.to_owned())
                    } else {
                        record_refused(page, page_id, method, "targetId must be a string").await;
                        send_ws_error(
                            ws_tx,
                            id,
                            session_id,
                            "cdp_command_refused: targetId must be a string",
                        )
                        .await?;
                        return Ok(TargetCommandAction::Done);
                    }
                }
                None => session_id.and_then(|sid| state.tracker.target_of(sid).map(str::to_owned)),
            };
            let Some(tid) = requested else {
                record_refused(
                    page,
                    page_id,
                    method,
                    "Browser.getWindowForTarget requires a visible targetId",
                )
                .await;
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: Browser.getWindowForTarget requires a visible targetId",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
            };
            if !state.visible_targets.contains(&tid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "target is outside the Lent page's scope",
                )
                .await;
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: target is outside the Lent page's scope",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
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
                    send_ws_result(ws_tx, id, session_id, result).await?;
                }
                Err(error) => return Ok(TargetCommandAction::DriverError(error)),
            }
            Ok(TargetCommandAction::Done)
        }
        "Browser.getWindowBounds" | "Browser.setWindowBounds" => {
            let Some(wid) = params.get("windowId").and_then(Value::as_i64) else {
                record_refused(page, page_id, method, "windowId required").await;
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: windowId required",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
            };
            if !state.visible_windows.contains(&wid) {
                record_refused(
                    page,
                    page_id,
                    method,
                    "windowId is outside the Lent page's scope",
                )
                .await;
                send_ws_error(
                    ws_tx,
                    id,
                    session_id,
                    "cdp_command_refused: windowId is outside the Lent page's scope",
                )
                .await?;
                return Ok(TargetCommandAction::Done);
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
            .await?;
            Ok(TargetCommandAction::Done)
        }
    }
}

/// Attaches the library to a visible target and emits `Target.attachedToTarget`.
/// Returns `Ok(Some(error))` when a driver command fails after the page's lease
/// ended so callers surface `attach_ended` instead of silently replying `Ok({})`.
async fn attach_visible_target<S>(
    driver: &PageDriver,
    page: &OpenPage,
    target_id: &str,
    tracker: &mut SessionTracker,
    event_tx: &mpsc::Sender<SessionEventMsg>,
    connection_stop: &CancellationToken,
    ws_tx: &mut S,
) -> Result<Option<CallError>, ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let call = Call::Action {
        operation: "page.lend",
    };
    let sid = match driver.attach_lent_target(target_id, &call).await {
        Ok(sid) => sid,
        Err(error) if page.lease().is_some_and(|l| l.check().is_err()) => return Ok(Some(error)),
        Err(_) => return Ok(None),
    };
    tracker.insert_top_level(sid.clone(), target_id.to_owned());
    spawn_session_forwarder(
        driver,
        page,
        sid.clone(),
        event_tx.clone(),
        connection_stop.clone(),
    );
    let target_info = match driver
        .send_raw_cdp(
            RawCdpTarget::Browser,
            "Target.getTargetInfo".to_owned(),
            json!({ "targetId": target_id }),
            &call,
        )
        .await
    {
        Ok(v) => v
            .get("targetInfo")
            .cloned()
            .unwrap_or_else(|| json!({ "targetId": target_id, "type": "page", "attached": true })),
        Err(error) if page.lease().is_some_and(|l| l.check().is_err()) => return Ok(Some(error)),
        Err(_) => json!({ "targetId": target_id, "type": "page", "attached": true }),
    };

    let evt = json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": sid,
            "targetInfo": target_info,
            "waitingForDebugger": false,
        },
    });
    send_ws_json(ws_tx, &evt).await?;
    Ok(None)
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
) -> Result<Option<CallError>, ()>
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
        if *state.auto_attach_browser
            && !state.tracker.has_target(tid)
            && let Some(error) = attach_visible_target(
                driver,
                page,
                tid,
                state.tracker,
                state.event_tx,
                state.connection_stop,
                ws_tx,
            )
            .await?
        {
            return Ok(Some(error));
        }
    }
    Ok(None)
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
    announced_targets: &mut BTreeSet<String>,
    tracker: &mut SessionTracker,
    discover_targets: bool,
    auto_attach_browser: bool,
    driver: &PageDriver,
    page: &OpenPage,
    event_tx: &mpsc::Sender<SessionEventMsg>,
    connection_stop: &CancellationToken,
    ws_tx: &mut S,
) -> Result<Option<CallError>, ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    match method {
        "Target.targetCreated" | "Target.attachedToTarget" => {
            let Some(info) = params.get("targetInfo") else {
                return Ok(None);
            };
            let Some(tid) = info.get("targetId").and_then(Value::as_str) else {
                return Ok(None);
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
                if auto_attach_browser
                    && !tracker.has_target(tid)
                    && let Some(error) = attach_visible_target(
                        driver,
                        page,
                        tid,
                        tracker,
                        event_tx,
                        connection_stop,
                        ws_tx,
                    )
                    .await?
                {
                    return Ok(Some(error));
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
                return Ok(None);
            };
            if visible_targets.remove(tid) {
                created_targets.remove(tid);
                announced_targets.remove(tid);
                tracker.drop_target(tid);
                if discover_targets {
                    send_ws_json(ws_tx, &json!({ "method": method, "params": params })).await?;
                }
            }
        }
        "Target.detachedFromTarget" => {
            if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                tracker.remove_session(sid);
            }
        }
        _ => {}
    }
    Ok(None)
}

/// Spawns a task under the page's `TaskOwner` that forwards raw CDP events from
/// `session_id` to `event_tx` until `stop` cancels or the session ends. On
/// `stop.cancelled()`, drains up to [`MAX_FORWARDER_DRAIN`] already-buffered
/// subscription events into `event_tx` before exiting so teardown never drops
/// `Target.attachedToTarget(waitingForDebugger: true)` events buffered before
/// `Target.setAutoAttach(false)` completed (ADR 0089; #775).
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
                () = stop.cancelled() => {
                    let mut drained = 0_usize;
                    while drained < MAX_FORWARDER_DRAIN {
                        match subscription.next().now_or_never() {
                            Some(Some(event)) => {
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
                                drained += 1;
                            }
                            _ => break,
                        }
                    }
                    break;
                }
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

async fn cut_ws_pending_on_lease_end<S>(
    ws_tx: &mut S,
    in_flight: &mut InFlightCommands,
    reason: AttachEndReason,
    work_item_id: Option<&str>,
) -> AttachCutReason
where
    S: futures_util::Sink<Message> + Unpin,
{
    in_flight
        .drain_attach_ended(ws_tx, reason, work_item_id)
        .await;
    let _ = send_ws_close(ws_tx, reason).await;
    AttachCutReason::from(reason)
}

async fn cut_ws_on_lease_end<S>(
    ws_tx: &mut S,
    id: &Value,
    session_id: Option<&str>,
    reason: AttachEndReason,
    work_item_id: Option<&str>,
) -> AttachCutReason
where
    S: futures_util::Sink<Message> + Unpin,
{
    let _ = send_attach_ended_error(ws_tx, id, session_id, reason, work_item_id).await;
    let _ = send_ws_close(ws_tx, reason).await;
    AttachCutReason::from(reason)
}

async fn queue_raw_while_leased<S, P>(
    driver: &PageDriver,
    ws_tx: &mut S,
    fence: &mut LoopFence<'_, P>,
    in_flight: &mut InFlightCommands,
    tracker: &mut SessionTracker,
    cmd: RawCommand<'_>,
) -> Result<(), AttachCutReason>
where
    S: futures_util::Sink<Message> + Unpin,
    P: Future,
{
    let call = lend_call(cmd.method, &cmd.params);
    let target = cmd
        .session_id
        .map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
    let queued = fence
        .race(driver.start_raw_cdp(target, cmd.method.to_owned(), cmd.params, &call))
        .await;
    match queued {
        Err(interrupt) => Err(fence
            .cut_with_current(ws_tx, in_flight, &cmd.id, cmd.session_id, interrupt)
            .await),
        Ok(Ok(reply)) => {
            let on_reply_clear = cmd
                .session_id
                .and_then(|sid| tracker.note_pass_queued(sid, cmd.method));
            in_flight.push(
                cmd.id,
                cmd.session_id.map(str::to_owned),
                None,
                on_reply_clear,
                reply,
            );
            Ok(())
        }
        Ok(Err(error)) => {
            if let Some(reason) = fence.lease_ended_now() {
                return Err(fence
                    .cut_on_lease_end(ws_tx, in_flight, &cmd.id, cmd.session_id, reason)
                    .await);
            }
            send_ws_error(ws_tx, &cmd.id, cmd.session_id, &error.to_string())
                .await
                .map_err(|()| AttachCutReason::ClientDisconnected)
        }
    }
}

async fn forward_raw<S>(
    driver: &PageDriver,
    ws_tx: &mut S,
    id: &Value,
    session_id: Option<&str>,
    method: &str,
    params: Value,
) -> Result<TargetCommandAction, ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let call = lend_call(method, &params);
    let target = session_id.map_or(RawCdpTarget::Browser, RawCdpTarget::Session);
    match driver
        .send_raw_cdp(target, method.to_owned(), params, &call)
        .await
    {
        Ok(result) => {
            send_ws_result(ws_tx, id, session_id, result).await?;
            Ok(TargetCommandAction::Done)
        }
        Err(error) => Ok(TargetCommandAction::DriverError(error)),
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

fn lease_ended_now(lease_guard: &mut LeaseGuard, page: &OpenPage) -> Option<AttachEndReason> {
    lease_guard.check_now().or_else(|| {
        page.lease()
            .and_then(|l| l.check().err())
            .map(goodfetch_engine::lease::LeaseEnded::as_attach_reason)
    })
}

fn resolve_cut_reason(
    lease_guard: &mut LeaseGuard,
    page: &OpenPage,
    close_reason: &crate::sync::Mutex<Option<AttachCutReason>>,
    default: AttachCutReason,
) -> AttachCutReason {
    lease_ended_now(lease_guard, page)
        .map(AttachCutReason::from)
        .or_else(|| *close_reason.lock())
        .unwrap_or(default)
}

const fn attach_end_reason(reason: AttachCutReason) -> Option<AttachEndReason> {
    match reason {
        AttachCutReason::LeaseLost => Some(AttachEndReason::LeaseLost),
        AttachCutReason::LeaseReleased => Some(AttachEndReason::LeaseReleased),
        AttachCutReason::Unconfirmed => Some(AttachEndReason::Unconfirmed),
        AttachCutReason::Closed
        | AttachCutReason::BrowserClose
        | AttachCutReason::ClientDisconnected
        | AttachCutReason::PageClosed => None,
    }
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
        let mut tracker = SessionTracker::default();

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
            &mut tracker,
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
            &mut tracker,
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
            &mut tracker,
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
            &mut tracker,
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
        let mut tracker = SessionTracker::default();

        // Launcher tab closes before its popup is observed by browser_events.
        track_browser_event_for_cleanup(
            "Target.targetDestroyed",
            &json!({ "targetId": "loan-launcher" }),
            "ctx-1",
            &mut visible,
            &mut created,
            &mut ancestors,
            &mut tracker,
        );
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
    fn session_tracker_tracks_paused_requests_and_child_targets_and_clears_on_detach() {
        let mut tracker = SessionTracker::default();
        tracker.insert_top_level("parent-sid".to_owned(), "lent-1".to_owned());

        // Enable Fetch, auto-attach, Debugger, and Runtime on parent.
        assert_eq!(tracker.note_pass_queued("parent-sid", "Fetch.enable"), None);
        tracker.set_session_auto_attach("parent-sid", true);
        assert_eq!(
            tracker.note_pass_queued("parent-sid", "Debugger.enable"),
            None
        );
        assert_eq!(
            tracker.note_pass_queued("parent-sid", "Runtime.enable"),
            None
        );
        assert!(tracker.fetch_enabled.contains("parent-sid"));
        assert!(tracker.auto_attach_enabled.contains("parent-sid"));
        assert!(tracker.debugger_enabled.contains("parent-sid"));
        assert!(tracker.runtime_enabled.contains("parent-sid"));

        // Child worker attaches with `waitingForDebugger: true`.
        let mut visible = BTreeSet::from(["lent-1".to_owned()]);
        let mut created = BTreeSet::new();
        let mut ancestors = BTreeSet::new();
        let attached = track_session_event(
            &SessionEventMsg {
                session_id: "parent-sid".to_owned(),
                method: "Target.attachedToTarget".to_owned(),
                params: json!({
                    "sessionId": "worker-sid",
                    "waitingForDebugger": true,
                    "targetInfo": {
                        "targetId": "worker-tid",
                        "type": "worker",
                        "browserContextId": "ctx-1",
                    }
                }),
            },
            &mut visible,
            &mut created,
            &mut ancestors,
            &mut tracker,
        );
        assert_eq!(attached.as_deref(), Some("worker-sid"));
        assert_eq!(
            tracker.child_sessions.get("worker-sid"),
            Some(&Some("parent-sid".to_owned()))
        );
        assert!(tracker.waiting_for_debugger.contains("worker-sid"));
        // Worker target is not in browser-level `live_ids`, yet child sessions are NOT skipped.
        let live_ids = BTreeSet::from(["lent-1"]);
        assert!(!session_target_is_gone(
            &tracker,
            "worker-sid",
            Some(&live_ids)
        ));

        // Queueing `Runtime.runIfWaitingForDebugger` keeps waiting_for_debugger until Ok reply.
        let (clear_wait, wait_seq) = tracker
            .note_pass_queued("worker-sid", "Runtime.runIfWaitingForDebugger")
            .expect("clear token");
        assert!(tracker.waiting_for_debugger.contains("worker-sid"));
        tracker.apply_reply_clear("worker-sid", clear_wait, wait_seq);
        assert!(!tracker.waiting_for_debugger.contains("worker-sid"));

        // Re-pause another child and verify `Target.detachedFromTarget` clears everything.
        assert!(tracker.note_child_attached(Some("parent-sid"), "worker-2", "worker-tid-2", true));
        assert!(tracker.waiting_for_debugger.contains("worker-2"));
        let _ = track_session_event(
            &SessionEventMsg {
                session_id: "parent-sid".to_owned(),
                method: "Target.detachedFromTarget".to_owned(),
                params: json!({ "sessionId": "worker-2" }),
            },
            &mut visible,
            &mut created,
            &mut ancestors,
            &mut tracker,
        );
        assert!(!tracker.contains("worker-2"));
        assert!(!tracker.child_sessions.contains_key("worker-2"));
        assert!(!tracker.waiting_for_debugger.contains("worker-2"));

        // Explicit disable commands clear only after `apply_reply_clear`, and a
        // pipelined re-enable supersedes an earlier pending disable reply.
        let (clear_fetch, fetch_seq) = tracker
            .note_pass_queued("parent-sid", "Fetch.disable")
            .expect("fetch clear");
        assert!(tracker.fetch_enabled.contains("parent-sid"));
        // Pipelined re-enable before disable reply arrives keeps fetch_enabled set.
        assert_eq!(tracker.note_pass_queued("parent-sid", "Fetch.enable"), None);
        tracker.apply_reply_clear("parent-sid", clear_fetch, fetch_seq);
        assert!(tracker.fetch_enabled.contains("parent-sid"));
        // Subsequent disable confirmed with Ok clears fetch_enabled.
        let (clear_fetch2, fetch_seq2) = tracker
            .note_pass_queued("parent-sid", "Fetch.disable")
            .expect("fetch clear 2");
        tracker.apply_reply_clear("parent-sid", clear_fetch2, fetch_seq2);
        assert!(!tracker.fetch_enabled.contains("parent-sid"));

        tracker.set_session_auto_attach("parent-sid", false);
        let (clear_dbg, dbg_seq) = tracker
            .note_pass_queued("parent-sid", "Debugger.disable")
            .expect("debugger clear");
        assert!(tracker.debugger_enabled.contains("parent-sid"));
        tracker.apply_reply_clear("parent-sid", clear_dbg, dbg_seq);
        assert!(!tracker.auto_attach_enabled.contains("parent-sid"));
        assert!(!tracker.debugger_enabled.contains("parent-sid"));
    }

    #[test]
    fn lend_call_uses_navigation_call_for_navigation_commands() {
        assert_eq!(
            lend_call("Page.navigate", &json!({ "url": "https://site.test/slow" })),
            Call::Navigation {
                url: "https://site.test/slow".to_owned()
            }
        );
        assert_eq!(
            lend_call("Page.reload", &json!({})),
            Call::Navigation { url: String::new() }
        );
        assert_eq!(
            lend_call("Page.navigateToHistoryEntry", &json!({ "entryId": 1 })),
            Call::Navigation { url: String::new() }
        );
        assert_eq!(
            lend_call("Runtime.evaluate", &json!({ "expression": "1+1" })),
            Call::Action {
                operation: "page.lend"
            }
        );
    }

    #[test]
    fn ordered_child_sessions_detaches_deepest_first_and_parent_detach_prunes_descendants() {
        let mut tracker = SessionTracker::default();
        tracker.insert_top_level("top-page".to_owned(), "tid-page".to_owned());
        // Nested hierarchy: top-page -> oopif-z -> worker-a (lexicographically
        // smaller than oopif-z, so BTreeMap order would detach in the wrong order).
        assert!(tracker.note_child_attached(Some("top-page"), "oopif-z", "tid-oopif", false));
        assert!(tracker.note_child_attached(Some("oopif-z"), "worker-a", "tid-worker", true));
        assert!(tracker.note_child_attached(Some("top-page"), "sibling-b", "tid-sib", false));

        let ordered = ordered_child_sessions(&tracker.child_sessions);
        let sids: Vec<&str> = ordered.iter().map(|(sid, _)| sid.as_str()).collect();
        assert_eq!(
            sids,
            vec!["worker-a", "oopif-z", "sibling-b"],
            "grandchild must detach before intermediate child, tie-broken deterministically"
        );

        // Detaching `top-page` transitively prunes every descendant session.
        assert_eq!(
            tracker.remove_session("top-page").as_deref(),
            Some("tid-page")
        );
        assert!(tracker.sessions.is_empty());
        assert!(tracker.child_sessions.is_empty());
        assert!(tracker.waiting_for_debugger.is_empty());
    }
}
